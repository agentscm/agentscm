//! `agentscm demo --once` against a synthetic Git repository: the scripted refusal and repeat
//! happen over the real hook endpoint, then a handoff over MCP, and neither the repository nor
//! the temporary directory is left changed.
use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Demo", "-c", "user.email=demo@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// Runs the demo with its temporary files directed at `tmp`.
fn demo(dir: &Path, tmp: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["demo", "--once", "--no-open"])
        .current_dir(dir)
        .env("TMPDIR", tmp)
        .env("TEMP", tmp)
        .env("TMP", tmp)
        .output()
        .unwrap()
}

/// A repository whose most often changed file is `busiest`.
fn repository(root: &Path, busiest: &str) {
    git(root, &["init", "-q"]);
    for (round, others) in [
        ("one", vec!["beta.txt"]),
        ("two", vec!["gamma.txt"]),
        ("three", vec!["beta.txt", "gamma.txt"]),
    ] {
        for file in others.iter().copied().chain([busiest]) {
            std::fs::write(root.join(file), round).unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", round]);
    }
}

fn check_demo(busiest: &str) {
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    repository(dir.path(), busiest);

    let output = demo(dir.path(), tmp.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout.lines().next(),
        Some("Simulated agents, real hub, your file names.")
    );
    let note = stdout
        .lines()
        .find(|line| line.starts_with("     AgentSCM: "))
        .unwrap_or_else(|| panic!("no live-hold note in {stdout}"));
    assert!(note.contains(busiest), "{note}");
    assert!(
        stdout.contains(&format!(
            "holds {busiest} for \"Refactor error handling in {busiest}\""
        )),
        "{stdout}"
    );
    assert!(stdout.contains("let through"), "{stdout}");
    assert!(!stdout.contains("Status page:"), "{stdout}");
    assert!(!stdout.contains("/ui/"), "{stdout}");
    assert!(
        stdout
            .lines()
            .last()
            .is_some_and(|line| line.contains("agentscm quickstart")),
        "{stdout}"
    );
    // The repository has three files, so the handoff beat runs.
    assert!(
        stdout.lines().any(|line| line
            .starts_with("5. demo-riley (codex) asks demo-alex's agent to hand over ")
            && line.ends_with(
                " (experimental), and demo-alex hands it over; demo-riley's edit passes."
            )),
        "{stdout}"
    );

    let status = Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.stdout.is_empty(), "{:?}", status.stdout);
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "temporary files left behind: {left:?}");
}

#[test]
fn demo_notes_once_then_lets_a_repeat_through_without_writing() {
    check_demo("alpha.txt");
}

#[test]
fn a_file_named_deny_does_not_confuse_the_hook_check() {
    check_demo("deny.toml");
}

#[test]
fn demo_outside_a_git_repository_uses_sample_files() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let output = demo(dir.path(), tmp.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout
            .lines()
            .next()
            .is_some_and(|line| line.contains("sample file names")),
        "{stdout}"
    );
    assert!(stdout.contains("     AgentSCM: "), "{stdout}");
    assert!(
        stdout
            .contains("5. demo-riley (codex) asks demo-alex's agent to hand over src/handlers.rs"),
        "{stdout}"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "temporary files left behind: {left:?}");
}

/// Without `--once` the demo keeps its Hub up and prints a link to the local page, whose read-only
/// token reads the scripted agents' Work; a stop signal removes the temporary directory.
#[cfg(unix)]
#[tokio::test]
async fn demo_serves_the_local_page_with_the_agents_work() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentscm"))
        .args(["demo", "--no-open"])
        .current_dir(dir.path())
        .env("TMPDIR", tmp.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let link = lines
        .by_ref()
        .map_while(std::result::Result::ok)
        .find_map(|line| line.strip_prefix("Local page: ").map(str::to_owned))
        .expect("no local page link");
    let (page, token) = link.split_once("#token=").unwrap();
    let client = reqwest::Client::new();
    let html = client.get(page).send().await.unwrap();
    assert!(html.status().is_success());
    let base = page.trim_end_matches("/local/");
    let work = client
        .get(format!("{base}/v1/hub/standup/work?limit=50"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let work: serde_json::Value = serde_json::from_str(&work).unwrap();
    let titles: Vec<&str> = work["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["title"].as_str())
        .collect();
    assert_eq!(titles.len(), 3, "{work}");
    assert!(
        titles.contains(&"Refactor error handling in errors.rs"),
        "{work}"
    );

    let status = Command::new("kill")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    child.wait().unwrap();
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "temporary files left behind: {left:?}");
}
