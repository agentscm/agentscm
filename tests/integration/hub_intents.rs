//! Who holds a file (#353): a session with Work holds through its Work, one with no Work through
//! its own edit hold. Store cases run against SQLite always and PostgreSQL when
//! AGENTSCM_TEST_DATABASE_URL is set; HTTP cases run against SQLite.
use crate::hub_pg;

use std::sync::Arc;
use std::time::{Duration, Instant};

use agentscm::backend::LocalBackend;
use agentscm::hub::handoff::Answered;
use agentscm::hub::session::SessionCall;
use agentscm::hub::session::Touched;
use agentscm::hub::store::{
    self, ForgeIdentity, HubEvent, Store, agent_token_digest, mint_agent_token, unix_now,
};
use agentscm::hub::work::{WorkItem, WorkStart};
use agentscm::hub::{HubState, router};
use hub_pg::PgSchema;
use serde_json::{Value, json};
use tempfile::TempDir;

const TTL: i64 = 3600;
const REPO: &str = "acme/widgets";
const T0: i64 = 1000;

struct Db {
    url: String,
    _pg: Option<PgSchema>,
    _dir: Option<TempDir>,
}

impl Db {
    fn sqlite() -> Self {
        let dir = TempDir::new().unwrap();
        Self {
            url: format!("sqlite://{}", dir.path().join("hub.sqlite").display()),
            _pg: None,
            _dir: Some(dir),
        }
    }

    fn postgres() -> Option<Self> {
        let pg = PgSchema::create()?;
        Some(Self {
            url: pg.url.clone(),
            _pg: Some(pg),
            _dir: None,
        })
    }

    fn open(&self) -> Arc<dyn Store> {
        store::open(&self.url).unwrap()
    }
}

struct Agent {
    token: String,
}

fn agent_in(store: &dyn Store, repo: &str, provider: &str, user_id: i64, name: &str) -> Agent {
    let host = format!("{provider}.com");
    let identity = ForgeIdentity {
        provider: provider.into(),
        host,
        user_id,
    };
    let owner = store
        .upsert_user(&identity, &format!("user{user_id}"))
        .unwrap();
    let (token, _) = mint_agent_token(store, &owner.id, name, repo, TTL).unwrap();
    Agent { token }
}

fn agent(store: &dyn Store, user_id: i64, name: &str) -> Agent {
    agent_in(store, REPO, "github", user_id, name)
}

fn touch(store: &dyn Store, agent: &Agent, session: &str, paths: &[&str], now: i64) -> Touched {
    store
        .touch_session(
            &agent.token,
            &SessionCall {
                session: Some(session.into()),
                via: "hook:claude".into(),
                task: Some(format!("{session} task")),
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                deny: true,
                report: true,
            },
            now,
        )
        .unwrap()
}

fn start(store: &dyn Store, agent: &Agent, session: &str, scope: &[&str], now: i64) -> WorkItem {
    let start: WorkStart = serde_json::from_value(json!({
        "request_key": session, "title": format!("{session} work"), "session": session,
        "scope": scope
    }))
    .unwrap();
    store.work_start(&agent.token, &start, now).unwrap().item
}

fn holds(store: &dyn Store, now: i64) -> Vec<(String, Vec<String>)> {
    let mut holds: Vec<(String, Vec<String>)> = store
        .live_intents(&crate::repository_scope::github(REPO, None), now, 100)
        .unwrap()
        .into_iter()
        .map(|hold| (hold.id, hold.paths))
        .collect();
    holds.sort();
    holds
}

fn notices(store: &dyn Store, agent: &Agent) -> Vec<HubEvent> {
    store.notices_after(&agent.token, 0, 1000).unwrap()
}

/// A session with Work holds through it: no intent is written, the Work is the hold others see,
/// and an intent the session held before it started the Work is released on its next touch.
fn a_session_with_work_holds_through_it(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1, "a");
    touch(&*store, &alice, "w", &["docs/old.md"], T0);
    let before = holds(&*store, T0);
    assert_eq!(before.len(), 1);
    assert!(before[0].0.starts_with("int_"), "{before:?}");
    let work = start(
        &*store,
        &alice,
        "w",
        &["src/a.rs", "src/b.rs", "docs/old.md"],
        T0 + 1,
    );
    let touched = touch(&*store, &alice, "w", &["src/a.rs"], T0 + 2);
    assert!(touched.live_holds.is_empty());
    assert_eq!(
        touched.intent.as_ref().map(|hold| hold.id.as_str()),
        Some(work.id.as_str())
    );
    assert_eq!(
        holds(&*store, T0 + 2),
        [(
            work.id.clone(),
            vec![
                "docs/old.md".to_owned(),
                "src/a.rs".to_owned(),
                "src/b.rs".to_owned()
            ]
        )]
    );
    // The same file again is not new to the session, so it is reported once.
    assert!(
        touch(&*store, &alice, "w", &["src/a.rs"], T0 + 3)
            .added
            .is_empty()
    );
}

/// A file another session's Work holds goes through with a one-time live-hold note, no automatic
/// handoff request is filed, and the holder hears of the overlap once, under its Work.
fn a_work_hold_notes_once_without_refusal_or_auto_ask(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1, "a");
    let bob = agent(&*store, 2, "b");
    let work = start(&*store, &alice, "w", &["src/a.rs", "src/b.rs"], T0);
    let noted = touch(&*store, &bob, "b", &["src/a.rs"], T0 + 1);
    assert_eq!(noted.live_holds.len(), 1);
    assert_eq!(noted.live_holds[0].intent.id, work.id);
    assert_eq!(noted.live_holds[0].intent.session.as_deref(), Some("w"));
    assert!(noted.live_hold_ids.contains(&work.id));
    let repeat = touch(&*store, &bob, "b", &["src/a.rs"], T0 + 2);
    assert!(repeat.live_holds.is_empty());
    assert!(repeat.live_hold_ids.contains(&work.id));
    // A file the Work covers by a folder also produces a one-time live-hold note.
    start(&*store, &alice, "x", &["lib/**"], T0 + 3);
    let folder = touch(&*store, &bob, "b", &["lib/c.rs"], T0 + 4);
    assert_eq!(folder.live_holds.len(), 1);
    assert_eq!(folder.live_holds[0].their_paths, ["lib/**"]);
    let folder_second = touch(&*store, &bob, "b", &["lib/d.rs"], T0 + 4);
    assert!(folder_second.live_holds.is_empty());
    // The holder's lead session is told of the overlap as a notice, with no automatic handoff ask.
    let told = touch(&*store, &alice, "w", &[], T0 + 5);
    assert!(told.handoffs.is_empty(), "{:?}", told.handoffs);
    assert_eq!(told.notices.len(), 1, "{:?}", told.notices);
    assert!(!notices(&*store, &alice).is_empty());
}

/// Granting an explicit handoff request to a Work hold releases the file from the Work's scope,
/// and the requester with no Work then holds it.
fn a_work_holder_grant_releases_the_file_from_its_scope(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1, "a");
    let bob = agent(&*store, 2, "b");
    let work = start(&*store, &alice, "w", &["src/a.rs", "src/b.rs"], T0);
    touch(&*store, &bob, "b", &[], T0 + 1);
    store
        .ask_handoff(&bob.token, Some("b"), "src/a.rs", None, T0 + 1)
        .unwrap();
    let granted = store
        .answer_handoff(&alice.token, Some("w"), "src/a.rs", true, None, T0 + 2)
        .unwrap();
    assert!(matches!(granted, Answered::Granted { .. }), "{granted:?}");
    let after = store
        .work_get(&alice.token, &work.id, T0 + 2)
        .unwrap()
        .unwrap();
    assert_eq!(after.scope, ["src/b.rs"]);
    let held = holds(&*store, T0 + 2);
    assert!(
        held.iter()
            .any(|(id, paths)| id.starts_with("int_") && paths == &["src/a.rs"]),
        "{held:?}"
    );
    // The file was all the Work had left: a second grant releases the whole reservation.
    store
        .ask_handoff(&bob.token, Some("b"), "src/b.rs", None, T0 + 3)
        .unwrap();
    store
        .answer_handoff(&alice.token, Some("w"), "src/b.rs", true, None, T0 + 4)
        .unwrap();
    assert!(holds(&*store, T0 + 4).iter().all(|(id, _)| id != &work.id));
}

/// The live holds of a repository list its own Work only, filtered before the limit applies, so
/// Work in other repositories never crowds them out, and a caller asking one past its cap sees
/// that more exist.
fn live_holds_list_only_the_repositorys_work(db: &Db) {
    let store = db.open();
    let alice = agent(&*store, 1, "a");
    let elsewhere = agent_in(&*store, "acme/other", "github", 2, "b");
    for n in 0..3 {
        start(
            &*store,
            &elsewhere,
            &format!("o{n}"),
            &[&format!("src/{n}.rs")],
            T0,
        );
    }
    let first = start(&*store, &alice, "w1", &["src/a.rs"], T0);
    let second = start(&*store, &alice, "w2", &["src/b.rs"], T0);
    let ids: Vec<String> = holds(&*store, T0).into_iter().map(|(id, _)| id).collect();
    let mut want = vec![first.id, second.id];
    want.sort();
    assert_eq!(ids, want);
    let scope = crate::repository_scope::github(REPO, None);
    assert_eq!(store.live_intents(&scope, T0, 1).unwrap().len(), 1);
}

/// Two hub processes on one database: racing overlapping first edits see each other.
fn racing_touches_see_each_other(db: &Db) {
    let (first, second) = (db.open(), db.open());
    let alice = agent(&*first, 1, "a");
    let bob = agent(&*first, 2, "b");
    for round in 0..20_u128 {
        let path = format!("src/{round}.rs");
        let barrier = std::sync::Barrier::new(2);
        let seen: usize = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                let touched = touch(&*first, &alice, &format!("a{round}"), &[&path], T0);
                touched.overlaps.len() + touched.live_holds.len()
            });
            let b = scope.spawn(|| {
                barrier.wait();
                let touched = touch(&*second, &bob, &format!("b{round}"), &[&path], T0);
                touched.overlaps.len() + touched.live_holds.len()
            });
            a.join().unwrap() + b.join().unwrap()
        });
        assert_eq!(seen, 1, "round {round}");
    }
}

macro_rules! conformance {
    ($($case:ident),* $(,)?) => {
        mod on_sqlite {
            $(#[test] fn $case() { super::$case(&super::Db::sqlite()); })*
        }
        mod on_postgres {
            $(#[test] fn $case() {
                if let Some(db) = super::Db::postgres() { super::$case(&db); }
            })*
        }
    };
}

conformance!(
    a_session_with_work_holds_through_it,
    a_work_hold_notes_once_without_refusal_or_auto_ask,
    a_work_holder_grant_releases_the_file_from_its_scope,
    racing_touches_see_each_other,
    live_holds_list_only_the_repositorys_work,
);

struct Hub {
    base: String,
    store: Arc<dyn Store>,
    client: reqwest::Client,
    _dir: TempDir,
}

impl Hub {
    async fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let url = format!("sqlite://{}", dir.path().join("hub.sqlite").display());
        let store = store::open(&url).unwrap();
        let objects = LocalBackend::open(dir.path().join("objects")).unwrap();
        let app = router(HubState::new(store.clone(), Arc::new(objects)));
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

    /// A bearer secret for a fresh user's token named `name`.
    fn secret(&self, user_id: i64, name: &str) -> String {
        let identity = ForgeIdentity {
            provider: "github".into(),
            host: "github.com".into(),
            user_id,
        };
        let user = self
            .store
            .upsert_user(&identity, &format!("user{user_id}"))
            .unwrap();
        let (_, secret) = mint_agent_token(&*self.store, &user.id, name, REPO, TTL).unwrap();
        secret.expose().to_owned()
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        secret: Option<&str>,
        body: Option<&str>,
    ) -> (u16, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("content-type", "application/json");
        if let Some(secret) = secret {
            request = request.header("authorization", format!("Bearer {secret}"));
        }
        if let Some(body) = body {
            request = request.body(body.to_owned());
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (
            status,
            serde_json::from_str(&response.text().await.unwrap()).unwrap(),
        )
    }
}

const INTENTS: &str = "/v1/hub/repos/acme%2Fwidgets/intents";
const NOTICES: &str = "/v1/hub/repos/acme%2Fwidgets/notices";
const ACTIVITY: &str = "/v1/hub/repos/acme%2Fwidgets/activity";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_intent_routes_are_gone() {
    let hub = Hub::start().await;
    let alice = hub.secret(1, "a");
    let body = json!({"intent_id": format!("int_{}", "1".repeat(32)), "task": "t",
        "paths": ["src/a.rs"], "ttl_s": 600})
    .to_string();
    let id = format!("int_{}", "1".repeat(32));
    for (method, path, body) in [
        (
            reqwest::Method::POST,
            INTENTS.to_owned(),
            Some(body.as_str()),
        ),
        (reqwest::Method::GET, INTENTS.to_owned(), None),
        (
            reqwest::Method::POST,
            format!("{INTENTS}/{id}/renew"),
            Some(r#"{"ttl_s":600}"#),
        ),
        (reqwest::Method::DELETE, format!("{INTENTS}/{id}"), None),
    ] {
        let (status, reply) = hub.call(method.clone(), &path, Some(&alice), body).await;
        assert_eq!(status, 410, "{method} {path}");
        assert_eq!(reply["error"], "gone", "{method} {path}");
        assert!(
            reply["message"]
                .as_str()
                .unwrap()
                .contains("agentscm_start"),
            "{reply}"
        );
    }
    assert!(
        hub.store
            .events_after(0, 100)
            .unwrap()
            .iter()
            .all(|e| !e.kind.starts_with("intent_"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_poll_delivers_a_notice_to_a_work_hold() {
    let hub = Hub::start().await;
    let alice = hub.secret(1, "billing-agent");
    let bob = hub.secret(2, "docs-agent");
    let token = |secret: &str| {
        let digest = agent_token_digest(secret).unwrap();
        let principal = hub
            .store
            .authenticate(&digest, unix_now())
            .unwrap()
            .unwrap();
        Agent {
            token: principal.token_id,
        }
    };
    let (alice_agent, bob_agent) = (token(&alice), token(&bob));
    let work = start(&*hub.store, &alice_agent, "w", &["src/**"], unix_now());

    let url = format!("{NOTICES}?wait=20");
    let started = Instant::now();
    let waiting = {
        let (hub_base, client, alice) = (hub.base.clone(), hub.client.clone(), alice.clone());
        tokio::spawn(async move {
            let response = client
                .get(format!("{hub_base}{url}"))
                .header("authorization", format!("Bearer {alice}"))
                .send()
                .await
                .unwrap();
            serde_json::from_str::<Value>(&response.text().await.unwrap()).unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let touched = touch(&*hub.store, &bob_agent, "b", &["src/a.rs"], unix_now());
    // A folder hold is advisory: the edit is not refused, and the live-hold note names the Work.
    assert_eq!(touched.live_holds.len(), 1);
    assert_eq!(touched.live_holds[0].intent.id, work.id);
    assert_eq!(touched.live_holds[0].their_paths, ["src/**"]);

    let reply = waiting.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    let notices = reply["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1, "{reply}");
    assert_eq!(notices[0]["intent"], json!(work.id));
    assert_eq!(notices[0]["notice"]["agent"], "docs-agent");
    // The other holder has no notices.
    let (_, none) = hub
        .call(reqwest::Method::GET, NOTICES, Some(&bob), None)
        .await;
    assert!(none["notices"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notices_are_authenticated_scoped_and_validated() {
    let hub = Hub::start().await;
    let alice = hub.secret(1, "a");
    let get = reqwest::Method::GET;
    assert_eq!(hub.call(get.clone(), NOTICES, None, None).await.0, 401);
    assert_eq!(
        hub.call(get.clone(), NOTICES, Some("bogus"), None).await.0,
        401
    );
    for path in [
        "/v1/hub/repos/acme%2Fother/notices",
        "/v1/hub/repos/acme/widgets/notices",
    ] {
        let (status, body) = hub.call(get.clone(), path, Some(&alice), None).await;
        crate::assert_hub_error!(
            (status, body),
            (404, json!({"error": "not_found"})),
            "{path}"
        );
    }
    for query in ["wait=abc", "wait=26", "after=-1", "after=x", "foo=1"] {
        let url = format!("{NOTICES}?{query}");
        let (status, reply) = hub.call(get.clone(), &url, Some(&alice), None).await;
        crate::assert_hub_error!(
            (status, reply),
            (400, json!({"error": "invalid_request"})),
            "{query}"
        );
    }
    let (status, empty) = hub.call(get, NOTICES, Some(&alice), None).await;
    assert_eq!((status, empty), (200, json!({"notices": [], "cursor": 0})));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_is_authenticated_scoped_and_shaped() {
    let hub = Hub::start().await;
    let alice = hub.secret(1, "a");
    let get = reqwest::Method::GET;
    crate::assert_hub_error!(
        hub.call(get.clone(), ACTIVITY, None, None).await,
        (401, json!({"error": "unauthorized"}))
    );
    let other = "/v1/hub/repos/acme%2Fother/activity";
    crate::assert_hub_error!(
        hub.call(get.clone(), other, Some(&alice), None).await,
        (404, json!({"error": "not_found"}))
    );
    for query in [
        "limit=0",
        "limit=101",
        "limit=-1",
        "limit=x",
        "foo=1",
        "before=0",
        "before=-3",
        "before=x",
    ] {
        let url = format!("{ACTIVITY}?{query}");
        let (status, reply) = hub.call(get.clone(), &url, Some(&alice), None).await;
        crate::assert_hub_error!(
            (status, reply),
            (400, json!({"error": "invalid_request"})),
            "{query}"
        );
    }
    let (status, empty) = hub.call(get.clone(), ACTIVITY, Some(&alice), None).await;
    assert_eq!(
        (status, empty),
        (
            200,
            json!({"sessions": [], "quiet_sessions": [], "events": [], "next_before": null,
                "waiting_complete": true, "limits": []})
        )
    );

    let digest = agent_token_digest(&alice).unwrap();
    let token = hub
        .store
        .authenticate(&digest, unix_now())
        .unwrap()
        .unwrap();
    let call = SessionCall {
        session: Some("secret-session-name".into()),
        via: "mcp".into(),
        task: Some("refactor".into()),
        paths: vec!["src/a.rs".into()],
        deny: false,
        report: true,
    };
    hub.store
        .touch_session(&token.token_id, &call, unix_now())
        .unwrap();
    // Paging by `before` walks every event once, newest first, and ends with a null cursor.
    let (_, all) = hub.call(get.clone(), ACTIVITY, Some(&alice), None).await;
    assert_eq!(all["next_before"], Value::Null);
    let all_seqs: Vec<i64> = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert!(all_seqs.len() >= 2 && all_seqs.windows(2).all(|w| w[0] > w[1]));
    let mut walked = Vec::new();
    let mut url = format!("{ACTIVITY}?limit=1");
    loop {
        let (status, page) = hub.call(get.clone(), &url, Some(&alice), None).await;
        assert_eq!(status, 200);
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        walked.push(events[0]["seq"].as_i64().unwrap());
        match page["next_before"].as_i64() {
            Some(before) => {
                assert_eq!(before, *walked.last().unwrap());
                url = format!("{ACTIVITY}?limit=1&before={before}");
            }
            None => break,
        }
    }
    assert_eq!(walked, all_seqs);
    let url = format!("{ACTIVITY}?limit=1");
    let (status, body) = hub.call(get.clone(), &url, Some(&alice), None).await;
    assert_eq!(status, 200);
    let sessions = body["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    // A reader gets the ID of their own session once, as their Work replies name it. Anyone else
    // gets its key there, and the ID nowhere.
    assert_eq!(session["session"], "secret-session-name");
    assert_eq!(body.to_string().matches("secret-session-name").count(), 1);
    let (_, theirs) = hub.call(get, &url, Some(&hub.secret(2, "b")), None).await;
    assert_eq!(theirs["sessions"][0]["session"], session["key"]);
    assert!(!theirs.to_string().contains("secret-session-name"));
    assert_eq!(
        session["agent"],
        json!({"token": token.token_id, "name": "a"})
    );
    assert_eq!(session["owner"], json!({"login": "user1"}));
    assert_eq!(session["via"], json!(["mcp"]));
    assert_eq!(session["task"], "refactor");
    assert!(session["intent"].as_str().unwrap().starts_with("int_"));
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["agent"], session["agent"]);
    assert!(events[0]["data"].is_object() && events[0]["seq"].is_i64());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_hand_off_events_carry_session_keys_and_no_session_ids() {
    let hub = Hub::start().await;
    let (alice, bob) = (hub.secret(1, "a"), hub.secret(2, "b"));
    let token = |secret: &str| {
        let digest = agent_token_digest(secret).unwrap();
        hub.store
            .authenticate(&digest, unix_now())
            .unwrap()
            .unwrap()
            .token_id
    };
    let (alice_token, bob_token) = (token(&alice), token(&bob));
    let call = |session: &str, paths: &[&str]| SessionCall {
        session: Some(session.into()),
        via: "hook:claude".into(),
        task: None,
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        deny: true,
        report: true,
    };
    let now = unix_now();
    hub.store
        .touch_session(&alice_token, &call("raw-holder-id", &["src/a.rs"]), now)
        .unwrap();
    hub.store
        .touch_session(&bob_token, &call("raw-requester-id", &[]), now)
        .unwrap();
    assert!(matches!(
        hub.store
            .ask_handoff(&bob_token, Some("raw-requester-id"), "src/a.rs", None, now)
            .unwrap(),
        agentscm::hub::handoff::Asked::Requested { .. }
    ));
    hub.store
        .answer_handoff(
            &alice_token,
            Some("raw-holder-id"),
            "src/a.rs",
            true,
            None,
            now,
        )
        .unwrap();
    let (status, body) = hub
        .call(reqwest::Method::GET, ACTIVITY, Some(&alice), None)
        .await;
    assert_eq!(status, 200);
    let text = body.to_string();
    // No event carries a session ID, and nobody else's appears anywhere. The reader's own is on
    // its session's row alone.
    assert!(!text.contains("raw-requester-id"), "{text}");
    assert!(
        !body["events"].to_string().contains("raw-holder-id"),
        "{text}"
    );
    assert_eq!(text.matches("raw-holder-id").count(), 1, "{text}");
    let events = body["events"].as_array().unwrap();
    let find = |kind: &str| events.iter().find(|e| e["kind"] == kind).unwrap();
    let key = |token: &str, session: &str| {
        let input = format!("agentscm.hub.session-view.v1\0{token}\0{session}");
        agentscm::hub::store::lower_hex_of(input.as_bytes())[..16].to_owned()
    };
    assert_eq!(
        find("handoff_request")["data"]["to"]["session"],
        json!({"key": key(&alice_token, "raw-holder-id"), "kind": "Claude Code"})
    );
    assert_eq!(
        find("handoff_grant")["data"]["from"]["session"],
        json!({"key": key(&bob_token, "raw-requester-id"), "kind": "Claude Code"})
    );
}
