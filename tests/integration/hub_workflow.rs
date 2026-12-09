//! Concurrent agent coordination through the real loopback Hub and SQLite store.

use crate::hub_pg;

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use agentscm::backend::LocalBackend;
use agentscm::hub::coordination::CoordinationRequest;
use agentscm::hub::session::SessionCall;
use agentscm::hub::store::{self, ForgeIdentity, Store, mint_bound_agent_token, unix_now};
use agentscm::hub::work::{CheckpointKind, WorkCheckpoint, WorkRole, WorkStart};
use agentscm::hub::{HubState, router};
use hub_pg::PgSchema;
use postgres::NoTls;
use reqwest::Method;
use serde_json::{Value, json};
use tempfile::TempDir;

const REPOSITORY: &str = "acme/widgets";
const OTHER_REPOSITORY: &str = "acme/private";
const REPOSITORY_ID: i64 = 101;

struct Hub {
    base: String,
    store: Arc<dyn Store>,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
    _directory: TempDir,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Hub {
    async fn start() -> Self {
        Self::start_with_database(None).await
    }

    async fn start_with_database(database: Option<String>) -> Self {
        let directory = TempDir::new().unwrap();
        let database = database.unwrap_or_else(|| {
            format!("sqlite://{}", directory.path().join("hub.sqlite").display())
        });
        let store = tokio::task::spawn_blocking(move || store::open(&database))
            .await
            .unwrap()
            .unwrap();
        let objects = LocalBackend::open(directory.path().join("objects")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router(HubState::new(store.clone(), Arc::new(objects)));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            store,
            client: reqwest::Client::new(),
            server,
            _directory: directory,
        }
    }

    async fn token(&self, owner_id: i64, agent: &str, repository: &str, read_only: bool) -> String {
        self.token_with_id(owner_id, agent, repository, read_only)
            .await
            .1
    }

    async fn token_with_id(
        &self,
        owner_id: i64,
        agent: &str,
        repository: &str,
        read_only: bool,
    ) -> (String, String) {
        let store = self.store.clone();
        let agent = agent.to_owned();
        let repository = repository.to_owned();
        tokio::task::spawn_blocking(move || {
            let owner = store
                .upsert_user(
                    &ForgeIdentity {
                        provider: "github".into(),
                        host: "github.com".into(),
                        user_id: owner_id,
                    },
                    &format!("contributor{owner_id}"),
                )
                .unwrap();
            let (token_id, secret, _) = mint_bound_agent_token(
                &*store,
                &owner.id,
                &agent,
                &repository,
                REPOSITORY_ID,
                3600,
                read_only,
            )
            .unwrap();
            (token_id, secret.expose().to_owned())
        })
        .await
        .unwrap()
    }

    async fn seed_request(&self, token_id: &str, request: Value) -> Value {
        let store = self.store.clone();
        let token_id = token_id.to_owned();
        let request: WorkStart = serde_json::from_value(request).unwrap();
        let seeded = tokio::task::spawn_blocking(move || {
            store::seed_start_coordination_request(&*store, &token_id, &request, unix_now())
                .unwrap()
        })
        .await
        .unwrap();
        serde_json::to_value(seeded).unwrap()
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        secret: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(secret);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        let value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"text": text}));
        (status, value)
    }

    async fn mcp(&self, secret: &str, name: &str, arguments: Value) -> Value {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        let (status, response) = self.call(Method::POST, "/mcp", secret, Some(body)).await;
        assert_eq!(status, 200, "{response}");
        response["result"].clone()
    }
}

fn start(key: &str, title: &str, session: &str, scope: &[&str]) -> Value {
    json!({
        "request_key": key,
        "title": title,
        "session": session,
        "scope": scope,
        "branch": format!("feat/{key}"),
        "worktree": format!("{key}-checkout"),
        "next_action": "Inspect the current implementation"
    })
}

fn checkpoint(
    work_id: &str,
    operation_id: &str,
    session: &str,
    updated_seq: i64,
    kind: &str,
    summary: &str,
) -> Value {
    json!({
        "work_id": work_id,
        "operation_id": operation_id,
        "generation": 1,
        "expected_updated_seq": updated_seq,
        "session": session,
        "kind": kind,
        "summary": summary
    })
}

fn assert_overlaps_contain(overlaps: &Value, expected_incumbent: &str) {
    let overlaps = overlaps.as_array().unwrap();
    assert!(!overlaps.is_empty(), "{overlaps:?}");
    assert!(
        overlaps
            .iter()
            .any(|overlap| overlap["item"]["id"] == expected_incumbent),
        "{overlaps:?}"
    );
    assert!(
        overlaps.iter().any(|overlap| {
            overlap["reasons"]
                .as_array()
                .is_some_and(|reasons| !reasons.is_empty())
        }),
        "{overlaps:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_http_claims_and_mcp_participation_fence_overlapping_work() {
    let hub = Hub::start().await;
    let alpha = hub.token(7, "alpha-agent", REPOSITORY, false).await;
    let beta = hub.token(7, "beta-agent", REPOSITORY, false).await;
    let gamma = hub.token(7, "gamma-agent", REPOSITORY, false).await;
    let delta = hub.token(7, "delta-agent", REPOSITORY, false).await;
    let reader = hub.token(7, "overview", REPOSITORY, true).await;
    let outsider = hub
        .token(7, "private-repository", OTHER_REPOSITORY, true)
        .await;

    let alpha_start = start(
        "alpha-goal",
        "Refine the request engine",
        "alpha-session",
        &["src/core.rs", "src/alpha-only.rs"],
    );
    let beta_start = start(
        "beta-goal",
        "Add request tracing",
        "beta-session",
        &["src/core.rs", "src/beta-only.rs"],
    );
    let (alpha_reply, beta_reply) = tokio::join!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/start?overlaps=1",
            &alpha,
            Some(alpha_start)
        ),
        hub.call(
            Method::POST,
            "/v1/hub/standup/start?overlaps=1",
            &beta,
            Some(beta_start)
        )
    );
    assert_eq!(alpha_reply.0, 200, "{}", alpha_reply.1);
    assert_eq!(beta_reply.0, 200, "{}", beta_reply.1);

    // Concurrent overlapping starts are both admitted; the second to commit sees the first in
    // its advisory overlaps list while neither gets a refusal or coordination request.
    assert_eq!(alpha_reply.1["created"], true, "{}", alpha_reply.1);
    assert_eq!(beta_reply.1["created"], true, "{}", beta_reply.1);
    assert_eq!(alpha_reply.1["conflict"], Value::Null, "{}", alpha_reply.1);
    assert_eq!(beta_reply.1["conflict"], Value::Null, "{}", beta_reply.1);
    let alpha_has_overlaps = alpha_reply.1["overlaps"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty());
    let beta_has_overlaps = beta_reply.1["overlaps"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty());
    assert_ne!(
        alpha_has_overlaps, beta_has_overlaps,
        "exactly the second concurrent claim should report the first as an overlap: alpha={}, beta={}",
        alpha_reply.1, beta_reply.1
    );
    let (winner, winner_secret, winner_session, second, second_secret) = if !alpha_has_overlaps {
        (
            &alpha_reply.1,
            &alpha,
            "alpha-session",
            &beta_reply.1,
            &beta,
        )
    } else {
        (&beta_reply.1, &beta, "beta-session", &alpha_reply.1, &alpha)
    };
    let winner_id = winner["item"]["id"].as_str().unwrap().to_owned();
    let second_id = second["item"]["id"].as_str().unwrap().to_owned();
    assert!(
        winner["context"]["current"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"] != winner_id),
        "the pre-claim context included the work it was about to create: {winner}"
    );
    assert_eq!(
        winner["context"]["until"].as_i64().unwrap()
            - winner["context"]["recent_since"].as_i64().unwrap(),
        24 * 60 * 60
    );
    assert_ne!(second_id, winner_id);
    assert_overlaps_contain(&second["overlaps"], &winner_id);
    assert_eq!(second["coordination_request"], Value::Null, "{second}");

    // An MCP client is also admitted on overlap, announces its scope, and carries an advisory note.
    let overlapping = hub
        .mcp(
            second_secret,
            "agentscm_start",
            json!({
                "task": "Try another overlapping lead",
                "session": "overlap-session",
                "request_key": "advisory-overlap",
                "paths": ["src/core.rs", "src/overlap-only.rs"],
                "detail": "full"
            }),
        )
        .await;
    assert_eq!(overlapping["isError"], false, "{overlapping}");
    assert_eq!(
        overlapping["structuredContent"]["claim_acquired"], true,
        "{overlapping}"
    );
    assert_overlaps_contain(
        &overlapping["structuredContent"]["work"]["overlaps"],
        &winner_id,
    );
    assert!(
        overlapping["structuredContent"]["coordination"]
            .as_str()
            .is_some_and(|text| text.contains("src/core.rs")),
        "{overlapping}"
    );
    let live = hub
        .store
        .live_intents(
            &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
            unix_now(),
            100,
        )
        .unwrap();
    assert!(
        live.iter()
            .any(|intent| intent.paths.contains(&"src/overlap-only.rs".to_owned())),
        "admitted overlapping lead did not announce its path: {live:?}"
    );

    // Explicit collaboration on the incumbent is allowed despite sharing its scope.
    let joined = hub
        .mcp(
            second_secret,
            "agentscm_start",
            json!({
                "task": "Help with the request engine",
                "session": "helper-session",
                "work_id": winner_id,
                "role": "helper",
                "paths": ["src/core.rs"]
            }),
        )
        .await;
    assert_eq!(joined["isError"], false, "{joined}");
    assert_eq!(joined["structuredContent"]["work"]["joined"], true);
    assert!(
        joined["structuredContent"]["work"]["item"]["participants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|participant| participant["role"] == "helper")
    );

    let helper_check = hub
        .mcp(
            second_secret,
            "agentscm_check",
            json!({"session": "helper-session", "paths": ["src/core.rs"]}),
        )
        .await;
    assert_eq!(helper_check["isError"], false, "{helper_check}");

    let outside_scope = hub
        .mcp(
            second_secret,
            "agentscm_check",
            json!({
                "session": "helper-session",
                "paths": ["src/outside-declared-scope.rs"]
            }),
        )
        .await;
    assert_eq!(outside_scope["isError"], true, "{outside_scope}");
    assert_eq!(
        outside_scope["structuredContent"]["error"]["kind"],
        "invalid_or_changed"
    );
    let no_goal = hub
        .mcp(
            &delta,
            "agentscm_check",
            json!({"session": "delta-session", "paths": ["src/no-goal.rs"]}),
        )
        .await;
    assert_eq!(no_goal["isError"], true, "{no_goal}");
    let live = hub
        .store
        .live_intents(
            &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
            unix_now(),
            100,
        )
        .unwrap();
    for refused_path in ["src/outside-declared-scope.rs", "src/no-goal.rs"] {
        assert!(
            live.iter()
                .all(|intent| !intent.paths.contains(&refused_path.to_owned())),
            "refused check announced {refused_path}: {live:?}"
        );
    }

    // A separate lead may own a non-overlapping path.
    let (status, separate) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &gamma,
            Some(start(
                "ui-goal",
                "Refine the work panel",
                "gamma-session",
                &["ui/panel.tsx"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{separate}");
    assert_eq!(separate["created"], true, "{separate}");
    let separate_id = separate["item"]["id"].as_str().unwrap();

    let work_path = format!("/v1/hub/standup/work/{winner_id}");
    let (status, current) = hub.call(Method::GET, &work_path, winner_secret, None).await;
    assert_eq!(status, 200, "{current}");
    let expansion = json!({
        "work_id": winner_id,
        "operation_id": "expand-into-ui",
        "generation": current["generation"],
        "expected_updated_seq": current["updated_seq"],
        "session": winner_session,
        "kind": "progress",
        "summary": "Request work now needs a UI adjustment",
        "scope": ["src/core.rs", "ui/**"]
    });
    let (status, expanded) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint?overlaps=1",
            winner_secret,
            Some(expansion),
        )
        .await;
    assert_eq!(status, 200, "{expanded}");
    assert_overlaps_contain(&expanded["overlaps"], separate_id);

    let mcp_expanded = hub
        .mcp(
            winner_secret,
            "agentscm_work_checkpoint",
            json!({
                "work_id": winner_id,
                "operation_id": "expand-into-ui-mcp",
                "generation": expanded["item"]["generation"],
                "expected_updated_seq": expanded["item"]["updated_seq"],
                "session": winner_session,
                "kind": "progress",
                "summary": "Request work still needs a UI adjustment",
                "scope": ["src/core.rs", "ui/**", "src/extra.rs"]
            }),
        )
        .await;
    assert_eq!(mcp_expanded["isError"], false, "{mcp_expanded}");
    assert_overlaps_contain(&mcp_expanded["structuredContent"]["overlaps"], separate_id);
    assert!(
        mcp_expanded["structuredContent"]["coordination"]
            .as_str()
            .is_some_and(|text| text.contains("Refine the work panel")),
        "{mcp_expanded}"
    );

    let events_before_overview = hub.store.events_after(0, 1000).unwrap().len();
    let (status, overview) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/overview?recent_since=0&limit=100",
            &reader,
            None,
        )
        .await;
    assert_eq!(status, 200, "{overview}");
    assert!(
        overview["current"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == winner_id)
    );
    assert!(
        overview["current"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == separate_id)
    );
    assert!(
        overview["overlaps"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{overview}"
    );
    assert_eq!(overview["recent_since"], 0);
    assert!(overview["until"].as_i64().unwrap() <= unix_now());

    let mcp_overview = hub
        .mcp(
            &reader,
            "agentscm_work_overview",
            json!({"recent_since": 0, "limit": 100}),
        )
        .await;
    assert_eq!(mcp_overview["isError"], false, "{mcp_overview}");
    assert!(
        mcp_overview["structuredContent"]["current"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == winner_id)
    );
    assert!(
        mcp_overview["structuredContent"]["overlaps"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{mcp_overview}"
    );
    assert_eq!(
        hub.store.events_after(0, 1000).unwrap().len(),
        events_before_overview,
        "read-only overview calls wrote a Hub event"
    );

    let (status, hidden) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/overview?recent_since=0&limit=100",
            &outsider,
            None,
        )
        .await;
    assert_eq!(status, 200, "{hidden}");
    assert_eq!(hidden["current"], json!([]));
    assert_eq!(hidden["recent"], json!([]));
    assert!(!hidden.to_string().contains(&winner_id));
    assert_eq!(
        hub.call(Method::GET, &work_path, &outsider, None).await.0,
        404
    );
    for path in [
        "/v1/hub/standup/overview?limit=101",
        "/v1/hub/standup/overview?recent_since=-1",
        "/v1/hub/standup/overview?repository=acme/private",
    ] {
        assert_eq!(hub.call(Method::GET, path, &reader, None).await.0, 400);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exact_claims_acknowledgements_and_reconnects_remain_token_scoped() {
    let hub = Hub::start().await;
    let alpha = hub.token(9, "alpha-agent", REPOSITORY, false).await;
    let beta = hub.token(9, "beta-agent", REPOSITORY, false).await;
    let reader = hub.token(9, "overview", REPOSITORY, true).await;

    // Concurrent requests for one stable goal create one item and elect one lead.
    let alpha_start = start(
        "shared-goal",
        "Implement shared validation",
        "alpha-shared",
        &["src/shared.rs"],
    );
    let beta_start = start(
        "shared-goal",
        "Implement shared validation",
        "beta-shared",
        &["src/shared.rs"],
    );
    let (alpha_reply, beta_reply) = tokio::join!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/start",
            &alpha,
            Some(alpha_start)
        ),
        hub.call(
            Method::POST,
            "/v1/hub/standup/start",
            &beta,
            Some(beta_start)
        )
    );
    assert_eq!(alpha_reply.0, 200, "{}", alpha_reply.1);
    assert_eq!(beta_reply.0, 200, "{}", beta_reply.1);
    assert_eq!(alpha_reply.1["item"]["id"], beta_reply.1["item"]["id"]);
    assert_eq!(
        [
            alpha_reply.1["created"].as_bool().unwrap(),
            beta_reply.1["created"].as_bool().unwrap()
        ]
        .into_iter()
        .filter(|created| *created)
        .count(),
        1
    );
    let (lead, lead_secret, lead_session, follower) = if alpha_reply.1["created"] == true {
        (&alpha_reply.1, &alpha, "alpha-shared", &beta_reply.1)
    } else {
        (&beta_reply.1, &beta, "beta-shared", &alpha_reply.1)
    };
    assert_eq!(follower["conflict"]["kind"], "claim_held", "{follower}");
    let work_id = lead["item"]["id"].as_str().unwrap().to_owned();

    let (status, first_delivery) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/briefing?limit=100",
            lead_secret,
            None,
        )
        .await;
    assert_eq!(status, 200, "{first_delivery}");
    assert_eq!(first_delivery["complete"], true);
    let delivery = first_delivery["delivery"].as_str().unwrap();
    // Another token for the same owner cannot acknowledge this agent's delivery.
    assert_eq!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/ack",
            if lead_secret == &alpha { &beta } else { &alpha },
            Some(json!({"delivery": delivery}))
        )
        .await
        .0,
        400
    );
    assert_eq!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/ack",
            lead_secret,
            Some(json!({"delivery": delivery}))
        )
        .await
        .0,
        200
    );

    let mut updated_seq = lead["item"]["updated_seq"].as_i64().unwrap();
    let (status, decision) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            lead_secret,
            Some(checkpoint(
                &work_id,
                "decision-1",
                lead_session,
                updated_seq,
                "decision",
                "Keep the validation boundary repository scoped",
            )),
        )
        .await;
    assert_eq!(status, 200, "{decision}");
    updated_seq = decision["item"]["updated_seq"].as_i64().unwrap();

    // The next briefing is a distinct catch-up after the acknowledged start.
    let (status, decision_delivery) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/briefing?limit=100",
            lead_secret,
            None,
        )
        .await;
    assert_eq!(status, 200, "{decision_delivery}");
    assert!(
        decision_delivery["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| {
                event["kind"] == "work_checkpoint" && event["item"]["current"]["kind"] == "decision"
            })
    );
    let decision_delivery_id = decision_delivery["delivery"].as_str().unwrap();
    assert_eq!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/ack",
            lead_secret,
            Some(json!({"delivery": decision_delivery_id}))
        )
        .await
        .0,
        200
    );

    let (status, finished) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            lead_secret,
            Some(checkpoint(
                &work_id,
                "finish-1",
                lead_session,
                updated_seq,
                "finish",
                "Validation boundary implemented and checked",
            )),
        )
        .await;
    assert_eq!(status, 200, "{finished}");
    assert_eq!(finished["item"]["state"], "finished");

    let (status, finish_delivery) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/briefing?limit=100",
            lead_secret,
            None,
        )
        .await;
    assert_eq!(status, 200, "{finish_delivery}");
    assert!(finish_delivery["items"].as_array().unwrap().is_empty());
    assert!(
        finish_delivery["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["work_id"] == work_id && event["item"]["state"] == "finished" })
    );
    assert_eq!(
        hub.call(
            Method::POST,
            "/v1/hub/standup/ack",
            lead_secret,
            Some(json!({"delivery": finish_delivery["delivery"]}))
        )
        .await
        .0,
        200
    );

    // The other token reconnects after that acknowledgement and still receives
    // the missed finish because acknowledgement state is per agent token.
    let reconnect_secret = if lead_secret == &alpha { &beta } else { &alpha };
    let (status, reconnect) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/briefing?limit=100",
            reconnect_secret,
            None,
        )
        .await;
    assert_eq!(status, 200, "{reconnect}");
    assert!(
        reconnect["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["work_id"] == work_id && event["item"]["state"] == "finished" })
    );

    let since = unix_now() - 60;
    let (status, overview) = hub
        .call(
            Method::GET,
            &format!("/v1/hub/standup/overview?recent_since={since}&limit=100"),
            &reader,
            None,
        )
        .await;
    assert_eq!(status, 200, "{overview}");
    assert!(overview["current"].as_array().unwrap().is_empty());
    assert!(
        overview["recent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|outcome| {
                outcome["kind"] == "completion"
                    && outcome["item"]["id"] == work_id
                    && outcome["item"]["state"] == "finished"
            })
    );
    assert_eq!(overview["overlaps"], json!([]));
    assert_eq!(overview["current_complete"], true);
    assert_eq!(overview["recent_complete"], true);
    assert_eq!(overview["overlaps_complete"], true);
}

/// Only the target that replied sees the requester's state; another target of the same request
/// has said nothing, so it shows none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requester_state_shows_only_to_the_target_that_replied() {
    let hub = Hub::start().await;
    let first = hub.token(11, "first-lead", REPOSITORY, false).await;
    let second = hub.token(11, "second-lead", REPOSITORY, false).await;
    let (requester_id, _) = hub
        .token_with_id(11, "requester-agent", REPOSITORY, false)
        .await;
    let mut work_ids = Vec::new();
    for (token, key, session, path) in [
        (&first, "first-held", "first-session", "src/one.rs"),
        (&second, "second-held", "second-session", "src/two.rs"),
    ] {
        let (status, held) = hub
            .call(
                Method::POST,
                "/v1/hub/standup/start",
                token,
                Some(start(key, key, session, &[path])),
            )
            .await;
        assert_eq!(status, 200, "{held}");
        work_ids.push(held["item"]["id"].as_str().unwrap().to_owned());
    }
    let request = hub
        .seed_request(
            &requester_id,
            start(
                "asked",
                "Asked",
                "requester-session",
                &["src/one.rs", "src/two.rs"],
            ),
        )
        .await;
    assert_eq!(request["targets"].as_array().unwrap().len(), 2, "{request}");
    let reply = hub
        .mcp(
            &first,
            "agentscm_coordination_reply",
            json!({"request_id": request["id"], "operation_id": "first-declines",
                "target_work_id": work_ids[0], "session": "first-session",
                "expected_updated_seq": request["updated_seq"], "kind": "decline"}),
        )
        .await;
    assert_eq!(reply["isError"], false, "{reply}");
    let notice = |view: &Value| {
        view["_meta"]["agentscm"]["coordination_notifications"]["notices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["request_id"] == request["id"])
            .unwrap()
            .clone()
    };
    let replied = hub
        .mcp(
            &first,
            "agentscm_status",
            json!({"session": "first-session"}),
        )
        .await;
    assert_eq!(notice(&replied)["requester"], json!({"state": "not_seen"}));
    let silent = hub
        .mcp(
            &second,
            "agentscm_status",
            json!({"session": "second-session"}),
        )
        .await;
    assert!(notice(&silent).get("requester").is_none(), "{silent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn durable_coordination_replays_until_ack_and_requires_a_real_resolution() {
    let hub = Hub::start().await;
    let lead = hub.token(11, "lead-agent", REPOSITORY, false).await;
    let (requester_id, requester) = hub
        .token_with_id(11, "requester-agent", REPOSITORY, false)
        .await;
    let outsider = hub
        .token(11, "other-repository", OTHER_REPOSITORY, false)
        .await;

    let (status, incumbent) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &lead,
            Some(start(
                "coordination-incumbent",
                "Own the shared request path",
                "lead-session",
                &["src/shared-request.rs"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{incumbent}");
    let work_id = incumbent["item"]["id"].as_str().unwrap().to_owned();

    let proposed = start(
        "coordination-proposal",
        "Extend the shared request path",
        "requester-session",
        &["src/shared-request.rs", "src/requester-only.rs"],
    );
    let request = hub.seed_request(&requester_id, proposed.clone()).await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    assert_eq!(request["status"], "pending");
    assert_eq!(request["acknowledgements"], json!([]));
    assert_eq!(request["responses"], json!([]));

    // A retry after a lost response resolves to the same durable request.
    let replay = hub.seed_request(&requester_id, proposed).await;
    assert_eq!(replay["id"], request_id);
    assert_eq!(replay["acknowledgements"], json!([]));

    let surfaced = hub
        .mcp(&lead, "agentscm_status", json!({"session": "lead-session"}))
        .await;
    assert_eq!(surfaced["isError"], false, "{surfaced}");
    assert!(
        surfaced["_meta"]["agentscm"]["coordination_notifications"]["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| candidate["request_id"] == request_id)
    );
    assert!(surfaced["content"].as_array().unwrap().len() >= 2);

    // Reading again after a gap in polling is a replay, not an implicit receipt.
    let inbox_path = "/v1/hub/standup/inbox?session=lead-session&limit=100";
    let (status, first_inbox) = hub.call(Method::GET, inbox_path, &lead, None).await;
    assert_eq!(status, 200, "{first_inbox}");
    assert_eq!(first_inbox["requests"][0]["id"], request_id);
    assert_eq!(first_inbox["requests"][0]["acknowledgements"], json!([]));
    let (status, replayed_inbox) = hub.call(Method::GET, inbox_path, &lead, None).await;
    assert_eq!(status, 200, "{replayed_inbox}");
    assert_eq!(replayed_inbox["requests"][0]["id"], request_id);
    assert_eq!(replayed_inbox["requests"][0]["acknowledgements"], json!([]));

    // The lead's next edit hook carries the request as a non-blocking note, read in the same store
    // hop as its touch, and never refuses the lead's own edit.
    let edit = json!({
        "session_id": "lead-session",
        "cwd": "/work/repo",
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": {"file_path": "/work/repo/src/shared-request.rs"},
    });
    let (status, hooked) = hub
        .call(Method::POST, "/v1/hub/hook/claude", &lead, Some(edit))
        .await;
    assert_eq!(status, 200, "{hooked}");
    assert_eq!(refusal(&hooked), None, "{hooked}");
    let hooked = hooked.to_string();
    assert!(hooked.contains(&request_id), "{hooked}");
    assert!(!hooked.contains("needs your response"), "{hooked}");

    let acknowledged_seq = first_inbox["requests"][0]["updated_seq"].as_i64().unwrap();
    let (status, acknowledged) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/coordination/ack",
            &lead,
            Some(json!({
                "request_id": request_id,
                "target_work_id": work_id,
                "session": "lead-session",
                "expected_updated_seq": acknowledged_seq
            })),
        )
        .await;
    assert_eq!(status, 200, "{acknowledged}");
    assert_eq!(
        acknowledged["acknowledgements"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        acknowledged["acknowledgements"][0]["target_work_id"],
        work_id
    );

    let reply = hub
        .mcp(
            &lead,
            "agentscm_coordination_reply",
            json!({
                "request_id": request_id,
                "operation_id": "lead-offers-join",
                "target_work_id": work_id,
                "session": "lead-session",
                "expected_updated_seq": acknowledged["updated_seq"],
                "kind": "join",
                "note": "Join the existing work and report against the shared goal."
            }),
        )
        .await;
    assert_eq!(reply["isError"], false, "{reply}");
    assert_eq!(reply["structuredContent"]["status"], "responded");
    assert_eq!(reply["structuredContent"]["responses"][0]["kind"], "join");
    let _: CoordinationRequest =
        serde_json::from_value(reply["structuredContent"].clone()).unwrap();

    // The requester's session receives the report, but delivery itself is not an ack.
    let requester_inbox = hub
        .mcp(
            &requester,
            "agentscm_coordination_inbox",
            json!({"session": "requester-session", "limit": 100}),
        )
        .await;
    assert_eq!(requester_inbox["isError"], false, "{requester_inbox}");
    let reported = &requester_inbox["structuredContent"]["requests"][0];
    assert_eq!(reported["id"], request_id);
    assert_eq!(reported["responses"][0]["operation_id"], "lead-offers-join");
    assert!(
        reported["acknowledgements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|receipt| receipt["target_work_id"].is_string()),
        "requester was acknowledged merely by reading: {reported}"
    );

    // The requester's next tool reply delivers the reply and the hold without polling.
    let delivered = hub
        .mcp(
            &requester,
            "agentscm_status",
            json!({"session": "requester-session"}),
        )
        .await;
    let notice = delivered["_meta"]["agentscm"]["coordination_notifications"]["notices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["request_id"] == request_id)
        .unwrap()
        .clone();
    assert_eq!(notice["yours"], true, "{delivered}");
    assert_eq!(notice["replies"][0]["kind"], "join", "{delivered}");
    assert_eq!(notice["requested_paths"], "held", "{delivered}");
    let text = delivered["content"].to_string();
    assert!(text.contains("For your own requests"), "{text}");

    // The lead's notice for a request it replied to says whether the requester has seen the reply.
    let holder_view = hub
        .mcp(&lead, "agentscm_status", json!({"session": "lead-session"}))
        .await;
    let held = holder_view["_meta"]["agentscm"]["coordination_notifications"]["notices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["request_id"] == request_id)
        .unwrap()
        .clone();
    assert_eq!(held["requester"], json!({"state": "not_seen"}), "{held}");

    // A response is a report, not permission to close an overlap that still exists.
    let unresolved = hub
        .mcp(
            &requester,
            "agentscm_coordination_resolve",
            json!({
                "request_id": request_id,
                "operation_id": "resolve-before-join",
                "session": "requester-session",
                "expected_updated_seq": reported["updated_seq"]
            }),
        )
        .await;
    assert_eq!(unresolved["isError"], true, "{unresolved}");

    let requester_ack = hub
        .mcp(
            &requester,
            "agentscm_coordination_ack",
            json!({
                "request_id": request_id,
                "session": "requester-session",
                "expected_updated_seq": reported["updated_seq"]
            }),
        )
        .await;
    assert_eq!(requester_ack["isError"], false, "{requester_ack}");
    assert!(
        requester_ack["structuredContent"]["acknowledgements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|receipt| receipt["target_work_id"].is_null())
    );

    let joined = hub
        .mcp(
            &requester,
            "agentscm_start",
            json!({
                "task": "Join the shared request work",
                "session": "requester-session",
                "work_id": work_id,
                "role": "helper",
                "paths": ["src/shared-request.rs"]
            }),
        )
        .await;
    assert_eq!(joined["isError"], false, "{joined}");
    assert_eq!(joined["structuredContent"]["work"]["joined"], true);

    let resolved = hub
        .mcp(
            &requester,
            "agentscm_coordination_resolve",
            json!({
                "request_id": request_id,
                "operation_id": "resolve-after-join",
                "session": "requester-session",
                "expected_updated_seq": requester_ack["structuredContent"]["updated_seq"]
            }),
        )
        .await;
    assert_eq!(resolved["isError"], false, "{resolved}");
    assert_eq!(resolved["structuredContent"]["status"], "resolved");

    // Repository scoping applies to both inspection and mutation, even with known IDs.
    let (status, hidden) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/coordination?after=0&limit=100",
            &outsider,
            None,
        )
        .await;
    assert_eq!(status, 200, "{hidden}");
    assert_eq!(hidden["requests"], json!([]));
    assert!(!hidden.to_string().contains(&request_id));
    let (status, hidden_mutation) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/coordination/ack",
            &outsider,
            Some(json!({
                "request_id": request_id,
                "target_work_id": work_id,
                "session": "lead-session",
                "expected_updated_seq": resolved["structuredContent"]["updated_seq"]
            })),
        )
        .await;
    assert!(matches!(status, 400 | 403), "{hidden_mutation}");
    assert!(!hidden_mutation.to_string().contains(&request_id));
    assert!(!hidden_mutation.to_string().contains(&work_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn takeover_long_poll_and_fixed_pages_follow_current_recipients() {
    let hub = Hub::start().await;
    let original = hub.token(13, "original-lead", REPOSITORY, false).await;
    let (requester_id, requester) = hub.token_with_id(13, "requester", REPOSITORY, false).await;
    let successor = hub.token(13, "successor", REPOSITORY, false).await;
    let (additional_id, _) = hub
        .token_with_id(13, "additional-requester", REPOSITORY, false)
        .await;

    let (status, incumbent) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &original,
            Some(start(
                "takeover-incumbent",
                "Own the takeover path",
                "original-session",
                &["src/takeover.rs"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{incumbent}");
    let work_id = incumbent["item"]["id"].as_str().unwrap().to_owned();

    let request = hub
        .seed_request(
            &requester_id,
            start(
                "takeover-request",
                "Need the takeover path",
                "requester-session",
                &["src/takeover.rs"],
            ),
        )
        .await;
    let request_id = request["id"].as_str().unwrap().to_owned();

    let (status, handover) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &original,
            Some(checkpoint(
                &work_id,
                "offer-handover",
                "original-session",
                incumbent["item"]["updated_seq"].as_i64().unwrap(),
                "handover",
                "Successor may take the current generation",
            )),
        )
        .await;
    assert_eq!(status, 200, "{handover}");

    let takeover = json!({
        "work_id": work_id,
        "title": "Own the takeover path",
        "session": "successor-session",
        "role": "lead",
        "scope": ["src/takeover.rs"],
        "branch": "feat/takeover-incumbent",
        "worktree": "takeover-incumbent-checkout",
        "next_action": "Inspect the current implementation",
        "takeover_generation": 1
    });
    let (status, taken) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &successor,
            Some(takeover),
        )
        .await;
    assert_eq!(status, 200, "{taken}");
    assert_eq!(taken["took_over"], true, "{taken}");
    assert_eq!(taken["item"]["generation"], 2);
    assert_eq!(taken["item"]["lead_session"], "successor-session");

    let fenced_check = hub
        .mcp(
            &original,
            "agentscm_check",
            json!({"session": "original-session", "paths": ["src/takeover.rs"]}),
        )
        .await;
    assert_eq!(fenced_check["isError"], true, "{fenced_check}");

    let (status, old_inbox) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/inbox?session=original-session&limit=100",
            &original,
            None,
        )
        .await;
    assert_eq!(status, 200, "{old_inbox}");
    assert_eq!(old_inbox["requests"], json!([]));
    let (status, old_ack) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/coordination/ack",
            &original,
            Some(json!({
                "request_id": request_id,
                "target_work_id": work_id,
                "session": "original-session",
                "expected_updated_seq": request["updated_seq"]
            })),
        )
        .await;
    // The replaced lead is signed in but no longer leads: a role refusal, not a sign-in one.
    assert_eq!(status, 403, "{old_ack}");

    let (status, successor_inbox) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/inbox?session=successor-session&limit=100",
            &successor,
            None,
        )
        .await;
    assert_eq!(status, 200, "{successor_inbox}");
    let transferred = successor_inbox["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["id"] == request_id)
        .unwrap();
    assert_eq!(
        transferred["targets"][0]["lead"]["session"],
        "successor-session"
    );
    assert_eq!(transferred["targets"][0]["generation"], 2);

    let (status, acknowledged) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/coordination/ack",
            &successor,
            Some(json!({
                "request_id": request_id,
                "target_work_id": work_id,
                "session": "successor-session",
                "expected_updated_seq": transferred["updated_seq"]
            })),
        )
        .await;
    assert_eq!(status, 200, "{acknowledged}");

    // Wait after a fixed cursor; a reply commits a new version and wakes the requester.
    let wait_path = format!(
        "/v1/hub/standup/inbox?session=requester-session&after={}&limit=100&wait_seconds=5",
        acknowledged["updated_seq"].as_i64().unwrap()
    );
    let waiting = hub.call(Method::GET, &wait_path, &requester, None);
    let reporting = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        hub.call(
            Method::POST,
            "/v1/hub/standup/coordination/reply",
            &successor,
            Some(json!({
                "request_id": request_id,
                "operation_id": "successor-proposes-split",
                "target_work_id": work_id,
                "session": "successor-session",
                "expected_updated_seq": acknowledged["updated_seq"],
                "kind": "propose_split",
                "note": "Keep takeover.rs here and split the caller-only path."
            })),
        )
        .await
    };
    let (waited, response) = tokio::join!(waiting, reporting);
    assert_eq!(response.0, 200, "{}", response.1);
    assert_eq!(waited.0, 200, "{}", waited.1);
    assert!(
        waited.1["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| candidate["id"] == request_id
                && candidate["responses"][0]["operation_id"] == "successor-proposes-split"),
        "{}",
        waited.1
    );

    // Capture a watermark, then prove later requests cannot drift into its pages.
    let mut before_watermark = Vec::new();
    for (key, session) in [
        ("fixed-page-one", "additional-one"),
        ("fixed-page-two", "additional-two"),
    ] {
        let row = hub
            .seed_request(
                &additional_id,
                start(key, "Need the paged path", session, &["src/takeover.rs"]),
            )
            .await;
        before_watermark.push(row["id"].as_str().unwrap().to_owned());
    }
    let (status, first_page) = hub
        .call(
            Method::GET,
            "/v1/hub/standup/inbox?session=successor-session&after=0&limit=1",
            &successor,
            None,
        )
        .await;
    assert_eq!(status, 200, "{first_page}");
    assert_eq!(first_page["complete"], false);
    let through = first_page["through"].as_i64().unwrap();

    let after_watermark = hub
        .seed_request(
            &additional_id,
            start(
                "fixed-page-later",
                "Need the later paged path",
                "additional-later",
                &["src/takeover.rs"],
            ),
        )
        .await;
    let later_id = after_watermark["id"].as_str().unwrap().to_owned();

    let mut fixed_ids = Vec::new();
    let mut page = first_page;
    loop {
        fixed_ids.extend(
            page["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|request| request["id"].as_str().unwrap().to_owned()),
        );
        if page["complete"] == true {
            break;
        }
        let path = format!(
            "/v1/hub/standup/inbox?session=successor-session&after={}&through={through}&limit=1",
            page["next_after"].as_i64().unwrap()
        );
        let (status, next) = hub.call(Method::GET, &path, &successor, None).await;
        assert_eq!(status, 200, "{next}");
        assert_eq!(next["through"], through);
        page = next;
    }
    assert!(!fixed_ids.contains(&later_id));
    assert!(before_watermark.iter().all(|id| fixed_ids.contains(id)));
    let (status, fresh) = hub
        .call(
            Method::GET,
            &format!("/v1/hub/standup/inbox?session=successor-session&after={through}&limit=100"),
            &successor,
            None,
        )
        .await;
    assert_eq!(status, 200, "{fresh}");
    assert!(
        fresh["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|request| request["id"] == later_id)
    );

    // A successful finish removes both durable ownership and the live MCP intent.
    let finishing = hub
        .mcp(
            &requester,
            "agentscm_start",
            json!({
                "task": "Finish an isolated live assignment",
                "session": "finishing-session",
                "request_key": "finish-releases-live-intent",
                "paths": ["src/finished-live.rs"]
            }),
        )
        .await;
    assert_eq!(finishing["isError"], false, "{finishing}");
    let finishing_work = &finishing["structuredContent"]["work"]["item"];
    let finishing_id = finishing_work["id"].as_str().unwrap().to_owned();
    assert!(
        hub.store
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                unix_now(),
                100
            )
            .unwrap()
            .iter()
            .any(|intent| intent.paths.contains(&"src/finished-live.rs".to_owned()))
    );
    let finished = hub
        .mcp(
            &requester,
            "agentscm_work_checkpoint",
            checkpoint(
                &finishing_id,
                "finish-and-release",
                "finishing-session",
                finishing_work["updated_seq"].as_i64().unwrap(),
                "finish",
                "The isolated assignment is complete",
            ),
        )
        .await;
    assert_eq!(finished["isError"], false, "{finished}");
    assert_eq!(finished["structuredContent"]["item"]["state"], "finished");
    assert!(
        hub.store
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                unix_now(),
                100
            )
            .unwrap()
            .iter()
            .all(|intent| !intent.paths.contains(&"src/finished-live.rs".to_owned()))
    );
    let (status, replacement) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &original,
            Some(start(
                "finished-live-replacement",
                "Claim the released live path",
                "replacement-session",
                &["src/finished-live.rs"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{replacement}");
    assert_eq!(replacement["created"], true, "{replacement}");
}

#[test]
fn postgres_finish_and_live_heartbeat_share_one_lock_order() {
    let Some(pg) = PgSchema::create() else {
        return;
    };
    // Bound any regression to a test failure instead of leaving database workers deadlocked.
    let database = pg.url.replace(
        "&application_name=",
        "%20-c%20statement_timeout%3D3000&application_name=",
    );
    let setup = store::open(&database).unwrap();
    let owner = setup
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 21,
            },
            "contributor21",
        )
        .unwrap();
    let (token, _, _) = mint_bound_agent_token(
        &*setup,
        &owner.id,
        "finish-race-agent",
        REPOSITORY,
        REPOSITORY_ID,
        3600,
        false,
    )
    .unwrap();
    let now = unix_now();
    let started = setup
        .work_start(
            &token,
            &WorkStart {
                issue_choice: None,
                work_id: None,
                source: None,
                request_key: Some("postgres-finish-race".into()),
                title: "Finish while the live session heartbeats".into(),
                description: None,
                session: "finish-race-session".into(),
                role: WorkRole::Lead,
                scope: vec!["src/finish-race.rs".into()],
                branch: Some("feat/postgres-finish-race".into()),
                worktree: Some("postgres-finish-race".into()),
                checkout_id: None,
                next_action: Some("finish after the final heartbeat".into()),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                preflight: None,
            },
            now,
        )
        .unwrap()
        .item;
    let initial_touch = setup
        .touch_session(
            &token,
            &SessionCall {
                session: Some("finish-race-session".into()),
                via: "mcp".into(),
                task: Some("Finish while the live session heartbeats".into()),
                paths: vec!["src/finish-race.rs".into()],
                deny: false,
                report: false,
            },
            now,
        )
        .unwrap();
    // The session holds its file through the Work, so its hold is the Work.
    let intent_id = initial_touch.intent.unwrap().id;
    assert_eq!(intent_id, started.id);
    drop(setup);

    // Hold the session row so the heartbeat is observably inside its transaction with the
    // repository lock. The finish must wait behind it before appending its event.
    let mut blocker_client = postgres::Client::connect(&database, NoTls).unwrap();
    let mut blocker = blocker_client.transaction().unwrap();
    blocker
        .query_one(
            "SELECT session FROM hub_sessions WHERE session = $1 FOR UPDATE",
            &[&"finish-race-session"],
        )
        .unwrap();

    let touch_store = store::open(&database).unwrap();
    let finish_store = store::open(&database).unwrap();
    let start_touch = Arc::new(Barrier::new(2));
    let touch_gate = Arc::clone(&start_touch);
    let touch_token = token.clone();
    let touch = thread::spawn(move || {
        touch_gate.wait();
        touch_store.touch_session(
            &touch_token,
            &SessionCall {
                session: Some("finish-race-session".into()),
                via: "hook:codex".into(),
                task: None,
                paths: vec!["src/finish-race.rs".into()],
                deny: false,
                report: false,
            },
            now + 1,
        )
    });
    start_touch.wait();
    thread::sleep(Duration::from_millis(100));
    assert!(
        !touch.is_finished(),
        "heartbeat did not wait on the held intent row"
    );

    let finish_token = token.clone();
    let work_id = started.id.clone();
    let finish = thread::spawn(move || {
        finish_store.work_checkpoint(
            &finish_token,
            &WorkCheckpoint {
                work_id,
                operation_id: "finish-after-heartbeat".into(),
                generation: started.generation,
                session: "finish-race-session".into(),
                expected_updated_seq: Some(started.updated_seq),
                kind: CheckpointKind::Finish,
                summary: "Final heartbeat observed; work is complete".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            now + 2,
        )
    });
    thread::sleep(Duration::from_millis(50));
    assert!(!touch.is_finished());
    assert!(!finish.is_finished());
    blocker.commit().unwrap();

    touch.join().unwrap().unwrap();
    let finished = finish.join().unwrap().unwrap();
    assert_eq!(
        finished.item.state,
        agentscm::hub::work::WorkState::Finished
    );
    assert!(
        store::open(&database)
            .unwrap()
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                now + 2,
                100
            )
            .unwrap()
            .iter()
            .all(|intent| intent.id != intent_id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hook_adopts_default_work_and_enforces_its_lifecycle() {
    let hub = Hub::start().await;
    let original = hub
        .token(23, "native-hook-original", REPOSITORY, false)
        .await;
    let successor = hub
        .token(23, "native-hook-successor", REPOSITORY, false)
        .await;
    let original_session = "11111111-2222-3333-4444-555555555555";
    let successor_session = "66666666-7777-8888-9999-000000000000";
    let hook_path = "/v1/hub/hook/codex";

    let started = hub
        .mcp(
            &original,
            "agentscm_start",
            json!({
                "task": "Exercise native hook lifecycle enforcement",
                "request_key": "native-hook-default-work",
                "paths": ["src/native-hook.rs"],
                "branch": "feat/native-hook-lifecycle",
                "next_action": "Edit through the native hook"
            }),
        )
        .await;
    assert_eq!(started["isError"], false, "{started}");
    let started_item = &started["structuredContent"]["work"]["item"];
    assert_eq!(started_item["lead_session"], "default", "{started}");
    let work_id = started_item["id"].as_str().unwrap().to_owned();

    let session_start = json!({
        "session_id": original_session,
        "transcript_path": "/work/.codex/sessions/native-hook-original.jsonl",
        "cwd": "/work/acme-widgets",
        "hook_event_name": "SessionStart",
        "model": "synthetic-model",
        "permission_mode": "default",
        "source": "startup"
    });
    let (status, startup) = hub
        .call(Method::POST, hook_path, &original, Some(session_start))
        .await;
    assert_eq!(status, 200, "{startup}");
    assert!(
        startup["hookSpecificOutput"]["additionalContext"].is_string(),
        "{startup}"
    );

    let edit = |session: &str, path: &str, call: &str| {
        json!({
            "session_id": session,
            "transcript_path": format!("/work/.codex/sessions/{call}.jsonl"),
            "cwd": "/work/acme-widgets",
            "hook_event_name": "PreToolUse",
            "model": "synthetic-model",
            "permission_mode": "default",
            "turn_id": "turn-synthetic",
            "tool_name": "apply_patch",
            "tool_use_id": call,
            "tool_input": {
                "command": format!(
                    "*** Begin Patch\n*** Update File: {path}\n@@\n-old\n+new\n*** End Patch\n"
                )
            }
        })
    };
    let denied = |answer: &Value| {
        answer["hookSpecificOutput"]["permissionDecision"] == "deny"
            && answer["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("AgentSCM: EDIT_UNLINKED: "))
    };

    // Another conversation of the token is its own session once the default Work is adopted.
    // Because `src/native-hook.rs` is already held by another Work, its first edit is allowed
    // with the one-time live-hold note (neither `EDIT_UNLINKED` nor `WORK_UNDECLARED`).
    let second_unknown_session = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let second_edit = edit(
        second_unknown_session,
        "src/native-hook.rs",
        "second-unknown-session",
    );
    let (status, noted) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(second_edit.clone()),
        )
        .await;
    assert_eq!(status, 200, "{noted}");
    let text = noted.to_string();
    assert!(
        text.contains("another session is working on src/native-hook.rs; this edit is allowed")
            && !text.contains("WORK_UNDECLARED")
            && !denied(&noted)
            && noted["hookSpecificOutput"]["permissionDecision"] != "deny",
        "{noted}"
    );
    let (status, second_repeat) = hub
        .call(Method::POST, hook_path, &original, Some(second_edit))
        .await;
    assert_eq!(status, 200, "{second_repeat}");
    assert_ne!(
        second_repeat["hookSpecificOutput"]["permissionDecision"], "deny",
        "{second_repeat}"
    );
    let intents = hub
        .store
        .live_intents(
            &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
            unix_now(),
            100,
        )
        .unwrap();
    assert!(
        intents
            .iter()
            .any(|intent| intent.session.as_deref() == Some(second_unknown_session)),
        "{intents:?}"
    );

    let (status, allowed) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(edit(
                original_session,
                "src/native-hook.rs",
                "allowed-active-edit",
            )),
        )
        .await;
    assert_eq!(status, 200, "{allowed}");
    assert!(!denied(&allowed), "{allowed}");
    assert!(
        hub.store
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                unix_now(),
                100
            )
            .unwrap()
            .iter()
            .any(|intent| intent.session.as_deref() == Some("default")
                && intent.paths.contains(&"src/native-hook.rs".to_owned()))
    );

    let (status, outside) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(edit(
                original_session,
                "src/outside-native-hook.rs",
                "rejected-outside-edit",
            )),
        )
        .await;
    assert_eq!(status, 200, "{outside}");
    assert!(denied(&outside), "{outside}");

    let session_end = json!({
        "session_id": original_session,
        "transcript_path": "/work/.codex/sessions/native-hook-original.jsonl",
        "cwd": "/work/acme-widgets",
        "hook_event_name": "SessionEnd",
        "reason": "other"
    });
    let (status, ended) = hub
        .call(Method::POST, hook_path, &original, Some(session_end))
        .await;
    assert_eq!(status, 200, "{ended}");
    assert_eq!(ended, json!({}));

    let work_path = format!("/v1/hub/standup/work/{work_id}");
    // The end may be only the gap between two turns: the Work's hold is live, so the Work stays
    // active and the session that comes back edits on.
    let (status, ended_work) = hub.call(Method::GET, &work_path, &original, None).await;
    assert_eq!(status, 200, "{ended_work}");
    assert_eq!(ended_work["state"], "active", "{ended_work}");
    assert_eq!(ended_work["lead_session"], "default", "{ended_work}");
    let (status, next_edit) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(edit(
                original_session,
                "src/native-hook.rs",
                "edit-after-session-end",
            )),
        )
        .await;
    assert_eq!(status, 200, "{next_edit}");
    assert!(!denied(&next_edit), "{next_edit}");

    let handed_over = hub
        .mcp(
            &original,
            "agentscm_work_checkpoint",
            checkpoint(
                &work_id,
                "native-hook-handover",
                "default",
                ended_work["updated_seq"].as_i64().unwrap(),
                "handover",
                "Ready for a successor",
            ),
        )
        .await;
    assert_eq!(handed_over["isError"], false, "{handed_over}");
    // Handed over, the Work is no longer its old lead's to edit.
    let (status, handed_over_edit) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(edit(
                original_session,
                "src/native-hook.rs",
                "rejected-handed-over-edit",
            )),
        )
        .await;
    assert_eq!(status, 200, "{handed_over_edit}");
    assert!(denied(&handed_over_edit), "{handed_over_edit}");

    let taken = hub
        .mcp(
            &successor,
            "agentscm_start",
            json!({
                "task": "Take over native hook lifecycle enforcement",
                "work_id": work_id,
                "takeover_generation": 1,
                "paths": ["src/native-hook.rs"],
                "branch": "feat/native-hook-lifecycle",
                "next_action": "Finish through the successor session"
            }),
        )
        .await;
    assert_eq!(taken["isError"], false, "{taken}");
    let taken_item = &taken["structuredContent"]["work"]["item"];
    assert_eq!(taken["structuredContent"]["work"]["took_over"], true);
    assert_eq!(taken_item["generation"], 2);
    assert_eq!(taken_item["lead_session"], "default");

    let (status, fenced_edit) = hub
        .call(
            Method::POST,
            hook_path,
            &original,
            Some(edit(
                original_session,
                "src/native-hook.rs",
                "rejected-fenced-edit",
            )),
        )
        .await;
    assert_eq!(status, 200, "{fenced_edit}");
    assert!(denied(&fenced_edit), "{fenced_edit}");

    let successor_start = json!({
        "session_id": successor_session,
        "transcript_path": "/work/.codex/sessions/native-hook-successor.jsonl",
        "cwd": "/work/acme-widgets",
        "hook_event_name": "SessionStart",
        "model": "synthetic-model",
        "permission_mode": "default",
        "source": "startup"
    });
    let (status, successor_started) = hub
        .call(Method::POST, hook_path, &successor, Some(successor_start))
        .await;
    assert_eq!(status, 200, "{successor_started}");

    let finished = hub
        .mcp(
            &successor,
            "agentscm_work_checkpoint",
            json!({
                "work_id": work_id,
                "operation_id": "native-hook-finish",
                "generation": 2,
                "expected_updated_seq": taken_item["updated_seq"],
                "session": "default",
                "kind": "finish",
                "summary": "Native hook lifecycle enforcement is complete"
            }),
        )
        .await;
    assert_eq!(finished["isError"], false, "{finished}");
    assert_eq!(finished["structuredContent"]["item"]["state"], "finished");

    let (status, finished_edit) = hub
        .call(
            Method::POST,
            hook_path,
            &successor,
            Some(edit(
                successor_session,
                "src/native-hook.rs",
                "rejected-finished-edit",
            )),
        )
        .await;
    assert_eq!(status, 200, "{finished_edit}");
    assert!(denied(&finished_edit), "{finished_edit}");
}

fn assert_managed_touch_transitions_are_atomic(database: &str) {
    let setup = store::open(database).unwrap();
    let owner = setup
        .upsert_user(
            &ForgeIdentity {
                provider: "github".into(),
                host: "github.com".into(),
                user_id: 31,
            },
            "contributor31",
        )
        .unwrap();
    let (original, _, _) = mint_bound_agent_token(
        &*setup,
        &owner.id,
        "managed-original",
        REPOSITORY,
        REPOSITORY_ID,
        3600,
        false,
    )
    .unwrap();
    let (successor, _, _) = mint_bound_agent_token(
        &*setup,
        &owner.id,
        "managed-successor",
        REPOSITORY,
        REPOSITORY_ID,
        3600,
        false,
    )
    .unwrap();
    let now = unix_now();

    let takeover_item = setup
        .work_start(
            &original,
            &WorkStart {
                issue_choice: None,
                work_id: None,
                source: None,
                request_key: Some("managed-takeover-race".into()),
                title: "Managed takeover race".into(),
                description: None,
                session: "managed-old-session".into(),
                role: WorkRole::Lead,
                scope: vec!["src/managed-takeover.rs".into()],
                branch: Some("feat/managed-takeover".into()),
                worktree: Some("managed-takeover".into()),
                checkout_id: None,
                next_action: Some("handover safely".into()),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                preflight: None,
            },
            now,
        )
        .unwrap()
        .item;
    let precheck = setup
        .work_scope_check_in_checkout(
            &original,
            "managed-old-session",
            &["src/managed-takeover.rs".into()],
            None,
            now,
        )
        .unwrap();
    assert!(precheck.uncovered_scope.is_empty());
    let handed_over = setup
        .work_checkpoint(
            &original,
            &WorkCheckpoint {
                work_id: takeover_item.id.clone(),
                operation_id: "prepare-managed-takeover".into(),
                generation: takeover_item.generation,
                session: "managed-old-session".into(),
                expected_updated_seq: Some(takeover_item.updated_seq),
                kind: CheckpointKind::Handover,
                summary: "Ready for the next lead".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            now + 1,
        )
        .unwrap()
        .item;
    let handover_touch = setup.touch_session(
        &original,
        &SessionCall {
            session: Some("managed-old-session".into()),
            via: "hook:codex".into(),
            task: None,
            paths: vec!["src/managed-takeover.rs".into()],
            deny: true,
            report: true,
        },
        now + 2,
    );
    assert!(matches!(
        handover_touch,
        Err(agentscm::hub::HubError::Invalid(ref message))
            if message.contains("not covered by a current unfinished assignment")
    ));
    assert!(
        setup
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                now + 2,
                100
            )
            .unwrap()
            .iter()
            // The taken-over Work is the hold now; no session intent kept the file.
            .filter(|hold| hold.id.starts_with("int_"))
            .all(|intent| !intent.paths.contains(&"src/managed-takeover.rs".to_owned()))
    );
    let resumed_takeover = setup
        .work_checkpoint(
            &original,
            &WorkCheckpoint {
                work_id: takeover_item.id.clone(),
                operation_id: "resume-managed-takeover".into(),
                generation: takeover_item.generation,
                session: "managed-old-session".into(),
                expected_updated_seq: Some(handed_over.updated_seq),
                kind: CheckpointKind::Progress,
                summary: "Resume before the atomic takeover race".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            now + 3,
        )
        .unwrap()
        .item;
    drop(setup);

    // Takeover needs the old lead's lease to have lapsed on the Hub's own clock.
    let takeover_at = now + 3 + agentscm::hub::work_lifecycle::LEASE_SECONDS + 1;
    let clock = store::open(database).unwrap();
    let mut at = now;
    while at < takeover_at {
        clock.observe_lease_clock(at).unwrap();
        at += 60;
    }
    clock.observe_lease_clock(takeover_at).unwrap();
    drop(clock);

    let barrier = Arc::new(Barrier::new(3));
    let old_store = store::open(database).unwrap();
    let old_barrier = Arc::clone(&barrier);
    let old_token = original.clone();
    let touch = thread::spawn(move || {
        old_barrier.wait();
        old_store.touch_session(
            &old_token,
            &SessionCall {
                session: Some("managed-old-session".into()),
                via: "hook:codex".into(),
                task: None,
                paths: vec!["src/managed-takeover.rs".into()],
                deny: true,
                report: true,
            },
            takeover_at,
        )
    });
    let takeover_store = store::open(database).unwrap();
    let takeover_barrier = Arc::clone(&barrier);
    let takeover_token = successor.clone();
    let takeover_id = resumed_takeover.id.clone();
    let takeover = thread::spawn(move || {
        takeover_barrier.wait();
        takeover_store.work_start(
            &takeover_token,
            &WorkStart {
                issue_choice: None,
                work_id: Some(takeover_id),
                source: None,
                request_key: None,
                title: "Managed takeover race".into(),
                description: None,
                session: "managed-new-session".into(),
                role: WorkRole::Lead,
                scope: vec!["src/managed-takeover.rs".into()],
                branch: Some("feat/managed-takeover".into()),
                worktree: Some("managed-takeover".into()),
                checkout_id: None,
                next_action: Some("handover safely".into()),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: Some(resumed_takeover.generation),
                preflight: None,
            },
            takeover_at,
        )
    });
    barrier.wait();
    // The old lead's edit never lands: before the takeover its lease has lapsed, and after it the
    // assignment is gone.
    let error = touch.join().unwrap().unwrap_err();
    assert!(
        matches!(&error, agentscm::hub::HubError::Invalid(message)
        if message.contains("not covered by a current unfinished assignment")
             )
            || matches!(&error, agentscm::hub::HubError::Rejected(rejection) if rejection.code() == agentscm::hub::error_envelope::ErrorCode::LeaseLapsed),
        "unexpected managed touch error: {error:?}"
    );
    assert!(takeover.join().unwrap().unwrap().took_over);

    let after_takeover = store::open(database).unwrap();
    assert!(
        after_takeover
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                takeover_at + 1,
                100
            )
            .unwrap()
            .iter()
            // The taken-over Work is the hold now; no session intent kept the file.
            .filter(|hold| hold.id.starts_with("int_"))
            .all(|intent| !intent.paths.contains(&"src/managed-takeover.rs".to_owned()))
    );
    let fenced = after_takeover.touch_session(
        &original,
        &SessionCall {
            session: Some("managed-old-session".into()),
            via: "hook:codex".into(),
            task: None,
            paths: vec!["src/managed-takeover.rs".into()],
            deny: true,
            report: true,
        },
        takeover_at + 1,
    );
    assert!(matches!(
        fenced,
        Err(agentscm::hub::HubError::Invalid(ref message))
            if message.contains("not covered by a current unfinished assignment")
    ));
    let fenced_scope = after_takeover
        .work_scope_check_in_checkout(
            &original,
            "managed-old-session",
            &["src/managed-takeover.rs".into()],
            None,
            takeover_at + 1,
        )
        .unwrap();
    assert!(fenced_scope.item.is_some());
    assert_eq!(
        fenced_scope.uncovered_scope,
        vec!["src/managed-takeover.rs"]
    );

    let finish_item = after_takeover
        .work_start(
            &original,
            &WorkStart {
                issue_choice: None,
                work_id: None,
                source: None,
                request_key: Some("managed-finish-race".into()),
                title: "Managed finish race".into(),
                description: None,
                session: "managed-finish-session".into(),
                role: WorkRole::Lead,
                scope: vec!["src/managed-finish.rs".into()],
                branch: Some("feat/managed-finish".into()),
                worktree: Some("managed-finish".into()),
                checkout_id: None,
                next_action: Some("finish safely".into()),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                takeover_generation: None,
                preflight: None,
            },
            takeover_at + 2,
        )
        .unwrap()
        .item;
    let finish_precheck = after_takeover
        .work_scope_check_in_checkout(
            &original,
            "managed-finish-session",
            &["src/managed-finish.rs".into()],
            None,
            takeover_at + 2,
        )
        .unwrap();
    assert!(finish_precheck.uncovered_scope.is_empty());
    let outside = after_takeover.touch_session(
        &original,
        &SessionCall {
            session: Some("managed-finish-session".into()),
            via: "hook:codex".into(),
            task: None,
            paths: vec!["src/not-declared.rs".into()],
            deny: true,
            report: true,
        },
        takeover_at + 2,
    );
    assert!(matches!(outside, Err(agentscm::hub::HubError::Invalid(_))));
    let paused = after_takeover
        .work_checkpoint(
            &original,
            &WorkCheckpoint {
                work_id: finish_item.id.clone(),
                operation_id: "pause-managed-finish".into(),
                generation: finish_item.generation,
                session: "managed-finish-session".into(),
                expected_updated_seq: Some(finish_item.updated_seq),
                kind: CheckpointKind::Pause,
                summary: "Pause before resuming the finish race".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            takeover_at + 3,
        )
        .unwrap()
        .item;
    let paused_touch = after_takeover.touch_session(
        &original,
        &SessionCall {
            session: Some("managed-finish-session".into()),
            via: "hook:codex".into(),
            task: None,
            paths: vec!["src/managed-finish.rs".into()],
            deny: true,
            report: true,
        },
        takeover_at + 4,
    );
    assert!(matches!(
        paused_touch,
        Err(agentscm::hub::HubError::Invalid(ref message))
            if message.contains("not covered by a current unfinished assignment")
    ));
    assert!(
        after_takeover
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                takeover_at + 4,
                100
            )
            .unwrap()
            .iter()
            .all(|intent| !intent.paths.contains(&"src/managed-finish.rs".to_owned()))
    );
    let resumed_finish = after_takeover
        .work_checkpoint(
            &original,
            &WorkCheckpoint {
                work_id: finish_item.id.clone(),
                operation_id: "resume-managed-finish".into(),
                generation: finish_item.generation,
                session: "managed-finish-session".into(),
                expected_updated_seq: Some(paused.updated_seq),
                kind: CheckpointKind::Progress,
                summary: "Resume before the atomic finish race".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            takeover_at + 5,
        )
        .unwrap()
        .item;
    drop(after_takeover);

    let barrier = Arc::new(Barrier::new(3));
    let touch_store = store::open(database).unwrap();
    let touch_barrier = Arc::clone(&barrier);
    let touch_token = original.clone();
    let touch = thread::spawn(move || {
        touch_barrier.wait();
        touch_store.touch_session(
            &touch_token,
            &SessionCall {
                session: Some("managed-finish-session".into()),
                via: "hook:codex".into(),
                task: None,
                paths: vec!["src/managed-finish.rs".into()],
                deny: true,
                report: true,
            },
            takeover_at + 6,
        )
    });
    let finish_store = store::open(database).unwrap();
    let finish_barrier = Arc::clone(&barrier);
    let finish_token = original.clone();
    let finish = thread::spawn(move || {
        finish_barrier.wait();
        finish_store.work_checkpoint(
            &finish_token,
            &WorkCheckpoint {
                work_id: resumed_finish.id,
                operation_id: "finish-managed-race".into(),
                generation: resumed_finish.generation,
                session: "managed-finish-session".into(),
                expected_updated_seq: Some(resumed_finish.updated_seq),
                kind: CheckpointKind::Finish,
                summary: "Managed work finished".into(),
                next_action: None,
                scope: None,
                branch: None,
                branches: None,
                worktree: None,
                checkout_id: None,
                resolve_blocker: false,
                source_refs: Vec::new(),
                depends_on: Vec::new(),
                related_work: Vec::new(),
                finished_paths: None,
            },
            takeover_at + 6,
        )
    });
    barrier.wait();
    let touched = touch.join().unwrap();
    if let Err(error) = &touched {
        assert!(
            matches!(error, agentscm::hub::HubError::Invalid(message)
                if message.contains("not covered by a current unfinished assignment")),
            "unexpected managed touch error: {error:?}"
        );
    }
    assert_eq!(
        finish.join().unwrap().unwrap().item.state,
        agentscm::hub::work::WorkState::Finished
    );

    let finished_store = store::open(database).unwrap();
    assert!(
        finished_store
            .live_intents(
                &crate::repository_scope::github(REPOSITORY, Some(REPOSITORY_ID)),
                takeover_at + 7,
                100
            )
            .unwrap()
            .iter()
            .all(|intent| !intent.paths.contains(&"src/managed-finish.rs".to_owned()))
    );
    let finished_touch = finished_store.touch_session(
        &original,
        &SessionCall {
            session: Some("managed-finish-session".into()),
            via: "hook:codex".into(),
            task: None,
            paths: vec!["src/managed-finish.rs".into()],
            deny: true,
            report: true,
        },
        takeover_at + 7,
    );
    assert!(matches!(
        finished_touch,
        Err(agentscm::hub::HubError::Invalid(ref message))
            if message.contains("not covered by a current unfinished assignment")
    ));
    let finished_scope = finished_store
        .work_scope_check_in_checkout(
            &original,
            "managed-finish-session",
            &["src/managed-finish.rs".into()],
            None,
            takeover_at + 7,
        )
        .unwrap();
    assert!(finished_scope.item.is_some());
    assert_eq!(
        finished_scope.uncovered_scope,
        vec!["src/managed-finish.rs"]
    );
}

#[test]
fn sqlite_managed_touches_are_atomic_with_takeover_and_finish() {
    let directory = TempDir::new().unwrap();
    let database = format!(
        "sqlite://{}",
        directory.path().join("managed-touch.sqlite").display()
    );
    assert_managed_touch_transitions_are_atomic(&database);
}

#[test]
fn postgres_managed_touches_are_atomic_with_takeover_and_finish() {
    let Some(pg) = PgSchema::create() else {
        return;
    };
    let database = pg.url.replace(
        "&application_name=",
        "%20-c%20statement_timeout%3D3000&application_name=",
    );
    assert_managed_touch_transitions_are_atomic(&database);
}

/// A Claude Code edit of `path` in the synthetic checkout; `subagent` adds the fields Claude Code
/// sends when the edit comes from a subagent, which keeps its parent's `session_id`.
fn claude_edit(session: &str, path: &str, subagent: Option<&str>) -> Value {
    let mut edit = json!({
        "session_id": session,
        "cwd": "/work/acme-widgets",
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": {
            "file_path": format!("/work/acme-widgets/{path}"),
            "old_string": "old",
            "new_string": "new"
        }
    });
    if let Some(agent) = subagent {
        edit["agent_id"] = json!(agent);
        edit["agent_type"] = json!("general-purpose");
    }
    edit
}

fn refusal(answer: &Value) -> Option<&str> {
    (answer["hookSpecificOutput"]["permissionDecision"] == "deny")
        .then(|| answer["hookSpecificOutput"]["permissionDecisionReason"].as_str())
        .flatten()
}

/// The issue #343 path: a fresh session gets the rules and its ID at start, a start that follows
/// them links its edits, and each refusal names the call that fixes it, which then works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn following_the_start_context_and_each_refusal_links_the_edits() {
    let hub = Hub::start().await;
    let token = hub.token(41, "rules-agent", REPOSITORY, false).await;
    let hook = "/v1/hub/hook/claude";
    let session = "11111111-aaaa-4bbb-8ccc-000000000343";

    let (status, started) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(json!({"session_id": session, "cwd": "/work/acme-widgets",
                "hook_event_name": "SessionStart", "source": "startup"})),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let context = started["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains(&format!("\"{session}\"")), "{context}");
    assert!(
        context.contains("as `session` to agentscm_start"),
        "{context}"
    );
    // The rules come once, in the MCP server's instructions below.
    assert!(!context.contains("Required AgentSCM rules"), "{context}");
    let (status, initialized) = hub
        .call(
            Method::POST,
            "/mcp",
            &token,
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})),
        )
        .await;
    assert_eq!(status, 200, "{initialized}");
    assert!(agentscm::hub::agent_rules::carries_all(
        initialized["result"]["instructions"].as_str().unwrap()
    ));

    let begun = hub
        .mcp(
            &token,
            "agentscm_start",
            json!({"task": "Link edits to this session", "request_key": "rules-343",
                "paths": ["src/linked.rs"], "session": session}),
        )
        .await;
    assert_eq!(begun["isError"], false, "{begun}");
    assert_eq!(
        begun["structuredContent"]["claim_acquired"], true,
        "{begun}"
    );
    assert!(
        begun["structuredContent"]["session_warning"].is_null(),
        "{begun}"
    );
    let item = &begun["structuredContent"]["work"]["item"];
    let work_id = item["id"].as_str().unwrap().to_owned();
    assert_eq!(item["lead_session"], session, "{begun}");

    let (_, linked) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(session, "src/linked.rs", None)),
        )
        .await;
    assert!(refusal(&linked).is_none(), "{linked}");
    // A subagent's edit carries its parent's session, so it is checked under the parent's Work.
    let (_, delegated) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(session, "src/linked.rs", Some("agent-343"))),
        )
        .await;
    assert!(refusal(&delegated).is_none(), "{delegated}");

    // Outside the scope: the refusal names this session and the checkpoint that adds the path.
    let outside = claude_edit(session, "src/outside.rs", None);
    let (_, refused) = hub
        .call(Method::POST, hook, &token, Some(outside.clone()))
        .await;
    let reason = refusal(&refused).unwrap_or_else(|| panic!("{refused}"));
    let seq = item["updated_seq"].as_i64().unwrap();
    for part in [
        "AgentSCM: EDIT_UNLINKED: ".to_owned(),
        format!(
            "agentscm_work_checkpoint with work_id {work_id}, session \"{session}\", generation 1, expected_updated_seq {seq}"
        ),
        "[\"src/outside.rs\"]".to_owned(),
        "another tool".to_owned(),
    ] {
        assert!(reason.contains(&part), "{part}: {reason}");
    }
    // A repeat meets the same refusal; only the named call changes it.
    let (_, repeated) = hub
        .call(Method::POST, hook, &token, Some(outside.clone()))
        .await;
    assert_eq!(refusal(&repeated), Some(reason), "{repeated}");
    // A subagent is told to leave the edit to its parent instead of starting Work of its own.
    let (_, child) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(session, "src/outside.rs", Some("agent-343"))),
        )
        .await;
    let child = refusal(&child).unwrap_or_else(|| panic!("{child}"));
    assert!(child.contains("You are a subagent"), "{child}");
    assert!(
        child.contains(&format!("parent's session \"{session}\"")),
        "{child}"
    );
    assert!(!child.contains("agentscm_work_checkpoint with"), "{child}");

    let widened = hub
        .mcp(
            &token,
            "agentscm_work_checkpoint",
            json!({"work_id": work_id, "operation_id": "widen-343", "generation": 1,
                "expected_updated_seq": seq, "session": session, "kind": "progress",
                "summary": "Add the outside file", "scope": ["src/linked.rs", "src/outside.rs"]}),
        )
        .await;
    assert_eq!(widened["isError"], false, "{widened}");
    let (_, allowed) = hub.call(Method::POST, hook, &token, Some(outside)).await;
    assert!(refusal(&allowed).is_none(), "{allowed}");

    // Paused Work: the refusal names the generation-checked start that resumes it.
    let seq = widened["structuredContent"]["item"]["updated_seq"]
        .as_i64()
        .unwrap_or_else(|| panic!("{widened}"));
    let paused = hub
        .mcp(
            &token,
            "agentscm_work_checkpoint",
            json!({"work_id": work_id, "operation_id": "pause-343", "generation": 1,
                "expected_updated_seq": seq, "session": session, "kind": "pause",
                "summary": "Pause for a moment"}),
        )
        .await;
    assert_eq!(paused["isError"], false, "{paused}");
    let (_, refused) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(session, "src/linked.rs", None)),
        )
        .await;
    let reason = refusal(&refused).unwrap_or_else(|| panic!("{refused}"));
    let resume = format!(
        "agentscm_start with work_id {work_id}, session \"{session}\" and takeover_generation 1"
    );
    assert!(reason.contains(&resume), "{reason}");
    let resumed = hub
        .mcp(
            &token,
            "agentscm_start",
            json!({"task": "Link edits to this session", "work_id": work_id,
                "paths": ["src/linked.rs", "src/outside.rs"], "session": session,
                "takeover_generation": 1}),
        )
        .await;
    assert_eq!(resumed["isError"], false, "{resumed}");
    let (_, allowed) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(session, "src/linked.rs", None)),
        )
        .await;
    assert!(refusal(&allowed).is_none(), "{allowed}");
}

/// An unnamed start whose `default` session is already bound to another conversation's hooks
/// warns instead of reporting readiness, and the start it names links the claim to the caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unnamed_start_bound_elsewhere_warns_and_its_fix_links_the_claim() {
    let hub = Hub::start().await;
    let token = hub.token(42, "unnamed-agent", REPOSITORY, false).await;
    let hook = "/v1/hub/hook/claude";
    let earlier = "22222222-aaaa-4bbb-8ccc-000000000343";
    let current = "33333333-aaaa-4bbb-8ccc-000000000343";
    let unnamed = json!({"task": "Unnamed start", "request_key": "unnamed-343",
        "paths": ["src/unnamed.rs"]});
    let first = hub.mcp(&token, "agentscm_start", unnamed.clone()).await;
    assert_eq!(first["isError"], false, "{first}");
    // Without hook evidence nothing is bound yet, so nothing is reported.
    assert!(
        first["structuredContent"]["session_warning"].is_null(),
        "{first}"
    );
    let work_id = first["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The first native session after the start adopts `default`.
    let session_start = |session: &str| {
        json!({"session_id": session, "cwd": "/work/acme-widgets",
            "hook_event_name": "SessionStart", "source": "startup"})
    };
    let (status, _) = hub
        .call(Method::POST, hook, &token, Some(session_start(earlier)))
        .await;
    assert_eq!(status, 200);

    let again = hub.mcp(&token, "agentscm_start", unnamed).await;
    assert_eq!(again["isError"], false, "{again}");
    let structured = &again["structuredContent"];
    assert_eq!(structured["ready_for_work"], false, "{again}");
    let warning = structured["session_warning"].as_str().unwrap();
    assert!(
        warning.contains(&format!("agentscm_start again with work_id {work_id}")),
        "{warning}"
    );
    let text = again["content"][0]["text"].as_str().unwrap();
    assert!(
        !text.contains("Edits are checked automatically by hooks"),
        "{text}"
    );

    // Another conversation of the same token starts cleanly as its own session.
    let (status, started) = hub
        .call(Method::POST, hook, &token, Some(session_start(current)))
        .await;
    assert_eq!(status, 200, "{started}");
    let context = started["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains(&format!("\"{current}\"")), "{context}");
    assert!(!context.contains("coordination unknown ("), "{context}");

    // Following the warning moves the claim to this conversation, whose edits then link to it.
    let linked = hub
        .mcp(
            &token,
            "agentscm_start",
            json!({"task": "Unnamed start", "work_id": work_id,
                "paths": ["src/unnamed.rs"], "session": current}),
        )
        .await;
    assert_eq!(linked["isError"], false, "{linked}");
    let work = &linked["structuredContent"]["work"];
    assert_eq!(work["took_over"], true, "{linked}");
    assert_eq!(work["item"]["lead_session"], current, "{linked}");
    let (_, allowed) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(current, "src/unnamed.rs", None)),
        )
        .await;
    assert!(refusal(&allowed).is_none(), "{allowed}");
    let (_, outside) = hub
        .call(
            Method::POST,
            hook,
            &token,
            Some(claude_edit(current, "src/other.rs", None)),
        )
        .await;
    assert!(
        refusal(&outside).is_some_and(|reason| reason.starts_with("AgentSCM: EDIT_UNLINKED: ")),
        "{outside}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordination_http_reply_distinguishes_role_denial_from_bad_credentials() {
    let hub = Hub::start().await;
    let holder = hub.token(901, "holder", REPOSITORY, false).await;
    let (requester_id, requester) = hub.token_with_id(902, "requester", REPOSITORY, false).await;
    let (_, held) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &holder,
            Some(start(
                "role-holder",
                "Hold shared path",
                "holder",
                &["src/shared.rs"],
            )),
        )
        .await;
    let work_id = &held["item"]["id"];
    assert!(work_id.is_string(), "{held}");
    let request = hub
        .seed_request(
            &requester_id,
            start(
                "role-requester",
                "Request shared path",
                "requester",
                &["src/shared.rs"],
            ),
        )
        .await;
    assert!(request["id"].is_string(), "{request}");
    let mut reply = json!({"request_id":request["id"], "target_work_id":work_id,
        "expected_updated_seq":request["updated_seq"], "operation_id":"role-reply",
        "session":"requester", "kind":"propose_split", "note":"Split shared work"});
    let path = "/v1/hub/standup/coordination/reply";
    let (status, denied) = hub
        .call(Method::POST, path, &requester, Some(reply.clone()))
        .await;
    assert_eq!(status, 403, "{denied}");
    assert_eq!(denied["error"], "forbidden", "{denied}");
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .contains("current affected Work lead")
    );
    assert!(!denied.to_string().contains("hub login"));
    let (status, invalid) = hub
        .call(
            Method::POST,
            path,
            "invalid-synthetic-token",
            Some(reply.clone()),
        )
        .await;
    assert_eq!(status, 401, "{invalid}");
    assert_eq!(invalid["error"], "unauthorized", "{invalid}");
    reply["session"] = json!("holder");
    let (status, allowed) = hub.call(Method::POST, path, &holder, Some(reply)).await;
    assert_eq!(status, 200, "{allowed}");
    for (token, session) in [(&holder, "holder"), (&requester, "requester")] {
        let (status, inbox) = hub
            .call(
                Method::GET,
                &format!("/v1/hub/standup/inbox?session={session}"),
                token,
                None,
            )
            .await;
        assert_eq!(status, 200, "{inbox}");
        assert!(
            inbox["requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == request["id"]
                    && row["responses"][0]["operation_id"] == "role-reply"),
            "{inbox}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordination_mcp_reply_distinguishes_role_denial_from_bad_credentials() {
    let hub = Hub::start().await;
    let holder = hub.token(901, "holder", REPOSITORY, false).await;
    let (requester_id, requester) = hub.token_with_id(902, "requester", REPOSITORY, false).await;
    let (_, held) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &holder,
            Some(start(
                "role-holder",
                "Hold shared path",
                "holder",
                &["src/shared.rs"],
            )),
        )
        .await;
    let work_id = &held["item"]["id"];
    assert!(work_id.is_string(), "{held}");
    let request = hub
        .seed_request(
            &requester_id,
            start(
                "role-requester",
                "Request shared path",
                "requester",
                &["src/shared.rs"],
            ),
        )
        .await;
    assert!(request["id"].is_string(), "{request}");
    let mut reply = json!({"request_id":request["id"], "target_work_id":work_id,
        "expected_updated_seq":request["updated_seq"], "operation_id":"role-reply",
        "session":"requester", "kind":"propose_split", "note":"Split shared work"});
    let denied = hub
        .mcp(&requester, "agentscm_coordination_reply", reply.clone())
        .await;
    assert_eq!(denied["isError"], true, "{denied}");
    let error = &denied["structuredContent"]["error"];
    assert_eq!(error["code"], "forbidden", "{denied}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("current affected Work lead")
    );
    assert_eq!(error["recovery"]["action"], "ask_owner");
    assert!(!denied.to_string().contains("hub login"));
    let (status, invalid) = hub
        .call(
            Method::POST,
            "/mcp",
            "invalid-synthetic-token",
            Some(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"agentscm_coordination_reply","arguments":reply}}),
            ),
        )
        .await;
    assert_eq!(status, 401, "{invalid}");
    reply["session"] = json!("holder");
    let allowed = hub.mcp(&holder, "agentscm_coordination_reply", reply).await;
    assert_eq!(allowed["isError"], false, "{allowed}");
    for (token, session) in [(&holder, "holder"), (&requester, "requester")] {
        let read = hub
            .mcp(
                token,
                "agentscm_coordination_inbox",
                json!({"session":session}),
            )
            .await;
        assert_eq!(read["isError"], false, "{read}");
        let inbox = &read["structuredContent"];
        assert!(
            inbox["requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == request["id"]
                    && row["responses"][0]["operation_id"] == "role-reply"),
            "{inbox}"
        );
    }
}

/// Issue #619: once the holder stops, by `agentscm_done` with either outcome, its files are
/// released for other sessions (and any open coordination request flips to `released`). A hook's
/// end with no done, between two turns, keeps the live hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_holder_frees_its_files_for_a_waiter() {
    for ending in ["complete", "pause", "session end"] {
        let hub = Hub::start().await;
        let holder = hub.token(61, "holder", REPOSITORY, false).await;
        let (waiter_id, waiter) = hub.token_with_id(62, "waiter", REPOSITORY, false).await;
        let hook = "/v1/hub/hook/claude";
        let (a, b) = (
            "11111111-aaaa-4bbb-8ccc-000000000619",
            "22222222-aaaa-4bbb-8ccc-000000000619",
        );
        let event = |session: &str, name: &str| json!({"session_id": session, "cwd": "/work/acme-widgets", "hook_event_name": name});
        hub.call(Method::POST, hook, &holder, Some(event(a, "SessionStart")))
            .await;
        let begun = hub
            .mcp(
                &holder,
                "agentscm_start",
                json!({"task": "Add discount", "paths": ["cart.py"], "session": a}),
            )
            .await;
        assert_eq!(
            begun["structuredContent"]["claim_acquired"], true,
            "{begun}"
        );
        // Seed a coordination request from the waiter while the file is held.
        hub.call(Method::POST, hook, &waiter, Some(event(b, "SessionStart")))
            .await;
        let seeded = hub
            .seed_request(&waiter_id, start("add-tax", "Add tax", b, &["cart.py"]))
            .await;
        if ending != "session end" {
            let done = hub
                .mcp(
                    &holder,
                    "agentscm_done",
                    json!({"session": a, "outcome": ending, "summary": "done"}),
                )
                .await;
            assert_eq!(done["isError"], false, "{done}");
        }
        hub.call(Method::POST, hook, &holder, Some(event(a, "SessionEnd")))
            .await;
        let inbox = hub
            .mcp(
                &waiter,
                "agentscm_coordination_inbox",
                json!({"session": b}),
            )
            .await;
        let free = ending != "session end";
        // The waiter's request reads released once the holder stops, and the release is
        // recorded on it.
        let request = &inbox["structuredContent"]["requests"][0];
        let told = if free { "released" } else { "held" };
        assert_eq!(request["requested_paths"], told, "{ending}: {inbox}");
        let asked_seq = &seeded["updated_seq"];
        assert_eq!(
            request["updated_seq"].as_i64() > asked_seq.as_i64(),
            free,
            "{ending}: {inbox}"
        );

        let started = hub
            .mcp(
                &waiter,
                "agentscm_start",
                json!({"task": "Add tax", "paths": ["cart.py"], "session": b, "detail": "full"}),
            )
            .await;
        let (_, edit) = hub
            .call(
                Method::POST,
                hook,
                &waiter,
                Some(claude_edit(b, "cart.py", None)),
            )
            .await;
        assert_eq!(
            started["structuredContent"]["claim_acquired"], true,
            "{ending}: {started}"
        );
        let overlaps_empty = started["structuredContent"]["work"]["overlaps"]
            .as_array()
            .is_none_or(|rows| rows.is_empty());
        assert_eq!(overlaps_empty, free, "{ending}: {started}");
        let has_overlap_advice = started["structuredContent"]["coordination"]
            .as_str()
            .is_some_and(|text| text.contains("Add discount"));
        assert_eq!(!has_overlap_advice, free, "{ending}: {started}");
        assert_eq!(refusal(&edit), None, "{ending}: {edit}");
    }
}

/// Issue #637 (A4): a waiter's pending overlap request notifies the holder without blocking the
/// holder's own edits, and multi-holder overlaps are ordered by Hub event order (`created_seq`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiters_pending_request_never_blocks_the_holders_edits() {
    let hub = Hub::start().await;
    let first = hub.token(71, "holder-one", REPOSITORY, false).await;
    let second = hub.token(72, "holder-two", REPOSITORY, false).await;
    let (waiter_id, waiter) = hub.token_with_id(73, "waiter", REPOSITORY, false).await;
    let hook = "/v1/hub/hook/claude";
    let (s1, s2, sw) = (
        "11111111-aaaa-4bbb-8ccc-000000000637",
        "22222222-aaaa-4bbb-8ccc-000000000637",
        "33333333-aaaa-4bbb-8ccc-000000000637",
    );

    let first_start = hub
        .mcp(
            &first,
            "agentscm_start",
            json!({"task": "First hold", "paths": ["src/a.rs"], "session": s1}),
        )
        .await;
    assert_eq!(first_start["structuredContent"]["claim_acquired"], true);
    let first_id = first_start["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let second_start = hub
        .mcp(
            &second,
            "agentscm_start",
            json!({"task": "Second hold", "paths": ["src/b.rs"], "session": s2}),
        )
        .await;
    assert_eq!(second_start["structuredContent"]["claim_acquired"], true);
    let second_id = second_start["structuredContent"]["work"]["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let seeded = hub
        .seed_request(
            &waiter_id,
            start(
                "waiter-req",
                "Waiter request",
                "waiter-req",
                &["src/a.rs", "src/b.rs"],
            ),
        )
        .await;
    let request_id = seeded["id"].as_str().unwrap().to_owned();

    // Waiter overlaps both; earliest hold by Hub event order (`first_id`) leads the overlaps list.
    let asked = hub
        .mcp(
            &waiter,
            "agentscm_start",
            json!({
                "task": "Waiter task",
                "paths": ["src/a.rs", "src/b.rs"],
                "session": sw,
                "detail": "full"
            }),
        )
        .await;
    assert_eq!(
        asked["structuredContent"]["claim_acquired"], true,
        "{asked}"
    );
    let overlaps = asked["structuredContent"]["work"]["overlaps"]
        .as_array()
        .unwrap();
    assert_eq!(overlaps.len(), 2, "{asked}");
    assert_eq!(overlaps[0]["item"]["id"], first_id, "{asked}");
    assert_eq!(overlaps[1]["item"]["id"], second_id, "{asked}");

    // First holder edits freely while waiter's request is pending; note arrives once per version.
    let (status, first_edit) = hub
        .call(
            Method::POST,
            hook,
            &first,
            Some(claude_edit(s1, "src/a.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{first_edit}");
    assert_eq!(refusal(&first_edit), None, "{first_edit}");
    assert!(
        first_edit.to_string().contains(&request_id),
        "first edit should carry the non-blocking coordination note: {first_edit}"
    );

    let (status, repeat_edit) = hub
        .call(
            Method::POST,
            hook,
            &first,
            Some(claude_edit(s1, "src/a.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{repeat_edit}");
    assert_eq!(refusal(&repeat_edit), None, "{repeat_edit}");
    assert!(
        !repeat_edit.to_string().contains(&request_id),
        "unchanged request version should not repeat on every edit: {repeat_edit}"
    );
}

/// Issue #637 (A14) + #782: when `agentscm_start` overlaps another Work (live exact file, live
/// folder `src/**`, or paused `retained`), start admits the session with an advisory overlap note
/// and the session's first edit carries a one-time live-hold note naming the holder rather than
/// `WORK_UNDECLARED` / `agentscm_start`, and a repeat passes silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiters_edit_refusal_names_the_holder_not_work_undeclared() {
    for mode in ["live-file", "live-folder", "paused-retained"] {
        let hub = Hub::start().await;
        let holder = hub.token(81, "holder", REPOSITORY, false).await;
        let waiter = hub.token(82, "waiter", REPOSITORY, false).await;
        let hook = "/v1/hub/hook/claude";
        let (sh, sw) = (
            "11111111-aaaa-4bbb-8ccc-000000000638",
            "22222222-aaaa-4bbb-8ccc-000000000638",
        );

        let scope = if mode == "live-folder" {
            json!(["src/**"])
        } else {
            json!(["src/target.rs"])
        };
        let begun = hub
            .mcp(
                &holder,
                "agentscm_start",
                json!({"task": "Holder task", "paths": scope, "session": sh}),
            )
            .await;
        assert_eq!(
            begun["structuredContent"]["claim_acquired"], true,
            "{mode}: {begun}"
        );
        let work_id = begun["structuredContent"]["work"]["item"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let seq = begun["structuredContent"]["work"]["item"]["updated_seq"]
            .as_i64()
            .unwrap();

        if mode == "paused-retained" {
            let retained = hub
                .mcp(
                    &holder,
                    "agentscm_work_transition",
                    json!({
                        "work_id": work_id,
                        "operation_id": "retain-1",
                        "generation": 1,
                        "expected_updated_seq": seq,
                        "session": sh,
                        "transition": "retain",
                        "reason": "keeping scope while paused"
                    }),
                )
                .await;
            assert_eq!(retained["isError"], false, "{retained}");
            let paused = hub
                .mcp(
                    &holder,
                    "agentscm_done",
                    json!({"session": sh, "outcome": "pause", "summary": "pausing with retain"}),
                )
                .await;
            assert_eq!(paused["isError"], false, "{paused}");
        }

        // Waiter starts Work on `src/target.rs`; overlap is advisory and names the holder.
        let asked = hub
            .mcp(
                &waiter,
                "agentscm_start",
                json!({"task": "Waiter task", "paths": ["src/target.rs"], "session": sw}),
            )
            .await;
        assert_eq!(asked["isError"], false, "{mode}: {asked}");
        assert_eq!(
            asked["structuredContent"]["claim_acquired"], true,
            "{mode}: {asked}"
        );
        let advice = asked["structuredContent"]["coordination"]
            .as_str()
            .unwrap_or_else(|| panic!("{mode}: expected advisory overlap note, got {asked}"));
        assert!(
            advice.contains("src/target.rs") && advice.contains("Holder task"),
            "{mode}: advisory note must name file and holder task: {advice}"
        );

        // Waiter's edit is allowed (never `WORK_UNDECLARED`, never refused) and does not repeat
        // the overlap warning that `agentscm_start` already delivered for `src/target.rs`.
        let (status, first_edit) = hub
            .call(
                Method::POST,
                hook,
                &waiter,
                Some(claude_edit(sw, "src/target.rs", None)),
            )
            .await;
        assert_eq!(status, 200, "{mode}: {first_edit}");
        assert_eq!(refusal(&first_edit), None, "{mode}: {first_edit}");
        assert!(
            !first_edit.to_string().contains("WORK_UNDECLARED")
                && !first_edit.to_string().contains("agentscm_start"),
            "{mode}: edit must not send waiter back to agentscm_start: {first_edit}"
        );
        let _ = work_id;

        // Repeating the edit stays silent (no refusal, no WORK_UNDECLARED).
        let (status, repeat_edit) = hub
            .call(
                Method::POST,
                hook,
                &waiter,
                Some(claude_edit(sw, "src/target.rs", None)),
            )
            .await;
        assert_eq!(status, 200, "{mode}: {repeat_edit}");
        assert_eq!(refusal(&repeat_edit), None, "{mode}: {repeat_edit}");
        assert!(
            !repeat_edit
                .to_string()
                .contains("another session is working on src/target.rs"),
            "{mode}: {repeat_edit}"
        );
    }
}

/// Issue #637 (A2): a session with hooks but no MCP connection is never refused with
/// `WORK_UNDECLARED` (on an unheld file it passes cleanly; on a held file it still gets the
/// holder's warn-once refusal). An MCP-connected session with no Work still gets `WORK_UNDECLARED`
/// once on an unheld file and passes on repeat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hook_only_sessions_are_never_refused_for_undeclared_work() {
    let hub = Hub::start().await;
    let hook_only = hub.token(91, "hook-only", REPOSITORY, false).await;
    let holder = hub.token(92, "holder", REPOSITORY, false).await;
    let mcp_agent = hub.token(93, "mcp-agent", REPOSITORY, false).await;
    let hook = "/v1/hub/hook/claude";
    let (s_hook, s_holder, s_mcp) = (
        "11111111-aaaa-4bbb-8ccc-000000000639",
        "22222222-aaaa-4bbb-8ccc-000000000639",
        "33333333-aaaa-4bbb-8ccc-000000000639",
    );

    // 1. Hook-only session edits an unheld file -> allowed with no `WORK_UNDECLARED`.
    let (status, allowed) = hub
        .call(
            Method::POST,
            hook,
            &hook_only,
            Some(claude_edit(s_hook, "src/unheld.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{allowed}");
    assert_eq!(refusal(&allowed), None, "{allowed}");
    assert!(
        !allowed.to_string().contains("WORK_UNDECLARED"),
        "{allowed}"
    );

    // 2. Hook-only session edits a file held by another agent -> gets holder refusal (not
    //    `WORK_UNDECLARED`), and repeat passes.
    let begun = hub
        .mcp(
            &holder,
            "agentscm_start",
            json!({"task": "Holder work", "paths": ["src/held.rs"], "session": s_holder}),
        )
        .await;
    assert_eq!(
        begun["structuredContent"]["claim_acquired"], true,
        "{begun}"
    );

    let (status, held_reply) = hub
        .call(
            Method::POST,
            hook,
            &hook_only,
            Some(claude_edit(s_hook, "src/held.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{held_reply}");
    assert_eq!(refusal(&held_reply), None, "{held_reply}");
    let context = held_reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("held file should carry one-time live-hold note");
    assert!(
        !context.contains("WORK_UNDECLARED")
            && context.contains("another session is working on src/held.rs; this edit is allowed"),
        "{context}"
    );
    let (status, held_repeat) = hub
        .call(
            Method::POST,
            hook,
            &hook_only,
            Some(claude_edit(s_hook, "src/held.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{held_repeat}");
    assert_eq!(refusal(&held_repeat), None, "{held_repeat}");
    assert_eq!(held_repeat, json!({}));

    // 3. MCP-connected session (initialized, no Work declared) edits an unheld file -> gets
    //    `WORK_UNDECLARED` once, and repeat passes.
    let (status, init) = hub
        .call(
            Method::POST,
            "/mcp",
            &mcp_agent,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1.0"}}
            })),
        )
        .await;
    assert_eq!(status, 200, "{init}");

    let (status, undeclared) = hub
        .call(
            Method::POST,
            hook,
            &mcp_agent,
            Some(claude_edit(s_mcp, "src/mcp_unheld.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{undeclared}");
    let reason =
        refusal(&undeclared).expect("MCP-connected undeclared edit should be refused once");
    assert!(
        reason.contains("WORK_UNDECLARED") && reason.contains("agentscm_start"),
        "{reason}"
    );
    let (status, mcp_repeat) = hub
        .call(
            Method::POST,
            hook,
            &mcp_agent,
            Some(claude_edit(s_mcp, "src/mcp_unheld.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{mcp_repeat}");
    assert_eq!(refusal(&mcp_repeat), None, "{mcp_repeat}");
}

async fn advisory_782_end_to_end_scenario(hub: Hub) {
    let alice = hub.token(7821, "alice-agent", REPOSITORY, false).await;
    let bob = hub.token(7822, "bob-agent", REPOSITORY, false).await;
    let carol = hub.token(7823, "carol-agent", REPOSITORY, false).await;
    let dave = hub.token(7824, "dave-agent", REPOSITORY, false).await;
    let hook = "/v1/hub/hook/claude";
    let (sa, sb, sc) = (
        "11111111-aaaa-4bbb-8ccc-000000000782",
        "22222222-aaaa-4bbb-8ccc-000000000782",
        "33333333-aaaa-4bbb-8ccc-000000000782",
    );

    // 1. Alice starts Work on src/shared.rs with branch and a progress checkpoint.
    let a_start = hub
        .mcp(
            &alice,
            "agentscm_start",
            json!({
                "task": "Refactor shared parser",
                "paths": ["src/shared.rs"],
                "branch": "feat/alice-shared",
                "session": sa
            }),
        )
        .await;
    assert_eq!(a_start["isError"], false, "{a_start}");
    let a_item = &a_start["structuredContent"]["work"]["item"];
    let a_work_id = a_item["id"].as_str().unwrap().to_owned();
    let alice_notices = || {
        let store = hub.store.clone();
        let target = a_work_id.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                store
                    .events_after(0, 1000)
                    .unwrap()
                    .into_iter()
                    .filter(|e| e.kind == "intent_notice" && e.subject == target)
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap()
        }
    };
    let a_cp = hub
        .mcp(
            &alice,
            "agentscm_work_checkpoint",
            json!({
                "work_id": a_work_id,
                "operation_id": "alice-cp-1",
                "generation": a_item["generation"],
                "expected_updated_seq": a_item["updated_seq"],
                "session": sa,
                "kind": "progress",
                "summary": "splitting tokenizer helpers"
            }),
        )
        .await;
    assert_eq!(a_cp["isError"], false, "{a_cp}");

    // 2. Bob starts Work on src/bob.rs, tries to edit src/shared.rs -> EDIT_UNLINKED, widens via
    //    agentscm_work_checkpoint -> admitted with advisory overlap in structuredContent + content,
    //    then retries the edit -> allowed with live-hold note, repeat silent.
    let b_start = hub
        .mcp(
            &bob,
            "agentscm_start",
            json!({"task": "Bob task", "paths": ["src/bob.rs"], "session": sb}),
        )
        .await;
    assert_eq!(b_start["isError"], false, "{b_start}");
    let b_item = &b_start["structuredContent"]["work"]["item"];

    let (status, unlinked) = hub
        .call(
            Method::POST,
            hook,
            &bob,
            Some(claude_edit(sb, "src/shared.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{unlinked}");
    let reason =
        refusal(&unlinked).expect("editing outside declared scope should hit EDIT_UNLINKED");
    assert!(reason.contains("EDIT_UNLINKED"), "{reason}");

    let widened = hub
        .mcp(
            &bob,
            "agentscm_work_checkpoint",
            json!({
                "work_id": b_item["id"],
                "operation_id": "bob-widen",
                "generation": b_item["generation"],
                "expected_updated_seq": b_item["updated_seq"],
                "session": sb,
                "kind": "progress",
                "summary": "widening to shared parser",
                "scope": ["src/bob.rs", "src/shared.rs"]
            }),
        )
        .await;
    assert_eq!(widened["isError"], false, "{widened}");
    let cp_advice = widened["structuredContent"]["coordination"]
        .as_str()
        .expect("checkpoint should surface advisory overlap in structuredContent.coordination");
    let cp_content = widened["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(cp_content.contains(cp_advice), "{widened}");
    assert!(
        cp_advice.contains("Refactor shared parser")
            && cp_advice.contains("feat/alice-shared")
            && cp_advice.contains("splitting tokenizer helpers")
            && !cp_advice.contains("stop-once"),
        "{cp_advice}"
    );
    assert_eq!(
        alice_notices().await.len(),
        1,
        "Alice should receive 1 intent_notice from Bob's widen"
    );

    let (status, retry_edit) = hub
        .call(
            Method::POST,
            hook,
            &bob,
            Some(claude_edit(sb, "src/shared.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{retry_edit}");
    assert_eq!(refusal(&retry_edit), None, "{retry_edit}");
    let edit_ctx = retry_edit["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        edit_ctx.contains("another session is working on src/shared.rs; this edit is allowed"),
        "{retry_edit}"
    );
    let (status, repeat_edit) = hub
        .call(
            Method::POST,
            hook,
            &bob,
            Some(claude_edit(sb, "src/shared.rs", None)),
        )
        .await;
    assert_eq!(status, 200, "{repeat_edit}");
    assert_eq!(refusal(&repeat_edit), None, "{repeat_edit}");
    assert!(
        !repeat_edit
            .to_string()
            .contains("another session is working on src/shared.rs")
    );

    // 3. Carol calls MCP agentscm_start on src/shared.rs: admitted with advisory overlap in
    //    structuredContent + content, NO duplicate "this edit is allowed" block, NO "stop-once",
    //    and Alice receives exactly ONE intent_notice (deduped between work_start & announce_work).
    let before_carol = alice_notices().await.len();
    let c_start = hub
        .mcp(
            &carol,
            "agentscm_start",
            json!({"task": "Carol task", "paths": ["src/shared.rs"], "session": sc}),
        )
        .await;
    assert_eq!(c_start["isError"], false, "{c_start}");
    assert_eq!(
        c_start["structuredContent"]["claim_acquired"], true,
        "{c_start}"
    );
    let start_advice = c_start["structuredContent"]["coordination"]
        .as_str()
        .expect("start should surface advisory overlap in structuredContent.coordination");
    let start_content = c_start["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(start_content.contains(start_advice), "{c_start}");
    assert!(
        start_advice.contains("Refactor shared parser")
            && !start_advice.contains("stop-once")
            && !start_content.contains("this edit is allowed"),
        "{c_start}"
    );
    assert_eq!(
        alice_notices().await.len(),
        before_carol + 1,
        "MCP agentscm_start must not emit duplicate intent_notice to Alice"
    );

    // 4. Carol finishes and reopens via MCP agentscm_work_transition while Alice holds src/shared.rs:
    //    admitted with advisory overlap in structuredContent + content.
    let c_item = &c_start["structuredContent"]["work"]["item"];
    let c_done = hub
        .mcp(
            &carol,
            "agentscm_done",
            json!({"session": sc, "outcome": "complete", "summary": "done"}),
        )
        .await;
    assert_eq!(c_done["isError"], false, "{c_done}");
    let (_, c_now) = hub
        .call(
            Method::GET,
            &format!("/v1/hub/standup/work/{}", c_item["id"].as_str().unwrap()),
            &carol,
            None,
        )
        .await;
    let c_reopen = hub
        .mcp(
            &carol,
            "agentscm_work_transition",
            json!({
                "work_id": c_item["id"],
                "operation_id": "carol-reopen-mcp",
                "generation": c_now["generation"],
                "expected_updated_seq": c_now["updated_seq"],
                "session": sc,
                "transition": "reopen",
                "reason": "follow-up fix"
            }),
        )
        .await;
    assert_eq!(c_reopen["isError"], false, "{c_reopen}");
    let reopen_advice = c_reopen["structuredContent"]["coordination"]
        .as_str()
        .expect("reopen should surface advisory overlap in structuredContent.coordination");
    assert!(
        reopen_advice.contains("Refactor shared parser"),
        "{c_reopen}"
    );

    // 5. HTTP ?overlaps=1 opt-in on start, checkpoint, and transition (reopen).
    let (status, start_default) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start",
            &dave,
            Some(start(
                "dave-default",
                "Dave default",
                "s-dave-1",
                &["src/shared.rs"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{start_default}");
    assert!(start_default.get("overlaps").is_none(), "{start_default}");

    let (status, start_optin) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/start?overlaps=1",
            &dave,
            Some(start(
                "dave-optin",
                "Dave opt-in",
                "s-dave-2",
                &["src/shared.rs"],
            )),
        )
        .await;
    assert_eq!(status, 200, "{start_optin}");
    assert!(
        start_optin["overlaps"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|o| o["item"]["id"] == a_work_id)),
        "{start_optin}"
    );

    let d_item = &start_default["item"];
    let d_id = d_item["id"].as_str().unwrap();
    let (status, cp_default) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-cp-default",
                "generation": d_item["generation"],
                "expected_updated_seq": d_item["updated_seq"],
                "session": "s-dave-1",
                "kind": "progress",
                "summary": "touch shared",
                "scope": ["src/shared.rs", "src/dave.rs"]
            })),
        )
        .await;
    assert_eq!(status, 200, "{cp_default}");
    assert!(cp_default.get("overlaps").is_none(), "{cp_default}");

    let (status, cp_optin) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint?overlaps=1",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-cp-optin",
                "generation": cp_default["item"]["generation"],
                "expected_updated_seq": cp_default["item"]["updated_seq"],
                "session": "s-dave-1",
                "kind": "progress",
                "summary": "touch shared again",
                "scope": ["src/shared.rs", "src/dave2.rs"]
            })),
        )
        .await;
    assert_eq!(status, 200, "{cp_optin}");
    assert!(
        cp_optin["overlaps"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|o| o["item"]["id"] == a_work_id)),
        "{cp_optin}"
    );

    let (status, d_fin) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(checkpoint(
                d_id,
                "dave-fin",
                "s-dave-1",
                cp_optin["item"]["updated_seq"].as_i64().unwrap(),
                "finish",
                "done",
            )),
        )
        .await;
    assert_eq!(status, 200, "{d_fin}");
    let (status, tr_default) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/work-transition",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-reopen-default",
                "generation": d_fin["item"]["generation"],
                "expected_updated_seq": d_fin["item"]["updated_seq"],
                "session": "s-dave-1",
                "transition": "reopen",
                "reason": "reopen without flag"
            })),
        )
        .await;
    assert_eq!(status, 200, "{tr_default}");
    assert!(tr_default.get("overlaps").is_none(), "{tr_default}");

    let (status, d_fin2) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-fin-2",
                "generation": tr_default["item"]["generation"],
                "expected_updated_seq": tr_default["item"]["updated_seq"],
                "session": "s-dave-1",
                "kind": "finish",
                "summary": "done again"
            })),
        )
        .await;
    assert_eq!(status, 200, "{d_fin2}");
    let (status, tr_optin) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/work-transition?overlaps=1",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-reopen-optin",
                "generation": d_fin2["item"]["generation"],
                "expected_updated_seq": d_fin2["item"]["updated_seq"],
                "session": "s-dave-1",
                "transition": "reopen",
                "reason": "reopen with flag"
            })),
        )
        .await;
    assert_eq!(status, 200, "{tr_optin}");
    assert!(
        tr_optin["overlaps"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|o| o["item"]["id"] == a_work_id)),
        "{tr_optin}"
    );

    // 6. Batch HTTP `/v1/hub/standup/work-transitions` omits `result.overlaps` unless `?overlaps=1`
    //    is passed, and MCP `agentscm_work_transitions` surfaces advisory overlap text.
    let (status, d_fin3) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-fin-3",
                "generation": tr_optin["item"]["generation"],
                "expected_updated_seq": tr_optin["item"]["updated_seq"],
                "session": "s-dave-1",
                "kind": "finish",
                "summary": "done for batch test"
            })),
        )
        .await;
    assert_eq!(status, 200, "{d_fin3}");
    let (status, batch_default) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/work-transitions",
            &dave,
            Some(json!({
                "session": "s-dave-1",
                "items": [{
                    "work_id": d_id,
                    "operation_id": "dave-batch-reopen-default",
                    "generation": d_fin3["item"]["generation"],
                    "expected_updated_seq": d_fin3["item"]["updated_seq"],
                    "transition": "reopen",
                    "reason": "batch reopen without flag"
                }]
            })),
        )
        .await;
    assert_eq!(status, 200, "{batch_default}");
    assert!(
        batch_default["items"][0]["result"]
            .get("overlaps")
            .is_none(),
        "{batch_default}"
    );

    let (status, d_fin4) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-fin-4",
                "generation": batch_default["items"][0]["result"]["item"]["generation"],
                "expected_updated_seq": batch_default["items"][0]["result"]["item"]["updated_seq"],
                "session": "s-dave-1",
                "kind": "finish",
                "summary": "done for batch opt-in"
            })),
        )
        .await;
    assert_eq!(status, 200, "{d_fin4}");
    let (status, batch_optin) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/work-transitions?overlaps=1",
            &dave,
            Some(json!({
                "session": "s-dave-1",
                "items": [{
                    "work_id": d_id,
                    "operation_id": "dave-batch-reopen-optin",
                    "generation": d_fin4["item"]["generation"],
                    "expected_updated_seq": d_fin4["item"]["updated_seq"],
                    "transition": "reopen",
                    "reason": "batch reopen with flag"
                }]
            })),
        )
        .await;
    assert_eq!(status, 200, "{batch_optin}");
    assert!(
        batch_optin["items"][0]["result"]["overlaps"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|o| o["item"]["id"] == a_work_id)),
        "{batch_optin}"
    );

    let (status, d_fin5) = hub
        .call(
            Method::POST,
            "/v1/hub/standup/checkpoint",
            &dave,
            Some(json!({
                "work_id": d_id,
                "operation_id": "dave-fin-5",
                "generation": batch_optin["items"][0]["result"]["item"]["generation"],
                "expected_updated_seq": batch_optin["items"][0]["result"]["item"]["updated_seq"],
                "session": "s-dave-1",
                "kind": "finish",
                "summary": "done for mcp batch"
            })),
        )
        .await;
    assert_eq!(status, 200, "{d_fin5}");
    let batch_mcp = hub
        .mcp(
            &dave,
            "agentscm_work_transitions",
            json!({
                "session": "s-dave-1",
                "items": [{
                    "work_id": d_id,
                    "operation_id": "dave-batch-reopen-mcp",
                    "generation": d_fin5["item"]["generation"],
                    "expected_updated_seq": d_fin5["item"]["updated_seq"],
                    "transition": "reopen",
                    "reason": "mcp batch reopen"
                }]
            }),
        )
        .await;
    assert_eq!(batch_mcp["isError"], false, "{batch_mcp}");
    assert!(
        batch_mcp["structuredContent"]["coordination"]
            .as_str()
            .is_some_and(|text| text.contains("Refactor shared parser")),
        "{batch_mcp}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn advisory_782_edit_unlinked_checkpoint_dedup_and_http_overlaps_flag_sqlite() {
    advisory_782_end_to_end_scenario(Hub::start().await).await;
}

#[test]
fn advisory_782_edit_unlinked_checkpoint_dedup_and_http_overlaps_flag_postgres() {
    let Some(pg) = PgSchema::create() else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        advisory_782_end_to_end_scenario(Hub::start_with_database(Some(pg.url.clone())).await).await
    });
}
