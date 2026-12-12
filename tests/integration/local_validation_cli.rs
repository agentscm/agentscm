//! `local-validation` CLI against a synthetic Git repository. Synthetic keys only.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agentscm::local_validation::{
    CHECK_KIND, RecipeCommand, Services, TestSelection, TestSelectionRule, ValidationPolicy,
    ValidationRecipe, comment,
};
use agentscm::policy::issuers::{
    CommonControl, IssuerKeyRecord, IssuerRecord, IssuerRegistrySnapshot, issuer_key_id,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::SigningKey;
use serde_json::Value;

struct Fixture {
    dir: tempfile::TempDir,
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn command(id: &str, script: &str, timeout_secs: u64) -> RecipeCommand {
    RecipeCommand {
        id: id.into(),
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_secs,
        test_selection: None,
        paths: None,
    }
}

impl Fixture {
    fn new(commands: Vec<RecipeCommand>) -> Self {
        Self::with_recipe(commands, None, None)
    }

    fn with_recipe(
        commands: Vec<RecipeCommand>,
        dependency_files: Option<Vec<String>>,
        toolchain_probes: Option<Vec<Vec<String>>>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        fs::write(repo.join("Cargo.lock"), "# synthetic lock\n").unwrap();
        fs::write(repo.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        fs::write(repo.join("b.txt"), "b").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "work"]);

        let key = SigningKey::from_bytes(&[7; 32]);
        fs::write(root.join("key"), [7; 32]).unwrap();
        fs::set_permissions(root.join("key"), fs::Permissions::from_mode(0o600)).unwrap();
        let public_key_hex: String = key
            .verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let registry = IssuerRegistrySnapshot {
            version: 1,
            repository: "repo-1".into(),
            epoch: 1,
            issuers: vec![IssuerRecord {
                issuer_id: "maintainer".into(),
                trust_domain: "local".into(),
                common_control: CommonControl::Unknown {},
                allowed_check_kinds: vec![CHECK_KIND.into()],
                keys: vec![IssuerKeyRecord {
                    key_id: issuer_key_id(&public_key_hex).unwrap(),
                    public_key_hex,
                    not_before_ms: 0,
                    not_after_ms: 4_000_000_000_000,
                    revoked_at_ms: None,
                }],
            }],
        };
        let recipe = ValidationRecipe {
            recipe_id: "gate".into(),
            commands,
            dependency_files,
            toolchain_probes,
            constituents: None,
        };
        let policy = ValidationPolicy {
            repository: "repo-1".into(),
            recipe_sha256: recipe.sha256().unwrap(),
            required_services: Services {
                postgres: false,
                s3: false,
            },
            max_age_seconds: 3600,
            epoch: 1,
            exempt_paths: None,
            check_id: None,
        };
        fs::write(
            root.join("registry.json"),
            serde_json::to_vec(&registry).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("recipe.json"),
            serde_json::to_vec(&recipe).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("policy.json"),
            serde_json::to_vec(&policy).unwrap(),
        )
        .unwrap();
        Self { dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn repo(&self) -> PathBuf {
        self.root().join("repo")
    }

    fn state(&self) -> PathBuf {
        self.root().join("state")
    }

    fn cli(&self, args: &[&str]) -> Output {
        let data = self.root().join("data");
        Command::new(env!("CARGO_BIN_EXE_agentscm"))
            .args(["--no-telemetry", "--data-dir"])
            .arg(data)
            .arg("local-validation")
            .args(args)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root().join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("GH_TOKEN", "synthetic-secret")
            .output()
            .unwrap()
    }

    fn run(&self) -> Output {
        let root = self.root();
        let p = |n: &str| root.join(n).to_str().unwrap().to_owned();
        self.cli(&[
            "run",
            "--repo",
            self.repo().to_str().unwrap(),
            "--recipe",
            &p("recipe.json"),
            "--policy",
            &p("policy.json"),
            "--registry",
            &p("registry.json"),
            "--key-file",
            &p("key"),
            "--issuer-id",
            "maintainer",
            "--state-dir",
            self.state().to_str().unwrap(),
        ])
    }

    /// Runs `run` and returns the envelope digest and exit code.
    fn attest(&self) -> (String, i32) {
        let out = self.run();
        let json: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        (
            json["envelope_sha256"].as_str().unwrap().into(),
            out.status.code().unwrap(),
        )
    }

    fn show_to_file(&self, sha: &str, name: &str) -> PathBuf {
        let out = self.cli(&[
            "show",
            "--state-dir",
            self.state().to_str().unwrap(),
            "--attestation",
            sha,
        ]);
        assert!(out.status.success());
        let path = self.root().join(name);
        fs::write(&path, &out.stdout).unwrap();
        path
    }

    fn verify(&self, body: &Path, repository: &str) -> (i32, Value) {
        self.verify_all(&[body], repository)
    }

    /// Bodies oldest first.
    fn verify_all(&self, bodies: &[&Path], repository: &str) -> (i32, Value) {
        let root = self.root();
        let mut args = vec!["verify"];
        for body in bodies {
            args.extend(["--comment-body", body.to_str().unwrap()]);
        }
        let out = self.cli(
            &[
                &args[..],
                &[
                    "--policy",
                    root.join("policy.json").to_str().unwrap(),
                    "--registry",
                    root.join("registry.json").to_str().unwrap(),
                    "--recipe",
                    root.join("recipe.json").to_str().unwrap(),
                    "--repo",
                    self.repo().to_str().unwrap(),
                    "--repository",
                    repository,
                ][..],
            ]
            .concat(),
        );
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), json)
    }

    fn record(&self, sha: &str) -> Value {
        serde_json::from_slice(&fs::read(self.state().join(format!("{sha}.record.json"))).unwrap())
            .unwrap()
    }

    fn retained_bytes(&self, sha: &str) -> (Vec<u8>, Vec<u8>) {
        (
            fs::read(self.state().join(format!("{sha}.envelope.json"))).unwrap(),
            fs::read(self.state().join(format!("{sha}.record.json"))).unwrap(),
        )
    }
}

fn flat_comment(sha: &str, envelope: &[u8], record: &[u8]) -> String {
    format!(
        "<!-- agentscm-local-validation:v1 {sha} -->\n\nlegacy summary\n\n```agentscm-envelope-v1\n{}\n```\n\n```agentscm-record-v1\n{}\n```\n",
        STANDARD.encode(envelope),
        STANDARD.encode(record),
    )
}

fn ok_fixture() -> Fixture {
    Fixture::new(vec![command("gate", r#"test -z "$GH_TOKEN""#, 30)])
}

#[test]
fn success_flow_then_stale_after_new_commit() {
    let f = ok_fixture();
    let (sha, code) = f.attest();
    assert_eq!(code, 0, "GH_TOKEN must not reach recipe commands");
    let body = f.show_to_file(&sha, "body.md");
    let text = fs::read_to_string(&body).unwrap();
    assert!(text.starts_with(&format!("<!-- agentscm-local-validation:v1 {sha} -->\n")));
    assert_eq!(text.matches("<details>").count(), 4);
    assert_eq!(text.matches("</details>").count(), 4);
    assert!(!text.contains("<details open"));
    let (envelope, record) = f.retained_bytes(&sha);
    assert_eq!(comment::parse(&text).unwrap(), (envelope, record));
    let again = f.show_to_file(&sha, "body2.md");
    assert_eq!(text, fs::read_to_string(again).unwrap());
    let (code, verdict) = f.verify(&body, "repo-1");
    assert_eq!(
        (code, verdict["state"].as_str()),
        (0, Some("success")),
        "{verdict}"
    );
    assert_eq!(verdict["envelope_sha256"], sha.as_str());

    fs::write(f.repo().join("c.txt"), "c").unwrap();
    git(&f.repo(), &["add", "."]);
    git(&f.repo(), &["commit", "-q", "-m", "more"]);
    let (code, verdict) = f.verify(&body, "repo-1");
    assert_eq!(
        (code, verdict["reason"].as_str()),
        (3, Some("attestation is for a different head")),
        "{verdict}"
    );
    assert_eq!(verdict["outcome"], "stale_head");
}

#[test]
fn wrong_repository_tampering_and_marker_mismatch_fail() {
    let f = ok_fixture();
    let (sha, _) = f.attest();
    let body = f.show_to_file(&sha, "body.md");
    assert_eq!(f.verify(&body, "repo-2").0, 3);

    let text = fs::read_to_string(&body).unwrap();
    let at = text.find("```agentscm-record-v1\n").unwrap() + "```agentscm-record-v1\n".len();
    let mut tampered = text.clone().into_bytes();
    tampered[at + 4] = if tampered[at + 4] == b'A' { b'B' } else { b'A' };
    let path = f.root().join("tampered.md");
    fs::write(&path, tampered).unwrap();
    assert_eq!(f.verify(&path, "repo-1").0, 3);

    let path = f.root().join("marker.md");
    fs::write(&path, text.replace(&sha, &"0".repeat(64))).unwrap();
    let (code, verdict) = f.verify(&path, "repo-1");
    assert_eq!(
        (code, verdict["reason"].as_str()),
        (3, Some("no attestation for this head"))
    );

    let path = f.root().join("dup.md");
    let record_block = &text[text.find("```agentscm-record-v1").unwrap()..];
    fs::write(&path, format!("{text}\n{record_block}")).unwrap();
    assert_eq!(f.verify(&path, "repo-1").0, 3);
}

#[test]
fn missing_lockfile_is_an_error_not_an_empty_digest() {
    let f = ok_fixture();
    git(&f.repo(), &["rm", "-q", "Cargo.lock"]);
    git(&f.repo(), &["commit", "-q", "-m", "drop lock"]);
    let out = f.run();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cargo.lock"));
    assert!(!f.state().exists() || fs::read_dir(f.state()).unwrap().next().is_none());
}

#[test]
fn a_dependency_path_naming_a_directory_fails_before_any_command() {
    let f = Fixture::with_recipe(
        vec![command("gate", "true", 30)],
        Some(vec!["Cargo.lock".into(), "sub".into()]),
        None,
    );
    fs::create_dir(f.repo().join("sub")).unwrap();
    fs::write(f.repo().join("sub/x.txt"), "x").unwrap();
    git(&f.repo(), &["add", "."]);
    git(&f.repo(), &["commit", "-q", "-m", "dir"]);
    let out = f.run();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("sub"));
    assert!(!f.state().exists() || fs::read_dir(f.state()).unwrap().next().is_none());
}

fn bun_fixture(command: RecipeCommand, probes: Vec<Vec<String>>) -> Fixture {
    let f = Fixture::with_recipe(
        vec![command],
        Some(vec!["bun.lock".into(), "package.json".into()]),
        Some(probes),
    );
    // No Cargo.lock in the repository: only the declared files are required.
    git(
        &f.repo(),
        &["rm", "-q", "Cargo.lock", "rust-toolchain.toml"],
    );
    fs::write(f.repo().join("bun.lock"), "synthetic\n").unwrap();
    fs::write(f.repo().join("package.json"), "{}\n").unwrap();
    git(&f.repo(), &["add", "."]);
    git(&f.repo(), &["commit", "-q", "-m", "bun"]);
    f
}

fn record_of(f: &Fixture, sha: &str) -> (Value, Value) {
    let text = fs::read_to_string(f.show_to_file(sha, "shown.md")).unwrap();
    let (envelope, record) = comment::parse(&text).unwrap();
    (
        serde_json::from_slice(&envelope).unwrap(),
        serde_json::from_slice(&record).unwrap(),
    )
}

#[test]
fn declared_dependencies_and_probes_are_recorded_in_order() {
    let probes = vec![
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo synthetic-tool 1".into(),
        ],
        vec!["/nonexistent-synthetic-tool".into(), "-V".into()],
    ];
    let f = bun_fixture(command("gate", "true", 30), probes);
    let (sha, code) = f.attest();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&f.run().stderr));
    let (envelope, record) = record_of(&f, &sha);
    let deps: Vec<_> = envelope["payload"]["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["identity"].as_str().unwrap())
        .collect();
    assert_eq!(deps, ["bun.lock", "package.json"]);
    let toolchain: Vec<_> = record["toolchain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    assert_eq!(toolchain.len(), 3);
    assert_eq!(toolchain[0], "synthetic-tool 1");
    assert_eq!(toolchain[1], "/nonexistent-synthetic-tool -V: unavailable");
    assert!(toolchain[2].starts_with("git version"));
}

#[test]
fn missing_declared_dependency_fails_before_any_command_runs() {
    let f = bun_fixture(
        command("gate", "touch ran-marker", 30),
        vec![vec!["git".into(), "--version".into()]],
    );
    git(&f.repo(), &["rm", "-q", "bun.lock"]);
    git(&f.repo(), &["commit", "-q", "-m", "drop bun lock"]);
    let out = f.run();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("bun.lock"));
    assert!(!f.repo().join("ran-marker").exists());
    assert!(!f.state().exists() || fs::read_dir(f.state()).unwrap().next().is_none());
}

#[test]
fn verify_selects_the_newest_attestation_for_the_head() {
    let f = Fixture::new(vec![command("gate", "test -f marker", 30)]);
    let (bad, code) = f.attest();
    assert_eq!(code, 1);
    let bad = f.show_to_file(&bad, "bad.md");
    // Not an attestation at all.
    let junk = f.root().join("junk.md");
    fs::write(&junk, "hello").unwrap();
    let (code, verdict) = f.verify_all(&[&junk], "repo-1");
    assert_eq!((code, verdict["state"].as_str()), (3, Some("pending")));
    let (code, _) = f.verify_all(&[&junk, &bad], "repo-1");
    assert_eq!(code, 1);
    // A later junk body does not override the failure.
    let (code, _) = f.verify_all(&[&bad, &junk], "repo-1");
    assert_eq!(code, 1);
}

#[test]
fn verify_input_errors_are_error_verdicts_not_failures() {
    let f = ok_fixture();
    let missing = f.root().join("missing.md");
    let (code, verdict) = f.verify_all(&[&missing], "repo-1");
    assert_eq!((code, verdict["state"].as_str()), (2, Some("error")));
    fs::remove_file(f.root().join("policy.json")).unwrap();
    let (code, verdict) = f.verify_all(&[&missing], "repo-1");
    assert_eq!((code, verdict["state"].as_str()), (2, Some("error")));
}

#[test]
fn command_output_is_retained_privately_and_matches_the_record_digests() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new(vec![command("noisy", "echo out; echo err >&2; exit 1", 30)]);
    let (sha, code) = f.attest();
    assert_eq!(code, 1);
    let record = f.record(&sha);
    for (stream, key) in [("stdout", "stdout_sha256"), ("stderr", "stderr_sha256")] {
        let path = f.state().join(format!("{sha}.cmd1.{stream}"));
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            bytes,
            if stream == "stdout" {
                b"out\n"
            } else {
                b"err\n"
            }
        );
        assert_eq!(
            record["results"][0][key].as_str().unwrap(),
            agentscm::store::hex_encode(&Sha256::digest(&bytes))
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn dirty_tree_is_refused_before_running() {
    let f = ok_fixture();
    fs::write(f.repo().join("untracked.txt"), "x").unwrap();
    let out = f.run();
    assert!(!out.status.success());
    assert!(!f.state().exists() || fs::read_dir(f.state()).unwrap().next().is_none());
}

#[test]
fn failures_are_signed_retained_and_never_verify() {
    let f = Fixture::new(vec![
        command("bad", "exit 1", 30),
        command("never", "exit 0", 30),
    ]);
    let (sha, code) = f.attest();
    assert_eq!(code, 1);
    assert_eq!(
        f.record(&sha)["results"].as_array().unwrap().len(),
        1,
        "stops at first failure"
    );
    let body = f.show_to_file(&sha, "body.md");
    assert!(
        std::fs::read_to_string(&body)
            .unwrap()
            .contains("<code>skipped&#x3a; never</code>"),
        "the collapsed disclosure lists signed omissions"
    );
    assert_eq!(f.verify(&body, "repo-1").0, 1);
}

#[test]
fn timeout_and_output_flood_are_recorded_as_stops() {
    let f = Fixture::new(vec![command("slow", "sleep 20", 1)]);
    let (sha, code) = f.attest();
    assert_eq!(code, 1);
    assert_eq!(f.record(&sha)["results"][0]["stop"], "timed_out");

    let f = Fixture::new(vec![command("flood", "head -c 20000000 /dev/zero", 60)]);
    let (sha, code) = f.attest();
    assert_eq!(code, 1);
    let result = &f.record(&sha)["results"][0];
    assert_eq!(
        (&result["stop"], &result["truncated"]),
        (&Value::from("output_limit"), &Value::from(true))
    );
}

#[test]
fn command_that_dirties_the_tree_is_incomplete() {
    let f = Fixture::new(vec![command("dirty", "echo x > generated.txt", 30)]);
    let (sha, code) = f.attest();
    assert_eq!(code, 1);
    assert_eq!(f.record(&sha)["tree_unchanged_after"], false);
    let body = f.show_to_file(&sha, "body.md");
    let (code, verdict) = f.verify(&body, "repo-1");
    assert_eq!(
        (code, verdict["reason"].as_str()),
        (1, Some("tree changed")),
        "{verdict}"
    );
}

use crate::fake_github;

use fake_github::{Comment, FakeGithub, Pull, Repo};

const TOKEN: &str = "synthetic-token";

impl Fixture {
    fn head(&self) -> String {
        let out = Command::new("git")
            .current_dir(self.repo())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn post(&self, api: &str, sha: &str) -> Output {
        let token = self.root().join("token");
        fs::write(&token, TOKEN).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        tokio::task::block_in_place(|| {
            self.cli(&[
                "post",
                "--state-dir",
                self.state().to_str().unwrap(),
                "--attestation",
                sha,
                "--github-repo",
                "o/r",
                "--pr",
                "7",
                "--token-file",
                token.to_str().unwrap(),
                "--api-url",
                api,
            ])
        })
    }
}

async fn fake(head: &str) -> FakeGithub {
    let fake = FakeGithub::start().await;
    fake.with(|s| {
        let mut repo = Repo::new(1, "o/r");
        repo.pulls.insert(
            7,
            Pull {
                head_sha: head.into(),
                ..Pull::new(7, "feature", &[])
            },
        );
        s.repos.insert(1, repo);
        s.pats.insert(
            TOKEN.into(),
            ("maintainer-login".into(), 9, [1].into_iter().collect()),
        );
    });
    fake
}

fn comments(fake: &FakeGithub) -> Vec<Comment> {
    fake.with(|s| s.repos[&1].comments.get(&7).cloned().unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread")]
async fn post_creates_once_and_rerun_adopts_the_comment() {
    let f = ok_fixture();
    let fake = fake(&f.head()).await;
    let (sha, _) = tokio::task::block_in_place(|| f.attest());
    let out = f.post(&fake.base, &sha);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = comments(&fake);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].author, "maintainer-login");
    let receipt: Value =
        serde_json::from_slice(&fs::read(f.state().join(format!("{sha}.posted.json"))).unwrap())
            .unwrap();
    assert_eq!(receipt["comment_id"], first[0].id);
    assert_eq!(receipt["pr"], 7);
    assert!(
        receipt["html_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("#issuecomment-{}", first[0].id))
    );

    assert!(f.post(&fake.base, &sha).status.success());
    assert_eq!(comments(&fake).len(), 1);
    // The producer side never posts a commit status.
    assert!(fake.with(|s| s.repos[&1].statuses.is_empty()));

    // A different attestation is a new comment; the earlier one stays.
    let (second, _) = tokio::task::block_in_place(|| f.attest());
    assert_ne!(second, sha);
    assert!(f.post(&fake.base, &second).status.success());
    assert_eq!(comments(&fake).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_create_reply_is_adopted_not_duplicated() {
    let f = ok_fixture();
    let fake = fake(&f.head()).await;
    let (sha, _) = tokio::task::block_in_place(|| f.attest());
    fake.with(|s| s.lose_next_comment_reply = true);
    assert!(!f.post(&fake.base, &sha).status.success());
    assert_eq!(comments(&fake).len(), 1);
    assert!(!f.state().join(format!("{sha}.posted.json")).exists());
    assert!(f.post(&fake.base, &sha).status.success());
    assert_eq!(comments(&fake).len(), 1);
    assert!(f.state().join(format!("{sha}.posted.json")).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_flat_comment_is_upgraded_in_place_without_changing_signed_bytes() {
    let f = ok_fixture();
    let fake = fake(&f.head()).await;
    let (sha, _) = tokio::task::block_in_place(|| f.attest());
    let (envelope, record) = f.retained_bytes(&sha);
    let legacy = flat_comment(&sha, &envelope, &record);
    fake.with(|s| {
        s.repos.get_mut(&1).unwrap().comments.insert(
            7,
            vec![Comment {
                id: 50,
                body: legacy.clone(),
                author: "maintainer-login".into(),
                ..Default::default()
            }],
        );
    });

    assert!(f.post(&fake.base, &sha).status.success());
    let upgraded = comments(&fake);
    assert_eq!(upgraded.len(), 1);
    assert_eq!(upgraded[0].id, 50);
    assert_ne!(upgraded[0].body, legacy);
    assert_eq!(
        comment::parse(&upgraded[0].body).unwrap(),
        (envelope.clone(), record.clone())
    );

    assert!(f.post(&fake.base, &sha).status.success());
    let rerun = comments(&fake);
    assert_eq!(rerun.len(), 1);
    assert_eq!(rerun[0].id, 50);
    assert_eq!(comment::parse(&rerun[0].body).unwrap(), (envelope, record));
}

#[tokio::test(flavor = "multi_thread")]
async fn another_authors_marker_comment_is_not_adopted() {
    let f = ok_fixture();
    let fake = fake(&f.head()).await;
    let (sha, _) = tokio::task::block_in_place(|| f.attest());
    let body = String::from_utf8(
        tokio::task::block_in_place(|| {
            f.cli(&[
                "show",
                "--state-dir",
                f.state().to_str().unwrap(),
                "--attestation",
                &sha,
            ])
        })
        .stdout,
    )
    .unwrap();
    fake.with(|s| {
        s.repos.get_mut(&1).unwrap().comments.insert(
            7,
            vec![Comment {
                id: 50,
                body,
                author: "mallory".into(),
                ..Default::default()
            }],
        );
    });
    assert!(f.post(&fake.base, &sha).status.success());
    let all = comments(&fake);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].author, "mallory");
    assert_eq!(all[1].author, "maintainer-login");
}

#[tokio::test(flavor = "multi_thread")]
async fn moved_pr_head_is_refused_and_nothing_is_posted() {
    let f = ok_fixture();
    let fake = fake(&"9".repeat(40)).await;
    let (sha, _) = tokio::task::block_in_place(|| f.attest());
    let out = f.post(&fake.base, &sha);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("head differs"));
    assert!(comments(&fake).is_empty());
    assert!(!f.state().join(format!("{sha}.posted.json")).exists());
}

fn scoped(id: &str, paths: &[&str]) -> RecipeCommand {
    RecipeCommand {
        paths: Some(paths.iter().map(|p| (*p).to_owned()).collect()),
        ..command(id, "true", 30)
    }
}

fn ran(record: &Value) -> Vec<&str> {
    record["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect()
}

#[test]
fn a_scoped_command_the_diff_does_not_touch_is_not_run_and_still_verifies() {
    let f = Fixture::new(vec![command("gate", "true", 30), scoped("docs", &["docs"])]);
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let (envelope, record) = record_of(&f, &sha);
    assert_eq!(ran(&record), ["gate"]);
    assert_eq!(record["not_required"], serde_json::json!(["docs"]));
    let omissions = envelope["payload"]["coverage"]["omissions"].to_string();
    assert!(omissions.contains("not required: docs"));
    assert!(!omissions.contains("skipped: docs"));
    let body = f.show_to_file(&sha, "body.md");
    assert!(
        fs::read_to_string(&body)
            .unwrap()
            .contains("Not required by the changed paths: <code>docs</code>")
    );
    let (code, verdict) = f.verify(&body, "repo-1");
    assert_eq!(
        (code, verdict["state"].as_str()),
        (0, Some("success")),
        "{verdict}"
    );
}

#[test]
fn a_scoped_command_the_diff_touches_runs() {
    let f = Fixture::new(vec![
        command("gate", "true", 30),
        scoped("work", &["b.txt"]),
    ]);
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let (_, record) = record_of(&f, &sha);
    assert_eq!(ran(&record), ["gate", "work"]);
    assert!(record.get("not_required").is_none());
    let body = f.show_to_file(&sha, "body.md");
    assert_eq!(f.verify(&body, "repo-1").0, 0);
}

#[test]
fn a_change_under_the_config_dir_or_verifier_workflow_requires_every_command() {
    for path in [
        ".github/local-validation/note.txt",
        ".github/workflows/local-validation.yml",
    ] {
        let f = Fixture::new(vec![command("gate", "true", 30), scoped("docs", &["docs"])]);
        fs::create_dir_all(f.repo().join(path).parent().unwrap()).unwrap();
        fs::write(f.repo().join(path), "x").unwrap();
        git(&f.repo(), &["add", "."]);
        git(&f.repo(), &["commit", "-q", "-m", "trust input"]);
        let (sha, code) = f.attest();
        assert_eq!(code, 0, "{path}");
        let (_, record) = record_of(&f, &sha);
        assert_eq!(ran(&record), ["gate", "docs"], "{path}");
        let body = f.show_to_file(&sha, "body.md");
        assert_eq!(f.verify(&body, "repo-1").0, 0, "{path}");
    }
}

#[test]
fn an_attestation_for_an_older_head_does_not_cover_a_head_touching_scoped_paths() {
    let f = Fixture::new(vec![command("gate", "true", 30), scoped("docs", &["docs"])]);
    let (sha, _) = f.attest();
    let body = f.show_to_file(&sha, "body.md");
    // The attestation was made before the head changed under a path the command covers.
    fs::create_dir(f.repo().join("docs")).unwrap();
    fs::write(f.repo().join("docs/x.md"), "x").unwrap();
    git(&f.repo(), &["add", "."]);
    git(&f.repo(), &["commit", "-q", "-m", "docs"]);
    let (sha2, _) = f.attest();
    assert_ne!(sha, sha2);
    // Replaying the old body for the new head is stale, never a pass.
    assert_eq!(f.verify(&body, "repo-1").0, 3);
    let body2 = f.show_to_file(&sha2, "body2.md");
    assert_eq!(f.verify(&body2, "repo-1").0, 0);
}

#[test]
fn unsafe_trust_paths_are_refused_by_run_and_verify() {
    let f = ok_fixture();
    let p = |n: &str| f.root().join(n).to_str().unwrap().to_owned();
    for flag in [["--config-dir", "../x"], ["--verifier-workflow", "/abs"]] {
        let out = f.cli(&[
            "verify",
            "--comment-body",
            &p("none.md"),
            "--policy",
            &p("policy.json"),
            "--registry",
            &p("registry.json"),
            "--recipe",
            &p("recipe.json"),
            "--repo",
            f.repo().to_str().unwrap(),
            "--repository",
            "repo-1",
            flag[0],
            flag[1],
        ]);
        assert_eq!(out.status.code(), Some(2), "{flag:?}");
    }
}

#[test]
fn selected_cli_evidence_round_trips_and_tampering_is_rejected() {
    let selected = RecipeCommand {
        id: "nextest".into(),
        argv: ["cargo", "nextest", "run", "--locked"]
            .map(String::from)
            .to_vec(),
        timeout_secs: 30,
        paths: None,
        test_selection: Some(TestSelection {
            rules: vec![TestSelectionRule {
                path: "a.txt".into(),
                filter: "test(/^synthetic::/)".into(),
            }],
            ..Default::default()
        }),
    };
    let f = Fixture::new(vec![selected]);
    // The command transport is synthetic; Git, signing and verification are real.
    fs::create_dir(f.root().join("bin")).unwrap();
    let cargo = f.root().join("bin/cargo");
    fs::write(&cargo, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    git(&f.repo(), &["reset", "--hard", "origin/main"]);
    fs::write(f.repo().join("a.txt"), "changed").unwrap();
    git(&f.repo(), &["commit", "-qam", "mapped change"]);
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let (_, record) = record_of(&f, &sha);
    assert_eq!(record["selections"][0]["reason"], "selected");
    assert_eq!(record["results"][0]["argv"][5], "(test(/^synthetic::/))");
    let body = f.show_to_file(&sha, "selected.md");
    assert!(
        fs::read_to_string(&body)
            .unwrap()
            .contains("Test selection for")
    );
    assert_eq!(f.verify(&body, "repo-1").0, 0);
    let (envelope, mut record) = comment::parse(&fs::read_to_string(&body).unwrap()).unwrap();
    let mut value: Value = serde_json::from_slice(&record).unwrap();
    value["selections"][0]["paths"] = serde_json::json!(["forged.txt"]);
    record = serde_json::to_vec(&value).unwrap();
    fs::write(&body, comment::render(&envelope, &record).unwrap()).unwrap();
    assert_ne!(f.verify(&body, "repo-1").0, 0);
}

#[test]
fn hub_submit_retains_pending_and_never_automatically_posts_to_forge() {
    let f = ok_fixture();
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let token = f.root().join("hub-token");
    fs::write(&token, "synthetic-hub-secret").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let repo = format!("rep_{}", "1".repeat(32));
    // Answer the token's repository, then drop the submission after reading the complete
    // request, twice: each retry must submit the exact same body to the resolved repository
    // and retain a retryable pending journal without exposing secrets.
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut bodies = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).unwrap();
            assert!(request[..n].starts_with(b"GET /v1/hub/whoami "));
            stream
                .write_all(&whoami_reply(&whoami_body(Some(&repo))))
                .unwrap();
            drop(stream);
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if let Some(end) = request.windows(4).position(|x| x == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]);
                    let len: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + len {
                        assert!(headers.starts_with(&format!(
                            "POST /v1/hub/repos/{repo}/validation-evidence/1 "
                        )));
                        bodies.push(request[end + 4..].to_vec());
                        break;
                    }
                }
            }
        }
        assert_eq!(bodies[0], bodies[1]);
    });
    for _ in 0..2 {
        let out = f.cli(&[
            "submit",
            "--state-dir",
            f.state().to_str().unwrap(),
            "--attestation",
            &sha,
            "--hub-url",
            &base,
            "--proposal",
            "1",
            "--token-file",
            token.to_str().unwrap(),
        ]);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-hub-secret"));
    }
    server.join().unwrap();
    let pending = fs::read_dir(f.state())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".pending.json"))
        .count();
    assert_eq!(pending, 1);
}

fn whoami_body(connected: Option<&str>) -> Value {
    serde_json::json!({"token": {"repository": "acme/widget", "repository_id": 100,
        "read_only": false, "connected_repository": connected}})
}

fn whoami_reply(body: &Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn hub_submit_names_why_the_hub_has_no_repository_for_the_token() {
    use std::io::{Read, Write};
    let f = ok_fixture();
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let token = f.root().join("hub-token");
    fs::write(&token, "synthetic-hub-secret").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let mut read_only = whoami_body(Some(&format!("rep_{}", "1".repeat(32))));
    read_only["token"]["read_only"] = true.into();
    let mut no_id = whoami_body(None);
    no_id["token"]["repository_id"] = Value::Null;
    let mut old_hub = whoami_body(None);
    old_hub["token"]
        .as_object_mut()
        .unwrap()
        .remove("connected_repository");
    let mut hostile = whoami_body(None);
    hostile["token"]["repository"] = "acme/\u{1b}[31mwidget".into();
    let unauthorized = b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".to_vec();
    for (reply, cause) in [
        (unauthorized, "revoked, expired or from another Hub"),
        (
            whoami_reply(&whoami_body(None)),
            "acme/widget is not a repository connected to this Hub",
        ),
        (whoami_reply(&read_only), "read-only"),
        (whoami_reply(&no_id), "has no forge repository id"),
        (whoami_reply(&old_hub), "upgrade the Hub"),
        (
            whoami_reply(&hostile),
            "the token's repository is not a repository connected",
        ),
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // One connection only: nothing is submitted once the repository is unknown.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).unwrap();
            assert!(request[..n].starts_with(b"GET /v1/hub/whoami "));
            stream.write_all(&reply).unwrap();
        });
        let out = f.cli(&[
            "submit",
            "--state-dir",
            f.state().to_str().unwrap(),
            "--attestation",
            &sha,
            "--hub-url",
            &base,
            "--proposal",
            "1",
            "--token-file",
            token.to_str().unwrap(),
        ]);
        server.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(stderr.contains(cause), "{stderr}");
        assert!(!stderr.contains("synthetic-hub-secret"));
        assert!(!stderr.contains('\u{1b}'));
    }
    // Nothing was retained for a submission the Hub could not place.
    assert!(!fs::read_dir(f.state()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".hub.pending.json")
    }));
}

#[derive(Clone)]
struct MigrationFake {
    state: std::sync::Arc<std::sync::Mutex<MigrationState>>,
}
struct MigrationState {
    other_body: Option<String>,
    login: String,
    registry: Vec<u8>,
    body: Option<String>,
    author: String,
    scenario: &'static str,
    bundle: Option<Value>,
    events: Vec<String>,
}
async fn migration_reply(
    axum::extract::State(fake): axum::extract::State<MigrationFake>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    use serde_json::json;
    let mut s = fake.state.lock().unwrap();
    let path = uri.path();
    let mut status = 200;
    if path == "/v1/hub/whoami" {
        return axum::Json(whoami_body(Some(&format!("rep_{}", "1".repeat(32))))).into_response();
    }
    let value = if path == "/repos/acme/widget" {
        json!({"full_name":"acme/widget", "default_branch":"main"})
    } else if path == "/repos/acme/widget/git/ref/heads/main" {
        json!({"ref":"refs/heads/main", "object":{"sha":"a".repeat(40)}})
    } else if path.contains("/contents/") {
        assert!(
            uri.query()
                .unwrap()
                .contains(&format!("ref={}", "a".repeat(40)))
        );
        json!({"type":"file", "encoding":"base64", "size":s.registry.len(), "content":STANDARD.encode(&s.registry)})
    } else if path == "/user" {
        json!({"id":7, "login":s.login})
    } else if path == "/repos/acme/widget/issues/1/comments" {
        s.events.push("discover".into());
        let mut values = s.body.as_ref().map(|body| vec![json!({"id":42,"body":body,"user":{"login":s.author}}),
            json!({"id":43,"body":"<!-- agentscm-validation-summary:v1 untouched -->","user":{"login":"app[bot]"}})])
            .unwrap_or_default();
        if let Some(body) = &s.other_body {
            values.push(json!({"id":44,"body":body,"user":{"login":"other"}}));
        }
        if s.scenario == "quoted" {
            values.push(json!({"id":45,"body":"A discussion quoting <!-- agentscm-local-validation:v1 example -->", "user":{"login":"reader"}}));
        }
        if s.scenario == "second_refused" {
            let mut second = values[0].clone();
            second["id"] = json!(44);
            values.push(second);
        }
        if s.scenario == "malformed" {
            json!({"unexpected":"object"})
        } else {
            json!(values)
        }
    } else if path == "/repos/acme/widget/issues/comments/44" {
        assert_eq!(s.scenario, "mixed");
        if method == axum::http::Method::DELETE {
            assert_eq!(s.login, "other");
            assert!(s.events.iter().any(|e| e == "readback"));
            s.events.push("delete".into());
            s.other_body = None;
            status = 204;
            json!({})
        } else if let Some(body) = &s.other_body {
            json!({"id":44,"user":{"login":"other"},"body":body})
        } else {
            status = 404;
            json!({})
        }
    } else if path == "/repos/acme/widget/issues/comments/42" {
        if method == axum::http::Method::DELETE {
            assert!(
                s.events.iter().any(|e| e == "readback"),
                "delete before durable readback"
            );
            s.events.push("delete".into());
            s.body = None;
            if s.scenario == "lost" {
                status = 500;
            } else {
                status = 204;
            }
            json!({})
        } else {
            s.events.push("live".into());
            if let Some(body) = &s.body {
                json!({"id":42, "user":{"login":s.author}, "body": if s.scenario == "changed" {format!("{body}\nedited")} else {body.clone()}})
            } else {
                status = 404;
                json!({})
            }
        }
    } else if path.ends_with("/validation-evidence/1") && method == axum::http::Method::POST {
        s.events.push("archive".into());
        if s.scenario == "refused"
            || (s.scenario == "second_refused"
                && s.events.iter().filter(|e| *e == "archive").count() == 2)
        {
            status = 403;
            json!({})
        } else {
            let bundle =
                agentscm::local_validation::bundle::ValidationBundleV1::from_slice(&body).unwrap();
            let digest = agentscm::store::digest(&bundle.to_bytes().unwrap());
            let value = serde_json::from_slice(&body).unwrap();
            if let Some(old) = &s.bundle {
                assert_eq!(old, &value);
            }
            s.bundle = Some(value);
            if s.scenario == "archive_lost"
                && s.events.iter().filter(|e| *e == "archive").count() == 1
            {
                status = 500;
            }
            json!({"repository":format!("rep_{}","1".repeat(32)), "proposal":1,"generation":1,
                "bundle_sha256":digest,"received_at":1,"received_by":"synthetic","state":"received_unverified"})
        }
    } else if path.ends_with("/validation-evidence/1/1") {
        s.events.push("readback".into());
        s.bundle.clone().unwrap()
    } else {
        panic!("unexpected migration request {method} {uri}")
    };
    let mut reply = (
        axum::http::StatusCode::from_u16(status).unwrap(),
        axum::Json(value),
    )
        .into_response();
    if s.scenario == "truncated" && path == "/repos/acme/widget/issues/1/comments" {
        reply.headers_mut().insert(
            "link",
            "<http://127.0.0.1/comments?page=31>; rel=\"next\""
                .parse()
                .unwrap(),
        );
    }
    reply
}

async fn migration_case(scenario: &'static str, expected_success: bool) {
    let f = ok_fixture();
    for name in ["registry.json", "policy.json"] {
        let path = f.root().join(name);
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["repository"] = serde_json::json!("github.com/acme/widget");
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    let (sha, code) = f.attest();
    assert_eq!(code, 0);
    let envelope_path = f.state().join(format!("{sha}.envelope.json"));
    let mut envelope = fs::read(envelope_path).unwrap();
    if scenario == "forged" {
        let mut value: Value = serde_json::from_slice(&envelope).unwrap();
        value["signature_hex"] = serde_json::json!("0".repeat(128));
        envelope = serde_json::to_vec(&value).unwrap();
    }
    if matches!(scenario, "otherkind" | "otherrequirement") {
        let mut parsed = agentscm::evidence::EvidenceEnvelope::from_slice(&envelope).unwrap();
        if scenario == "otherkind" {
            parsed.payload.check_kind = "model_review/v1".into();
        } else {
            parsed.payload.requirement_id = "other-requirement".into();
        }
        envelope = serde_json::to_vec(
            &agentscm::evidence::sign_evidence(parsed.payload, &SigningKey::from_bytes(&[7; 32]))
                .unwrap(),
        )
        .unwrap();
    }
    let record = fs::read(f.state().join(format!("{sha}.record.json"))).unwrap();
    let fake = MigrationFake {
        state: std::sync::Arc::new(std::sync::Mutex::new(MigrationState {
            other_body: (scenario == "mixed").then(|| comment::render(&envelope, &record).unwrap()),
            login: "synthetic".into(),
            registry: fs::read(f.root().join("registry.json")).unwrap(),
            body: Some(comment::render(&envelope, &record).unwrap()),
            author: if scenario == "foreign" {
                "other"
            } else {
                "synthetic"
            }
            .into(),
            scenario,
            bundle: None,
            events: Vec::new(),
        })),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(migration_reply)
        .with_state(fake.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let token_path = f.root().join("migration-token");
    fs::write(&token_path, "synthetic-migration-secret").unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    let task_fake = fake.clone();
    let out = tokio::task::spawn_blocking(move || {
        let run = || {
            f.cli(&[
                "migrate",
                "--state-dir",
                f.state().to_str().unwrap(),
                "--github-repo",
                "acme/widget",
                "--proposal",
                "1",
                "--github-token-file",
                token_path.to_str().unwrap(),
                "--hub-token-file",
                token_path.to_str().unwrap(),
                "--hub-url",
                &base,
                "--api-url",
                &base,
                "--delete-legacy",
            ])
        };
        let first = run();
        let first = if scenario == "mixed" {
            assert!(!first.status.success());
            assert!(String::from_utf8_lossy(&first.stderr).contains("1 legacy comments remain"));
            {
                let mut state = task_fake.state.lock().unwrap();
                assert!(state.body.is_none());
                assert!(state.other_body.is_some());
                assert_eq!(state.events.iter().filter(|e| *e == "archive").count(), 2);
                state.login = "other".into();
            }
            run()
        } else if scenario == "archive_lost" {
            assert!(!first.status.success());
            run()
        } else {
            first
        };
        if expected_success {
            assert!(
                first.status.success(),
                "{}",
                String::from_utf8_lossy(&first.stderr)
            );
            let again = run();
            assert!(
                again.status.success(),
                "{}",
                String::from_utf8_lossy(&again.stderr)
            );
            let journals: Vec<_> = fs::read_dir(f.state())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("migration-")
                })
                .collect();
            assert_eq!(journals.len(), if scenario == "mixed" { 2 } else { 1 });
            for path in journals {
                let journal: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert!(
                    journal["comment_id"] == 42
                        || (scenario == "mixed" && journal["comment_id"] == 44)
                );
                assert_eq!(journal["state"], "deleted_or_absent");
            }
        }
        first
    })
    .await
    .unwrap();
    assert_eq!(
        out.status.success(),
        expected_success,
        "scenario {scenario}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("synthetic-migration-secret"));
    let state = fake.state.lock().unwrap();
    if expected_success {
        assert_eq!(
            state.events.iter().filter(|e| *e == "delete").count(),
            if scenario == "mixed" { 2 } else { 1 }
        );
    } else {
        assert!(!state.events.iter().any(|e| e == "delete"));
        assert!(state.body.is_some());
    }
    server.abort();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_archives_before_cleanup_and_retries_lost_delete_reply() {
    migration_case("ok", true).await;
    migration_case("lost", true).await;
    migration_case("archive_lost", true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_refuses_destructive_effects_for_unsafe_or_incomplete_inputs() {
    for scenario in [
        "changed",
        "foreign",
        "forged",
        "otherkind",
        "otherrequirement",
        "second_refused",
        "refused",
        "truncated",
        "malformed",
    ] {
        migration_case(scenario, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migration_allows_each_author_to_clean_up_and_ignores_quoted_markers() {
    migration_case("mixed", true).await;
    migration_case("quoted", true).await;
}
