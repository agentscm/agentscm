//! Synthetic forge, keys and temporary Git; no production transport escape exists.
use super::*;
use crate::backend::LocalBackend;
use crate::hub::connection::NewConnection;
use crate::hub::store::{self, ForgeIdentity, User, mint_bound_agent_token};
use crate::hub::validation_evidence::{ValidationSummaryConfig, persist_bundle};
use crate::hub::work_transition::WorkLifecycleReader;
use crate::local_validation::bundle::{EvidencePairV1, ValidationBundleV1};
use crate::local_validation::fetch::HostedTestTransport;
use crate::local_validation::*;
use crate::policy::issuers::{CommonControl, IssuerKeyRecord, IssuerRecord, issuer_key_id};
use ed25519_dalek::SigningKey;
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

#[path = "../../../tests/support/fake_github.rs"]
mod fake;

struct Fixture {
    root: TempDir,
    hub: HubState,
    conn: Connection,
    repo: ConnectedRepository,
    forge: fake::FakeGithub,
    agent: String,
    pull_owner: User,
    source: std::path::PathBuf,
    remote: std::path::PathBuf,
    base: String,
    head: String,
    registry: IssuerRegistrySnapshot,
    recipe: ValidationRecipe,
    policies: Vec<ValidationPolicy>,
    _transport: HostedTestTransport,
}
fn git(path: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("/usr/bin/git")
        .current_dir(path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Synthetic")
        .env("GIT_AUTHOR_EMAIL", "synthetic@example.invalid")
        .env("GIT_COMMITTER_NAME", "Synthetic")
        .env("GIT_COMMITTER_EMAIL", "synthetic@example.invalid")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Git fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}
impl Fixture {
    async fn new() -> Self {
        Self::with_key_expiry(i64::MAX as u64, 3600, None).await
    }
    async fn with_key_expiry(
        key_expiry: u64,
        max_age_seconds: u64,
        revoked_at_ms: Option<u64>,
    ) -> Self {
        Self::with_options(
            key_expiry,
            max_age_seconds,
            revoked_at_ms,
            [None, None],
            Some("change"),
        )
        .await
    }
    async fn with_options(
        key_expiry: u64,
        max_age_seconds: u64,
        revoked_at_ms: Option<u64>,
        exemptions: [Option<Vec<String>>; 2],
        changed_path: Option<&str>,
    ) -> Self {
        Self::build(
            key_expiry,
            max_age_seconds,
            revoked_at_ms,
            exemptions,
            changed_path,
            false,
        )
        .await
    }
    async fn build(
        key_expiry: u64,
        max_age_seconds: u64,
        revoked_at_ms: Option<u64>,
        exemptions: [Option<Vec<String>>; 2],
        changed_path: Option<&str>,
        app: bool,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        let key = SigningKey::from_bytes(&[7; 32]);
        let public = key
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let registry = IssuerRegistrySnapshot {
            version: 1,
            repository: "github.com/acme/widgets".into(),
            epoch: 1,
            issuers: vec![IssuerRecord {
                issuer_id: "maintainer".into(),
                trust_domain: "local".into(),
                common_control: CommonControl::Unknown {},
                allowed_check_kinds: vec![CHECK_KIND.into()],
                keys: vec![IssuerKeyRecord {
                    key_id: issuer_key_id(&public).unwrap(),
                    public_key_hex: public,
                    not_before_ms: 0,
                    not_after_ms: key_expiry,
                    revoked_at_ms,
                }],
            }],
        };
        let recipe = ValidationRecipe {
            recipe_id: "gate".into(),
            commands: vec![RecipeCommand {
                id: "test".into(),
                argv: vec!["true".into()],
                timeout_secs: 30,
                test_selection: None,
                paths: None,
            }],
            dependency_files: None,
            toolchain_probes: None,
            constituents: None,
        };
        let policies: Vec<_> = ["unit", "static"]
            .iter()
            .enumerate()
            .map(|(index, id)| ValidationPolicy {
                repository: registry.repository.clone(),
                recipe_sha256: recipe.sha256().unwrap(),
                required_services: Services {
                    postgres: false,
                    s3: false,
                },
                max_age_seconds,
                epoch: 1,
                exempt_paths: exemptions[index].clone(),
                check_id: Some((*id).into()),
            })
            .collect();
        let config = source.join(CONFIG_DIR);
        fs::create_dir_all(config.join("static")).unwrap();
        fs::write(config.join("checks.json"),r#"{"schema_version":1,"checks":[{"name":"Unit","dir":"."},{"name":"Static","dir":"static"}]}"#).unwrap();
        fs::write(
            config.join("registry.json"),
            serde_json::to_vec(&registry).unwrap(),
        )
        .unwrap();
        for (index, dir) in [".", "static"].iter().enumerate() {
            fs::write(
                config.join(dir).join("policy.json"),
                serde_json::to_vec(&policies[index]).unwrap(),
            )
            .unwrap();
            fs::write(
                config.join(dir).join("recipe.json"),
                serde_json::to_vec(&recipe).unwrap(),
            )
            .unwrap();
        }
        fs::write(source.join("base"), "base").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "base"]);
        let base = git(&source, &["rev-parse", "HEAD"]);
        if let Some(path) = changed_path {
            let path = source.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "first").unwrap();
        }
        git(&source, &["add", "."]);
        git(&source, &["commit", "--allow-empty", "-qm", "head"]);
        let head = git(&source, &["rev-parse", "HEAD"]);
        let remote = fake::bare_clone(root.path(), &source);
        git(&remote, &["update-ref", "refs/heads/main", &base]);
        git(&remote, &["update-ref", "refs/pull/1/head", &head]);
        let transport = HostedTestTransport::enter(&remote);
        let forge = fake::FakeGithub::start().await;
        forge.with(|s| {
            let mut repo = fake::Repo::new(42, "acme/widgets");
            repo.git = Some(remote.clone());
            let mut pull = fake::Pull::new(1, "topic", &["change"]);
            pull.head_sha = head.clone();
            repo.pulls.insert(1, pull);
            repo.branches.push(fake::Branch {
                name: "main".into(),
                sha: base.clone(),
                committed_at: "2026-01-01T00:00:00Z".into(),
            });
            s.repos.insert(42, repo);
            s.pats.insert(
                "synthetic-token".into(),
                ("publisher".into(), 7, [42].into()),
            );
            s.pushers.insert("synthetic-token".into(), [42].into());
            if app {
                s.installations.push(fake::Installation {
                    id: 99,
                    account: "acme".into(),
                    repos: vec![42],
                });
            }
        });
        let store = store::open(&format!(
            "sqlite://{}",
            root.path().join("hub.sqlite").display()
        ))
        .unwrap();
        let owner = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 7,
                },
                "publisher",
            )
            .unwrap();
        let pull_owner = store
            .upsert_user(
                &ForgeIdentity {
                    provider: "github".into(),
                    host: "github.com".into(),
                    user_id: 1,
                },
                "octocat",
            )
            .unwrap();
        let conn = store
            .insert_connection(
                &NewConnection {
                    id: store::new_connection_id().unwrap(),
                    provider: "github".into(),
                    host: "github.com".into(),
                    kind: if app { "app" } else { "pat" }.into(),
                    app_id: app.then_some(fake::APP_ID),
                    app_slug: app.then(|| fake::APP_SLUG.into()),
                    acts_as: (!app).then(|| "publisher".into()),
                },
                &owner.id,
            )
            .unwrap();
        let repo = store
            .upsert_repository(&conn.id, "github.com", 42, "acme/widgets", None, None)
            .unwrap();
        store
            .configure_validation_summary(&ValidationSummaryConfig {
                repository: repo.id.clone(),
                connection: conn.id.clone(),
                enabled: true,
            })
            .unwrap();
        let (agent, _, _) = mint_bound_agent_token(
            &*store,
            &owner.id,
            "synthetic",
            "acme/widgets",
            42,
            3600,
            false,
        )
        .unwrap();
        let secrets = root.path().join("secrets");
        if app {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;

            crate::hub::sync::prepare_secrets_dir(&secrets, true).unwrap();
            let mut file = fs::OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(secrets.join(format!("{}.json", conn.id)))
                .unwrap();
            write!(
                file,
                "{}",
                serde_json::json!({
                    "app_id": fake::APP_ID,
                    "slug": fake::APP_SLUG,
                    "client_id": "synthetic",
                    "client_secret": fake::CLIENT_SECRET,
                    "webhook_secret": fake::WEBHOOK_SECRET,
                    "pem": fake::private_pem(),
                })
            )
            .unwrap();
        }
        let config = crate::hub::sync::SyncConfig::from_lookup(
            "http://127.0.0.1:7332",
            secrets,
            30,
            |name| match name {
                "AGENTSCM_GITHUB_API_URL" => Some(forge.base.clone()),
                _ => None,
            },
        )
        .unwrap();
        let hub = HubState::new(
            store,
            Arc::new(LocalBackend::open(root.path().join("objects")).unwrap()),
        )
        .with_sync(crate::hub::sync::Sync::new(config).unwrap());
        if app {
            crate::hub::sync::start(&hub).await.unwrap();
        }
        Self {
            root,
            hub,
            conn,
            repo,
            forge,
            agent,
            pull_owner,
            source,
            remote,
            base,
            head,
            registry,
            recipe,
            policies,
            _transport: transport,
        }
    }
    fn submit(&self, check: usize, issued: u64, wrong_signature: bool) {
        self.submit_with_artifact_expiry(check, issued, wrong_signature, None);
    }
    fn submit_with_artifact_expiry(
        &self,
        check: usize,
        issued: u64,
        wrong_signature: bool,
        artifact_expiry: Option<u64>,
    ) {
        let key = SigningKey::from_bytes(&[7; 32]);
        let record = ValidationRecord {
            subject: GitValidationSubject {
                repository: self.registry.repository.clone(),
                commit: self.head.clone(),
                tree: git(&self.source, &["rev-parse", "HEAD^{tree}"]),
            },
            context: GitValidationContext {
                // The CLI's default `--base-ref main`, which the Hub must accept (#538).
                base_ref: "main".into(),
                merge_base: self.base.clone(),
            },
            base_tip: self.base.clone(),
            recipe_sha256: self.recipe.sha256().unwrap(),
            results: vec![CommandResult {
                id: "test".into(),
                argv: vec!["true".into()],
                exit_code: Some(0),
                stop: StopReason::Exited,
                duration_ms: 1,
                stdout_sha256: "a".repeat(64),
                stderr_sha256: "b".repeat(64),
                truncated: false,
                incomplete: false,
            }],
            not_required: vec![],
            selections: vec![],
            services: Services {
                postgres: false,
                s3: false,
            },
            platform: "synthetic".into(),
            toolchain: vec!["synthetic".into()],
            tree_unchanged_after: true,
        };
        let registry_digest = self.registry.digest().unwrap();
        let issuance = Issuance {
            issuer_id: "maintainer",
            key_id: &self.registry.issuers[0].keys[0].key_id,
            attempt_id: "synthetic",
            run_generation: 1,
            issued_at_ms: issued,
            expires_at_ms: issued + 86_400_000,
            issuer_registry_sha256: &registry_digest,
            dependencies: &[],
        };
        let (mut payload, record) =
            evidence_payload(&record, &self.recipe, &self.policies[check], &issuance).unwrap();
        payload.artifacts[0].expires_at_ms = artifact_expiry;
        let mut envelope = crate::evidence::sign_evidence(payload, &key).unwrap();
        if wrong_signature {
            envelope.signature_hex = "a".repeat(128);
        }
        let bundle = ValidationBundleV1 {
            version: 1,
            entries: vec![EvidencePairV1::new(
                &serde_json::to_vec(&envelope).unwrap(),
                &record,
            )],
        };
        let durable = persist_bundle(
            &*self.hub.objects,
            &self.repo.id,
            &self.registry.repository,
            &bundle,
        )
        .unwrap();
        self.hub
            .store
            .receive_validation_evidence(&self.agent, 1, &durable, super::super::store::unix_now())
            .unwrap();
    }
    async fn run(&self) -> Gh<()> {
        reconcile_repo(
            &self.hub,
            &self.conn,
            &self.repo,
            "synthetic-token",
            Some(1),
        )
        .await
    }
    fn journal(&self) -> ValidationPublication {
        self.hub
            .store
            .validation_publication(&self.repo.id, 1)
            .unwrap()
            .unwrap()
    }
    fn counts(&self) -> (usize, usize) {
        self.forge.with(|s| {
            (
                s.repos[&42].comments.get(&1).map_or(0, Vec::len),
                s.repos[&42].statuses.len(),
            )
        })
    }

    fn assert_pending_without_summary_update(&self, previous: (usize, usize)) {
        assert_eq!(self.journal().phase, PublicationPhase::Idle);
        assert_eq!(self.counts(), (previous.0, previous.1 + 2));
        self.forge.with(|s| {
            assert!(
                s.repos[&42]
                    .statuses
                    .iter()
                    .rev()
                    .take(2)
                    .all(|(_, v)| v["state"] == "pending")
            );
        });
    }
    fn reserve_preparation(&self) -> ValidationPublication {
        let old = self.journal();
        let mut preparing = old.clone();
        preparing.revision += 1;
        preparing.phase = PublicationPhase::Preparing;
        preparing.operation_id = digest("synthetic-reservation");
        preparing.body_sha256 = digest("unpublished");
        assert!(cas(&*self.hub.store, &self.repo.id, 1, Some(&old), &preparing).unwrap());
        preparing
    }
    fn now() -> u64 {
        super::super::store::unix_now() as u64 * 1000
    }
    fn advance(&mut self) {
        fs::write(self.source.join("change"), "second").unwrap();
        git(&self.source, &["add", "."]);
        git(&self.source, &["commit", "-qm", "second"]);
        self.head = git(&self.source, &["rev-parse", "HEAD"]);
        git(
            &self.source,
            &[
                "push",
                self.remote.to_str().unwrap(),
                &format!("{}:refs/pull/1/head", self.head),
            ],
        );
        self.forge.with(|s| {
            s.repos
                .get_mut(&42)
                .unwrap()
                .pulls
                .get_mut(&1)
                .unwrap()
                .head_sha = self.head.clone()
        });
    }

    fn notices(&self) -> Vec<crate::hub::notices::OwnerNotice> {
        self.hub
            .store
            .owner_notice_list(
                &WorkLifecycleReader::Person {
                    owner: &self.pull_owner,
                    repository: &self.repo.full_name,
                    repository_id: self.repo.repository_id,
                },
                None,
                100,
                super::super::store::unix_now(),
            )
            .unwrap()
            .notices
    }

    fn transition_trusted_config(&mut self, cause: InvalidationCause) {
        git(&self.source, &["checkout", "-q", &self.base]);
        match cause {
            InvalidationCause::Policy => {
                self.policies[0].epoch += 1;
                fs::write(
                    self.source.join(CONFIG_DIR).join("policy.json"),
                    serde_json::to_vec(&self.policies[0]).unwrap(),
                )
                .unwrap();
            }
            InvalidationCause::Recipe => {
                self.recipe.commands[0].timeout_secs += 1;
                self.policies[0].recipe_sha256 = self.recipe.sha256().unwrap();
                fs::write(
                    self.source.join(CONFIG_DIR).join("recipe.json"),
                    serde_json::to_vec(&self.recipe).unwrap(),
                )
                .unwrap();
                fs::write(
                    self.source.join(CONFIG_DIR).join("policy.json"),
                    serde_json::to_vec(&self.policies[0]).unwrap(),
                )
                .unwrap();
            }
            InvalidationCause::Registry => {
                self.registry.epoch += 1;
                fs::write(
                    self.source.join(CONFIG_DIR).join("registry.json"),
                    serde_json::to_vec(&self.registry).unwrap(),
                )
                .unwrap();
            }
        }
        git(&self.source, &["add", CONFIG_DIR]);
        git(
            &self.source,
            &["commit", "-qm", "trusted config transition"],
        );
        self.base = git(&self.source, &["rev-parse", "HEAD"]);
        git(
            &self.source,
            &[
                "push",
                self.remote.to_str().unwrap(),
                &format!("{}:refs/heads/main", self.base),
            ],
        );
        self.forge.with(|s| {
            s.repos
                .get_mut(&42)
                .unwrap()
                .branches
                .iter_mut()
                .find(|branch| branch.name == "main")
                .unwrap()
                .sha = self.base.clone();
        });
        git(&self.source, &["checkout", "-q", &self.head]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusted_transitions_notice_only_affected_current_attestations() {
    for cause in [
        InvalidationCause::Policy,
        InvalidationCause::Recipe,
        InvalidationCause::Registry,
    ] {
        let mut f = Fixture::new().await;
        let now = Fixture::now();
        f.submit(0, now, false);
        f.submit(1, now + 1, false);
        f.run().await.unwrap();
        assert!(f.notices().is_empty());

        f.transition_trusted_config(cause);
        f.run().await.unwrap();
        let notices = f.notices();
        assert_eq!(notices.len(), 1, "{cause:?}");
        assert!(notices[0].body.contains(cause.label()));
        assert!(notices[0].body.contains("Pull request #1"));
        assert!(notices[0].body.contains("local-validation/unit"));
        if cause == InvalidationCause::Registry {
            assert!(notices[0].body.contains("local-validation/static"));
        }

        // Scoped transitions leave the other requirement valid; every replay is idempotent.
        f.run().await.unwrap();
        assert_eq!(f.notices(), notices, "{cause:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_invalidation_is_deferred_until_current_inventory_reports_ready() {
    let mut f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    f.forge.with(|s| {
        s.repos
            .get_mut(&42)
            .unwrap()
            .pulls
            .get_mut(&1)
            .unwrap()
            .draft = true;
    });
    f.transition_trusted_config(InvalidationCause::Policy);
    f.run().await.unwrap();
    assert!(f.notices().is_empty());

    f.forge.with(|s| {
        s.repos
            .get_mut(&42)
            .unwrap()
            .pulls
            .get_mut(&1)
            .unwrap()
            .draft = false;
    });
    f.run().await.unwrap();
    assert_eq!(f.notices().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_or_unavailable_evidence_never_becomes_an_invalidation_notice() {
    {
        let mut stale = Fixture::new().await;
        stale.submit(0, Fixture::now(), false);
        stale.advance();
        stale.run().await.unwrap();
        assert!(stale.notices().is_empty());
    }

    let unavailable = Fixture::new().await;
    unavailable.submit(0, Fixture::now(), false);
    fs::remove_dir_all(unavailable.root.path().join("objects")).unwrap();
    unavailable.run().await.unwrap();
    assert!(unavailable.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_requirements_update_noop_and_new_head_keep_one_identity() {
    let mut f = Fixture::new().await;
    let now = Fixture::now();
    f.submit(0, now, false);
    f.run().await.unwrap();
    let first = f.journal().comment_id;
    assert_eq!(f.counts(), (1, 4));
    f.forge.with(|s| {
        let statuses = &s.repos[&42].statuses;
        assert_eq!(statuses[2].1["state"], "success");
        assert_eq!(statuses[3].1["state"], "pending");
    });
    f.submit(1, now + 1, false);
    f.run().await.unwrap();
    assert_eq!(f.journal().comment_id, first);
    let counts = f.counts();
    f.run().await.unwrap();
    assert_eq!(f.counts(), counts);
    f.advance();
    f.run().await.unwrap();
    assert_eq!(f.journal().comment_id, first);
    f.forge.with(|s| {
        let repo = &s.repos[&42];
        assert!(
            repo.statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        );
        assert!(repo.comments[&1][0].body.contains("none for current head"));
    });
    f.submit(0, now + 2, false);
    f.submit(1, now + 3, false);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "success")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_comment_reply_recovers_exact_marker_without_duplicate() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| s.lose_next_comment_reply = true);
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Attempting);
    let counts = f.counts();
    f.run().await.unwrap();
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(f.counts(), counts);
    f.run().await.unwrap();
    assert_eq!(f.counts(), counts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_status_never_retries_or_creates_comment() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| s.lose_next_status_reply = true);
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Attempting);
    let counts = f.counts();
    assert_eq!(counts, (0, 1));
    assert!(f.run().await.is_err());
    assert_eq!(f.counts(), counts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_status_is_recorded_with_its_context_for_admins() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    let context = f.policies[0].status_context();
    f.forge.with(|s| {
        s.reject_status_contexts.insert(context.clone(), 403);
    });
    let error = format!("{:?}", f.run().await.unwrap_err());
    assert!(error.contains(&context), "{error}");
    let refusal = last_refusal(&f.repo.id).expect("refusal recorded");
    assert_eq!(refusal["status"], 403);
    assert_eq!(refusal["context"], context.as_str());
    // The first write of a new attempt is the pending invalidation of its status slots.
    assert_eq!(
        refusal["reason"], "validation_invalidation_refused",
        "{refusal}"
    );
    assert_eq!(f.counts().0, 0, "no summary comment after a refused status");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_comment_with_rate_limit_headers_is_recorded() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| s.reject_comments = Some(403));
    assert!(f.run().await.is_err());
    let refusal = last_refusal(&f.repo.id).expect("refusal recorded");
    assert_eq!(refusal["reason"], "validation_comment_refused", "{refusal}");
    assert_eq!(refusal["status"], 403);
    assert_eq!(refusal["context"], serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_status_releases_the_journal_and_publishes_once_fixed() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    let context = f.policies[0].status_context();
    f.forge.with(|s| {
        s.reject_status_contexts.insert(context.clone(), 403);
    });
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert!(f.run().await.is_err(), "still refused: no comment yet");
    assert_eq!(f.counts().0, 0);
    f.forge.with(|s| s.reject_status_contexts.clear());
    f.run().await.unwrap();
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(f.counts().0, 1);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1, "no duplicate summary comment");
}

fn last_state(f: &Fixture, context: &str) -> Option<serde_json::Value> {
    f.forge.with(|s| {
        s.repos[&42]
            .statuses
            .iter()
            .rev()
            .find(|(_, v)| v["context"] == context)
            .map(|(_, v)| v["state"].clone())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_verdict_status_releases_and_invalidates_sent_statuses() {
    for code in [404, 422] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        // The pending invalidation is accepted; the verdict is refused.
        f.forge.with(|s| s.reject_non_pending_statuses = Some(code));
        assert!(f.run().await.is_err());
        assert_eq!(f.journal().phase, PublicationPhase::Idle);
        let refusal = last_refusal(&f.repo.id).expect("refusal recorded");
        assert_eq!(refusal["reason"], "validation_status_refused", "{refusal}");
        assert_eq!(refusal["status"], code);
        for policy in &f.policies {
            let context = policy.status_context();
            assert_eq!(last_state(&f, &context), Some("pending".into()), "{code}");
        }
        f.forge.with(|s| s.reject_non_pending_statuses = None);
        f.run().await.unwrap();
        assert_eq!(f.counts().0, 1, "{code}");
        assert_eq!(
            last_state(&f, &f.policies[0].status_context()),
            Some("success".into())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_comment_edit_releases_and_edits_once_fixed() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1);
    let body = || f.forge.with(|s| s.repos[&42].comments[&1][0].body.clone());
    let before = body();
    f.submit(1, Fixture::now(), false);
    f.forge.with(|s| s.reject_comment_edits = Some(403));
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(body(), before);
    f.forge.with(|s| s.reject_comment_edits = None);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1, "edited, not duplicated");
    assert_ne!(body(), before);
    assert_eq!(
        last_state(&f, &f.policies[1].status_context()),
        Some("success".into())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_comment_releases_the_journal_and_publishes_once_fixed() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| s.reject_comments = Some(403));
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    let context = f.policies[0].status_context();
    // The statuses the refused attempt sent were invalidated before the release.
    f.forge.with(|s| {
        let last = s.repos[&42]
            .statuses
            .iter()
            .rev()
            .find(|(_, v)| v["context"] == context.as_str())
            .map(|(_, v)| v["state"].clone());
        assert_eq!(last, Some("pending".into()));
    });
    f.forge.with(|s| s.reject_comments = None);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1);
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1, "no duplicate summary comment");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_marker_is_never_adopted_and_wrong_signature_cannot_pass() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), true);
    f.forge.with(|s| {
        s.repos.get_mut(&42).unwrap().comments.insert(
            1,
            vec![fake::Comment {
                id: 99,
                body: format!("{}forged -->", MARKER),
                author: "outsider".into(),
                author_association: "OWNER".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                html_url: None,
            }],
        )
    });
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 2);
    assert_ne!(f.journal().comment_id, Some(99));
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .all(|(_, v)| v["state"] != "success")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_archive_invalidates_previously_green_contexts() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.submit(1, Fixture::now() + 1, false);
    f.run().await.unwrap();
    fs::remove_dir_all(f.root.path().join("objects")).unwrap();
    f.run().await.unwrap();
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        );
        assert!(
            s.repos[&42].comments[&1][0]
                .body
                .contains("Verification unavailable")
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn definite_deleted_comment_recreates_after_complete_discovery() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    let first = f.journal().comment_id;
    f.forge.with(|s| {
        s.repos
            .get_mut(&42)
            .unwrap()
            .comments
            .get_mut(&1)
            .unwrap()
            .clear()
    });
    f.run().await.unwrap();
    assert_eq!(f.counts().0, 1);
    assert!(f.journal().comment_id.is_some());
    // The fake may reuse deleted numeric IDs; production's ID is retained in either case.
    assert!(first.is_some());
}

#[test]
fn renderer_bounds_history_and_escapes_requirement_text() {
    let snapshot = ValidationSnapshot {
        config: None,
        generation: 1000,
        entries: (1..=1000)
            .map(
                |generation| super::super::validation_evidence::ValidationEvidenceReceipt {
                    repository: "repo".into(),
                    proposal: 1,
                    generation,
                    bundle_sha256: "a".repeat(64),
                    received_at: 0,
                    received_by: "synthetic".into(),
                    state: "received_unverified".into(),
                },
            )
            .collect(),
    };
    let body = render(
        &[Row {
            requirement: "<script>|".into(),
            state: VerdictState::Pending,
            reason: "missing".into(),
            head: None,
            omissions: vec![],
        }],
        &snapshot,
        None,
    )
    .unwrap();
    assert!(body.len() < 6000);
    assert!(!body.contains("<script>"));
    assert!(body.contains("1000 submitted generations"));
    assert_eq!(body.matches("## Local validation").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_change_during_status_sequence_invalidates_and_releases_owner() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.submit(1, Fixture::now() + 1, false);
    f.forge
        .with(|s| s.advance_base_after_status_count = Some((3, f.head.clone())));
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(f.counts().0, 0);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .any(|(_, v)| v["state"] == "success")
        );
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_workers_cannot_send_duplicate_summaries() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    let (a, b) = tokio::join!(f.run(), f.run());
    // A worker observing the other owner's in-flight Attempting state reports
    // blocked. At least one worker completes or safely fences a preparation.
    assert!(a.is_ok() || b.is_ok());
    // A preparation may be fenced by the other worker; a later poll completes it.
    for _ in 0..3 {
        f.run().await.unwrap();
    }
    assert_eq!(f.counts().0, 1);
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_head_across_bases_cannot_pass() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.submit(1, Fixture::now() + 1, false);
    f.forge.with(|s| {
        let repo = s.repos.get_mut(&42).unwrap();
        let mut pull = repo.pulls[&1].clone();
        pull.number = 2;
        pull.base_ref = "release".into();
        repo.pulls.insert(2, pull);
    });
    f.run().await.unwrap();
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_receipt_inventory_uses_fence_only_to_invalidate() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    let db = rusqlite::Connection::open(f.root.path().join("hub.sqlite")).unwrap();
    db.execute("DELETE FROM hub_validation_evidence", [])
        .unwrap();
    assert!(
        f.hub
            .store
            .validation_snapshot(&f.repo.id, 1, MAX_RECEIPTS)
            .is_err()
    );
    assert_eq!(
        f.hub
            .store
            .validation_fence(&f.repo.id, 1)
            .unwrap()
            .generation,
        1
    );
    f.run().await.unwrap();
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_discovery_cannot_preserve_old_green_statuses() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    f.forge
        .with(|s| s.arrayless_path = Some("/comments".into()));
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_pull_does_not_block_later_repository_pulls() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| s.lose_next_status_reply = true);
    assert!(f.run().await.is_err());
    git(&f.remote, &["update-ref", "refs/pull/2/head", &f.base]);
    f.forge.with(|s| {
        let repo = s.repos.get_mut(&42).unwrap();
        let mut pull = fake::Pull::new(2, "other", &[]);
        pull.head_sha = f.base.clone();
        repo.pulls.insert(2, pull);
    });
    assert!(
        reconcile_repo(&f.hub, &f.conn, &f.repo, "synthetic-token", None)
            .await
            .is_err()
    );
    assert_eq!(f.journal().phase, PublicationPhase::Attempting);
    assert!(
        f.hub
            .store
            .validation_publication(&f.repo.id, 2)
            .unwrap()
            .unwrap()
            .comment_id
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_outer_pull_inventory_invalidates_known_idle_journals() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    let first = store_call(|| {
        f.hub
            .store
            .validation_publication_proposals(&f.repo.id, 0, None, 1)
    })
    .unwrap();
    assert_eq!(first.proposals, vec![1]);
    assert_eq!(first.through, 1);
    assert!(
        store_call(|| f.hub.store.validation_publication_proposals(
            &f.repo.id,
            1,
            Some(first.through),
            1
        ))
        .unwrap()
        .proposals
        .is_empty()
    );
    f.forge.with(|s| {
        let repo = s.repos.get_mut(&42).unwrap();
        for number in 2..=301 {
            repo.pulls
                .insert(number, fake::Pull::new(number, "synthetic", &[]));
        }
    });
    assert!(
        reconcile_repo(&f.hub, &f.conn, &f.repo, "synthetic-token", None)
            .await
            .is_err()
    );
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_outer_inventory_invalidates_prior_green() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    f.forge.with(|s| s.arrayless_path = Some("/pulls".into()));
    assert!(
        reconcile_repo(&f.hub, &f.conn, &f.repo, "synthetic-token", None)
            .await
            .is_err()
    );
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_later_inventory_page_cannot_hide_shared_head() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.forge.with(|s| {
        let repo = s.repos.get_mut(&42).unwrap();
        for number in 2..=101 {
            let mut pull = fake::Pull::new(number, "other", &[]);
            pull.head_sha = f.head.clone();
            repo.pulls.insert(number, pull);
        }
        s.arrayless_query = Some("pulls?state=open&per_page=100&page=2".into());
    });
    assert!(f.run().await.is_err());
    assert_eq!(f.counts(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_after_preparation_or_success_invalidates_and_releases() {
    for kind in [
        "envelope",
        "policy",
        "key",
        "revoked",
        "artifact",
        "uncertain",
    ] {
        for passed_guards in 0..=2 {
            let now = Fixture::now();
            let f = Fixture::with_key_expiry(
                if kind == "key" {
                    now + 1000
                } else {
                    i64::MAX as u64
                },
                if kind == "envelope" { 172800 } else { 3600 },
                (kind == "revoked").then_some(now + 1000),
            )
            .await;
            f.submit_with_artifact_expiry(
                0,
                now,
                false,
                (kind == "artifact").then_some(now + 1000),
            );
            f.submit_with_artifact_expiry(
                1,
                now,
                false,
                (kind == "artifact").then_some(now + 1000),
            );
            let later = match kind {
                "envelope" => EvaluationClock::Known {
                    unix_ms: now + 86_400_001,
                },
                "policy" => EvaluationClock::Known {
                    unix_ms: now + 3_600_001,
                },
                "key" | "revoked" | "artifact" => EvaluationClock::Known {
                    unix_ms: now + 1001,
                },
                _ => EvaluationClock::Uncertain,
            };
            TEST_CLOCKS.with(|clocks| {
                let mut clocks = clocks.borrow_mut();
                clocks.clear();
                clocks.extend(std::iter::repeat_n(
                    EvaluationClock::Known { unix_ms: now },
                    2 + 2 * passed_guards,
                ));
                clocks.push_back(later);
            });
            assert!(f.run().await.is_err(), "{kind}/{passed_guards}");
            assert_eq!(f.journal().phase, PublicationPhase::Idle);
            assert_eq!(f.counts().0, 0);
            f.forge.with(|s| {
                let statuses = &s.repos[&42].statuses;
                assert_eq!(
                    statuses
                        .iter()
                        .filter(|(_, v)| v["state"] == "success")
                        .count(),
                    passed_guards
                );
                assert!(
                    statuses
                        .iter()
                        .rev()
                        .take(2)
                        .all(|(_, v)| v["state"] == "pending")
                );
            });
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_rename_updates_the_existing_validation_summary_on_poll() {
    let f = Fixture::build(
        i64::MAX as u64,
        3600,
        None,
        [None, None],
        Some("change"),
        true,
    )
    .await;
    let now = Fixture::now();
    f.submit(0, now, false);
    assert_eq!(crate::hub::sync::poll_once(&f.hub).await.unwrap().len(), 1);
    let id = f.journal().comment_id.unwrap();
    let original = f.forge.with(|s| {
        let comment = &mut s.repos.get_mut(&42).unwrap().comments.get_mut(&1).unwrap()[0];
        assert_eq!(comment.author, format!("{}[bot]", fake::APP_SLUG));
        comment.author = "renamed-app[bot]".into();
        s.app_slug = Some("renamed-app".into());
        comment.body.clone()
    });
    f.submit(1, now + 1, false);
    assert_eq!(crate::hub::sync::poll_once(&f.hub).await.unwrap().len(), 1);
    assert_eq!(f.journal().comment_id, Some(id));
    let stored = f.hub.store.connection(&f.conn.id).unwrap().unwrap();
    assert_eq!(stored.app_slug.as_deref(), Some("renamed-app"));
    f.forge.with(|s| {
        let repo = &s.repos[&42];
        assert_eq!(repo.comments[&1].len(), 1);
        assert_ne!(repo.comments[&1][0].body, original);
        assert_eq!(repo.comments[&1][0].author, "renamed-app[bot]");
        assert!(s.requests.iter().any(|request| {
            request.method == "PATCH"
                && request.path_and_query == format!("/repos/acme/widgets/issues/comments/{id}")
        }));
        assert!(
            repo.statuses
                .iter()
                .rev()
                .take(2)
                .all(|(_, status)| status["state"] == "success")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_inventory_entry_cannot_hide_shared_head() {
    for sha in [String::new(), "A".repeat(40)] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        f.run().await.unwrap();
        f.forge.with(|s| {
            let mut pull = fake::Pull::new(2, "other", &[]);
            pull.head_sha = sha;
            s.repos.get_mut(&42).unwrap().pulls.insert(2, pull);
        });
        assert!(f.run().await.is_err());
        assert_eq!(f.journal().phase, PublicationPhase::Idle);
        f.forge.with(|s| {
            assert!(
                s.repos[&42]
                    .statuses
                    .iter()
                    .rev()
                    .take(2)
                    .all(|(_, v)| v["state"] == "pending")
            )
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_recheck_failure_or_change_invalidates_prior_green() {
    for kind in ["read", "source", "configuration", "configuration_read"] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        f.submit(1, Fixture::now(), false);
        f.run().await.unwrap();
        let counts = f.counts();
        // New evidence makes an otherwise identical completed plan publish again.
        f.submit(0, Fixture::now() + 1, false);
        let forge = f.forge.state.clone();
        TEST_PREPARING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                let mut state = forge.lock().unwrap();
                match kind {
                    "read" => state.arrayless_path = Some("/pulls/1".into()),
                    "source" => {
                        state
                            .repos
                            .get_mut(&42)
                            .unwrap()
                            .pulls
                            .get_mut(&1)
                            .unwrap()
                            .head_sha = "a".repeat(40)
                    }
                    "configuration" => {
                        state.repos.get_mut(&42).unwrap().default_branch = Some("other".into())
                    }
                    _ => state.repos.get_mut(&42).unwrap().default_branch = None,
                }
            }))
        });
        assert!(f.run().await.is_err(), "{kind}");
        f.assert_pending_without_summary_update(counts);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_receipt_before_attempting_cas_invalidates_prior_green() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.submit(1, Fixture::now(), false);
    f.run().await.unwrap();
    let counts = f.counts();
    f.submit(0, Fixture::now() + 1, false);
    let mut bundle = ValidationBundleV1 {
        version: 1,
        entries: Vec::new(),
    };
    // Use a valid new signed archive, captured from the existing snapshot, with
    // a distinct carrier digest by including both checks.
    let entries = f
        .hub
        .store
        .validation_snapshot(&f.repo.id, 1, MAX_RECEIPTS)
        .unwrap()
        .entries;
    for receipt in &entries[..2] {
        bundle
            .entries
            .extend(read_bundle(&*f.hub.objects, receipt).unwrap().entries);
    }
    let durable =
        persist_bundle(&*f.hub.objects, &f.repo.id, &f.registry.repository, &bundle).unwrap();
    let agent = f.agent.clone();
    TEST_BEFORE_ATTEMPT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |hub| {
            hub.store
                .receive_validation_evidence(&agent, 1, &durable, super::super::store::unix_now())
                .unwrap();
        }))
    });
    f.run().await.unwrap();
    f.assert_pending_without_summary_update(counts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_before_reservation_or_unchanged_return_invalidates_prior_green() {
    for changed in [false, true] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        f.submit(1, Fixture::now(), false);
        f.run().await.unwrap();
        let counts = f.counts();
        if changed {
            f.submit(0, Fixture::now() + 1, false);
        }
        let mut bundle = ValidationBundleV1 {
            version: 1,
            entries: Vec::new(),
        };
        // Use a valid new signed archive, captured from the existing snapshot, with
        // a distinct carrier digest by including both checks.
        let entries = f
            .hub
            .store
            .validation_snapshot(&f.repo.id, 1, MAX_RECEIPTS)
            .unwrap()
            .entries;
        for receipt in &entries[..2] {
            bundle
                .entries
                .extend(read_bundle(&*f.hub.objects, receipt).unwrap().entries);
        }
        let durable =
            persist_bundle(&*f.hub.objects, &f.repo.id, &f.registry.repository, &bundle).unwrap();
        let agent = f.agent.clone();
        TEST_BEFORE_RESERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |hub| {
                hub.store
                    .receive_validation_evidence(
                        &agent,
                        1,
                        &durable,
                        super::super::store::unix_now(),
                    )
                    .unwrap();
            }))
        });
        f.run().await.unwrap();
        f.assert_pending_without_summary_update(counts);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_preparing_recovery_invalidates_prior_green_in_same_sweep() {
    for drift in [false, true] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        f.submit(1, Fixture::now(), false);
        f.run().await.unwrap();
        let counts = f.counts();
        f.reserve_preparation();
        if drift {
            f.submit(0, Fixture::now() + 1, false);
        }
        f.run().await.unwrap();
        f.assert_pending_without_summary_update(counts);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_preparation_cas_does_not_reset_or_invalidate_attempting_owner() {
    let f = Fixture::new().await;
    f.submit(0, Fixture::now(), false);
    f.run().await.unwrap();
    let counts = f.counts();
    let preparing = f.reserve_preparation();
    let mut attempt = preparing.clone();
    attempt.revision += 1;
    attempt.phase = PublicationPhase::Attempting;
    assert!(cas(&*f.hub.store, &f.repo.id, 1, Some(&preparing), &attempt).unwrap());
    abort_preparation(
        &f.hub,
        &f.repo,
        "synthetic-token",
        f.hub.sync.api().unwrap(),
        1,
        &preparing,
    )
    .await
    .unwrap();
    assert_eq!(f.journal(), attempt);
    assert_eq!(f.counts(), counts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsigned_exempt_source_is_not_required_per_requirement() {
    for (exemptions, expected) in [
        (
            [Some(vec!["docs/**".into()]), Some(vec!["docs/**".into()])],
            ["success", "success"],
        ),
        ([Some(vec!["docs/**".into()]), None], ["success", "pending"]),
        ([None, None], ["pending", "pending"]),
    ] {
        let f = Fixture::with_options(
            i64::MAX as u64,
            3600,
            None,
            exemptions,
            Some("docs/guide.md"),
        )
        .await;
        f.run().await.unwrap();
        f.forge.with(|s| {
            let repo = &s.repos[&42];
            for (index, state) in expected.iter().enumerate() {
                assert_eq!(repo.statuses[2 + index].1["state"], *state);
            }
            let body = &repo.comments[&1][0].body;
            if expected.contains(&"success") {
                assert!(body.contains("not required&#x3a; only exempt paths changed"));
                assert!(body.contains(&f.head));
                assert!(body.contains("0 submitted generations"));
            }
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_inputs_empty_diff_and_shared_head_never_exempt() {
    for path in [
        Some(".github/local-validation/new.json"),
        Some(DEFAULT_VERIFIER_WORKFLOW),
        None,
        Some("docs/guide.md"),
    ] {
        let f = Fixture::with_options(
            i64::MAX as u64,
            3600,
            None,
            [Some(vec!["**".into()]), Some(vec!["**".into()])],
            path,
        )
        .await;
        if path == Some("docs/guide.md") {
            f.forge.with(|s| {
                let repo = s.repos.get_mut(&42).unwrap();
                let mut pull = repo.pulls[&1].clone();
                pull.number = 2;
                repo.pulls.insert(2, pull);
            });
        }
        f.run().await.unwrap();
        f.forge.with(|s| {
            assert!(
                s.repos[&42]
                    .statuses
                    .iter()
                    .all(|(_, v)| v["state"] == "pending")
            )
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exempt_source_change_before_verdict_cannot_pass() {
    let f = Fixture::with_options(
        i64::MAX as u64,
        3600,
        None,
        [Some(vec!["docs/**".into()]), Some(vec!["docs/**".into()])],
        Some("docs/guide.md"),
    )
    .await;
    f.forge
        .with(|s| s.advance_base_after_status_count = Some((2, f.head.clone())));
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(f.counts().0, 0);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_archives_do_not_suppress_independent_source_exemptions() {
    for inventory_missing in [false, true] {
        for mixed in [false, true] {
            let f = Fixture::with_options(
                i64::MAX as u64,
                3600,
                None,
                [
                    Some(vec!["docs/**".into()]),
                    (!mixed).then(|| vec!["docs/**".into()]),
                ],
                Some("docs/guide.md"),
            )
            .await;
            f.submit(0, Fixture::now(), false);
            if inventory_missing {
                let db = rusqlite::Connection::open(f.root.path().join("hub.sqlite")).unwrap();
                db.execute("DELETE FROM hub_validation_evidence", [])
                    .unwrap();
            } else {
                fs::remove_dir_all(f.root.path().join("objects")).unwrap();
            }
            f.run().await.unwrap();
            assert_eq!(f.journal().phase, PublicationPhase::Idle);
            f.forge.with(|s| {
                let repo = &s.repos[&42];
                assert_eq!(repo.statuses[2].1["state"], "success");
                assert_eq!(
                    repo.statuses[3].1["state"],
                    if mixed { "pending" } else { "success" }
                );
                let body = &repo.comments[&1][0].body;
                assert!(body.contains("Verification unavailable"));
                assert!(body.contains("not required&#x3a; only exempt paths changed"));
                assert!(body.contains(&f.head));
            });
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_evidence_exemption_still_rechecks_trusted_configuration() {
    let f = Fixture::with_options(
        i64::MAX as u64,
        3600,
        None,
        [Some(vec!["docs/**".into()]), Some(vec!["docs/**".into()])],
        Some("docs/guide.md"),
    )
    .await;
    f.submit(0, Fixture::now(), false);
    fs::remove_dir_all(f.root.path().join("objects")).unwrap();
    let forge = f.forge.state.clone();
    TEST_PREPARING.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            forge
                .lock()
                .unwrap()
                .repos
                .get_mut(&42)
                .unwrap()
                .default_branch = Some("other".into());
        }))
    });
    assert!(f.run().await.is_err());
    assert_eq!(f.journal().phase, PublicationPhase::Idle);
    assert_eq!(f.counts().0, 0);
    f.forge.with(|s| {
        assert!(
            s.repos[&42]
                .statuses
                .iter()
                .all(|(_, v)| v["state"] == "pending")
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reservation_race_preserves_another_attempting_owner() {
    for changed in [false, true] {
        let f = Fixture::new().await;
        f.submit(0, Fixture::now(), false);
        f.submit(1, Fixture::now(), false);
        f.run().await.unwrap();
        let counts = f.counts();
        if changed {
            f.submit(0, Fixture::now() + 1, false);
        }
        let repo = f.repo.id.clone();
        TEST_BEFORE_RESERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |hub| {
                let old = hub.store.validation_publication(&repo, 1).unwrap().unwrap();
                let mut next = old.clone();
                next.revision += 1;
                next.evidence_generation = hub.store.validation_fence(&repo, 1).unwrap().generation;
                next.operation_id = digest("competing-operation");
                next.phase = PublicationPhase::Preparing;
                assert!(cas(&*hub.store, &repo, 1, Some(&old), &next).unwrap());
                let preparing = next.clone();
                next.revision += 1;
                next.phase = PublicationPhase::Attempting;
                assert!(cas(&*hub.store, &repo, 1, Some(&preparing), &next).unwrap());
            }));
        });
        f.run().await.unwrap();
        assert_eq!(f.journal().phase, PublicationPhase::Attempting);
        assert_eq!(f.counts(), counts);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verification_setup_failures_name_the_failed_step() {
    // 1. Default-branch lookup failure.
    {
        let f = Fixture::new().await;
        f.forge.with(|s| {
            s.repos.get_mut(&42).unwrap().default_branch = None;
        });
        f.run().await.unwrap();
        f.forge.with(|s| {
            let body = &s.repos[&42].comments[&1][0].body;
            assert!(
                body.contains("Verification unavailable: default branch lookup failed."),
                "unexpected body: {body}"
            );
        });
    }

    // 2. Default-branch pin failure (branch missing from git remote).
    {
        let f = Fixture::new().await;
        f.forge.with(|s| {
            s.repos.get_mut(&42).unwrap().default_branch = Some("no-such-branch".into());
        });
        f.run().await.unwrap();
        f.forge.with(|s| {
            let body = &s.repos[&42].comments[&1][0].body;
            assert!(
                body.contains("Verification unavailable: default branch pin failed."),
                "unexpected body: {body}"
            );
        });
    }

    // 3. PR fetch failure (refs/pull/1/head missing from git remote).
    {
        let f = Fixture::new().await;
        git(&f.remote, &["update-ref", "-d", "refs/pull/1/head"]);
        f.run().await.unwrap();
        f.forge.with(|s| {
            let body = &s.repos[&42].comments[&1][0].body;
            assert!(
                body.contains("Verification unavailable: PR fetch failed."),
                "unexpected body: {body}"
            );
        });
    }
}
