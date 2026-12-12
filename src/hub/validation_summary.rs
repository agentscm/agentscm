//! Hosted local-validation controller. Trusted policy and source/evidence decide statuses.
//! A durable CAS owns a whole status sequence; the summary is its final completion marker.
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use super::connection::{ConnectedRepository, Connection};
use super::github::{Api, CommitStatus, Gh, GhError, PullHead, StatusState};
use super::notices::{NewOwnerNotice, OwnerNoticeRecipient, OwnerNoticeSourceKind};
use super::store::ForgeIdentity;
use super::validation_evidence::{
    PublicationPhase, ValidationPublication, ValidationSnapshot, ValidationStatusSlot, read_bundle,
};
use super::{HubState, Store};
use crate::evidence::EvaluationClock;
use crate::local_validation::checks::{self, LoadedCheck};
use crate::local_validation::fetch::FetchContext;
use crate::local_validation::{
    self as validation, Observed, Outcome, ValidationRecord, Verdict, VerdictState,
};
use crate::policy::issuers::IssuerRegistrySnapshot;

const CONFIG_DIR: &str = ".github/local-validation";
const MARKER: &str = "<!-- agentscm-validation-summary:v1 ";
const MAX_COMMENTS: u32 = 30;
const MAX_RECEIPTS: usize = 1000;
const MAX_VERIFICATION_BYTES: usize = 64 * 1024 * 1024;

fn failed(message: &str) -> GhError {
    GhError::Failed(message.into())
}

// ponytail: in memory per process, like merge-queue readiness; persist it if restarts hide too much.
static REFUSALS: std::sync::Mutex<Option<HashMap<String, serde_json::Value>>> =
    std::sync::Mutex::new(None);

/// The last definite GitHub refusal of a validation status or comment for `repo` in this process.
pub(super) fn last_refusal(repo: &str) -> Option<serde_json::Value> {
    REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()?
        .get(repo)
        .cloned()
}

/// Forgets `repo`'s refusal: a publication succeeded, or the repository moved connections.
pub(super) fn forget_refusal(repo: &str) {
    if let Some(refusals) = REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        refusals.remove(repo);
    }
}

/// The HTTP status of a strict reply's error text (`"403 from repos"`) when it is definite.
fn definite_refusal(message: &str) -> Option<u16> {
    let status = message.split(' ').next()?.parse().ok()?;
    matches!(status, 403 | 404 | 422).then_some(status)
}

/// Records a definite refusal so an admin sees it without Hub logs, and returns the error.
fn refused(repo: &str, reason: &str, context: Option<&str>, status: u16) -> GhError {
    REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(
            repo.to_owned(),
            serde_json::json!({"reason": reason, "context": context, "status": status,
                "at": super::store::unix_now()}),
        );
    let message = match context {
        Some(context) => format!("{reason}: GitHub replied {status} for status context {context}"),
        None => format!("{reason}: GitHub replied {status}"),
    };
    GhError::Failed(message)
}
fn digest(bytes: impl AsRef<[u8]>) -> String {
    crate::store::digest(bytes.as_ref())
}
fn store_call<T>(action: impl FnOnce() -> super::Result<T>) -> Gh<T> {
    tokio::task::block_in_place(action).map_err(GhError::from)
}
fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().take(4096) {
        if c.is_ascii_alphanumeric() || c == ' ' {
            out.push(c);
        } else {
            write!(out, "&#x{:x};", c as u32).expect("string write");
        }
    }
    out
}

/// Presentation only. This model never serializes or modifies signed evidence.
#[derive(Debug)]
struct Row {
    requirement: String,
    state: VerdictState,
    reason: String,
    head: Option<String>,
    omissions: Vec<String>,
}
fn render(rows: &[Row], snapshot: &ValidationSnapshot, problem: Option<&str>) -> Gh<String> {
    let mut body = String::from(
        "## Local validation\n\nInformational summary; the Hub verifier publishes verification statuses. Branch protection remains operator configured. Signatures attest to worker assertions, not independently observed execution.\n\n",
    );
    if let Some(problem) = problem {
        writeln!(body, "Verification unavailable: {}.\n", escape(problem)).expect("string write");
    }
    body.push_str("| Requirement | Outcome / freshness | Validated commit | Omissions |\n| --- | --- | --- | --- |\n");
    for row in rows {
        writeln!(
            body,
            "| {} | {}: {} | {} | {} |",
            escape(&row.requirement),
            row.state.as_str(),
            escape(&row.reason),
            row.head
                .as_deref()
                .map_or_else(|| "none for current head".into(), escape),
            escape(&row.omissions.join(", "))
        )
        .expect("string write");
    }
    body.push_str("\nAudit archives (received unverified; retained until explicit repository administration/removal):\n");
    writeln!(body, "{} submitted generations. Complete authorized history: `/v1/hub/repos/{{repository}}/validation-evidence/{{proposal}}?after=0&limit=100` (follow `next_after`). Latest archive references:", snapshot.generation).expect("string write");
    for receipt in snapshot.entries.iter().rev().take(20) {
        writeln!(
            body,
            "- generation {}: `{}`",
            receipt.generation, receipt.bundle_sha256
        )
        .expect("string write");
    }
    if body.len() > 58 * 1024 {
        return Err(failed("validation summary exceeds presentation limit"));
    }
    Ok(body)
}

struct Trusted {
    checks: Vec<LoadedCheck>,
    registry: IssuerRegistrySnapshot,
}
fn trusted(fetch: &FetchContext<'_>, commit: &str) -> crate::Result<Trusted> {
    // The filesystem loader's symlink checks inspect only this fresh private directory.
    // Every requested byte still comes from a regular Git blob at the pinned default head.
    let private = tempfile::tempdir()?;
    let read = |path: &Path| {
        let relative = path
            .strip_prefix(private.path())
            .map_err(|_| crate::Error::Invalid("configuration path escaped".into()))?;
        fetch.read_file(
            commit,
            &Path::new(CONFIG_DIR).join(relative),
            2 * 1024 * 1024,
        )
    };
    Ok(Trusted {
        checks: checks::load(private.path(), &read)?,
        registry: IssuerRegistrySnapshot::from_slice(&read(
            &private.path().join("registry.json"),
        )?)?,
    })
}
#[cfg(test)]
type PreparationHook = Box<dyn FnOnce(&HubState)>;
#[cfg(test)]
thread_local! {
    static TEST_BEFORE_RESERVATION: std::cell::RefCell<Option<PreparationHook>> = const { std::cell::RefCell::new(None) };
    static TEST_PREPARING: std::cell::RefCell<Option<PreparationHook>> = const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_ATTEMPT: std::cell::RefCell<Option<PreparationHook>> = const { std::cell::RefCell::new(None) };
    static TEST_CLOCKS: std::cell::RefCell<std::collections::VecDeque<EvaluationClock>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}
fn clock() -> EvaluationClock {
    #[cfg(test)]
    if let Some(clock) = TEST_CLOCKS.with(|clocks| clocks.borrow_mut().pop_front()) {
        return clock;
    }

    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .map_or(EvaluationClock::Uncertain, |unix_ms| {
            EvaluationClock::Known { unix_ms }
        })
}
fn status_state(state: VerdictState) -> StatusState {
    match state {
        VerdictState::Success => StatusState::Success,
        VerdictState::Failure => StatusState::Failure,
        VerdictState::Error => StatusState::Error,
        VerdictState::Pending => StatusState::Pending,
    }
}
struct Plan {
    rows: Vec<Row>,
    statuses: Vec<(ValidationStatusSlot, StatusState, String)>,
    freshness: Vec<Box<dyn Fn(EvaluationClock) -> bool + Send>>,
    success_windows: Vec<(u64, u64)>,
    requires_inventory: bool,
    problem: Option<&'static str>,
    invalidations: Vec<AttestationInvalidation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InvalidationCause {
    Policy,
    Recipe,
    Registry,
}

impl InvalidationCause {
    fn label(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Recipe => "recipe",
            Self::Registry => "issuer registry",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AttestationInvalidation {
    cause: InvalidationCause,
    requirement: String,
    evidence: String,
    trusted: String,
}

#[derive(Clone, Debug)]
struct PullNoticeTarget {
    number: i64,
    draft: bool,
    author_id: i64,
}

fn pull_notice_target(value: &serde_json::Value) -> Gh<PullNoticeTarget> {
    let number = value["number"]
        .as_i64()
        .filter(|number| *number > 0)
        .ok_or_else(|| failed("malformed pull number"))?;
    let draft = value["draft"]
        .as_bool()
        .ok_or_else(|| failed("pull draft state unavailable"))?;
    let author_id = value["user"]["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| failed("pull author identity unavailable"))?;
    Ok(PullNoticeTarget {
        number,
        draft,
        author_id,
    })
}

fn proven_transition(
    pairs: &[(Vec<u8>, Vec<u8>)],
    verdict: &Verdict,
    observed: Observed<'_>,
    policy: &validation::ValidationPolicy,
    registry: &IssuerRegistrySnapshot,
) -> Option<AttestationInvalidation> {
    let mut cause = match (verdict.outcome, verdict.reason) {
        (Outcome::StalePolicy, _) => InvalidationCause::Policy,
        (Outcome::RegistryStale, _) => InvalidationCause::Registry,
        (Outcome::Unverified, "recipe mismatch") => InvalidationCause::Recipe,
        _ => return None,
    };
    let (envelope_bytes, record_bytes) = pairs
        .iter()
        .find(|(envelope, _)| digest(envelope) == verdict.envelope_sha256)?;
    let envelope = crate::evidence::EvidenceEnvelope::from_slice(envelope_bytes).ok()?;
    let record = ValidationRecord::from_slice(record_bytes).ok()?;
    let artifact = envelope
        .payload
        .artifacts
        .iter()
        .find(|artifact| artifact.artifact_id == "record")?;
    if artifact.sha256 != digest(record_bytes)
        || record.subject.repository != observed.repository
        || record.subject.commit != observed.commit
        || record.subject.tree != observed.tree
        || record.context.merge_base != observed.merge_base
        || record
            .context
            .base_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(&record.context.base_ref)
            != observed
                .base_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(observed.base_ref)
    {
        return None;
    }
    if record.recipe_sha256 != policy.recipe_sha256 {
        cause = InvalidationCause::Recipe;
    }
    let trusted = match cause {
        InvalidationCause::Policy => policy.digest().ok()?,
        InvalidationCause::Recipe => policy.recipe_sha256.clone(),
        InvalidationCause::Registry => registry.digest().ok()?,
    };
    Some(AttestationInvalidation {
        cause,
        requirement: policy.requirement_id(),
        evidence: verdict.envelope_sha256.clone(),
        trusted,
    })
}
impl Plan {
    fn source_decision(
        &mut self,
        check: &LoadedCheck,
        head: &PullHead,
        state: VerdictState,
        reason: &str,
        applies_to_head: bool,
    ) {
        self.statuses.push((
            ValidationStatusSlot {
                head: head.head_sha.clone(),
                context: check.policy.status_context(),
            },
            status_state(state),
            reason.into(),
        ));
        if let Some(groups) = &check.recipe.constituents {
            for group in groups {
                self.statuses.push((
                    ValidationStatusSlot {
                        head: head.head_sha.clone(),
                        context: check.policy.constituent_status_context(&group.id),
                    },
                    status_state(state),
                    reason.into(),
                ));
            }
        }
        // These source-only decisions use no signed envelope or expiry window.
        // Exact Git/policy/evidence fences are rechecked before every send.
        self.freshness.push(Box::new(|clock| {
            matches!(clock, EvaluationClock::Known { .. })
        }));
        self.rows.push(Row {
            requirement: check
                .name
                .clone()
                .unwrap_or_else(|| "Local validation".into()),
            state,
            reason: reason.into(),
            head: applies_to_head.then(|| head.head_sha.clone()),
            omissions: Vec::new(),
        });
    }
    fn fresh(&self) -> bool {
        let before = clock();
        if !tokio::task::block_in_place(|| self.freshness.iter().all(|check| check(before))) {
            return false;
        }
        // Verification can be expensive. Sample again after it, checking cheap
        // exclusive bounds before dispatch, including the policy's inclusive age.
        let (EvaluationClock::Known { unix_ms: before }, EvaluationClock::Known { unix_ms: after }) =
            (before, clock())
        else {
            return false;
        };
        after >= before
            && self
                .success_windows
                .iter()
                .all(|(issued, expires)| after >= *issued && after < *expires)
    }
}
fn evaluate(
    state: &HubState,
    repo: &ConnectedRepository,
    snapshot: &ValidationSnapshot,
    inventory_available: bool,
    fetch: &FetchContext<'_>,
    commit: &str,
    head: &PullHead,
) -> Gh<Plan> {
    let trusted = trusted(fetch, commit)
        .map_err(|_| failed("trusted validation configuration unavailable"))?;
    let canonical = format!("github.com/{}", repo.full_name);
    if trusted.registry.repository != canonical
        || trusted
            .checks
            .iter()
            .any(|c| c.policy.repository != canonical)
    {
        return Err(failed("validation policy repository differs"));
    }
    let pairs = (|| {
        if !inventory_available {
            return Err(failed("validation evidence inventory unavailable"));
        }
        let mut pairs = Vec::new();
        let mut bytes = 0_usize;
        for receipt in &snapshot.entries {
            let bundle = read_bundle(&*state.objects, receipt)
                .map_err(|_| failed("validation archive unavailable"))?;
            bundle
                .validate_repository(&canonical)
                .map_err(|_| failed("validation archive repository differs"))?;
            for pair in bundle.entries {
                let decoded = pair
                    .decode()
                    .map_err(|_| failed("validation archive invalid"))?;
                bytes = bytes
                    .saturating_add(decoded.0.len())
                    .saturating_add(decoded.1.len());
                if bytes > MAX_VERIFICATION_BYTES {
                    return Err(failed(
                        "validation verification inventory exceeds byte limit",
                    ));
                }
                pairs.push(decoded);
            }
        }
        Ok(std::sync::Arc::new(pairs))
    })();
    let git = fetch.repository_path();
    let observed = validation::run::observe(
        git,
        &head.head_sha,
        &format!("refs/remotes/origin/{}", head.base_ref),
    )
    .map_err(|_| failed("validation Git source unavailable"))?;
    if observed.tree != head.head_tree || observed.base_tip != head.base_tip {
        return Err(failed("validation source moved during fetch"));
    }
    let trust = validation::run::trust_paths(CONFIG_DIR, validation::DEFAULT_VERIFIER_WORKFLOW);
    let mut plan = Plan {
        rows: Vec::new(),
        statuses: Vec::new(),
        freshness: Vec::new(),
        success_windows: Vec::new(),
        requires_inventory: false,
        problem: pairs
            .as_ref()
            .err()
            .map(|_| "signed validation evidence unavailable"),
        invalidations: Vec::new(),
    };
    let evaluated_at = clock();
    for check in trusted.checks {
        let exempt = check
            .policy
            .exempt_paths
            .as_ref()
            .map(|paths| {
                validation::run::only_exempt(
                    git,
                    &observed.merge_base,
                    &head.head_sha,
                    paths,
                    &trust,
                )
            })
            .transpose()
            .map_err(|_| failed("exempt source inventory unavailable"))?
            .unwrap_or(false);
        if exempt {
            plan.source_decision(
                &check,
                head,
                VerdictState::Success,
                "not required: only exempt paths changed",
                true,
            );
            continue;
        }
        let Ok(pairs) = &pairs else {
            plan.source_decision(
                &check,
                head,
                VerdictState::Pending,
                "signed validation evidence unavailable",
                false,
            );
            continue;
        };
        plan.requires_inventory = true;
        let required = validation::run::required_commands(
            git,
            &observed.merge_base,
            &head.head_sha,
            &check.recipe,
            &trust,
        )
        .map_err(|_| failed("required command inventory unavailable"))?;
        let selections = validation::run::command_selections(
            git,
            &observed.merge_base,
            &head.head_sha,
            &check.recipe,
            &trust,
        )
        .map_err(|_| failed("command selection unavailable"))?;
        let verdict = validation::select_pairs(
            pairs.iter().map(|(e, r)| (e, r)),
            &check.recipe,
            &trusted.registry,
            &check.policy,
            Observed {
                repository: &canonical,
                commit: &head.head_sha,
                tree: &observed.tree,
                base_ref: &head.base_ref,
                merge_base: &observed.merge_base,
                required: &required,
                selections: &selections,
            },
            evaluated_at,
        );
        if let Some(invalidation) = proven_transition(
            pairs,
            &verdict,
            Observed {
                repository: &canonical,
                commit: &head.head_sha,
                tree: &observed.tree,
                base_ref: &head.base_ref,
                merge_base: &observed.merge_base,
                required: &required,
                selections: &selections,
            },
            &check.policy,
            &trusted.registry,
        ) {
            plan.invalidations.push(invalidation);
        }
        if verdict.state == VerdictState::Success
            || verdict
                .constituents
                .iter()
                .any(|v| v.state == VerdictState::Success)
        {
            let envelope = pairs
                .iter()
                .find(|(e, _)| digest(e) == verdict.envelope_sha256)
                .and_then(|(e, _)| crate::evidence::EvidenceEnvelope::from_slice(e).ok())
                .ok_or_else(|| failed("selected validation envelope unavailable"))?;
            let payload = &envelope.payload;
            let key = trusted
                .registry
                .key_record(&payload.issuer_id, &payload.key_id)
                .map_err(|_| failed("selected issuer unavailable"))?
                .ok_or_else(|| failed("selected issuer unavailable"))?;
            let expires = payload
                .expires_at_ms
                .min(key.not_after_ms)
                .min(key.revoked_at_ms.unwrap_or(u64::MAX))
                .min(
                    payload
                        .artifacts
                        .iter()
                        .filter_map(|a| a.expires_at_ms)
                        .min()
                        .unwrap_or(u64::MAX),
                )
                .min(
                    payload
                        .issued_at_ms
                        .saturating_add(check.policy.max_age_seconds.saturating_mul(1000))
                        .saturating_add(1),
                );
            plan.success_windows.push((payload.issued_at_ms, expires));
        }
        let omissions = selected_omissions(pairs, &verdict);
        // Cache the exact authenticated inputs and observed Git bindings. No IO may
        // intervene between this pure clock re-evaluation and the corresponding send.
        let expected = verdict.clone();
        let recipe = check.recipe.clone();
        let policy = check.policy.clone();
        let registry = trusted.registry.clone();
        let pairs = pairs.clone();
        let canonical = canonical.clone();
        let cached_head = head.clone();
        let tree = observed.tree.clone();
        let merge_base = observed.merge_base.clone();
        plan.freshness.push(Box::new(move |clock| {
            if matches!(clock, EvaluationClock::Uncertain) {
                return false;
            }
            validation::select_pairs(
                pairs.iter().map(|(e, r)| (e, r)),
                &recipe,
                &registry,
                &policy,
                Observed {
                    repository: &canonical,
                    commit: &cached_head.head_sha,
                    tree: &tree,
                    base_ref: &cached_head.base_ref,
                    merge_base: &merge_base,
                    required: &required,
                    selections: &selections,
                },
                clock,
            ) == expected
        }));

        plan.statuses.push((
            ValidationStatusSlot {
                head: head.head_sha.clone(),
                context: check.policy.status_context(),
            },
            status_state(verdict.state),
            verdict.reason.into(),
        ));
        if let Some(groups) = &check.recipe.constituents {
            for group in groups {
                let result = verdict.constituents.iter().find(|v| v.id == group.id);
                plan.statuses.push((
                    ValidationStatusSlot {
                        head: head.head_sha.clone(),
                        context: check.policy.constituent_status_context(&group.id),
                    },
                    status_state(result.map_or(verdict.state, |v| v.state)),
                    result.map_or(verdict.reason, |v| v.reason).into(),
                ));
            }
        }
        plan.rows.push(Row {
            requirement: check.name.unwrap_or_else(|| "Local validation".into()),
            state: verdict.state,
            reason: format!("{}; {}", verdict.reason, verdict.detail),
            head: verdict.applies_to_head.then(|| head.head_sha.clone()),
            omissions,
        });
    }
    Ok(plan)
}
fn selected_omissions(pairs: &[(Vec<u8>, Vec<u8>)], verdict: &Verdict) -> Vec<String> {
    if !verdict.applies_to_head {
        return Vec::new();
    }
    pairs
        .iter()
        .find(|(e, _)| digest(e) == verdict.envelope_sha256)
        .and_then(|(e, _)| crate::evidence::EvidenceEnvelope::from_slice(e).ok())
        .map(|e| e.payload.coverage.omissions)
        .unwrap_or_default()
}

fn same_head(a: &PullHead, b: &PullHead) -> bool {
    a.open == b.open
        && a.head_sha == b.head_sha
        && a.base_ref == b.base_ref
        && a.base_tip == b.base_tip
        && a.head_tree == b.head_tree
        && a.base_repo_id == b.base_repo_id
        && a.head_repo_id == b.head_repo_id
}
fn marker(operation: &str) -> String {
    format!("{MARKER}{operation} -->\n")
}
fn cas(
    store: &dyn Store,
    repo: &str,
    proposal: i64,
    previous: Option<&ValidationPublication>,
    next: &ValidationPublication,
) -> Gh<bool> {
    store_call(|| {
        store.compare_validation_publication(
            repo,
            proposal,
            previous.map_or(0, |p| p.revision),
            next,
        )
    })
}

/// Called with the connected credential and Sync's repository mutex. The journal provides
/// exclusion across processes. There is deliberately no lease or automatic uncertain retry.
pub(super) async fn reconcile_repo(
    hub: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    only: Option<i64>,
) -> Gh<()> {
    // This hook also runs in existing callers that have not enabled validation.
    // Read enrollment on a blocking worker before entering the controller, so a
    // single-threaded caller can safely take the disabled path (including PostgreSQL).
    let store = hub.store.clone();
    let repository = repo.id.clone();
    let config = tokio::task::spawn_blocking(move || store.validation_summary_config(&repository))
        .await
        .map_err(|_| failed("validation enrollment read task failed"))??;
    if !config.is_some_and(|c| c.enabled && c.connection == conn.id) {
        return Ok(());
    }
    if conn.provider != "github"
        || conn.host != "github.com"
        || repo.host != "github.com"
        || !hub.sync.matches_forge(conn)
    {
        return Err(failed(
            "hosted local validation supports canonical GitHub only",
        ));
    }
    let api = hub.sync.api()?;
    let discovery = async {
        let page = api.validation_open_pulls(token, &repo.full_name).await?;
        if page.unread != 0 {
            return Err(failed("open pull inventory incomplete"));
        }
        let pulls = page
            .items
            .iter()
            .map(pull_notice_target)
            .collect::<Gh<Vec<_>>>()?;
        let pulls = only.map_or(pulls.clone(), |number| {
            pulls
                .into_iter()
                .filter(|pull| pull.number == number)
                .collect()
        });
        let identity = if conn.kind == "app" {
            format!(
                "{}[bot]",
                conn.app_slug
                    .as_deref()
                    .ok_or_else(|| failed("connection bot identity unavailable"))?
            )
        } else {
            let (_, login) = api.user(token).await?;
            if conn.acts_as.as_deref() != Some(login.as_str()) {
                return Err(failed("connection identity changed"));
            }
            login
        };
        Ok::<_, GhError>((pulls, identity))
    }
    .await;
    let (pulls, identity) = match discovery {
        Ok(discovery) => discovery,
        Err(error) => {
            if !matches!(error, GhError::Auth(_) | GhError::Limited(_)) {
                invalidate_known(hub, conn, repo, token, api).await?;
            }
            return Err(error);
        }
    };
    let mut failure = None;
    for pull in pulls {
        if let Err(error) = reconcile_pull(hub, conn, repo, token, api, &identity, &pull).await {
            if matches!(error, GhError::Auth(_) | GhError::Limited(_)) {
                return Err(error);
            }
            eprintln!("hub: validation pull {}: {error:?}", pull.number);
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// A failed forge inventory is not an empty repository. Discover prior journals
/// independently of the forge; fence unsent preparations and invalidate Idle owners.
async fn invalidate_known(
    hub: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
) -> Gh<()> {
    let (mut after, mut through) = (0, None);
    let mut failure = None;
    loop {
        let page = store_call(|| {
            hub.store
                .validation_publication_proposals(&repo.id, after, through, 100)
        })?;
        through = Some(page.through);
        if page.proposals.is_empty() {
            break;
        }
        for proposal in page.proposals {
            if proposal <= after || proposal > page.through {
                return Err(failed("validation journal inventory invalid"));
            }
            after = proposal;
            if let Err(error) = invalidate_idle(hub, conn, repo, token, api, proposal).await {
                if matches!(error, GhError::Auth(_) | GhError::Limited(_)) {
                    return Err(error);
                }
                failure.get_or_insert(error);
            }
        }
        if after == page.through {
            break;
        }
    }
    failure.map_or(Ok(()), Err)
}

async fn reconcile_pull(
    hub: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
    identity: &str,
    pull: &PullNoticeTarget,
) -> Gh<()> {
    let result = reconcile_pull_inner(hub, conn, repo, token, api, identity, pull).await;
    if result.is_err() {
        // Discovery/setup/read errors cannot preserve earlier green statuses. This
        // path fences unsent preparations and reserves Idle journals; an ambiguous
        // Attempting write is untouched.
        invalidate_idle(hub, conn, repo, token, api, pull.number).await?;
    }
    result
}

async fn invalidate_idle(
    hub: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
    number: i64,
) -> Gh<()> {
    let Some(old) = store_call(|| hub.store.validation_publication(&repo.id, number))? else {
        return Ok(());
    };
    if old.phase == PublicationPhase::Attempting || old.connection != conn.id {
        return Ok(());
    }
    if old.phase == PublicationPhase::Preparing {
        return abort_preparation(hub, repo, token, api, number, &old).await;
    }
    invalidate_publication(hub, repo, token, api, number, &old).await
}

/// Fence only this preparation. A lost CAS may belong to an in-flight worker;
/// never invalidate or release that worker's Attempting operation.
async fn abort_preparation(
    hub: &HubState,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
    number: i64,
    preparing: &ValidationPublication,
) -> Gh<()> {
    if let Some(idle) = release_preparation(hub, repo, number, preparing)? {
        invalidate_publication(hub, repo, token, api, number, &idle).await?;
    }
    Ok(())
}

fn release_preparation(
    hub: &HubState,
    repo: &ConnectedRepository,
    number: i64,
    preparing: &ValidationPublication,
) -> Gh<Option<ValidationPublication>> {
    debug_assert_eq!(preparing.phase, PublicationPhase::Preparing);
    let mut idle = preparing.clone();
    idle.revision += 1;
    idle.phase = PublicationPhase::Idle;
    Ok(cas(&*hub.store, &repo.id, number, Some(preparing), &idle)?.then_some(idle))
}

async fn invalidate_publication(
    hub: &HubState,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
    number: i64,
    old: &ValidationPublication,
) -> Gh<()> {
    let mut old = old.clone();
    // Only unsent journal reservations may be retried. Bound contention from
    // incoming receipts; a remote mutation is never retried after an uncertain reply.
    for _ in 0..3 {
        let fence = store_call(|| hub.store.validation_fence(&repo.id, number))?;
        let mut next = old.clone();
        next.revision += 1;
        next.phase = PublicationPhase::Preparing;
        next.evidence_generation = fence.generation;
        next.operation_id = digest(super::store::new_id("validation")?);
        // Force reevaluation even if source matches the last visible summary.
        next.body_sha256 = digest(format!("unavailable:{}", next.operation_id));
        if !cas(&*hub.store, &repo.id, number, Some(&old), &next)? {
            if store_call(|| hub.store.validation_publication(&repo.id, number))?.as_ref()
                == Some(&old)
            {
                continue;
            }
            return Ok(());
        }
        let preparing = next.clone();
        next.revision += 1;
        next.phase = PublicationPhase::Attempting;
        if cas(&*hub.store, &repo.id, number, Some(&preparing), &next)? {
            return abort_attempt(hub, api, token, repo, number, &next).await;
        }
        // A receipt may change the generation without changing the journal. Fence
        // only our unsent preparation; never release another worker's operation.
        let Some(idle) = release_preparation(hub, repo, number, &preparing)? else {
            return Ok(());
        };
        old = idle;
    }
    Err(failed("validation invalidation fence repeatedly changed"))
}

async fn reconcile_pull_inner(
    hub: &HubState,
    conn: &Connection,
    repo: &ConnectedRepository,
    token: &str,
    api: &Api,
    identity: &str,
    pull: &PullNoticeTarget,
) -> Gh<()> {
    use PublicationPhase::*;
    let number = pull.number;
    let old = store_call(|| hub.store.validation_publication(&repo.id, number))?;
    let comments = api
        .validation_comments(token, &repo.full_name, number, MAX_COMMENTS)
        .await?;
    if let Some(previous) = &old {
        if previous.connection != conn.id {
            return Err(failed("validation publisher connection changed"));
        }
        if previous.phase == Attempting {
            // Exact final marker proves that all preceding status replies returned. A missing
            // marker cannot distinguish an unsent request from an in-flight one.
            let matches: Vec<_> = comments
                .iter()
                .filter(|(_, author, body)| {
                    author == identity
                        && body.starts_with(&marker(&previous.operation_id))
                        && digest(&body[marker(&previous.operation_id).len()..])
                            == previous.body_sha256
                })
                .collect();
            if matches.len() != 1 || previous.comment_id.is_some_and(|id| id != matches[0].0) {
                return Err(failed(
                    "validation publication uncertain; operator recovery required",
                ));
            }
            let mut idle = previous.clone();
            idle.revision += 1;
            idle.phase = Idle;
            idle.comment_id = Some(matches[0].0);
            cas(&*hub.store, &repo.id, number, old.as_ref(), &idle)?;
            return Ok(());
        }
        if previous.phase == Preparing {
            // No remote write may occur in Preparing. Abort fences a crashed or slower worker.
            return abort_preparation(hub, repo, token, api, number, previous).await;
        }
    }
    // Never adopt a marker-only comment. A new journal cannot prove who created it.
    let owned: Vec<_> = comments
        .iter()
        .filter(|(_, author, body)| author == identity && body.starts_with(MARKER))
        .collect();
    if owned.len() > 1
        || owned
            .first()
            .is_some_and(|c| old.as_ref().and_then(|p| p.comment_id) != Some(c.0))
    {
        return Err(failed("untracked or duplicate owned validation summary"));
    }
    let mut canonical_id = old.as_ref().and_then(|p| p.comment_id);
    if let Some(id) = canonical_id
        && !comments.iter().any(|(n, a, _)| *n == id && a == identity)
    {
        match api.validation_comment(token, &repo.full_name, id).await? {
            None => canonical_id = None,
            Some(_) => return Err(failed("canonical summary discovery or ownership differs")),
        }
    }
    let full_snapshot = store_call(|| {
        hub.store
            .validation_snapshot(&repo.id, number, MAX_RECEIPTS)
    });
    let inventory_available = full_snapshot.is_ok();
    let snapshot = match full_snapshot {
        Ok(snapshot) => snapshot,
        Err(_) => {
            let fence = store_call(|| hub.store.validation_fence(&repo.id, number))?;
            ValidationSnapshot {
                config: fence.config,
                generation: fence.generation,
                entries: Vec::new(),
            }
        }
    };
    let head = api
        .pull_head(token, &repo.full_name, number, &mut HashMap::new())
        .await?
        .ok_or_else(|| failed("pull unavailable"))?;
    if !head.open {
        return Ok(());
    }
    if head.base_repo_id != repo.repository_id as u64 {
        return Err(failed("validation base repository identity changed"));
    }
    let pulls = api.validation_open_pulls(token, &repo.full_name).await?;
    if pulls.unread != 0 {
        return Err(failed("open pull inventory incomplete"));
    }
    let shared_head = pulls
        .items
        .iter()
        .filter(|p| p["head"]["sha"].as_str() == Some(head.head_sha.as_str()))
        .count()
        != 1;
    let default = match api.default_branch(token, &repo.full_name).await {
        Ok(branch) => Ok(branch),
        Err(err) => {
            eprintln!(
                "hub: validation pull {number} ({}): default-branch lookup failed: {err:?}",
                repo.full_name
            );
            Err("default branch lookup failed")
        }
    };
    let fetch = match default.as_ref() {
        Ok(_) => {
            match tokio::task::block_in_place(|| {
                FetchContext::hosted_github(&repo.full_name, token)
            }) {
                Ok(fetch) => Ok(fetch),
                Err(err) => {
                    eprintln!(
                        "hub: validation pull {number} ({}): temporary repository creation failed: {err}",
                        repo.full_name
                    );
                    Err("temporary repository creation failed")
                }
            }
        }
        Err(problem) => Err(*problem),
    };
    let commit = match (fetch.as_ref(), default.as_ref()) {
        (Ok(fetch), Ok(default)) => {
            match tokio::task::block_in_place(|| fetch.pin_default_branch(default)) {
                Ok(commit) => Ok(commit),
                Err(err) => {
                    eprintln!(
                        "hub: validation pull {number} ({}): default-branch pin failed: {err}",
                        repo.full_name
                    );
                    Err("default branch pin failed")
                }
            }
        }
        (Err(problem), _) | (_, Err(problem)) => Err(*problem),
    };
    let evaluated: std::result::Result<Plan, &'static str> =
        tokio::task::block_in_place(|| match (fetch.as_ref(), commit.as_ref()) {
            (Ok(fetch), Ok(commit)) => {
                match fetch.fetch_pull(&head.base_ref, number, &head.head_sha) {
                    Ok(()) => evaluate(
                        hub,
                        repo,
                        &snapshot,
                        inventory_available,
                        fetch,
                        commit,
                        &head,
                    )
                    .map_err(|err| {
                        eprintln!(
                            "hub: validation pull {number} ({}): evaluation failed: {err:?}",
                            repo.full_name
                        );
                        "configuration, source or evidence unavailable"
                    }),
                    Err(err) => {
                        eprintln!(
                            "hub: validation pull {number} ({}): PR fetch failed: {err}",
                            repo.full_name
                        );
                        Err("PR fetch failed")
                    }
                }
            }
            (Err(problem), _) | (_, Err(problem)) => Err(*problem),
        });
    let evaluated_source = evaluated.is_ok();
    let (mut plan, problem) = match evaluated {
        Ok(plan) => {
            let problem = plan.problem;
            (plan, problem)
        }
        Err(problem) => (
            Plan {
                rows: Vec::new(),
                statuses: Vec::new(),
                freshness: Vec::new(),
                success_windows: Vec::new(),
                requires_inventory: false,
                problem: None,
                invalidations: Vec::new(),
            },
            Some(problem),
        ),
    };
    if shared_head {
        for (_, state, reason) in &mut plan.statuses {
            *state = StatusState::Pending;
            *reason = "head shared by multiple pull requests".into();
        }
        for row in &mut plan.rows {
            row.state = VerdictState::Pending;
            row.reason = "head shared by multiple pull requests".into();
            row.head = None;
        }
    }
    let migration_pending = comments
        .iter()
        .any(|(_, _, body)| body.starts_with(validation::comment::MARKER_PREFIX));
    let mut body = render(&plan.rows, &snapshot, problem)?;
    if migration_pending {
        body.push_str("\nLegacy evidence comments remain: explicit archive migration and ownership-aware cleanup are pending.\n");
    }
    body = body
        .replace("{repository}", &repo.id)
        .replace("{proposal}", &number.to_string());
    let source = digest(format!(
        "{}:{}:{}:{}",
        commit.as_deref().unwrap_or("unavailable"),
        head.head_sha,
        head.base_tip,
        head.base_ref
    ));
    let body_digest = digest(&body);
    #[cfg(test)]
    if let Some(hook) = TEST_BEFORE_RESERVATION.with(|hook| hook.borrow_mut().take()) {
        hook(hub);
    }
    if old.as_ref().is_some_and(|p| {
        p.body_sha256 == body_digest
            && p.source_sha256 == source
            && p.evidence_generation == snapshot.generation
    }) && owned.first().is_some_and(|c| {
        c.2.strip_prefix(&marker(&old.as_ref().unwrap().operation_id)) == Some(body.as_str())
    }) {
        let current = api
            .pull_head(token, &repo.full_name, number, &mut HashMap::new())
            .await?
            .ok_or_else(|| failed("pull unavailable before unchanged summary"))?;
        let source_current = same_head(&head, &current)
            && (!evaluated_source
                || configuration_current(
                    api,
                    token,
                    repo,
                    default.as_deref().ok(),
                    fetch.as_ref().ok(),
                )
                .await?);
        let fresh = plan.fresh();
        let fence = store_call(|| hub.store.validation_fence(&repo.id, number))?;
        if !source_current
            || !fresh
            || fence.generation != snapshot.generation
            || fence.config != snapshot.config
        {
            return invalidate_idle(hub, conn, repo, token, api, number).await;
        }
        produce_invalidation_notices(hub, repo, pull, &plan.invalidations)?;
        return Ok(());
    }
    let mut slots = old
        .as_ref()
        .map(|p| p.status_slots.clone())
        .unwrap_or_default();
    for (slot, _, _) in &plan.statuses {
        if !slots.contains(slot) {
            slots.push(slot.clone());
        }
    }
    if slots.len() > 512 {
        return Err(failed("retained validation status inventory exceeds limit"));
    }
    let mut next = ValidationPublication {
        revision: old.as_ref().map_or(1, |p| p.revision + 1),
        evidence_generation: snapshot.generation,
        connection: conn.id.clone(),
        phase: Preparing,
        operation_id: digest(super::store::new_id("validation")?.as_bytes()),
        body_sha256: body_digest,
        source_sha256: source,
        comment_id: canonical_id,
        status_slots: slots,
    };
    if !cas(&*hub.store, &repo.id, number, old.as_ref(), &next)? {
        return invalidate_idle(hub, conn, repo, token, api, number).await;
    }
    #[cfg(test)]
    if let Some(hook) = TEST_PREPARING.with(|hook| hook.borrow_mut().take()) {
        hook(hub);
    }
    // All source/configuration/evidence reads precede ownership of remote sends.
    let current = api
        .pull_head(token, &repo.full_name, number, &mut HashMap::new())
        .await?
        .ok_or_else(|| failed("pull unavailable on recheck"))?;
    if !same_head(&head, &current)
        || (evaluated_source
            && !configuration_current(
                api,
                token,
                repo,
                default.as_deref().ok(),
                fetch.as_ref().ok(),
            )
            .await?)
    {
        return Err(failed("validation source changed before publication"));
    }
    #[cfg(test)]
    if let Some(hook) = TEST_BEFORE_ATTEMPT.with(|hook| hook.borrow_mut().take()) {
        hook(hub);
    }
    let preparing = next.clone();
    next.revision += 1;
    next.phase = Attempting;
    if !cas(&*hub.store, &repo.id, number, Some(&preparing), &next)? {
        return abort_preparation(hub, repo, token, api, number, &preparing).await;
    }
    // Stop on every uncertain or refused reply. The nonce comment is always LAST.
    for slot in &next.status_slots {
        let status = CommitStatus::new(
            &slot.head,
            StatusState::Pending,
            &slot.context,
            "Hub validation rechecking",
        )?;
        send_status(
            hub,
            api,
            token,
            repo,
            number,
            &next,
            &status,
            "validation_invalidation_refused",
        )
        .await?;
    }
    for (slot, result, reason) in &plan.statuses {
        // Changed evidence cannot release this Attempting owner; no other controller can
        // write until its final marker. Re-read source before each verdict.
        let current = async {
            let current = api
                .pull_head(token, &repo.full_name, number, &mut HashMap::new())
                .await?
                .ok_or_else(|| failed("pull unavailable during publication"))?;
            let fence = store_call(|| hub.store.validation_fence(&repo.id, number))?;
            let evidence_current = fence.generation == snapshot.generation
                && fence.config == snapshot.config
                && (!plan.requires_inventory
                    || store_call(|| {
                        hub.store
                            .validation_snapshot(&repo.id, number, MAX_RECEIPTS)
                    })? == snapshot);
            let pulls = api.validation_open_pulls(token, &repo.full_name).await?;
            let shared_now = pulls
                .items
                .iter()
                .filter(|p| p["head"]["sha"].as_str() == Some(head.head_sha.as_str()))
                .count()
                != 1;
            Ok::<bool, GhError>(
                same_head(&head, &current)
                    && pulls.unread == 0
                    && shared_now == shared_head
                    && evidence_current
                    && configuration_current(
                        api,
                        token,
                        repo,
                        default.as_deref().ok(),
                        fetch.as_ref().ok(),
                    )
                    .await?,
            )
        }
        .await;
        if !matches!(current, Ok(true)) || !plan.fresh() {
            abort_attempt(hub, api, token, repo, number, &next).await?;
            return Err(failed(
                "validation changed during publication; statuses invalidated",
            ));
        }
        let status = CommitStatus::new(
            &slot.head,
            *result,
            &slot.context,
            &reason.chars().take(140).collect::<String>(),
        )?;
        send_status(
            hub,
            api,
            token,
            repo,
            number,
            &next,
            &status,
            "validation_status_refused",
        )
        .await?;
    }
    let current = async {
        let current = api
            .pull_head(token, &repo.full_name, number, &mut HashMap::new())
            .await?
            .ok_or_else(|| failed("pull unavailable before summary"))?;
        let fence = store_call(|| hub.store.validation_fence(&repo.id, number))?;
        Ok::<bool, GhError>(
            same_head(&head, &current)
                && fence.generation == snapshot.generation
                && fence.config == snapshot.config
                && (!evaluated_source
                    || configuration_current(
                        api,
                        token,
                        repo,
                        default.as_deref().ok(),
                        fetch.as_ref().ok(),
                    )
                    .await?),
        )
    }
    .await;
    if !matches!(current, Ok(true)) || !plan.fresh() {
        abort_attempt(hub, api, token, repo, number, &next).await?;
        return Err(failed(
            "validation changed before summary; statuses invalidated",
        ));
    }
    let rendered = format!("{}{body}", marker(&next.operation_id));
    let id = match next.comment_id {
        Some(id) => {
            let edited = match api
                .edit_comment(token, &repo.full_name, id, &rendered)
                .await
            {
                Err(GhError::Auth(message) | GhError::Failed(message))
                    if definite_refusal(&message).is_some() =>
                {
                    let status = definite_refusal(&message).unwrap_or_default();
                    let error = refused(&repo.id, "validation_comment_refused", None, status);
                    return Err(release_refused(hub, repo, number, &next, error));
                }
                other => other?,
            };
            if !edited {
                // Definite 404: all preceding sends returned. Release this operation,
                // then let the next complete discovery decide whether to recreate.
                let mut idle = next.clone();
                idle.revision += 1;
                idle.phase = Idle;
                cas(&*hub.store, &repo.id, number, Some(&next), &idle)?;
                return Ok(());
            }
            id
        }
        None => {
            // A definite refusal (usually a missing comment permission, or a locked
            // conversation). Real GitHub sends a permission 403 with rate-limit headers, which
            // arrives as `Failed`; without them it is `Auth`.
            match api
                .create_comment(token, &repo.full_name, number, &rendered)
                .await
            {
                Err(GhError::Auth(message) | GhError::Failed(message))
                    if definite_refusal(&message).is_some() =>
                {
                    let status = definite_refusal(&message).unwrap_or_default();
                    let error = refused(&repo.id, "validation_comment_refused", None, status);
                    return Err(release_refused(hub, repo, number, &next, error));
                }
                other => other?,
            }
        }
    };
    let mut idle = next.clone();
    idle.revision += 1;
    idle.phase = Idle;
    idle.comment_id = Some(id);
    if !cas(&*hub.store, &repo.id, number, Some(&next), &idle)? {
        return Err(failed("validation journal completion changed"));
    }
    // Published, so an older refusal no longer describes this repository.
    forget_refusal(&repo.id);
    produce_invalidation_notices(hub, repo, pull, &plan.invalidations)?;
    Ok(())
}

fn produce_invalidation_notices(
    hub: &HubState,
    repo: &ConnectedRepository,
    pull: &PullNoticeTarget,
    invalidations: &[AttestationInvalidation],
) -> Gh<()> {
    if pull.draft || invalidations.is_empty() {
        return Ok(());
    }
    let identity = ForgeIdentity {
        provider: "github".into(),
        host: "github.com".into(),
        user_id: pull.author_id,
    };
    let Some(owner) = store_call(|| hub.store.user_for_identity(&identity))? else {
        return Ok(());
    };
    if owner.disabled {
        return Ok(());
    }
    let mut invalidations = invalidations.to_vec();
    invalidations.sort_by(|a, b| {
        (a.cause.label(), &a.requirement, &a.evidence, &a.trusted).cmp(&(
            b.cause.label(),
            &b.requirement,
            &b.evidence,
            &b.trusted,
        ))
    });
    invalidations.dedup();
    let transition = serde_json::to_vec(
        &invalidations
            .iter()
            .map(|item| {
                (
                    item.cause.label(),
                    &item.requirement,
                    &item.evidence,
                    &item.trusted,
                )
            })
            .collect::<Vec<_>>(),
    )
    .map_err(|_| failed("validation invalidation identity unavailable"))?;
    let source_id = format!("pr:{}:transition:{}", pull.number, digest(transition));
    let mut causes = invalidations
        .iter()
        .map(|item| item.cause.label())
        .collect::<Vec<_>>();
    causes.sort_unstable();
    causes.dedup();
    let mut requirements = invalidations
        .iter()
        .map(|item| item.requirement.as_str())
        .collect::<Vec<_>>();
    requirements.sort_unstable();
    requirements.dedup();
    let request = NewOwnerNotice {
        idempotency_key: digest(&source_id),
        source_kind: OwnerNoticeSourceKind::AttestationInvalidation,
        source_id,
        recipient: OwnerNoticeRecipient {
            owner: owner.id,
            provider: identity.provider,
            host: identity.host,
        },
        route: super::notices::OwnerNoticeRoute::RepositoryChannel,
        body: format!(
            "Pull request #{} has current-head local-validation attestations invalidated by a {} change ({}). Update from the base branch and submit new attestations.",
            pull.number,
            causes.join(" and "),
            requirements.join(", "),
        ),
    };
    store_call(|| {
        hub.store.owner_notice_invalidation_put(
            &repo.full_name,
            repo.repository_id,
            &request,
            super::store::unix_now(),
        )
    })?;
    Ok(())
}

/// Sends one status of an Attempting operation. A definite refusal (403, 404 or 422) means
/// GitHub applied nothing, so the attempt is released; an uncertain reply keeps it.
#[allow(clippy::too_many_arguments)]
async fn send_status(
    hub: &HubState,
    api: &Api,
    token: &str,
    repo: &ConnectedRepository,
    number: i64,
    attempt: &ValidationPublication,
    status: &CommitStatus,
    reason: &str,
) -> Gh<()> {
    match api
        .post_commit_status(token, &repo.full_name, status)
        .await?
    {
        Ok(()) => Ok(()),
        Err(code) => {
            let error = refused(&repo.id, reason, Some(status.context()), code);
            Err(release_refused(hub, repo, number, attempt, error))
        }
    }
}

/// Releases an Attempting operation after a definite refusal, so the next reconciliation
/// starts a fresh attempt. The released journal keeps every status slot, so that attempt's
/// pending invalidation covers the statuses this one already sent.
fn release_refused(
    hub: &HubState,
    repo: &ConnectedRepository,
    number: i64,
    attempt: &ValidationPublication,
    error: GhError,
) -> GhError {
    debug_assert_eq!(attempt.phase, PublicationPhase::Attempting);
    let mut idle = attempt.clone();
    idle.revision += 1;
    idle.phase = PublicationPhase::Idle;
    match cas(&*hub.store, &repo.id, number, Some(attempt), &idle) {
        Err(store) => store,
        Ok(_) => error,
    }
}

/// All earlier mutations returned definite success. A failed source read or changed
/// source is not an ambiguous mutation: invalidate successes before releasing ownership.
async fn abort_attempt(
    hub: &HubState,
    api: &Api,
    token: &str,
    repo: &ConnectedRepository,
    number: i64,
    attempt: &ValidationPublication,
) -> Gh<()> {
    for slot in &attempt.status_slots {
        let status = CommitStatus::new(
            &slot.head,
            StatusState::Pending,
            &slot.context,
            "Hub validation source changed",
        )?;
        send_status(
            hub,
            api,
            token,
            repo,
            number,
            attempt,
            &status,
            "validation_invalidation_refused",
        )
        .await?;
    }
    let mut idle = attempt.clone();
    idle.revision += 1;
    idle.phase = PublicationPhase::Idle;
    cas(&*hub.store, &repo.id, number, Some(attempt), &idle)?;
    Ok(())
}

async fn configuration_current(
    api: &Api,
    token: &str,
    repo: &ConnectedRepository,
    default: Option<&str>,
    fetch: Option<&FetchContext<'_>>,
) -> Gh<bool> {
    let (Some(default), Some(fetch)) = (default, fetch) else {
        return Ok(false);
    };
    Ok(api.default_branch(token, &repo.full_name).await? == default
        && tokio::task::block_in_place(|| fetch.config_dir_unchanged(default, CONFIG_DIR))
            .map_err(|_| failed("configuration recheck unavailable"))?)
}

#[cfg(test)]
mod tests;
