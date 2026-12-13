//! Admin connection transfer routes (`/v1/hub/admin/repos/{repo}/connection`).
use super::HubState;
use super::connection::{ConnectedRepository, Connection};
use super::http::{ApiError, JsonBody, blocking};
use super::login::HumanSession;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn routes() -> Router<HubState> {
    Router::new().route(
        "/v1/hub/admin/repos/{repo}/connection",
        get(transfer_preview).post(transfer),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferTarget {
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    to: String,
    expect_from: String,
}

const TRANSFER_WARNING: &str = "The new App cannot edit or remove statuses or comments the old App \
    posted; clear or accept them on GitHub.";

struct TransferPlan {
    row: ConnectedRepository,
    to: String,
    installation: i64,
    reply: Value,
}

async fn plan_transfer(
    state: &HubState,
    repo: String,
    to: String,
) -> Result<TransferPlan, ApiError> {
    let store = state.store.clone();
    let (row, from, target) = blocking(state, move || {
        let Some(row) = store.repository_row(&repo)? else {
            return Ok(None);
        };
        let from = store.connection(&row.connection)?;
        let target = store.connection(&to)?;
        Ok(Some((row, from, target)))
    })
    .await?
    .ok_or_else(ApiError::not_found)?;
    let target = target
        .filter(|t| {
            t.kind == "app"
                && t.provider == "github"
                && t.host == row.host
                && t.id != row.connection
                && state.sync.matches_forge(t)
        })
        .ok_or_else(|| {
            ApiError::invalid()
                .with_message("to must name another GitHub App connection on the repository's host")
        })?;
    let unreachable = || {
        ApiError::new(StatusCode::FORBIDDEN, "forge_permission_missing").with_message(format!(
            "{} is not installed on {}; install it there first",
            target.app_slug.as_deref().unwrap_or("the target App"),
            row.full_name
        ))
    };
    let api = state.sync.api().map_err(super::sync::gh_to_hub)?;
    let jwt = state
        .sync
        .jwt(&target)
        .await
        .map_err(super::sync::gh_to_hub)?;
    let installation = api
        .repo_installation(&jwt, &row.full_name)
        .await
        .map_err(super::sync::gh_to_hub)?
        .ok_or_else(unreachable)?;
    let token = state
        .sync
        .token(&target, Some(installation))
        .await
        .map_err(super::sync::gh_to_hub)?;
    let seen = api
        .repo(&token, &row.full_name)
        .await
        .map_err(super::sync::gh_to_hub)?;
    if seen.is_none_or(|seen| seen.repository_id != row.repository_id) {
        return Err(unreachable());
    }
    let moved = ConnectedRepository {
        connection: target.id.clone(),
        installation_id: Some(installation),
        ..row.clone()
    };
    let publisher = publisher(state, &target, &moved).await;
    let store = state.store.clone();
    let (id, current, to) = (row.id.clone(), row.connection.clone(), target.id.clone());
    let counts = blocking(state, move || {
        store.transfer_repository(&id, &current, &to, Some(installation), "", false)
    })
    .await?;
    let mut blocked = Vec::new();
    if counts.mid_write > 0 {
        blocked.push("write_in_progress");
    }
    let reply = json!({
        "repository": {"id": row.id, "full_name": row.full_name},
        "from": {"connection": row.connection, "kind": from.as_ref().map(|c| &c.kind),
            "app_slug": from.as_ref().and_then(|c| c.app_slug.as_ref())},
        "to": {"connection": target.id, "app_slug": target.app_slug,
            "installation_id": installation},
        "publisher": publisher,
        "resets": {"outbound": counts.outbound, "forge_checks": counts.forge_checks,
            "merge_group_posts": counts.merge_group_posts, "publications": counts.publications},
        "blocked": blocked, "warnings": [TRANSFER_WARNING], "transferred": false,
    });
    Ok(TransferPlan {
        row,
        to: target.id,
        installation,
        reply,
    })
}

async fn transfer_preview(
    State(state): State<HubState>,
    human: HumanSession,
    Path(repo): Path<String>,
    Query(query): Query<TransferTarget>,
) -> Result<Json<Value>, ApiError> {
    human.admin()?;
    Ok(Json(plan_transfer(&state, repo, query.to).await?.reply))
}

fn connection_changed() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "already_connected")
        .with_message("the repository's connection changed; preview the transfer again")
}

fn write_in_progress() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "publication_conflict")
        .with_message("a forge check is mid-write on the repository; retry once it settles")
}

async fn transfer(
    State(state): State<HubState>,
    human: HumanSession,
    Path(repo): Path<String>,
    JsonBody(body): JsonBody<Transfer>,
) -> Result<Json<Value>, ApiError> {
    let actor = human.admin()?.user.id.clone();
    let mut plan = plan_transfer(&state, repo, body.to).await?;
    if plan.row.connection != body.expect_from {
        return Err(connection_changed());
    }
    if plan.reply["blocked"]
        .as_array()
        .is_some_and(|b| !b.is_empty())
    {
        return Err(write_in_progress());
    }
    let _guard = state.sync.lock_repo(&plan.row.id).await;
    let store = state.store.clone();
    let (id, from, to, installation) = (
        plan.row.id.clone(),
        body.expect_from,
        plan.to.clone(),
        plan.installation,
    );
    let done = blocking(&state, move || {
        store.transfer_repository(&id, &from, &to, Some(installation), &actor, true)
    })
    .await?;
    if done.connection_changed {
        return Err(connection_changed());
    }
    if !done.moved {
        return Err(write_in_progress());
    }
    plan.reply["transferred"] = json!(true);
    Ok(Json(plan.reply))
}

async fn publisher(state: &HubState, conn: &Connection, row: &ConnectedRepository) -> Value {
    let identity = match conn.kind.as_str() {
        "app" => conn.app_slug.as_ref().map(|slug| format!("{slug}[bot]")),
        _ => conn.acts_as.clone(),
    };
    let mut out = json!({"connection": conn.id, "kind": conn.kind, "app_id": conn.app_id,
        "identity": identity, "permissions": "not_inspected", "warnings": []});
    if conn.provider != "github" || !state.sync.matches_forge(conn) {
        return out;
    }
    let Ok(api) = state.sync.api() else {
        return out;
    };
    let mut warnings = Vec::new();
    if conn.kind == "app" {
        let installation = match (row.installation_id, state.sync.jwt(conn).await) {
            (Some(id), Ok(jwt)) => api.installation(&jwt, id).await.ok().flatten(),
            _ => None,
        };
        out["permissions"] = match installation {
            Some(found) => {
                let granted = |name: &str| found["permissions"][name].as_str().unwrap_or("none");
                if granted("pull_requests") != "write" && granted("issues") != "write" {
                    warnings.push("comment_permission_missing");
                }
                json!({"statuses": granted("statuses"), "pull_requests": granted("pull_requests"),
                    "issues": granted("issues"), "contents": granted("contents")})
            }
            None => {
                warnings.push("permissions_unreadable");
                json!("unknown")
            }
        };
    }
    out["warnings"] = json!(warnings);
    out
}
