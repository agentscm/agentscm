use std::sync::Arc;

use reqwest::Method;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::backend::LocalBackend;
use crate::hub::connection::NewConnection;
use crate::hub::store::{self, ForgeIdentity, Principal, Store, mint_bound_agent_token, unix_now};
use crate::hub::sync::{Sync as HubSync, SyncConfig};
use crate::hub::work::WorkStart;
use crate::hub::work_links::{WorkPrLinkTarget, WorkPrLinkUpdate};
use crate::hub::{HubState, router};

const CONNECTION: &str = "con_93100000000000000000000000000001";
const REPO: &str = "acme/widgets";
const REPO_ID: i64 = 931;

struct Fixture {
    base: String,
    store: Arc<dyn Store>,
    state: HubState,
    client: reqwest::Client,
    _dir: TempDir,
}

impl Fixture {
    async fn start(public_url: Option<&str>) -> Self {
        let dir = TempDir::new().unwrap();
        let database = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = tokio::task::spawn_blocking(move || store::open(&database))
            .await
            .unwrap()
            .unwrap();
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let mut state = HubState::new(store.clone(), Arc::new(objects));
        if let Some(url) = public_url {
            let secrets = dir.path().join("secrets");
            std::fs::create_dir_all(&secrets).unwrap();
            let config = SyncConfig::from_lookup(url, secrets, 30, |_| None).unwrap();
            state = state.with_sync(HubSync::new(config).unwrap());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            store,
            state,
            client: reqwest::Client::new(),
            _dir: dir,
        }
    }

    fn connect_repo(&self) -> String {
        let conn = self
            .store
            .insert_connection(
                &NewConnection {
                    id: CONNECTION.into(),
                    provider: "github".into(),
                    host: "github.com".into(),
                    kind: "pat".into(),
                    app_id: None,
                    app_slug: None,
                    acts_as: Some("synthetic".into()),
                },
                "test",
            )
            .unwrap();
        let repo = self
            .store
            .upsert_repository(&conn.id, "github.com", REPO_ID, REPO, None, None)
            .unwrap();
        repo.id
    }

    fn mint_token(&self, user_id: i64, read_only: bool) -> (Principal, String) {
        let user = self
            .store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id,
                },
                &format!("dev{user_id}"),
            )
            .unwrap();
        let (_, secret, _) = mint_bound_agent_token(
            &*self.store,
            &user.id,
            "cloud-agent",
            REPO,
            REPO_ID,
            3600,
            read_only,
        )
        .unwrap();
        let raw = secret.expose().to_owned();
        let digest = store::agent_token_digest(&raw).unwrap();
        let principal = self
            .store
            .authenticate(&digest, unix_now())
            .unwrap()
            .unwrap();
        (principal, raw)
    }

    fn observe_pr(
        &self,
        repo_id: &str,
        number: i64,
        branch: &str,
        title: &str,
        author: &str,
        head_repo_id: i64,
    ) {
        let data = json!({
            "number": number,
            "title": title,
            "state": "open",
            "repository_id": REPO_ID,
            "head_repository_id": head_repo_id,
            "head_ref": branch,
            "head_sha": format!("sha{number:037}"),
            "author": {"login": author, "id": 100 + number},
            "html_url": format!("https://github.com/{REPO}/pull/{number}"),
            "files": ["src/lib.rs"],
            "files_truncated": false,
        });
        self.store
            .observe(
                repo_id,
                "pull_request",
                &number.to_string(),
                &data.to_string(),
                1000 + number,
            )
            .unwrap();
    }

    fn start_work(&self, token_id: &str, session: &str, branch: &str, task: &str) -> String {
        let now = unix_now();
        let start: WorkStart = serde_json::from_value(json!({
            "request_key": format!("req-{session}-{branch}"),
            "title": task,
            "session": session,
            "branch": branch,
        }))
        .unwrap();
        let res = self.store.work_start(token_id, &start, now).unwrap();
        res.item.id
    }

    async fn post_json(&self, path: &str, secret: &str, binding: &str, body: &Value) -> Value {
        let resp = self
            .client
            .request(Method::POST, format!("{}{path}", self.base))
            .bearer_auth(secret)
            .header(CLIENT_HEADER, binding)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        serde_json::from_str(&resp.text().await.unwrap()).unwrap()
    }

    async fn get_json(&self, path: &str, secret: &str, binding: &str) -> Value {
        let resp = self
            .client
            .request(Method::GET, format!("{}{path}", self.base))
            .bearer_auth(secret)
            .header(CLIENT_HEADER, binding)
            .send()
            .await
            .unwrap();
        serde_json::from_str(&resp.text().await.unwrap()).unwrap()
    }

    fn link_pr(&self, token_id: &str, session: &str, work_id: &str, pr_number: i64) {
        let now = unix_now();
        let item = self
            .store
            .work_get(token_id, work_id, now)
            .unwrap()
            .unwrap();
        self.store
            .work_pr_link_set(
                token_id,
                &WorkPrLinkUpdate {
                    work_id: work_id.into(),
                    operation_id: format!("op-link-{work_id}-{pr_number}"),
                    generation: item.generation,
                    session: session.into(),
                    expected_updated_seq: item.updated_seq,
                    link: Some(WorkPrLinkTarget {
                        repository_id: REPO_ID,
                        number: pr_number,
                        head_sha: format!("{pr_number:040x}"),
                    }),
                },
                now,
            )
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untracked_prs_omitted_when_no_repo_or_all_prs_are_tracked() {
    let fx = Fixture::start(Some("https://hub.example.test")).await;
    let (principal, _) = fx.mint_token(1, false);
    let now = unix_now();

    // No connected forge repository: omitted.
    assert!(
        untracked_prs(
            &*fx.store,
            &principal,
            Some("https://hub.example.test"),
            now
        )
        .unwrap()
        .is_none()
    );

    let repo_id = fx.connect_repo();
    // Connected repository with no PR observations: omitted.
    assert!(
        untracked_prs(
            &*fx.store,
            &principal,
            Some("https://hub.example.test"),
            now
        )
        .unwrap()
        .is_none()
    );

    // PR #10 matched by branch; PR #11 matched by explicit PR link despite different branch.
    fx.observe_pr(
        &repo_id,
        10,
        "feat/branch-match",
        "Branch tracked",
        "alice",
        REPO_ID,
    );
    fx.observe_pr(
        &repo_id,
        11,
        "cloud/other-branch",
        "Link tracked",
        "bob",
        REPO_ID,
    );
    fx.start_work(
        &principal.token_id,
        "s-branch",
        "feat/branch-match",
        "Track by branch",
    );
    let linked_work = fx.start_work(&principal.token_id, "s-link", "local/work", "Track by link");
    fx.link_pr(&principal.token_id, "s-link", &linked_work, 11);

    assert!(
        untracked_prs(
            &*fx.store,
            &principal,
            Some("https://hub.example.test"),
            now
        )
        .unwrap()
        .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untracked_prs_detects_unmatched_and_fork_prs_with_bounds_and_guidance() {
    let fx = Fixture::start(Some("https://hub.example.test/")).await;
    let repo_id = fx.connect_repo();
    let (principal, _) = fx.mint_token(2, false);
    let now = unix_now();

    // Claimed branch in this repository.
    fx.start_work(
        &principal.token_id,
        "s-tracked",
        "feat/tracked",
        "Tracked work",
    );
    fx.observe_pr(
        &repo_id,
        1,
        "feat/tracked",
        "Same-repo tracked",
        "alice",
        REPO_ID,
    );

    // Fork PR sharing the same branch name must still be treated as untracked.
    fx.observe_pr(
        &repo_id,
        2,
        "feat/tracked",
        "Fork PR same branch",
        "fork-bot",
        REPO_ID + 99,
    );

    // 11 additional untracked PRs (total 12 untracked) including one with an oversized title.
    let long_title = "A".repeat(200);
    for n in 3..=13 {
        let title = if n == 13 {
            long_title.as_str()
        } else {
            "Cloud agent PR"
        };
        fx.observe_pr(
            &repo_id,
            n,
            &format!("cloud/pr-{n}"),
            title,
            "codex-cloud",
            REPO_ID,
        );
    }

    let found = untracked_prs(&*fx.store, &principal, fx.state.public_url(), now)
        .unwrap()
        .expect("expected untracked PRs");
    assert_eq!(found.count, 12);
    assert_eq!(found.items.len(), MAX_UNTRACKED_PRS);
    // Newest (highest PR number) first, capped at 10.
    let numbers: Vec<i64> = found.items.iter().map(|item| item.number).collect();
    assert_eq!(numbers, vec![13, 12, 11, 10, 9, 8, 7, 6, 5, 4]);
    assert_eq!(found.items[0].branch, "cloud/pr-13");
    assert_eq!(found.items[0].author, "codex-cloud");
    assert!(
        found.items[0].title.chars().count() <= MAX_UNTRACKED_TITLE_CHARS + 1
            && found.items[0].title.ends_with('…'),
        "title should be truncated: {}",
        found.items[0].title
    );
    assert!(
        found.guidance.contains("https://hub.example.test/mcp"),
        "guidance should include Remote MCP URL: {}",
        found.guidance
    );
    assert!(
        found.guidance.contains("agentscm cloud init"),
        "guidance should mention agentscm cloud init: {}",
        found.guidance
    );

    // Without a configured public_url, guidance falls back to `<public_url>/mcp`.
    let fallback = untracked_prs(&*fx.store, &principal, None, now)
        .unwrap()
        .unwrap();
    assert!(fallback.guidance.contains("<public_url>/mcp"));
    assert!(fallback.guidance.contains("agentscm cloud init"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_status_mcp_and_onboarding_http_surface_untracked_prs() {
    let fx = Fixture::start(Some("https://hub.acme.example")).await;
    let repo_id = fx.connect_repo();
    let (principal, secret) = fx.mint_token(3, false);
    let binding = "a".repeat(64);
    let session = "sess-setup-931";

    // Start the native session so agentscm_setup_status can verify MCP.
    let epoch = fx.state.onboarding.epoch();
    fx.state
        .onboarding
        .restart(&principal, Some(&binding), "claude", Some(session), epoch);

    // Before any PRs exist, untracked_prs is absent from both MCP and HTTP responses.
    let mcp_call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "agentscm_setup_status",
            "arguments": {"agent": "claude", "session": session}
        }
    });
    let resp = fx.post_json("/mcp", &secret, &binding, &mcp_call).await;
    let payload: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(payload.get("untracked_prs").is_none(), "{payload}");

    let list_before = fx.get_json("/v1/hub/onboarding", &secret, &binding).await;
    let rows_before = list_before.as_array().expect("backward-compatible array");
    assert_eq!(rows_before.len(), 1);
    assert!(
        rows_before[0].get("untracked_prs").is_none(),
        "{list_before}"
    );

    // Seed one untracked PR and one tracked PR.
    fx.observe_pr(
        &repo_id,
        42,
        "cloud/dark-pr",
        "Unconnected cloud fix",
        "devin-bot",
        REPO_ID,
    );
    fx.observe_pr(
        &repo_id,
        43,
        "feat/known",
        "Tracked local fix",
        "alice",
        REPO_ID,
    );
    fx.start_work(&principal.token_id, session, "feat/known", "Known work");

    // MCP agentscm_setup_status now reports untracked_prs with PR #42 only.
    let resp_after = fx.post_json("/mcp", &secret, &binding, &mcp_call).await;
    let payload_after: Value =
        serde_json::from_str(resp_after["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        payload_after["untracked_prs"]["count"], 1,
        "{payload_after}"
    );
    assert_eq!(payload_after["untracked_prs"]["items"][0]["number"], 42);
    assert_eq!(
        payload_after["untracked_prs"]["items"][0]["branch"],
        "cloud/dark-pr"
    );
    assert_eq!(
        payload_after["untracked_prs"]["items"][0]["title"],
        "Unconnected cloud fix"
    );
    assert_eq!(
        payload_after["untracked_prs"]["items"][0]["author"],
        "devin-bot"
    );
    assert!(
        payload_after["untracked_prs"]["guidance"]
            .as_str()
            .unwrap()
            .contains("https://hub.acme.example/mcp")
    );
    assert!(
        payload_after["untracked_prs"]["guidance"]
            .as_str()
            .unwrap()
            .contains("agentscm cloud init")
    );

    // GET /v1/hub/onboarding remains an array and includes untracked_prs on its status row.
    let list_after = fx.get_json("/v1/hub/onboarding", &secret, &binding).await;
    let rows_after = list_after.as_array().expect("backward-compatible array");
    assert_eq!(rows_after.len(), 1);
    assert_eq!(rows_after[0]["untracked_prs"]["count"], 1, "{list_after}");
    assert_eq!(rows_after[0]["untracked_prs"]["items"][0]["number"], 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untracked_prs_does_not_match_deleted_fork_branch_and_sanitizes_title() {
    let fx = Fixture::start(Some("https://hub.example.test")).await;
    let repo_id = fx.connect_repo();
    let (principal, _) = fx.mint_token(4, false);
    let now = unix_now();

    fx.start_work(
        &principal.token_id,
        "s-local",
        "feat/shared-name",
        "Local work",
    );

    // A PR from a deleted fork has `head_repository_id: null` and must not match by branch name.
    let data = json!({
        "number": 77,
        "title": "Fix\u{0000}\u{001b}[31m\nauth\r\tbug",
        "state": "open",
        "repository_id": REPO_ID,
        "head_repository_id": Value::Null,
        "head_ref": "feat/shared-name",
        "head_sha": format!("sha{:037}", 77),
        "author": {"login": "ghost", "id": 177},
        "html_url": format!("https://github.com/{REPO}/pull/77"),
        "files": ["src/auth.rs"],
        "files_truncated": false,
    });
    fx.store
        .observe(&repo_id, "pull_request", "77", &data.to_string(), 1077)
        .unwrap();

    let found = untracked_prs(&*fx.store, &principal, fx.state.public_url(), now)
        .unwrap()
        .expect("deleted-fork PR should remain untracked");
    assert_eq!(found.count, 1);
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].number, 77);
    assert!(
        !found.items[0]
            .title
            .chars()
            .any(|c| c.is_control() || c == '\n' || c == '\r'),
        "control chars must be sanitized: {:?}",
        found.items[0].title
    );
}
