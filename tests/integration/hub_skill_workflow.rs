//! Authenticated hub and MCP reads of operator-mapped native skill workflows.

use std::path::Path;
use std::sync::Arc;

use agentscm::authority::Authority;
use agentscm::backend::LocalBackend;
use agentscm::checks::SourcePathExpectation;
use agentscm::hub::skill_workflow::SkillWorkflowRegistry;
use agentscm::hub::store::{
    self, ForgeIdentity, Principal, Store, agent_token_digest, mint_bound_agent_token, unix_now,
};
use agentscm::hub::{HubState, router};
use agentscm::model::FileChange;
use agentscm::skill_workflow::{
    SkillReference, StepAction, StepDefinition, WorkflowDefinition, WorkflowSource, advance,
    compile, start,
};
use agentscm::store::Engine;
use reqwest::Method;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const HUB_REPOSITORY: &str = "acme/widgets";
const OTHER_REPOSITORY: &str = "acme/other";
const SKILL_PATH: &str = ".agents/skills/review/SKILL.md";
const SOURCE_PATH: &str = "src/example.rs";
const SOURCE_BYTES: &[u8] = b"fn example() {}\n";

struct Native {
    dir: TempDir,
    repository: String,
}

struct Hub {
    base: String,
    store: Arc<dyn Store>,
    client: reqwest::Client,
    _dir: TempDir,
}

impl Native {
    fn initialized() -> Self {
        let dir = TempDir::new().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let revision = engine
            .checkpoint(
                None,
                &[
                    FileChange {
                        path: SKILL_PATH.into(),
                        content: Some(b"# Review\n".to_vec()),
                    },
                    FileChange {
                        path: SOURCE_PATH.into(),
                        content: Some(SOURCE_BYTES.to_vec()),
                    },
                ],
            )
            .unwrap();
        let authority = Authority::open(dir.path()).unwrap();
        let repository = authority.repository_id().unwrap();
        drop(authority);
        drop(engine);

        let definition = WorkflowDefinition {
            version: 1,
            name: "review".into(),
            source: WorkflowSource {
                repository: repository.clone(),
                revision,
                policy_epoch: 0,
            },
            skill: SkillReference {
                entrypoint: SKILL_PATH.into(),
                resources: vec![],
            },
            steps: vec![StepDefinition {
                id: "source".into(),
                needs: vec![],
                required: true,
                action: StepAction::SourcePaths {
                    expectations: vec![SourcePathExpectation {
                        path: SOURCE_PATH.into(),
                        sha256: agentscm::store::hex_encode(&Sha256::digest(SOURCE_BYTES)),
                    }],
                },
            }],
        };
        let plan = compile(dir.path(), &definition).unwrap();
        start(dir.path(), "run-1", &plan).unwrap();
        advance(dir.path(), "run-1", 8).unwrap();
        Self { dir, repository }
    }

    fn authority_only() -> Self {
        let dir = TempDir::new().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let authority = Authority::open(dir.path()).unwrap();
        let repository = authority.repository_id().unwrap();
        drop(authority);
        drop(engine);
        Self { dir, repository }
    }

    fn registry(&self) -> SkillWorkflowRegistry {
        registry(self.dir.path(), &self.repository)
    }
}

impl Hub {
    async fn start(registry: SkillWorkflowRegistry) -> Self {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let state = HubState::new(store.clone(), Arc::new(objects)).with_skill_workflows(registry);
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            base: format!("http://{address}"),
            store,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    fn token(&self, repository: &str, read_only: bool) -> (String, Principal) {
        self.bound_token(
            repository,
            if repository == HUB_REPOSITORY { 1 } else { 2 },
            read_only,
        )
    }

    fn bound_token(
        &self,
        repository: &str,
        repository_id: i64,
        read_only: bool,
    ) -> (String, Principal) {
        let user = self
            .store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: if repository == HUB_REPOSITORY { 1 } else { 2 },
                },
                "reader",
            )
            .unwrap();
        let (_, secret, _) = mint_bound_agent_token(
            &*self.store,
            &user.id,
            "reader",
            repository,
            repository_id,
            600,
            read_only,
        )
        .unwrap();
        let principal = self
            .store
            .authenticate(&agent_token_digest(secret.expose()).unwrap(), unix_now())
            .unwrap()
            .unwrap();
        (secret.expose().to_owned(), principal)
    }

    async fn get(&self, path: &str, token: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
        (status, body)
    }

    async fn assert_workflow_visibility(&self, token: &str, availability: &str) {
        for path in [
            "/v1/hub/skill-workflows/run-1",
            "/v1/hub/skill-workflows",
            "/v1/hub/skill-workflows?q=review",
        ] {
            let (status, body) = self.get(path, token).await;
            assert_eq!(status, 200, "{path}: {body}");
            assert_eq!(body["availability"], availability, "{path}: {body}");
            if availability == "unavailable" {
                assert_eq!(body["reason"], "native_workflow_not_configured");
                assert!(body.get("projection").is_none() && body.get("runs").is_none());
            } else if path.ends_with("/run-1") {
                assert_eq!(body["projection"]["run"]["run_id"], "run-1");
            } else {
                assert_eq!(body["runs"][0]["run_id"], "run-1");
            }
        }
        for (name, arguments) in [
            ("agentscm_workflow_status", json!({"run_id": "run-1"})),
            ("agentscm_workflow_runs_list", json!({})),
            ("agentscm_workflow_runs_list", json!({"q": "review"})),
        ] {
            let (status, body) = self
                .rpc(
                    "/mcp",
                    token,
                    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}}),
                )
                .await;
            assert_eq!(status, 200, "{name}: {body}");
            assert_eq!(body["result"]["isError"], false, "{name}: {body}");
            let envelope: Value = if !body["result"]["structuredContent"].is_null() {
                body["result"]["structuredContent"].clone()
            } else {
                serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap()
            };
            assert_eq!(envelope["availability"], availability, "{name}: {envelope}");
            if availability == "unavailable" {
                assert_eq!(envelope["reason"], "native_workflow_not_configured");
                assert!(envelope.get("projection").is_none() && envelope.get("runs").is_none());
            } else if name == "agentscm_workflow_status" {
                assert_eq!(envelope["projection"]["run"]["run_id"], "run-1");
            } else {
                assert_eq!(envelope["runs"][0]["run_id"], "run-1");
            }
        }
    }

    async fn workflow_tool(&self, path: &str, token: &str, arguments: Value) -> Value {
        let (status, body) = self
            .rpc(
                path,
                token,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": "agentscm_workflow_status", "arguments": arguments}
                }),
            )
            .await;
        assert_eq!(status, 200);
        body
    }

    async fn rpc(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let response = self
            .client
            .request(Method::POST, format!("{}{path}", self.base))
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(serde_json::to_vec(&body).unwrap())
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (
            status,
            serde_json::from_slice(&response.bytes().await.unwrap()).unwrap(),
        )
    }
}

fn registry(data_dir: &Path, native_repository: &str) -> SkillWorkflowRegistry {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("bindings.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "version": 2,
            "bindings": [{
                "hub_repository": HUB_REPOSITORY, "hub_host": "github.com", "hub_repository_id": 1,
                "native_repository": native_repository,
                "data_dir": data_dir,
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    SkillWorkflowRegistry::from_file(&path).unwrap()
}

/// A search reads at most 256 rows below the cursor and hands back a cursor where it stopped,
/// so matches further back are reachable; the filter holds on every page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_search_scans_a_bounded_window_and_continues_by_cursor() {
    let native = Native::initialized();
    let definition =
        agentscm::skill_workflow::runtime::retained_definition(native.dir.path(), "run-1").unwrap();
    let plan = compile(native.dir.path(), &definition).unwrap();
    for index in 2..=300 {
        start(native.dir.path(), &format!("bulk-{index}"), &plan).unwrap();
    }
    let hub = Hub::start(native.registry()).await;
    let (token, _) = hub.token(HUB_REPOSITORY, true);
    let (other, _) = hub.token(OTHER_REPOSITORY, true);

    // Only the oldest run matches; it lies beyond the 256 newest rows.
    let (status, first) = hub.get("/v1/hub/skill-workflows?q=RUN-1", &token).await;
    assert_eq!(status, 200, "{first}");
    assert!(first["runs"].as_array().unwrap().is_empty(), "{first}");
    assert_eq!(first["next_cursor"], "45");
    assert_eq!(first["searched_to"], "45", "the oldest sequence examined");
    let (_, second) = hub
        .get("/v1/hub/skill-workflows?q=run-1&before=45", &token)
        .await;
    assert_eq!(second["runs"][0]["run_id"], "run-1", "{second}");
    assert_eq!(second["runs"].as_array().unwrap().len(), 1);
    assert_eq!(second["next_cursor"], Value::Null);
    assert_eq!(second["searched_to"], "1");
    let (_, plain) = hub.get("/v1/hub/skill-workflows", &token).await;
    assert!(plain.get("searched_to").is_none());

    // Few matches inside a full window still carry the continuation cursor.
    let (_, few) = hub.get("/v1/hub/skill-workflows?q=bulk-29", &token).await;
    assert_eq!(few["runs"].as_array().unwrap().len(), 10);
    assert_eq!(few["next_cursor"], "45");
    // Seventeen matches: a full page and the sixteenth match's sequence.
    let (_, many) = hub.get("/v1/hub/skill-workflows?q=bulk", &token).await;
    assert_eq!(many["runs"].as_array().unwrap().len(), 16);
    assert_eq!(many["next_cursor"], "285");
    let (_, state) = hub
        .get("/v1/hub/skill-workflows?q=PENDING&before=3", &token)
        .await;
    assert_eq!(
        state["runs"].as_array().unwrap().len(),
        1,
        "state is searched"
    );
    let (_, wildcard) = hub.get("/v1/hub/skill-workflows?q=%25", &token).await;
    assert!(wildcard["runs"].as_array().unwrap().is_empty());

    let long = "a".repeat(201);
    for path in [
        format!("/v1/hub/skill-workflows?q={long}"),
        "/v1/hub/skill-workflows?q=a%01b".to_owned(),
        "/v1/hub/skill-workflows?before=0".to_owned(),
        "/v1/hub/skill-workflows?before=1&before=2".to_owned(),
        "/v1/hub/skill-workflows?x=1".to_owned(),
    ] {
        assert_eq!(hub.get(&path, &token).await.0, 400, "{path}");
    }
    assert_eq!(
        hub.get("/v1/hub/skill-workflows?q=run", "nope").await.0,
        401
    );
    // Another repository is not mapped to this store.
    let (_, unmapped) = hub.get("/v1/hub/skill-workflows?q=run", &other).await;
    assert_eq!(unmapped["availability"], "unavailable");
    assert!(unmapped.get("runs").is_none());

    // The MCP tool returns the same page.
    let (status, reply) = hub
        .rpc(
            "/mcp",
            &token,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "agentscm_workflow_runs_list",
                    "arguments": {"q": "run-1"}}}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        reply["result"]["structuredContent"]["next_cursor"], "45",
        "{reply}"
    );
    let (_, reply) = hub
        .rpc(
            "/mcp",
            &token,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "agentscm_workflow_runs_list",
                    "arguments": {"q": "run-1", "before": "45"}}}),
        )
        .await;
    assert_eq!(
        reply["result"]["structuredContent"]["runs"][0]["run_id"],
        "run-1"
    );
    let (_, reply) = hub
        .rpc(
            "/mcp",
            &token,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "agentscm_workflow_runs_list", "arguments": {"before": "0"}}}),
        )
        .await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_run_has_the_same_envelope_over_http_and_mcp_for_a_read_only_token() {
    let native = Native::initialized();
    let definition =
        agentscm::skill_workflow::runtime::retained_definition(native.dir.path(), "run-1").unwrap();
    let plan = compile(native.dir.path(), &definition).unwrap();
    for index in 2..=18 {
        start(native.dir.path(), &format!("run-{index}"), &plan).unwrap();
    }
    let hub = Hub::start(native.registry()).await;
    let (token, principal) = hub.token(HUB_REPOSITORY, true);
    let events = hub.store.events_after(0, 1000).unwrap().len();

    // The workflow read tools and their wording are listed with ?tools=all, not in the core set.
    let (status, initialized) = hub
        .rpc(
            "/mcp?tools=all",
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": "init",
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {}}
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("agentscm_workflow_status"));
    assert!(instructions.contains("Historical run state"));
    assert!(instructions.contains("present applicability"));
    assert!(instructions.contains("neither is an admission decision"));
    for write_tool in ["agentscm_start", "agentscm_check", "agentscm_done"] {
        assert!(!instructions.contains(write_tool));
    }
    let (status, ping) = hub
        .rpc(
            "/mcp",
            &token,
            json!({"jsonrpc": "2.0", "id": "ping", "method": "ping"}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ping["result"], json!({}));
    let (status, listed) = hub
        .rpc(
            "/mcp?tools=all",
            &token,
            json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list"}),
        )
        .await;
    assert_eq!(status, 200);
    let tools = listed["result"]["tools"].as_array().unwrap();
    let mut tool_names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    tool_names.sort_unstable();
    assert_eq!(
        tool_names,
        [
            "agentscm_briefing_pending",
            "agentscm_briefing_read",
            "agentscm_change_record",
            "agentscm_contribution_receipt",
            "agentscm_coordination_inbox",
            "agentscm_memory_list",
            "agentscm_pr_context",
            "agentscm_promise_history",
            "agentscm_promise_show",
            "agentscm_promises_list",
            "agentscm_publications_list",
            "agentscm_shared_conversation",
            "agentscm_skill_list",
            "agentscm_skill_status",
            "agentscm_value_metrics",
            "agentscm_why",
            "agentscm_work_briefing",
            "agentscm_work_catchup",
            "agentscm_work_catchup_ack",
            "agentscm_work_declarations",
            "agentscm_work_dependency_notices",
            "agentscm_work_insight",
            "agentscm_work_insights",
            "agentscm_work_intent",
            "agentscm_work_overview",
            "agentscm_work_pr_link",
            "agentscm_work_preflight",
            "agentscm_work_reconciliation",
            "agentscm_work_repositories",
            "agentscm_work_search",
            "agentscm_work_status",
            "agentscm_work_usage_reports",
            "agentscm_workflow_runs_list",
            "agentscm_workflow_status"
        ]
    );
    assert!(
        tools.iter().all(|tool| tool["annotations"]["readOnlyHint"]
            == (tool["name"] != "agentscm_work_catchup_ack"))
    );

    let (status, recent) = hub.get("/v1/hub/skill-workflows", &token).await;
    assert_eq!(status, 200);
    assert_eq!(recent["availability"], "available");
    assert_eq!(recent["runs"].as_array().unwrap().len(), 16);
    assert_eq!(recent["runs"][0]["run_id"], "run-18");
    assert_eq!(recent["runs"][0]["state"], "pending");
    assert_eq!(recent["runs"][0]["revision"], definition.source.revision);
    assert_eq!(recent["runs"][15]["run_id"], "run-3");
    assert_eq!(recent["runs"][0]["name"], "review");
    assert_eq!(recent["runs"][0]["sequence"], "18");
    assert_eq!(recent["next_cursor"], "3");
    let (status, older) = hub.get("/v1/hub/skill-workflows?before=3", &token).await;
    assert_eq!(status, 200);
    assert_eq!(older["runs"].as_array().unwrap().len(), 2);
    assert_eq!(older["runs"][0]["run_id"], "run-2");
    assert_eq!(older["runs"][1]["run_id"], "run-1");
    assert_eq!(older["next_cursor"], Value::Null);
    let (status, empty) = hub.get("/v1/hub/skill-workflows?before=1", &token).await;
    assert_eq!(status, 200);
    assert!(empty["runs"].as_array().unwrap().is_empty());
    assert_eq!(empty["next_cursor"], Value::Null);

    let (status, http) = hub.get("/v1/hub/skill-workflows/run-1", &token).await;
    assert_eq!(status, 200);
    assert_eq!(http["availability"], "available");
    assert_eq!(http["projection"]["run"]["run_id"], "run-1");
    assert_eq!(http["projection"]["run"]["state"], "succeeded");
    assert_eq!(http["projection"]["run"]["admission"], "not_assessed");
    assert_eq!(http["projection"]["present_landing_binding"], Value::Null);

    let mcp = hub
        .workflow_tool("/mcp", &token, json!({"run_id": "run-1"}))
        .await;
    assert_eq!(mcp["result"]["isError"], false);
    let mcp_envelope: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mcp_envelope, http);
    let (status, denied) = hub
        .rpc(
            "/mcp",
            &token,
            json!({
                "jsonrpc": "2.0",
                "id": "write",
                "method": "tools/call",
                "params": {
                    "name": "agentscm_start",
                    "arguments": {"task": "must not start"}
                }
            }),
        )
        .await;
    assert_eq!(status, 403);
    crate::assert_hub_error!(denied, json!({"error": "read_only"}));
    assert_eq!(hub.store.events_after(0, 1000).unwrap().len(), events);
    assert!(
        hub.store
            .live_sessions(&principal, unix_now(), 10)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repository_scope_and_unconfigured_hubs_never_return_another_mapping() {
    let native = Native::initialized();
    let hub = Hub::start(native.registry()).await;
    let (other, _) = hub.token(OTHER_REPOSITORY, true);
    let (status, body) = hub.get("/v1/hub/skill-workflows/run-1", &other).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "version": 1,
            "availability": "unavailable",
            "reason": "native_workflow_not_configured"
        })
    );
    let other_mcp = hub
        .workflow_tool("/mcp", &other, json!({"run_id": "run-1"}))
        .await;
    let other_envelope: Value =
        serde_json::from_str(other_mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(other_envelope, body);
    let (status, list) = hub.get("/v1/hub/skill-workflows", &other).await;
    assert_eq!(status, 200);
    assert_eq!(list["availability"], "unavailable");
    assert_eq!(list["reason"], "native_workflow_not_configured");
    assert!(list.get("runs").is_none());

    let unconfigured = Hub::start(SkillWorkflowRegistry::unconfigured()).await;
    let (token, _) = unconfigured.token(HUB_REPOSITORY, true);
    let (status, body) = unconfigured
        .get("/v1/hub/skill-workflows/run-1", &token)
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["reason"], "native_workflow_not_configured");
    assert!(body.get("projection").is_none());
    let unconfigured_mcp = unconfigured
        .workflow_tool("/mcp", &token, json!({"run_id": "run-1"}))
        .await;
    assert_eq!(unconfigured_mcp["result"]["isError"], false);
    let mcp_envelope: Value = serde_json::from_str(
        unconfigured_mcp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mcp_envelope, body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_repository_name_on_another_forge_does_not_select_a_workflow_binding() {
    let native = Native::initialized();
    let hub = Hub::start(native.registry()).await;
    let (own, _) = hub.token(HUB_REPOSITORY, true);
    let (status, body) = hub.get("/v1/hub/skill-workflows/run-1", &own).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["availability"], "available", "{body}");
    let other = hub
        .store
        .upsert_user(
            &ForgeIdentity {
                provider: "gitlab".into(),
                host: "gitlab.com".into(),
                user_id: 2,
            },
            "other",
        )
        .unwrap();
    let (_, other, _) = mint_bound_agent_token(
        &*hub.store,
        &other.id,
        "reader",
        HUB_REPOSITORY,
        1,
        600,
        true,
    )
    .unwrap();
    hub.assert_workflow_visibility(other.expose(), "unavailable")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_bindings_follow_stable_ids_across_renames_and_reject_recreated_names() {
    let native = Native::initialized();
    let hub = Hub::start(native.registry()).await;
    let (renamed, _) = hub.bound_token("acme/renamed", 1, true);
    hub.assert_workflow_visibility(&renamed, "available").await;
    let (recreated, _) = hub.bound_token(HUB_REPOSITORY, 2, true);
    hub.assert_workflow_visibility(&recreated, "unavailable")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_http_and_mcp_requests_are_bounded_errors() {
    let native = Native::initialized();
    let hub = Hub::start(native.registry()).await;
    let (token, _) = hub.token(HUB_REPOSITORY, true);

    for path in [
        "/v1/hub/skill-workflows?limit=1",
        "/v1/hub/skill-workflows?before=0",
        "/v1/hub/skill-workflows?before=03",
        "/v1/hub/skill-workflows?before=-1",
        "/v1/hub/skill-workflows?before=abc",
        "/v1/hub/skill-workflows?before=9223372036854775808",
        "/v1/hub/skill-workflows?before=3&before=2",
        "/v1/hub/skill-workflows?before=3&repo=acme%2Fother",
        "/v1/hub/skill-workflows/run-1?limit=1",
        "/v1/hub/skill-workflows/bad%20id",
    ] {
        let (status, body) = hub.get(path, &token).await;
        assert_eq!(status, 400, "{body}");
        crate::assert_hub_error!(body, json!({"error": "invalid_request"}));
    }
    for arguments in [
        json!({}),
        json!({"run_id": "run-1", "extra": true}),
        json!({"run_id": "bad id"}),
        json!({"run_id": 1}),
    ] {
        let body = hub.workflow_tool("/mcp", &token, arguments).await;
        assert_eq!(body["result"]["isError"], true);
        assert!(
            body["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("invalid arguments")
        );
    }
    let foreign = hub
        .workflow_tool("/mcp?repo=acme%2Fother", &token, json!({"run_id": "run-1"}))
        .await;
    assert_eq!(foreign["result"]["isError"], true);
    assert!(
        foreign["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("another repository")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_native_authority_suppresses_the_retained_payload() {
    let native = Native::initialized();
    let hub = Hub::start(native.registry()).await;
    let (token, _) = hub.token(HUB_REPOSITORY, true);
    Connection::open(native.dir.path().join("state.sqlite"))
        .unwrap()
        .execute(
            "UPDATE authority_state SET repository_id=?1 WHERE singleton=1",
            ["0".repeat(32)],
        )
        .unwrap();

    let (status, body) = hub.get("/v1/hub/skill-workflows/run-1", &token).await;
    assert_eq!(status, 200);
    assert_eq!(body["availability"], "unavailable");
    assert_eq!(body["reason"], "native_workflow_binding_replaced");
    assert!(body.get("projection").is_none());
    let (status, list) = hub.get("/v1/hub/skill-workflows", &token).await;
    assert_eq!(status, 200);
    assert_eq!(list["availability"], "unavailable");
    assert_eq!(list["reason"], "native_workflow_binding_replaced");
    assert!(list.get("runs").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_journals_and_missing_configured_stores_are_never_initialized() {
    let native = Native::authority_only();
    assert!(!native.dir.path().join("skill-workflows").exists());
    let hub = Hub::start(native.registry()).await;
    let (token, _) = hub.token(HUB_REPOSITORY, true);
    let (status, list) = hub.get("/v1/hub/skill-workflows", &token).await;
    assert_eq!(status, 200);
    assert_eq!(list["availability"], "available");
    assert_eq!(list["runs"], json!([]));
    assert!(!native.dir.path().join("skill-workflows").exists());
    let (status, body) = hub.get("/v1/hub/skill-workflows/missing", &token).await;
    assert_eq!(status, 404, "{body}");
    assert!(!native.dir.path().join("skill-workflows").exists());

    let config_dir = TempDir::new().unwrap();
    let missing = config_dir.path().join("missing-native");
    let config = config_dir.path().join("bindings.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "version": 2,
            "bindings": [{
                "hub_repository": HUB_REPOSITORY, "hub_host": "github.com", "hub_repository_id": 1,
                "native_repository": "0".repeat(32),
                "data_dir": missing,
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(SkillWorkflowRegistry::from_file(&config).is_err());
    assert!(!missing.exists());
}

#[test]
fn binding_configuration_is_strict_bounded_and_unique() {
    let native = Native::authority_only();
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("bindings.json");
    let write = |value: Value| std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

    write(json!({"version": 2, "bindings": [], "unknown": true}));
    assert!(SkillWorkflowRegistry::from_file(&path).is_err());
    write(json!({
        "version": 2,
        "bindings": [
            {"hub_repository": HUB_REPOSITORY, "hub_host": "github.com", "hub_repository_id": 1, "native_repository": native.repository, "data_dir": native.dir.path()},
            {"hub_repository": HUB_REPOSITORY, "hub_host": "github.com", "hub_repository_id": 1, "native_repository": native.repository, "data_dir": native.dir.path()}
        ]
    }));
    assert!(SkillWorkflowRegistry::from_file(&path).is_err());
    write(json!({
        "version": 2,
        "bindings": [{
            "hub_repository": HUB_REPOSITORY, "hub_host": "github.com", "hub_repository_id": 1,
            "native_repository": "A".repeat(32),
            "data_dir": native.dir.path()
        }]
    }));
    assert!(SkillWorkflowRegistry::from_file(&path).is_err());
    let binding = json!({
        "hub_repository": HUB_REPOSITORY,
        "hub_host": "github.com",
        "hub_repository_id": 1,
        "native_repository": native.repository,
        "data_dir": native.dir.path()
    });
    for (field, value) in [
        ("hub_host", json!("")),
        ("hub_host", json!("GitHub.com")),
        ("hub_host", json!("https://github.com")),
        ("hub_repository_id", json!(0)),
        ("hub_repository_id", json!(-1)),
        ("hub_repository_id", json!("1")),
    ] {
        let mut invalid = binding.clone();
        invalid[field] = value;
        write(json!({"version": 2, "bindings": [invalid]}));
        assert!(SkillWorkflowRegistry::from_file(&path).is_err(), "{field}");
    }
    for field in ["hub_host", "hub_repository_id"] {
        let mut missing = binding.clone();
        missing.as_object_mut().unwrap().remove(field);
        write(json!({"version": 2, "bindings": [missing]}));
        assert!(SkillWorkflowRegistry::from_file(&path).is_err(), "{field}");
    }
    let mut renamed = binding.clone();
    renamed["hub_repository"] = json!("acme/renamed");
    write(json!({"version": 2, "bindings": [binding, renamed]}));
    assert!(
        SkillWorkflowRegistry::from_file(&path).is_err(),
        "a renamed identity is still a duplicate"
    );
    for (field, value) in [
        ("hub_host", json!("gitlab.com")),
        ("hub_repository_id", json!(2)),
    ] {
        let mut distinct = binding.clone();
        distinct[field] = value;
        write(json!({"version": 2, "bindings": [binding, distinct]}));
        assert!(SkillWorkflowRegistry::from_file(&path).is_ok(), "{field}");
    }
    std::fs::write(&path, br#"{"version":2,"version":2,"bindings":[]}"#).unwrap();
    assert!(SkillWorkflowRegistry::from_file(&path).is_err());
    std::fs::write(&path, vec![b' '; 64 * 1024 + 1]).unwrap();
    assert!(SkillWorkflowRegistry::from_file(&path).is_err());
}

#[test]
fn version_one_bindings_require_explicit_identity_migration() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("bindings.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({"version": 1, "bindings": [{
            "hub_repository": HUB_REPOSITORY,
            "native_repository": "0".repeat(32),
            "data_dir": directory.path().join("missing-native")
        }]}))
        .unwrap(),
    )
    .unwrap();
    let error = SkillWorkflowRegistry::from_file(&path)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("migrate to version 2 with hub_host and hub_repository_id"),
        "{error}"
    );
    assert!(
        error.contains("docs/advanced/skill-workflow-hub.md"),
        "{error}"
    );
    assert!(
        error.contains("unset AGENTSCM_WORKFLOW_BINDINGS_FILE"),
        "{error}"
    );
    assert!(!directory.path().join("missing-native").exists());
}
