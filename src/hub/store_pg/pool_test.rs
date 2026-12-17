use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[cfg(unix)]
use postgres::config::SslMode;
use postgres::error::SqlState;

use super::PgStore;
#[cfg(unix)]
use super::pool::parse_config;
use super::pool::{
    ALLOW_PLAINTEXT_ENV, CA_CERT_ENV, DEFAULT_POOL_SIZE, LOCK_TIMEOUT_ENV, POOL_SIZE_ENV,
    PgPoolOptions, STATEMENT_TIMEOUT_ENV,
};
use crate::backend::LocalBackend;
use crate::hub::http::blocking;
use crate::hub::store::{self, Store};
use crate::hub::{HubError, HubState, MAX_CONCURRENT_STORE_CALLS_ENV, STORE_WAIT_MS_ENV};

#[cfg(unix)]
#[test]
fn tls_policy_defaults_to_require_on_non_loopback_and_refuses_plaintext_without_opt_in() {
    let defaults = PgPoolOptions::default();

    for url in [
        "postgres://u:pw@127.0.0.1/db",
        "postgres://u:pw@[::1]/db",
        "postgres://u:pw@/db?host=/var/run/postgresql",
        "postgres://u:pw@127.0.0.1/db?sslmode=disable",
    ] {
        assert!(parse_config(url, &defaults).is_ok(), "{url}");
    }

    // Non-loopback URLs without sslmode or with sslmode=prefer are upgraded to Require.
    for url in [
        "postgres://u:pw@db.example.com/db",
        "postgres://u:pw@10.0.0.5/db?sslmode=prefer",
        "postgres://u:pw@localhost/db?hostaddr=10.0.0.5",
        "postgres://u:pw@localhost/db",
        "postgres://u:pw@db.example.com/db?sslmode=require",
    ] {
        let cfg = parse_config(url, &defaults).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!(
            cfg.get_ssl_mode(),
            SslMode::Require,
            "{url} should require TLS"
        );
    }

    // Non-loopback sslmode=disable is refused unless explicitly allowed.
    for url in [
        "postgres://u:pw@db.example.com/db?sslmode=disable",
        "postgres://u:pw@10.0.0.5/db?sslmode=disable",
        "postgres://u:pw@localhost/db?sslmode=disable",
    ] {
        let message = parse_config(url, &defaults)
            .expect_err("must refuse non-loopback sslmode=disable")
            .to_string();
        assert!(message.contains(ALLOW_PLAINTEXT_ENV), "{url}: {message}");
        assert!(!message.contains("pw"), "{message}");
    }

    // Explicit opt-in allows non-loopback sslmode=disable.
    let allow = PgPoolOptions {
        allow_plaintext: true,
        ..Default::default()
    };
    let cfg = parse_config("postgres://u:pw@db.example.com/db?sslmode=disable", &allow)
        .expect("explicit opt-in allows plaintext");
    assert_eq!(cfg.get_ssl_mode(), SslMode::Disable);

    // Malformed URL error must never echo the password.
    let message = parse_config("postgres://u:pw@h:notaport/db", &defaults)
        .expect_err("malformed port")
        .to_string();
    assert!(!message.contains("pw"), "{message}");
}

#[test]
fn pool_options_from_lookup_parses_and_validates() {
    let empty = PgPoolOptions::from_lookup(|_| None).unwrap();
    assert_eq!(empty.pool_size, DEFAULT_POOL_SIZE);
    assert_eq!(empty.statement_timeout_ms, 10_000);
    assert_eq!(empty.lock_timeout_ms, 5_000);
    assert!(!empty.allow_plaintext);
    assert!(empty.ca_cert.is_none());

    let map: HashMap<&str, &str> = [
        (POOL_SIZE_ENV, "24"),
        (STATEMENT_TIMEOUT_ENV, "2500"),
        (LOCK_TIMEOUT_ENV, "1500"),
        (ALLOW_PLAINTEXT_ENV, "true"),
        (CA_CERT_ENV, "/tmp/rds-ca.pem"),
    ]
    .into_iter()
    .collect();
    let parsed = PgPoolOptions::from_lookup(|k| map.get(k).map(|v| (*v).to_owned())).unwrap();
    assert_eq!(parsed.pool_size, 24);
    assert_eq!(parsed.statement_timeout_ms, 2500);
    assert_eq!(parsed.lock_timeout_ms, 1500);
    assert!(parsed.allow_plaintext);
    assert_eq!(
        parsed.ca_cert.as_deref(),
        Some(std::path::Path::new("/tmp/rds-ca.pem"))
    );

    for (key, bad) in [
        (POOL_SIZE_ENV, "0"),
        (POOL_SIZE_ENV, "257"),
        (POOL_SIZE_ENV, "abc"),
        (STATEMENT_TIMEOUT_ENV, "50"),
        (STATEMENT_TIMEOUT_ENV, "400000"),
        (LOCK_TIMEOUT_ENV, "10"),
        (ALLOW_PLAINTEXT_ENV, "maybe"),
    ] {
        let err = PgPoolOptions::from_lookup(|k| (k == key).then(|| bad.to_owned()))
            .expect_err(&format!("{key}={bad} should fail"));
        assert!(matches!(err, HubError::Invalid(_)), "{key}={bad}: {err}");
    }
}

#[tokio::test]
async fn store_concurrency_supports_above_32_and_bounded_burst_wait() {
    let dir = tempfile::tempdir().unwrap();
    let db = format!("sqlite://{}/hub.sqlite", dir.path().display());
    let store = store::open(&db).unwrap();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());

    // Configure 40 concurrent store calls (> legacy 32 cap) and verify all 40 run concurrently
    // using bounded waits so a regression fails fast instead of hanging.
    let state = HubState::new(store.clone(), objects.clone())
        .with_max_concurrent_store_calls(40)
        .unwrap()
        .with_store_wait_timeout(Duration::ZERO)
        .unwrap();

    let entered = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(40);
    for _ in 0..40 {
        let st = state.clone();
        let ent = entered.clone();
        let rel = release.clone();
        handles.push(tokio::spawn(async move {
            blocking(&st, move || {
                ent.fetch_add(1, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !rel.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(1usize)
            })
            .await
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) < 40 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let peak = entered.load(Ordering::SeqCst);
    release.store(true, Ordering::SeqCst);
    for h in handles {
        assert_eq!(h.await.unwrap().unwrap(), 1);
    }
    assert_eq!(peak, 40, "all 40 calls must overlap concurrently");

    // With limit=2 and wait=0ms, a 3rd concurrent call immediately returns Busy.
    let tight = HubState::new(store.clone(), objects.clone())
        .with_max_concurrent_store_calls(2)
        .unwrap()
        .with_store_wait_timeout(Duration::ZERO)
        .unwrap();
    let held_count = Arc::new(AtomicUsize::new(0));
    let release_tight = Arc::new(AtomicBool::new(false));
    let mut holders = Vec::new();
    for _ in 0..2 {
        let st = tight.clone();
        let hc = held_count.clone();
        let rt = release_tight.clone();
        holders.push(tokio::spawn(async move {
            blocking(&st, move || {
                hc.fetch_add(1, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !rt.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })
            .await
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while held_count.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(held_count.load(Ordering::SeqCst), 2);
    let shed = blocking(&tight, || Ok(())).await;
    release_tight.store(true, Ordering::SeqCst);
    for h in holders {
        h.await.unwrap().unwrap();
    }
    assert!(matches!(shed, Err(HubError::Busy)));

    // Waiter with bounded wait > hold time succeeds once permits release.
    let one = HubState::new(store.clone(), objects.clone())
        .with_max_concurrent_store_calls(1)
        .unwrap()
        .with_store_wait_timeout(Duration::from_millis(500))
        .unwrap();
    let one_c = one.clone();
    let holder = tokio::spawn(async move {
        blocking(&one_c, || {
            std::thread::sleep(Duration::from_millis(40));
            Ok("first")
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let second = blocking(&one, || Ok("second")).await.unwrap();
    assert_eq!(second, "second");
    assert_eq!(holder.await.unwrap().unwrap(), "first");

    // Lookup validation for env vars.
    let env_state = HubState::new(store.clone(), objects.clone())
        .with_store_concurrency_from_lookup(|k| match k {
            MAX_CONCURRENT_STORE_CALLS_ENV => Some("64".into()),
            STORE_WAIT_MS_ENV => Some("200".into()),
            _ => None,
        })
        .unwrap();
    assert_eq!(env_state.permits.available_permits(), 64);

    assert!(
        HubState::new(store.clone(), objects.clone())
            .with_store_concurrency_from_lookup(|k| {
                (k == MAX_CONCURRENT_STORE_CALLS_ENV).then(|| "0".into())
            })
            .is_err()
    );
    assert!(
        HubState::new(store, objects)
            .with_store_concurrency_from_lookup(|k| {
                (k == STORE_WAIT_MS_ENV).then(|| "99999".into())
            })
            .is_err()
    );
}

#[test]
fn pg_pool_overlaps_transactions_recovers_dropped_connection_and_enforces_timeouts() {
    let Some(base) = std::env::var("AGENTSCM_TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipping pg pool test: AGENTSCM_TEST_DATABASE_URL unset");
        return;
    };

    let mut random = [0_u8; 8];
    getrandom::fill(&mut random).unwrap();
    let db_name = format!(
        "hub_pool_{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let mut parsed = reqwest::Url::parse(&base).unwrap();
    parsed.set_path(&format!("/{db_name}"));
    let db_url = parsed.to_string();

    postgres::Client::connect(&base, postgres::NoTls)
        .unwrap()
        .batch_execute(&format!("CREATE DATABASE {db_name}"))
        .unwrap();

    struct Cleanup(String, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Ok(mut c) = postgres::Client::connect(&self.0, postgres::NoTls) {
                let _ = c.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.1));
            }
        }
    }
    let _cleanup = Cleanup(base.clone(), db_name.clone());

    let options = PgPoolOptions {
        pool_size: 4,
        statement_timeout_ms: 300,
        lock_timeout_ms: 250,
        allow_plaintext: true,
        ca_cert: None,
    };
    let pg = Arc::new(PgStore::open_with_options(&db_url, &options).unwrap());

    // 1. Prove two independent transactions overlap simultaneously on separate backend PIDs,
    // using bounded channels so a failure never hangs.
    let (ready_tx, ready_rx) = mpsc::channel();
    let (go1_tx, go1_rx) = mpsc::channel();
    let (go2_tx, go2_rx) = mpsc::channel();
    let pg_a = pg.clone();
    let r_a = ready_tx.clone();
    let t1 = std::thread::spawn(move || {
        pg_a.run(false, |client| {
            let mut tx = client.transaction()?;
            let pid: i32 = tx.query_one("SELECT pg_backend_pid()", &[])?.get(0);
            let _ = r_a.send(pid);
            let _ = go1_rx.recv_timeout(Duration::from_secs(5));
            tx.commit()?;
            Ok(pid)
        })
    });
    let pg_b = pg.clone();
    let r_b = ready_tx;
    let t2 = std::thread::spawn(move || {
        pg_b.run(false, |client| {
            let mut tx = client.transaction()?;
            let pid: i32 = tx.query_one("SELECT pg_backend_pid()", &[])?.get(0);
            let _ = r_b.send(pid);
            let _ = go2_rx.recv_timeout(Duration::from_secs(5));
            tx.commit()?;
            Ok(pid)
        })
    });
    let p1 = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 1 entered transaction");
    let p2 = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 2 entered transaction");
    let _ = go1_tx.send(());
    let _ = go2_tx.send(());
    let pid1 = t1.join().unwrap().unwrap();
    let pid2 = t2.join().unwrap().unwrap();
    assert_eq!(p1.min(p2), pid1.min(pid2));
    assert_ne!(
        pid1, pid2,
        "concurrent transactions must use distinct pooled connections"
    );

    // 2. Prove a server-terminated idle connection is validated on checkout and replaced cleanly
    // before the next write (retry = false) without failing or replaying uncertain writes.
    let mut admin = postgres::Client::connect(&base, postgres::NoTls).unwrap();
    assert!(
        admin
            .query_one("SELECT pg_terminate_backend($1)", &[&pid1])
            .unwrap()
            .get::<_, bool>(0),
        "pg_terminate_backend(pid1) must succeed"
    );
    assert!(
        admin
            .query_one("SELECT pg_terminate_backend($1)", &[&pid2])
            .unwrap()
            .get::<_, bool>(0),
        "pg_terminate_backend(pid2) must succeed"
    );
    let gone_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < gone_deadline {
        let alive: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE pid = ANY($1)",
                &[&vec![pid1, pid2]],
            )
            .unwrap()
            .get(0);
        if alive == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let new_pid: i32 = pg
        .run(false, |client| {
            client.batch_execute(
                "CREATE TABLE IF NOT EXISTS _pool_write_t (id INT PRIMARY KEY); \
                 INSERT INTO _pool_write_t VALUES (1) ON CONFLICT DO NOTHING;",
            )?;
            Ok(client.query_one("SELECT pg_backend_pid()", &[])?.get(0))
        })
        .expect(
            "next write after idle backend termination must transparently use a fresh connection",
        );
    assert!(new_pid != pid1 && new_pid != pid2);

    // 3. Prove statement_timeout triggers SQLSTATE 57014 (QUERY_CANCELED) on a slow query.
    let stmt_pg = PgStore::open_with_options(
        &db_url,
        &PgPoolOptions {
            pool_size: 2,
            statement_timeout_ms: 250,
            lock_timeout_ms: 5_000,
            allow_plaintext: true,
            ca_cert: None,
        },
    )
    .unwrap();
    let stmt_code = stmt_pg
        .run(false, |client| {
            let err = client
                .execute("SELECT pg_sleep(2)", &[])
                .expect_err("pg_sleep(2) must trip 250ms statement_timeout");
            Ok((err.code().cloned(), HubError::from(err)))
        })
        .unwrap();
    assert_eq!(
        stmt_code.0.as_ref(),
        Some(&SqlState::QUERY_CANCELED),
        "expected SQLSTATE 57014 (query_canceled), got {stmt_code:?}"
    );
    // The store error keeps the code, so an operator can tell a timeout from other failures.
    assert!(
        matches!(&stmt_code.1, HubError::Unavailable(m) if m.contains("(SQLSTATE 57014)")),
        "{:?}",
        stmt_code.1
    );

    // 4. Prove lock_timeout triggers SQLSTATE 55P03 (LOCK_NOT_AVAILABLE) on a contended row lock.
    let lock_pg = Arc::new(
        PgStore::open_with_options(
            &db_url,
            &PgPoolOptions {
                pool_size: 4,
                statement_timeout_ms: 5_000,
                lock_timeout_ms: 200,
                allow_plaintext: true,
                ca_cert: None,
            },
        )
        .unwrap(),
    );
    lock_pg
        .run(false, |client| {
            client.batch_execute(
                "CREATE TABLE IF NOT EXISTS _pool_lock_t (id INT PRIMARY KEY); \
                 INSERT INTO _pool_lock_t VALUES (1) ON CONFLICT DO NOTHING;",
            )?;
            Ok(())
        })
        .unwrap();
    let (locked_tx, locked_rx) = mpsc::channel();
    let (unlock_tx, unlock_rx) = mpsc::channel();
    let pg_holder = lock_pg.clone();
    let holder = std::thread::spawn(move || {
        pg_holder
            .run(false, |client| {
                let mut tx = client.transaction()?;
                tx.execute("SELECT id FROM _pool_lock_t WHERE id = 1 FOR UPDATE", &[])?;
                let _ = locked_tx.send(());
                let _ = unlock_rx.recv_timeout(Duration::from_secs(5));
                tx.commit()?;
                Ok(())
            })
            .unwrap();
    });
    locked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("holder acquired row lock");
    let lock_code = lock_pg
        .run(false, |client| {
            let mut tx = client.transaction()?;
            let err = tx
                .execute("SELECT id FROM _pool_lock_t WHERE id = 1 FOR UPDATE", &[])
                .expect_err("contended FOR UPDATE must trip 200ms lock_timeout");
            Ok(err.code().cloned())
        })
        .unwrap();
    let _ = unlock_tx.send(());
    holder.join().unwrap();
    assert_eq!(
        lock_code.as_ref(),
        Some(&SqlState::LOCK_NOT_AVAILABLE),
        "expected SQLSTATE 55P03 (lock_not_available), got {lock_code:?}"
    );

    // 4b. A lock timeout rolled the transaction back, so it is Busy, and a retrying write waits
    // out a holder that keeps the lock past one lock_timeout.
    let (locked_tx, locked_rx) = mpsc::channel();
    let (unlock_tx, unlock_rx) = mpsc::channel();
    let pg_holder = lock_pg.clone();
    let holder = std::thread::spawn(move || {
        pg_holder
            .run(false, |client| {
                let mut tx = client.transaction()?;
                tx.execute("SELECT id FROM _pool_lock_t WHERE id = 1 FOR UPDATE", &[])?;
                let _ = locked_tx.send(());
                let _ = unlock_rx.recv_timeout(Duration::from_secs(5));
                tx.commit()?;
                Ok(())
            })
            .unwrap();
    });
    locked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("holder acquired row lock");
    let lock_row = "SELECT id FROM _pool_lock_t WHERE id = 1 FOR UPDATE";
    assert!(matches!(
        lock_pg.run(false, |client| Ok(client
            .transaction()?
            .execute(lock_row, &[])?)),
        Err(HubError::Busy)
    ));
    let mut attempts = 0;
    lock_pg
        .run_retrying_busy(|client| {
            attempts += 1;
            if attempts == 2 {
                // The first attempt timed out while the holder kept the lock; release it now.
                let _ = unlock_tx.send(());
            }
            let mut tx = client.transaction()?;
            tx.execute(lock_row, &[])?;
            tx.commit()?;
            Ok(())
        })
        .expect("a retried write outlasts a lock held past one lock_timeout");
    holder.join().unwrap();
    assert!(attempts > 1, "the first attempt must have timed out");

    // 5. Prove HubState aligns concurrency limit with PgStore pool size (pool_size * 2).
    let dir = tempfile::tempdir().unwrap();
    let objects = Arc::new(LocalBackend::open(dir.path().join("objects")).unwrap());
    let pg_store: Arc<dyn Store> = pg.clone();
    let state = HubState::new(pg_store, objects);
    assert_eq!(state.permits.available_permits(), 8);
}

#[test]
fn pg_connects_over_tls_when_configured() {
    let Some(tls_url) = std::env::var("AGENTSCM_TEST_TLS_DATABASE_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("skipping TLS postgres test: AGENTSCM_TEST_TLS_DATABASE_URL unset");
        return;
    };
    let ca_cert = std::env::var("AGENTSCM_TEST_TLS_CA_CERT")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    let options = PgPoolOptions {
        pool_size: 2,
        ca_cert,
        ..Default::default()
    };
    let pg = PgStore::open_with_options(&tls_url, &options).expect("TLS postgres open");
    let ssl_active: bool = pg
        .run(true, |client| {
            Ok(client
                .query_one(
                    "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                    &[],
                )?
                .get(0))
        })
        .unwrap();
    assert!(ssl_active, "connection must be encrypted with TLS");
}
