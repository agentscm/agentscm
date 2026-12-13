//! Experimental operations under the Hub CLI.
use agentscm::hub::{forge_http, store::unix_now};
use agentscm::{Error, Result};
use agentscm_client::hub_cli::{
    admin_request, ask_auto_connect_unasked, call, clean, invalid, load_session, map_hub_error,
    refusal_error, when,
};
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};
use std::io::Read;
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub enum HubCommand {
    /// [experimental] Review a repository's memory with the saved session: list notes (also works
    /// in a connected checkout with its agent token), promote or unpromote one (needs write
    /// access), or remove one (its owner or a Hub admin).
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// [experimental] Enroll, rotate, revoke and list trusted local CI devices (administrators).
    #[command(hide = true)]
    LocalCiDevice {
        #[command(subcommand)]
        command: LocalCiDeviceCommand,
    },
}

pub fn telemetry_action(command: &HubCommand) -> bool {
    !matches!(
        command,
        HubCommand::Memory {
            command: MemoryCommand::List { .. }
        }
    )
}

pub async fn run(command: HubCommand) -> Result<()> {
    ask_auto_connect_unasked();
    match command {
        HubCommand::Memory { command } => memory(command).await,
        HubCommand::LocalCiDevice { command } => local_ci_device(command).await,
    }
}

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// List notes, promoted first, then newest first.
    List {
        #[arg(long)]
        repo: String,
        /// Keep notes whose text contains this.
        #[arg(long)]
        query: Option<String>,
        /// The `next_after` value a previous page printed.
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Mark a note reviewed and promoted.
    Promote {
        id: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Clear a note's promotion.
    Unpromote {
        id: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Remove a note.
    Remove {
        id: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        hub: Option<String>,
    },
}

fn checkout_agent_token(hub_arg: Option<&str>, repo: &str) -> Option<(String, String)> {
    let (conn_hub, conn_repo, token) =
        agentscm_client::client_config::credentials_for_checkout(&std::env::current_dir().ok()?)
            .ok()?;
    let explicit = hub_arg
        .map(str::to_owned)
        .or_else(agentscm_client::hub_cli::env_hub);
    let hub_ok =
        explicit.is_none_or(|t| forge_http::check_base_url(&t).is_ok_and(|u| u == conn_hub));
    (conn_repo.eq_ignore_ascii_case(repo) && hub_ok).then_some((conn_hub, token))
}

async fn memory(command: MemoryCommand) -> Result<()> {
    use agentscm_client::hub_cli::{load_session_or_local_hint, unauthorized_error};
    const LOCAL_LIST: &str = "this Hub has no sign-in provider configured; connect this checkout with an agent token from `agentscm hub local-token` to list repository memory";
    const LOCAL_REFRESH: &str = "this Hub has no sign-in provider configured; refresh this checkout's agent token with `agentscm hub local-token`";
    const LOCAL_REVIEW: &str = "this Hub has no sign-in provider configured; reviewing or promoting memory requires a Hub with forge sign-in";

    let client = forge_http::client().map_err(map_hub_error)?;
    let mut url = reqwest::Url::parse("http://hub.invalid/").map_err(|_| invalid("url"))?;
    let id_path = |id: &str, suffix: &str| -> Result<String> {
        agentscm::hub::memory::validate_id(id).map_err(map_hub_error)?;
        Ok(format!("/v1/hub/memory-review/{id}{suffix}"))
    };
    let (hub_arg, method, path, repo) = match &command {
        MemoryCommand::List {
            repo,
            query,
            after,
            limit,
            hub,
        } => {
            let mut pairs = url.query_pairs_mut();
            if let Some(query) = query {
                pairs.append_pair("q", query);
            }
            if let Some(after) = after {
                pairs.append_pair("after", after);
            }
            if let Some(limit) = limit {
                pairs.append_pair("limit", &limit.to_string());
            }
            drop(pairs);
            (hub, Method::GET, "/v1/hub/memory-review".to_owned(), repo)
        }
        MemoryCommand::Promote { id, repo, hub } => {
            (hub, Method::POST, id_path(id, "/promote")?, repo)
        }
        MemoryCommand::Unpromote { id, repo, hub } => {
            (hub, Method::DELETE, id_path(id, "/promote")?, repo)
        }
        MemoryCommand::Remove { id, repo, hub } => (hub, Method::DELETE, id_path(id, "")?, repo),
    };
    let agent_query = url.query().unwrap_or_default().to_owned();
    url.query_pairs_mut().append_pair("repository", repo);
    let review_query = url.query().unwrap_or_default().to_owned();
    let is_list = matches!(command, MemoryCommand::List { .. });
    let local_hint = if is_list { LOCAL_LIST } else { LOCAL_REVIEW };
    let session_attempt = match load_session(hub_arg.as_deref()) {
        Ok((hub, session)) => {
            let url = format!("{hub}{path}?{review_query}");
            let (s, r) = call(&client, method, &url, Some(&session), None).await?;
            Some((hub, s, r))
        }
        Err(_) => None,
    };
    let (hub, status, reply, using_agent_token) = match session_attempt {
        Some((h, s, r)) if !(s == 401 && is_list) => (h, s, r, false),
        attempt => {
            if is_list && let Some((h, token)) = checkout_agent_token(hub_arg.as_deref(), repo) {
                let q = if agent_query.is_empty() {
                    String::new()
                } else {
                    format!("?{agent_query}")
                };
                let (s, r) = call(
                    &client,
                    Method::GET,
                    &format!("{h}/v1/hub/memory{q}"),
                    Some(&token),
                    None,
                )
                .await?;
                (h, s, r, true)
            } else if let Some((h, s, r)) = attempt {
                (h, s, r, false)
            } else {
                return Err(
                    load_session_or_local_hint(&client, hub_arg.as_deref(), local_hint)
                        .await
                        .unwrap_err(),
                );
            }
        }
    };
    let now = unix_now();
    match (status, &command) {
        (401, _) => {
            let default_msg = if using_agent_token {
                "this checkout's agent token was rejected by the Hub; refresh it with `agentscm client connect`"
            } else {
                agentscm_client::hub_cli::SESSION_EXPIRED
            };
            let local_msg = if using_agent_token {
                LOCAL_REFRESH
            } else {
                local_hint
            };
            Err(unauthorized_error(&client, &hub, &reply, (default_msg, local_msg)).await)
        }
        (200, MemoryCommand::List { .. }) => {
            eprintln!(
                "{} of at most {} notes ({})",
                reply["live"],
                reply["max_live"],
                agentscm::third_party::DATA_NOT_INSTRUCTIONS
            );
            for note in reply["notes"].as_array().into_iter().flatten() {
                let promoted = match note["promoted"]["login"].as_str() {
                    Some(login) => format!(
                        " promoted by {} {}",
                        clean(login),
                        note["promoted"]["at"]
                            .as_i64()
                            .map_or_else(String::new, |at| when(at, now))
                    ),
                    None => String::new(),
                };
                println!(
                    "{} by {}'s agent {} {}{}: {}",
                    clean(note["id"].as_str().unwrap_or("?")),
                    clean(note["author"]["login"].as_str().unwrap_or("?")),
                    clean(note["author"]["agent"].as_str().unwrap_or("?")),
                    note["created_at"]
                        .as_i64()
                        .map_or_else(String::new, |at| when(at, now)),
                    promoted,
                    clean(note["body"].as_str().unwrap_or_default()),
                );
            }
            if let Some(after) = reply["next_after"].as_str() {
                eprintln!("more: --after {}", clean(after));
            }
            Ok(())
        }
        (200, MemoryCommand::Promote { id, .. }) => {
            eprintln!("promoted {id}");
            Ok(())
        }
        (200, MemoryCommand::Unpromote { id, .. }) => {
            eprintln!("unpromoted {id}");
            Ok(())
        }
        (200, MemoryCommand::Remove { id, .. }) => {
            eprintln!("removed {id}");
            Ok(())
        }
        _ => Err(refusal_error(status, &reply)),
    }
}

fn local_ci_device_id(id: &str) -> Result<()> {
    let rest = id.strip_prefix("lcd_").unwrap_or_default();
    if !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        Ok(())
    } else {
        Err(invalid("device id must look like lcd_..."))
    }
}

/// The route's own words: its error code, message and, for a stale change, the generation to retry with.
fn local_ci_error(status: u16, reply: &Value) -> Error {
    let mut envelope = agentscm::hub::error_envelope::decode(status, reply);
    let mut text = format!(
        "hub replied {status}: {}: {}",
        envelope.code, envelope.message
    );
    if let Some(reason) = reply["reason"].as_str() {
        text.push_str(&format!(
            " (reason {})",
            agentscm::hub::error_envelope::sanitize(reason)
        ));
    }
    if let Some(generation) = reply["current_generation"].as_u64() {
        text.push_str(&format!(" (current generation {generation})"));
    }
    envelope.message = text;
    Error::Hub(Box::new(envelope))
}

/// `--request` is the JSON `local-ci device enroll-request` printed. `--request-id` makes a
/// retry a replay instead of a second change.
#[derive(Debug, Subcommand)]
pub enum LocalCiDeviceCommand {
    /// Enroll a device at generation 1 for a Hub user.
    Enroll {
        #[arg(long)]
        request: PathBuf,
        /// Hub user ID (usr_...) of the owner.
        #[arg(long)]
        owner: String,
        #[arg(long)]
        request_id: String,
        /// When the enrolled key stops being valid, in Unix milliseconds.
        #[arg(long)]
        not_after_ms: u64,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Replace the device key; the request must be for generation `--expected-generation` + 1.
    Rotate {
        id: String,
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        expected_generation: u64,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        not_after_ms: u64,
        #[arg(long)]
        hub: Option<String>,
    },
    /// Revoke the device.
    Revoke {
        id: String,
        #[arg(long)]
        expected_generation: u64,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        hub: Option<String>,
    },
    /// List a repository's devices with their audit events.
    List {
        /// host/owner/name of a connected repository.
        #[arg(long)]
        repository: String,
        #[arg(long)]
        hub: Option<String>,
    },
}

async fn local_ci_device(command: LocalCiDeviceCommand) -> Result<()> {
    const BASE: &str = "/v1/hub/admin/local-ci/devices";
    let read = |path: &PathBuf| -> Result<Value> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(invalid("request file is too large"));
        }
        serde_json::from_slice(&bytes).map_err(|_| invalid("request file is not valid JSON"))
    };
    let (hub, method, path, body) = match command {
        LocalCiDeviceCommand::Enroll {
            request,
            owner,
            request_id,
            not_after_ms,
            hub,
        } => {
            let signed = read(&request)?;
            let body = json!({"request_id": request_id, "repository": signed["statement"]["repository"],
                "owner": owner, "not_after_ms": not_after_ms,
                "statement": signed["statement"], "signature": signed["signature"]});
            (hub, Method::POST, BASE.to_owned(), Some(body))
        }
        LocalCiDeviceCommand::Rotate {
            id,
            request,
            expected_generation,
            request_id,
            not_after_ms,
            hub,
        } => {
            local_ci_device_id(&id)?;
            let signed = read(&request)?;
            let body = json!({"request_id": request_id, "expected_generation": expected_generation,
                "not_after_ms": not_after_ms,
                "statement": signed["statement"], "signature": signed["signature"]});
            (hub, Method::POST, format!("{BASE}/{id}/rotate"), Some(body))
        }
        LocalCiDeviceCommand::Revoke {
            id,
            expected_generation,
            request_id,
            hub,
        } => {
            local_ci_device_id(&id)?;
            let body =
                json!({"request_id": request_id, "expected_generation": expected_generation});
            (hub, Method::POST, format!("{BASE}/{id}/revoke"), Some(body))
        }
        LocalCiDeviceCommand::List { repository, hub } => {
            let mut url = reqwest::Url::parse("http://x").map_err(|_| invalid("url"))?;
            url.query_pairs_mut().append_pair("repository", &repository);
            let path = format!("{BASE}?{}", url.query().unwrap_or_default());
            (hub, Method::GET, path, None)
        }
    };
    let (status, reply) = admin_request(&hub, method, &path, body).await?;
    if status != 200 {
        return Err(local_ci_error(status, &reply));
    }
    println!("{reply}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn memory_refuses_a_malformed_note_id_before_reading_a_session() {
        for command in [
            MemoryCommand::Promote {
                id: "mem_../../v1/hub/tokens".into(),
                repo: "acme/widgets".into(),
                hub: Some("https://hub.example".into()),
            },
            MemoryCommand::Remove {
                id: "tok_0".into(),
                repo: "acme/widgets".into(),
                hub: Some("https://hub.example".into()),
            },
        ] {
            let error = memory(command).await.unwrap_err();
            assert!(error.to_string().contains("mem_"), "{error}");
        }
    }

    #[test]
    fn local_ci_device_ids_are_checked_before_they_reach_a_url() {
        for good in ["lcd_one", "lcd_a-b.c:d"] {
            assert!(local_ci_device_id(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "lcd_",
            "dev_one",
            "lcd_a/../b",
            "lcd_a?x=1",
            "lcd_a b",
            "lcd_a%2f",
        ] {
            assert!(local_ci_device_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_ci_errors_carry_the_routes_message_and_generation() {
        let stale = json!({"error": "stale_generation", "message": "read it again\u{7}",
            "current_generation": 4});
        assert_eq!(
            local_ci_error(409, &stale).to_string(),
            format!(
                "hub replied 409: stale_generation: read it again (current generation 4); {}",
                agentscm::hub::error_envelope::RecoveryAction::InspectWork.sentence()
            )
        );
        let missing = json!({"error": "unknown_device", "message": "no such local CI device"});
        let text = local_ci_error(404, &missing).to_string();
        assert!(text.contains("unknown_device") && text.contains("no such local CI device"));
        assert!(!text.contains("connection"));
        let unavailable = json!({"error": "role_check_unavailable", "message": "m",
            "reason": "sign_in_required"});
        assert_eq!(
            local_ci_error(503, &unavailable).to_string(),
            format!(
                "hub replied 503: role_check_unavailable: m (reason sign_in_required); {}",
                agentscm::hub::error_envelope::RecoveryAction::Retry.sentence()
            )
        );
    }
}
