//! Authenticated HTTP transport for the shared change-record service.

use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Json, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};

use crate::backend::{ImmutableBackend, ObjectKey, SOURCE_PROFILE_V1};
use crate::change_record::{
    ActionFinishV1, ActionMutationReceiptV1, ActionStartV1, CaptureBatchV1, CaptureTargetV1,
    ChangeRecordResponseV1, ConversationMissingRequestV1, ConversationMissingV1,
    ConversationPageV1, IngestReceiptV1, MAX_BATCH_BYTES, MAX_CONVERSATION_MISSING_DIGESTS,
    MAX_SHARED_BODY_BYTES,
};
use crate::store::digest;

use super::change_record::{ConversationAudience, SharedBodyRow, SharedBodyState};
use super::http::{ApiError, Authenticated, JsonBody, Reader, blocking};
use super::store::{Store, unix_now};
use super::viewer::Shown;
use super::work::WorkRepositoryScope;
use super::work_http::actionable_status;
use super::{HubError, HubState, Principal};
use serde::Deserialize;

/// The trust domain of shared-body object keys, whose repository component is the work id.
pub const SHARED_BODY_DOMAIN: &str = "hub-conversation";
const SHARED_BODY_INCARNATION: &str = "v1";
/// Rows handled per sweep batch; a pass repeats batches until one comes back short.
const SWEEP_BATCH: usize = 100;
/// A pass stops starting new batches after this long; the rest waits for the next pass.
const SWEEP_BUDGET: Duration = Duration::from_secs(30);
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// A pass refused with `Busy` is retried this often, this many times, before waiting for the
/// next interval.
const SWEEP_BUSY_RETRY: Duration = Duration::from_secs(5);
const SWEEP_BUSY_ATTEMPTS: usize = 12;
/// A failed object removal is retried after one hour, doubling to at most a day.
const DELETE_BACKOFF_FIRST: i64 = 60 * 60;
const DELETE_BACKOFF_MAX: i64 = 24 * 60 * 60;
/// An available row younger than this may be between its mark and its object write, so a read
/// that finds no object leaves it alone.
const UPLOAD_GRACE: i64 = 120;

pub fn routes() -> Router<HubState> {
    Router::new()
        .route(
            "/v1/hub/repos/{repo}/change-records/events",
            post(ingest).layer(DefaultBodyLimit::max(MAX_BATCH_BYTES)),
        )
        .route(
            "/v1/hub/repos/{repo}/change-records/actions/start",
            post(action_start),
        )
        .route(
            "/v1/hub/repos/{repo}/change-records/actions/finish",
            post(action_finish),
        )
        .route(
            "/v1/hub/repos/{repo}/change-records/current",
            get(current_target),
        )
        .route("/v1/hub/repos/{repo}/change-records/{work_id}", get(show))
        .route(
            "/v1/hub/repos/{repo}/change-records/{work_id}/conversation",
            get(list_conversation),
        )
        .route(
            "/v1/hub/repos/{repo}/change-records/{work_id}/conversation/missing",
            post(missing_bodies),
        )
        .route(
            "/v1/hub/repos/{repo}/change-records/{work_id}/conversation/{sha256}",
            put(upload_body)
                .layer(DefaultBodyLimit::max(MAX_SHARED_BODY_BYTES as usize))
                .get(read_body)
                .delete(delete_body),
        )
}

async fn ingest(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path(repo): Path<String>,
    JsonBody(batch): JsonBody<CaptureBatchV1>,
) -> Result<Json<IngestReceiptV1>, ApiError> {
    scope(&principal, &repo)?;
    let store = state.store.clone();
    Ok(Json(
        blocking(&state, move || {
            store.change_ingest(&principal.token_id, &batch, unix_now())
        })
        .await?,
    ))
}

async fn action_start(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path(repo): Path<String>,
    JsonBody(start): JsonBody<ActionStartV1>,
) -> Result<Json<ActionMutationReceiptV1>, ApiError> {
    scope(&principal, &repo)?;
    let store = state.store.clone();
    Ok(Json(
        blocking(&state, move || {
            store.change_action_start(&principal.token_id, &start, unix_now())
        })
        .await?,
    ))
}

async fn action_finish(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path(repo): Path<String>,
    JsonBody(finish): JsonBody<ActionFinishV1>,
) -> Result<Json<ActionMutationReceiptV1>, ApiError> {
    scope(&principal, &repo)?;
    let store = state.store.clone();
    Ok(Json(
        blocking(&state, move || {
            store.change_action_finish(&principal.token_id, &finish, unix_now())
        })
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentTargetQuery {
    session_id: String,
    work_id: Option<String>,
}

async fn current_target(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path(repo): Path<String>,
    Query(query): Query<CurrentTargetQuery>,
) -> Result<Json<CaptureTargetV1>, ApiError> {
    scope(&principal, &repo)?;
    if principal.read_only {
        return Err(ApiError::unauthorized());
    }
    let store = state.store.clone();
    let token = principal.token_id;
    let target = blocking(&state, move || {
        let now = unix_now();
        let session_id = store.session_name_for(&token, Some(&query.session_id), now)?;
        let item = store.capture_work_for_session_at(
            &token,
            &session_id,
            query.work_id.as_deref(),
            now,
        )?;
        Ok(item.map(|item| CaptureTargetV1 {
            version: 1,
            work_id: item.id,
            generation: item.generation,
            session_id,
        }))
    })
    .await?
    .ok_or_else(ApiError::not_found)?;
    Ok(Json(target))
}

async fn show(
    State(state): State<HubState>,
    Reader(principal): Reader,
    Path((repo, work_id)): Path<(String, String)>,
) -> Result<Json<ChangeRecordResponseV1>, ApiError> {
    scope(&principal, &repo)?;
    let summary = read_summary(&state, &principal, &work_id)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let response = ChangeRecordResponseV1::bounded(summary)?;
    response.validate_encoded_size()?;
    Ok(Json(response))
}

/// Shared HTTP/MCP read so both transports expose the same exact-version status enrichment.
pub(super) async fn read_summary(
    state: &HubState,
    principal: &Principal,
    work_id: &str,
) -> super::Result<Option<crate::change_record::ChangeRecordSummaryV1>> {
    let store = state.store.clone();
    let setup = state.onboarding.clone();
    let principal = principal.clone();
    let work_id = work_id.to_owned();
    blocking(state, move || {
        let now = unix_now();
        let Some(mut summary) = store.change_record(&principal.token_id, &work_id, now)? else {
            return Ok(None);
        };
        let status = actionable_status::read(&*store, &setup, &principal, now)
            .map(|mut status| {
                status.show(super::viewer::Viewer(&principal.owner.id));
                status
            })
            .ok();
        super::change_record::enrich_actionable_status(&mut summary, status.as_ref());
        Ok(Some(summary))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationQuery {
    cursor: Option<String>,
}

async fn list_conversation(
    State(state): State<HubState>,
    Reader(principal): Reader,
    Path((repo, work_id)): Path<(String, String)>,
    Query(query): Query<ConversationQuery>,
) -> Result<Json<ConversationPageV1>, ApiError> {
    scope(&principal, &repo)?;
    Ok(Json(
        conversation_page(&state, &principal, work_id, query.cursor).await?,
    ))
}

/// The caller's own entries, every author's for a Hub admin, and, while the repository shares
/// agent conversations, those of every author who has not opted out, for anyone who can read the
/// repository. Shared by the HTTP and MCP reads.
pub(super) async fn conversation_page(
    state: &HubState,
    principal: &Principal,
    work_id: String,
    cursor: Option<String>,
) -> Result<ConversationPageV1, ApiError> {
    let store = state.store.clone();
    let token = principal.token_id.clone();
    let admin = state.login.is_admin_user(&principal.owner);
    let repository_id = principal.repository_id;
    let host = principal.owner.identity.host.clone();
    let entries = blocking(state, move || {
        let audience = if admin {
            ConversationAudience::Everyone
        } else if super::conversation_sharing::repository_shares(&*store, &host, repository_id)? {
            ConversationAudience::Sharing
        } else {
            ConversationAudience::Own
        };
        let mut entries = store.shared_conversation_page(
            &token,
            &work_id,
            cursor.as_deref(),
            audience,
            unix_now(),
        )?;
        // Each entry names who shared it by login; a page holds at most a few authors.
        let mut logins = std::collections::HashMap::new();
        for entry in entries.iter_mut().flatten() {
            let Some(id) = entry.author.take() else {
                continue;
            };
            if !logins.contains_key(&id) {
                let login = store.user_by_id(&id)?.map(|user| user.login);
                logins.insert(id.clone(), login);
            }
            entry.author = logins[&id].clone();
        }
        Ok(entries)
    })
    .await?
    .ok_or_else(ApiError::not_found)?;
    let page = ConversationPageV1::bounded(entries)?;
    page.validate_encoded_size()?;
    Ok(page)
}

/// What a caller with no access to a digest is told. A caller who is not an admin gets the same
/// refusal for a digest that exists and one that does not, so the route is no existence oracle.
fn no_access(admin: bool) -> ApiError {
    if admin {
        ApiError::not_found()
    } else {
        ApiError::forbidden()
    }
}

/// A shared body's verified bytes for its author, Hub admins and, while the repository shares
/// agent conversations and its author has not opted out, anyone who can read the repository.
/// Shared by the HTTP and MCP reads. Never uploaded is `not_found`, expired or deleted is `gone`, and an object that is
/// missing, corrupt or not the declared size is `integrity_failure` (424).
pub(super) async fn conversation_body(
    state: &HubState,
    principal: &Principal,
    work_id: String,
    sha256: String,
) -> Result<Vec<u8>, ApiError> {
    if !lower_hex_digest(&sha256) {
        return Err(ApiError::invalid());
    }
    let store = state.store.clone();
    let objects = state.objects.clone();
    let admin = state.login.is_admin_user(&principal.owner);
    let token = principal.token_id.clone();
    let repository_id = principal.repository_id;
    let host = principal.owner.identity.host.clone();
    blocking(
        state,
        move || -> Result<Result<Vec<u8>, ApiError>, HubError> {
            let now = unix_now();
            let Some(mut access) = store.shared_body_lookup(&token, &work_id, &sha256, now)? else {
                return Ok(Err(ApiError::not_found()));
            };
            let all = admin
                || super::conversation_sharing::repository_shares(&*store, &host, repository_id)?;
            if all && !admin {
                // Opting out hides what the author shared before, as in the listing. A reader is
                // then told what they are told for a digest nobody declared.
                let mut kept = Vec::with_capacity(access.rows.len());
                for row in std::mem::take(&mut access.rows) {
                    if row.author == access.caller
                        || super::conversation_sharing::person_shares(
                            &*store,
                            &host,
                            &row.author,
                            repository_id,
                        )?
                    {
                        kept.push(row);
                    }
                }
                access.rows = kept;
            }
            let Some(row) = access.accessible(all, now) else {
                return Ok(Err(no_access(all)));
            };
            let row = row.clone();
            match row.state_at(now) {
                SharedBodyState::Declared => return Ok(Err(ApiError::not_found())),
                SharedBodyState::Expired | SharedBodyState::Deleted => {
                    return Ok(Err(ApiError::gone()));
                }
                SharedBodyState::Available => {}
            }
            match objects.get_verified(
                &shared_body_key(&work_id, &sha256)?,
                SHARED_BODY_INCARNATION,
            ) {
                Ok(bytes) if bytes.len() as u64 == row.size_bytes => Ok(Ok(bytes)),
                result @ (Ok(_)
                | Err(
                    crate::Error::NotFound(_)
                    | crate::Error::MissingObject(_)
                    | crate::Error::Invalid(_),
                )) => {
                    // A vanished object is not coming back by itself: demote the rows so the
                    // authors' preflight lists the body missing and the clients upload it again.
                    if matches!(
                        result,
                        Err(crate::Error::NotFound(_) | crate::Error::MissingObject(_))
                    ) && row.uploaded_at.is_some_and(|at| now - at > UPLOAD_GRACE)
                        && let Err(error) =
                            store.shared_body_demote_available(&work_id, &sha256, None)
                    {
                        crate::hub::error_envelope::log_internal(&error);
                    }
                    Ok(Err(ApiError::new(
                        StatusCode::FAILED_DEPENDENCY,
                        "integrity_failure",
                    )))
                }
                Err(error) => Err(error.into()),
            }
        },
    )
    .await?
}

async fn read_body(
    State(state): State<HubState>,
    Reader(principal): Reader,
    Path((repo, work_id, sha256)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    scope(&principal, &repo)?;
    let bytes = conversation_body(&state, &principal, work_id, sha256).await?;
    // The body is untrusted agent output: never let a browser render or sniff it.
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"conversation.json\""),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn scope(principal: &Principal, repo: &str) -> Result<(), ApiError> {
    if principal.repository != repo {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

fn shared_body_key(work_id: &str, sha256: &str) -> Result<ObjectKey, HubError> {
    Ok(ObjectKey::new(
        SHARED_BODY_DOMAIN,
        work_id,
        SOURCE_PROFILE_V1,
        sha256,
    )?)
}

fn lower_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Retry delay after the `attempts`-th failed removal of an object.
fn delete_backoff(attempts: i64) -> i64 {
    (DELETE_BACKOFF_FIRST << attempts.clamp(0, 10)).min(DELETE_BACKOFF_MAX)
}

/// Removes the object unless another declaration of the digest may still need it, and records
/// `row` as removed. A failure leaves the row pending for the sweep, after the backoff or at
/// once with `retry_now`.
fn physically_delete(
    store: &dyn Store,
    objects: &dyn ImmutableBackend,
    row: &SharedBodyRow,
    now: i64,
    retry_now: bool,
) -> Result<(), HubError> {
    let removed = (|| {
        if !store.shared_body_object_in_use(&row.work, &row.digest)? {
            let key = shared_body_key(&row.work, &row.digest)?;
            // Kept so an upload that was acknowledged while the object went away can be restored.
            let bytes = match objects.get_verified(&key, SHARED_BODY_INCARNATION) {
                Ok(bytes) => Some(bytes),
                Err(
                    crate::Error::NotFound(_)
                    | crate::Error::MissingObject(_)
                    | crate::Error::Invalid(_),
                ) => None,
                Err(error) => return Err(error.into()),
            };
            objects.delete_incarnation(&key, SHARED_BODY_INCARNATION)?;
            if store.shared_body_object_in_use(&row.work, &row.digest)? {
                let restored = bytes.is_some_and(|bytes| {
                    objects
                        .put_if_absent(&key, SHARED_BODY_INCARNATION, &bytes)
                        .is_ok()
                });
                // Without the bytes the author uploads again.
                if !restored {
                    store.shared_body_demote_available(&row.work, &row.digest, None)?;
                }
            }
        }
        store.shared_body_mark_physically_deleted(&row.work, &row.digest, &row.author, now)
    })();
    if removed.is_err() {
        let retry_at = if retry_now {
            now
        } else {
            now.saturating_add(delete_backoff(row.delete_attempts))
        };
        if let Err(error) =
            store.shared_body_delete_failed(&row.work, &row.digest, &row.author, retry_at)
        {
            crate::hub::error_envelope::log_internal(&error);
        }
    }
    removed
}

/// A refusal the caller should see as a status, as opposed to a store failure.
type Refusal = Result<(), ApiError>;

async fn upload_body(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path((repo, work_id, sha256)): Path<(String, String, String)>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    scope(&principal, &repo)?;
    if !lower_hex_digest(&sha256) {
        return Err(ApiError::invalid());
    }
    let store = state.store.clone();
    let objects = state.objects.clone();
    let (hub, repository) = (state.clone(), WorkRepositoryScope::of(&principal));
    let token = principal.token_id;
    let admin = state.login.is_admin_user(&principal.owner);
    let (author, repository_id) = (principal.owner.id, principal.repository_id);
    blocking(&state, move || -> Result<Refusal, HubError> {
        let now = unix_now();
        let retention = hub.shared_conversation_retention_days(&repository)? * 24 * 60 * 60;
        // Off means off: nothing more is stored once the repository stops sharing, keeps no
        // bodies, or this person opts out, whatever the client still holds.
        if retention == 0
            || !super::conversation_sharing::person_shares(
                &*store,
                &repository.host,
                &author,
                repository_id,
            )?
        {
            return Ok(Err(ApiError::new(StatusCode::FORBIDDEN, "sharing_off")));
        }
        let Some(access) = store.shared_body_lookup(&token, &work_id, &sha256, now)? else {
            return Ok(Err(ApiError::not_found()));
        };
        // Only the author uploads, and only against their own declaration.
        let Some(row) = access.own() else {
            return Ok(Err(no_access(admin)));
        };
        match row.state_at(now) {
            SharedBodyState::Expired | SharedBodyState::Deleted => {
                return Ok(Err(ApiError::gone()));
            }
            SharedBodyState::Available => return Ok(Ok(())),
            SharedBodyState::Declared => {}
        }
        // Refused, never truncated: the bytes must be exactly the body the event declared.
        if body.len() as u64 != row.size_bytes || digest(&body) != sha256 {
            return Ok(Err(ApiError::invalid()));
        }
        let key = shared_body_key(&work_id, &sha256)?;
        objects.prepare_publication(&key, SHARED_BODY_INCARNATION)?;
        // Available first, object second: a removal that sees this row available keeps the object
        // or demotes the row, and the put restores bytes a racing removal took.
        if store.shared_body_mark_available(&work_id, &sha256, &row.author, now, retention)?
            != Some(SharedBodyState::Available)
        {
            // Deleted or expired while uploading.
            return Ok(Err(ApiError::gone()));
        }
        // Another author's upload of the same body may already be there; the bytes are the same.
        if let Err(error) = objects.put_if_absent(&key, SHARED_BODY_INCARNATION, &body) {
            // Never leave an available row without its object: let the client retry.
            if let Err(revert) =
                store.shared_body_demote_available(&work_id, &sha256, Some(&row.author))
            {
                super::error_envelope::log_internal(&revert);
            }
            return Err(error.into());
        }
        // Deleted between the mark and the write: the remover found no object to take, so this
        // write must not leave the bytes behind.
        if !store.shared_body_object_in_use(&work_id, &sha256)? {
            let own = store
                .shared_body_lookup(&token, &work_id, &sha256, unix_now())?
                .and_then(|access| access.own().cloned());
            return Ok(Err(match own {
                // Demoted by a racing removal, not deleted: the client keeps the body pending.
                Some(own) if own.state == SharedBodyState::Declared => {
                    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "retry_upload")
                }
                _ => {
                    if let Err(error) = physically_delete(&*store, &*objects, row, now, true) {
                        crate::hub::error_envelope::log_internal(&error);
                    }
                    ApiError::gone()
                }
            }));
        }
        Ok(Ok(()))
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

/// Largest brief turn summary accepted inline on MCP checkpoint / done calls.
pub(super) const MAX_TURN_SUMMARY_BYTES: usize = 8 * 1024;

/// Validates an inline MCP turn summary before any work mutation runs.
pub(super) fn validate_turn_summary(summary: &str) -> super::Result<String> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(HubError::Invalid("turn_summary must not be empty".into()));
    }
    if trimmed.len() > MAX_TURN_SUMMARY_BYTES {
        return Err(HubError::Invalid(format!(
            "turn_summary exceeds {MAX_TURN_SUMMARY_BYTES} bytes"
        )));
    }
    if trimmed.bytes().any(|b| b == 0) {
        return Err(HubError::Invalid(
            "turn_summary must not contain NUL bytes".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(super) struct McpTurnSummary<'a> {
    pub work_id: &'a str,
    pub generation: i64,
    pub session_id: &'a str,
    pub operation_id: &'a str,
    pub sequence: u64,
    pub observed_at: i64,
    pub summary: &'a str,
    pub now: i64,
}

/// Records an MCP-only session's brief turn summary into the existing shared-conversation
/// pipeline when the repository shares conversations and the author has not opted out.
pub(super) fn publish_mcp_turn_summary(
    hub: &HubState,
    principal: &Principal,
    turn: &McpTurnSummary<'_>,
) -> super::Result<bool> {
    use crate::change_record::{
        AgentHarnessV1, ArtifactMediaV1, ArtifactRefV1, CaptureModeV1, CapturedEventKindV1,
        CapturedEventV1, ContentAvailabilityV1, RetentionClassV1, SCHEMA_VERSION_V1,
        SessionIdentityV1,
    };
    use sha2::{Digest, Sha256};

    let repository = WorkRepositoryScope::of(principal);
    let retention = hub.shared_conversation_retention_days(&repository)? * 24 * 60 * 60;
    if retention == 0
        || !super::conversation_sharing::person_shares(
            hub.store.as_ref(),
            &repository.host,
            &principal.owner.id,
            principal.repository_id,
        )?
    {
        return Ok(false);
    }

    let mut hash = Sha256::new();
    for value in [
        principal.token_id.as_str(),
        turn.work_id,
        turn.session_id,
        turn.operation_id,
    ] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    hash.update(turn.generation.to_be_bytes());
    let id_hex = crate::store::hex_encode(&hash.finalize());
    let event_id = format!("evt:mcp-turn:{id_hex}");
    let batch_op_id = format!("mcp-turn-{id_hex}");

    let body = serde_json::to_vec(&serde_json::json!({
        "content": turn.summary,
        "message_id": event_id,
    }))
    .map_err(|_| HubError::Invalid("turn summary could not be encoded".into()))?;
    let sha256 = digest(&body);
    let size_bytes = body.len() as u64;

    let batch = CaptureBatchV1 {
        schema_version: SCHEMA_VERSION_V1,
        operation_id: batch_op_id,
        work_id: turn.work_id.to_owned(),
        generation: turn.generation,
        session: SessionIdentityV1 {
            harness: AgentHarnessV1::Mcp,
            adapter_version: "mcp-v1".into(),
            session_id: turn.session_id.to_owned(),
            parent_session_id: None,
            capture_mode: CaptureModeV1::SharedConversation,
        },
        events: vec![CapturedEventV1 {
            event_id,
            sequence: turn.sequence,
            observed_at: turn.observed_at,
            kind: CapturedEventKindV1::AssistantMessage,
            tool: None,
            artifact: Some(ArtifactRefV1 {
                digest: sha256.clone(),
                size_bytes,
                media: ArtifactMediaV1::Json,
                retention: RetentionClassV1::SharedApproved,
                availability: ContentAvailabilityV1::Local,
            }),
            setup: None,
            gap: None,
            boundary: None,
            subagent: None,
        }],
    };
    hub.store
        .change_ingest(&principal.token_id, &batch, turn.now)?;

    let Some(access) =
        hub.store
            .shared_body_lookup(&principal.token_id, turn.work_id, &sha256, turn.now)?
    else {
        return Ok(false);
    };
    let Some(row) = access.own().cloned() else {
        return Ok(false);
    };
    match row.state_at(turn.now) {
        SharedBodyState::Available => return Ok(true),
        SharedBodyState::Expired | SharedBodyState::Deleted => return Ok(false),
        SharedBodyState::Declared => {}
    }

    let key = shared_body_key(turn.work_id, &sha256)?;
    hub.objects
        .prepare_publication(&key, SHARED_BODY_INCARNATION)?;
    if hub.store.shared_body_mark_available(
        turn.work_id,
        &sha256,
        &row.author,
        turn.now,
        retention,
    )? != Some(SharedBodyState::Available)
    {
        return Ok(false);
    }
    if let Err(error) = hub
        .objects
        .put_if_absent(&key, SHARED_BODY_INCARNATION, &body)
    {
        if let Err(revert) =
            hub.store
                .shared_body_demote_available(turn.work_id, &sha256, Some(&row.author))
        {
            super::error_envelope::log_internal(&revert);
        }
        return Err(error.into());
    }
    if !hub.store.shared_body_object_in_use(turn.work_id, &sha256)? {
        let own = hub
            .store
            .shared_body_lookup(&principal.token_id, turn.work_id, &sha256, unix_now())?
            .and_then(|access| access.own().cloned());
        if !matches!(own, Some(own) if own.state == SharedBodyState::Declared)
            && let Err(error) = physically_delete(
                hub.store.as_ref(),
                hub.objects.as_ref(),
                &row,
                turn.now,
                true,
            )
        {
            super::error_envelope::log_internal(&error);
        }
        return Ok(false);
    }
    Ok(true)
}

async fn delete_body(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path((repo, work_id, sha256)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    scope(&principal, &repo)?;
    if !lower_hex_digest(&sha256) {
        return Err(ApiError::invalid());
    }
    let store = state.store.clone();
    let objects = state.objects.clone();
    let admin = state.login.is_admin_user(&principal.owner);
    let token = principal.token_id;
    let actor = principal.owner.id;
    blocking(&state, move || -> Result<Refusal, HubError> {
        let now = unix_now();
        let Some(access) = store.shared_body_lookup(&token, &work_id, &sha256, now)? else {
            return Ok(Err(ApiError::not_found()));
        };
        let Some(row) = access.accessible(admin, now) else {
            return Ok(Err(no_access(admin)));
        };
        // An author deletes their own declaration; an admin deletes every author's.
        let author = (!admin).then_some(row.author.as_str());
        // The tombstone is the decision; the object removal may fail and be retried by the sweep.
        for row in store.shared_body_tombstone(&work_id, &sha256, author, &actor, now)? {
            if row.physical_deleted_at.is_some() {
                continue;
            }
            if let Err(error) = physically_delete(&*store, &*objects, &row, now, false) {
                crate::hub::error_envelope::log_internal(&error);
            }
        }
        Ok(Ok(()))
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

/// Which of the caller's declared bodies still need their bytes. `missing` are declared and not
/// uploaded; `gone` are not declared by the caller, expired or deleted, so the client can stop
/// offering them. Bodies already available are in neither list.
async fn missing_bodies(
    State(state): State<HubState>,
    Authenticated(principal): Authenticated,
    Path((repo, work_id)): Path<(String, String)>,
    JsonBody(request): JsonBody<ConversationMissingRequestV1>,
) -> Result<Json<ConversationMissingV1>, ApiError> {
    scope(&principal, &repo)?;
    if request.digests.len() > MAX_CONVERSATION_MISSING_DIGESTS
        || !request
            .digests
            .iter()
            .all(|digest| lower_hex_digest(digest))
    {
        return Err(ApiError::invalid());
    }
    let store = state.store.clone();
    let (hub, repository) = (state.clone(), WorkRepositoryScope::of(&principal));
    let token = principal.token_id;
    let digests = request.digests;
    let (author, repository_id) = (principal.owner.id, principal.repository_id);
    let Some((rows, shares)) = ({
        let digests = digests.clone();
        blocking(&state, move || {
            let shares = hub.shared_conversation_retention_days(&repository)? > 0
                && super::conversation_sharing::person_shares(
                    &*store,
                    &repository.host,
                    &author,
                    repository_id,
                )?;
            Ok(store
                .shared_bodies_own(&token, &work_id, &digests, unix_now())?
                .map(|rows| (rows, shares)))
        })
        .await?
    }) else {
        return Err(ApiError::not_found());
    };
    // While sharing is off or the repository keeps no bodies nothing is missing, so the client
    // sends nothing and its bodies stay declared `local` on the Hub.
    if !shares {
        return Ok(Json(ConversationMissingV1::default()));
    }
    let now = unix_now();
    let mut answer = ConversationMissingV1::default();
    for digest in digests {
        if answer.missing.contains(&digest) || answer.gone.contains(&digest) {
            continue;
        }
        match rows
            .iter()
            .find(|row| row.digest == digest)
            .map(|row| row.state_at(now))
        {
            Some(SharedBodyState::Declared) => answer.missing.push(digest),
            Some(SharedBodyState::Available) => {}
            Some(SharedBodyState::Expired | SharedBodyState::Deleted) | None => {
                answer.gone.push(digest)
            }
        }
    }
    Ok(Json(answer))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub expired: usize,
    pub deleted: usize,
    pub failed: usize,
}

/// One retention pass at `now`: expires due bodies, then removes the objects of every expired or
/// deleted body not yet confirmed gone, oldest first, in batches until one comes back short or
/// `SWEEP_BUDGET` is spent. A failed removal waits out its backoff, so it cannot starve the rest.
pub async fn sweep_shared_bodies(state: &HubState, now: i64) -> Result<SweepReport, HubError> {
    let deadline = Instant::now() + SWEEP_BUDGET;
    let retention = state.shared_conversation_retention_days * 24 * 60 * 60;
    let mut report = SweepReport::default();
    loop {
        let store = state.store.clone();
        let expired = blocking(state, move || {
            store.shared_bodies_expire(now, SWEEP_BATCH, retention)
        })
        .await?
        .len();
        report.expired += expired;
        if expired < SWEEP_BATCH || Instant::now() >= deadline {
            break;
        }
    }
    loop {
        let store = state.store.clone();
        let objects = state.objects.clone();
        let (batch, pending) = blocking(state, move || {
            let rows = store.shared_bodies_pending_physical_delete(now, SWEEP_BATCH)?;
            let mut batch = SweepReport::default();
            for row in &rows {
                match physically_delete(&*store, &*objects, row, now, false) {
                    Ok(()) => batch.deleted += 1,
                    Err(error) => {
                        batch.failed += 1;
                        crate::hub::error_envelope::log_internal(&error);
                    }
                }
            }
            Ok((batch, rows.len()))
        })
        .await?;
        report.deleted += batch.deleted;
        report.failed += batch.failed;
        if pending < SWEEP_BATCH || Instant::now() >= deadline {
            break;
        }
    }
    Ok(report)
}

/// Runs a sweep at startup and then every ten minutes until the process exits.
pub async fn sweep_loop(state: HubState) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        for _ in 0..SWEEP_BUSY_ATTEMPTS {
            match sweep_shared_bodies(&state, unix_now()).await {
                Err(HubError::Busy) => tokio::time::sleep(SWEEP_BUSY_RETRY).await,
                Err(error) => {
                    crate::hub::error_envelope::log_internal(&error);
                    break;
                }
                Ok(_) => break,
            }
        }
    }
}
