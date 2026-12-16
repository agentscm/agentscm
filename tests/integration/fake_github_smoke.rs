//! Sanity checks for the GitHub client against the in-process fake GitHub server.
use crate::fake_github;

use agentscm::hub::github::{Api, CommitStatus, GhError, StatusState};
use fake_github::{Branch, FakeGithub, Pull, Repo, deployment_json, run_json, status_json};
use std::collections::HashMap;

fn with_pulls(fake: &FakeGithub, count: u64) {
    fake.with(|s| {
        let mut repo = Repo::new(1, "Acme/Widgets");
        for n in 1..=count {
            repo.pulls
                .insert(n, Pull::new(n, &format!("feature/{n}"), &["a.rs"]));
        }
        s.repos.insert(1, repo);
        s.pats
            .insert("pat".into(), ("octocat".into(), 1, [1].into()));
    });
}

const CONTEXT: &str = "agentscm/workflow/main";

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

fn api(fake: &FakeGithub) -> Api {
    Api::new(&fake.base, &fake.base).unwrap()
}

#[tokio::test]
async fn commit_statuses_are_recorded_exactly_and_validated_first() {
    let fake = FakeGithub::start().await;
    with_pulls(&fake, 1);
    let api = api(&fake);
    for (state, name) in [
        (StatusState::Pending, "pending"),
        (StatusState::Success, "success"),
        (StatusState::Failure, "failure"),
        (StatusState::Error, "error"),
    ] {
        let status = CommitStatus::new(&sha('a'), state, CONTEXT, &format!("is {name}")).unwrap();
        assert!(matches!(
            api.post_commit_status("pat", "Acme/Widgets", &status).await,
            Ok(Ok(()))
        ));
    }
    let recorded = fake.with(|s| s.repos[&1].statuses.clone());
    let states: Vec<_> = recorded
        .iter()
        .map(|(at, v)| {
            (
                at.as_str(),
                v["state"].as_str().unwrap(),
                v["context"].as_str().unwrap(),
                v["description"].as_str().unwrap(),
            )
        })
        .collect();
    let a = sha('a');
    assert_eq!(
        states,
        vec![
            (a.as_str(), "pending", CONTEXT, "is pending"),
            (a.as_str(), "success", CONTEXT, "is success"),
            (a.as_str(), "failure", CONTEXT, "is failure"),
            (a.as_str(), "error", CONTEXT, "is error"),
        ]
    );
    for (bad_sha, context, description) in [
        ("abc", CONTEXT, "ok"),
        (&"g".repeat(40), CONTEXT, "ok"),
        (&sha('a'), CONTEXT, &"x".repeat(141)),
        (&sha('a'), "", "ok"),
        (&sha('a'), CONTEXT, "line\nbreak"),
    ] {
        assert!(CommitStatus::new(bad_sha, StatusState::Success, context, description).is_err());
    }
    assert!(CommitStatus::new(&sha('a'), StatusState::Success, CONTEXT, &"x".repeat(140)).is_ok());
    assert_eq!(fake.with(|s| s.repos[&1].statuses.len()), 4);
}

#[tokio::test]
async fn status_failures_are_classified() {
    let fake = FakeGithub::start().await;
    with_pulls(&fake, 1);
    let api = api(&fake);
    let status = CommitStatus::new(&sha('b'), StatusState::Success, CONTEXT, "ok").unwrap();
    // The reply is lost after the status is recorded: uncertain, and the status exists.
    fake.with(|s| s.lose_next_status_reply = true);
    assert!(matches!(
        api.post_commit_status("pat", "Acme/Widgets", &status).await,
        Err(GhError::Failed(_))
    ));
    assert_eq!(fake.with(|s| s.repos[&1].statuses.len()), 1);
    // A 5xx before recording is also uncertain.
    fake.with(|s| {
        s.fail.push_back(fake_github::Failure {
            path_contains: "/statuses/".into(),
            status: 503,
            headers: vec![],
        })
    });
    assert!(matches!(
        api.post_commit_status("pat", "Acme/Widgets", &status).await,
        Err(GhError::Failed(_))
    ));
    // Rate limits and bad credentials are definite non-effects.
    fake.with(|s| {
        s.fail.push_back(fake_github::Failure {
            path_contains: "/statuses/".into(),
            status: 429,
            headers: vec![("retry-after".into(), "120".into())],
        })
    });
    assert!(matches!(
        api.post_commit_status("pat", "Acme/Widgets", &status).await,
        Err(GhError::Limited(_))
    ));
    fake.with(|s| {
        s.fail.push_back(fake_github::Failure {
            path_contains: "/statuses/".into(),
            status: 401,
            headers: vec![],
        })
    });
    assert!(matches!(
        api.post_commit_status("pat", "Acme/Widgets", &status).await,
        Err(GhError::Auth(_))
    ));
    // A refused write is a definite refusal.
    fake.with(|s| {
        s.fail.push_back(fake_github::Failure {
            path_contains: "/statuses/".into(),
            status: 422,
            headers: vec![],
        })
    });
    assert!(matches!(
        api.post_commit_status("pat", "Acme/Widgets", &status).await,
        Ok(Err(422))
    ));
    assert_eq!(fake.with(|s| s.repos[&1].statuses.len()), 1);
}

#[tokio::test]
async fn pull_head_reads_ids_live_base_tip_tree_and_parents() {
    let fake = FakeGithub::start().await;
    with_pulls(&fake, 2);
    let (head, tree, parent, tip) = (sha('1'), sha('2'), sha('3'), sha('4'));
    fake.with(|s| {
        let repo = s.repos.get_mut(&1).unwrap();
        let pull = repo.pulls.get_mut(&1).unwrap();
        pull.head_sha = head.clone();
        pull.base_repo_id = Some(1);
        repo.commits
            .insert(head.clone(), (tree.clone(), vec![parent.clone()]));
        repo.branches.push(Branch {
            name: "main".into(),
            sha: tip.clone(),
            committed_at: "2026-01-01T00:00:00Z".into(),
        });
        // A fork pull request and a deleted fork.
        repo.pulls.get_mut(&2).unwrap().head_repo = Some(Some(77));
    });
    let api = api(&fake);
    let read = api
        .pull_head("pat", "Acme/Widgets", 1, &mut HashMap::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            read.open,
            read.head_sha.as_str(),
            read.head_repo_id,
            read.base_repo_id
        ),
        (true, head.as_str(), 1, 1)
    );
    assert_eq!(
        (
            read.base_ref.as_str(),
            read.base_tip.as_str(),
            read.head_tree.as_str()
        ),
        ("main", tip.as_str(), tree.as_str())
    );
    assert_eq!(read.head_parents, vec![parent.clone()]);
    assert!(!read.merged);

    // A base tip already read in the pass is reused, even if the ref has since moved.
    let mut tips = HashMap::from([("main".to_owned(), sha('9'))]);
    let reused = api
        .pull_head("pat", "Acme/Widgets", 1, &mut tips)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reused.base_tip, sha('9'));

    // The fork's head commit is unseeded: that is an error, not a default.
    assert!(matches!(
        api.pull_head("pat", "Acme/Widgets", 2, &mut HashMap::new())
            .await,
        Err(GhError::Failed(_))
    ));
    let fork_head = fake.with(|s| s.repos[&1].pulls[&2].head_sha.clone());
    fake.with(|s| {
        s.repos
            .get_mut(&1)
            .unwrap()
            .commits
            .insert(fork_head, (tree.clone(), vec![]));
    });
    let fork = api
        .pull_head("pat", "Acme/Widgets", 2, &mut HashMap::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((fork.head_repo_id, fork.base_repo_id), (77, 1));
    assert!(fork.head_parents.is_empty());

    // A deleted head repository (null) is id 0, which matches no connected repository.
    fake.with(|s| {
        s.repos
            .get_mut(&1)
            .unwrap()
            .pulls
            .get_mut(&2)
            .unwrap()
            .head_repo = Some(None)
    });
    let gone = api
        .pull_head("pat", "Acme/Widgets", 2, &mut HashMap::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gone.head_repo_id, 0);

    // A pull that is not there, and a pull without repository objects.
    assert!(
        api.pull_head("pat", "Acme/Widgets", 9, &mut HashMap::new())
            .await
            .unwrap()
            .is_none()
    );
    fake.with(|s| s.omit_pull_repos = true);
    assert!(matches!(
        api.pull_head("pat", "Acme/Widgets", 1, &mut HashMap::new())
            .await,
        Err(GhError::Failed(_))
    ));
    // A moved live base is read, not the pull's recorded base.
    fake.with(|s| {
        s.omit_pull_repos = false;
        s.repos.get_mut(&1).unwrap().branches[0].sha = sha('5');
    });
    let moved = api
        .pull_head("pat", "Acme/Widgets", 1, &mut HashMap::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.base_tip, sha('5'));

    // A merged pull request says so.
    fake.with(|s| {
        let pull = s.repos.get_mut(&1).unwrap().pulls.get_mut(&1).unwrap();
        pull.state = "closed".into();
        pull.merged = true;
    });
    let merged = api
        .pull_head("pat", "Acme/Widgets", 1, &mut HashMap::new())
        .await
        .unwrap()
        .unwrap();
    assert!((!merged.open, merged.merged) == (true, true));
}

#[tokio::test]
async fn runs_and_deployments_are_listed_for_the_exact_commit() {
    let fake = FakeGithub::start().await;
    with_pulls(&fake, 0);
    let (a, b) = (sha('a'), sha('b'));
    fake.with(|s| {
        let repo = s.repos.get_mut(&1).unwrap();
        repo.runs
            .push(run_json(1, 10, &a, "main", "completed", Some("success")));
        repo.runs.push(run_json(1, 11, &b, "main", "queued", None));
        repo.deployments.push((
            deployment_json(20, &a, "production"),
            vec![status_json(2, "success"), status_json(1, "pending")],
        ));
        repo.deployments
            .push((deployment_json(21, &b, "staging"), vec![]));
    });
    let api = api(&fake);
    let (runs, complete) = api.workflow_runs("pat", "Acme/Widgets", &a).await.unwrap();
    assert_eq!((runs.len(), complete), (1, true));
    assert_eq!(runs[0]["id"], 10);
    let (deployments, complete) = api.deployments("pat", "Acme/Widgets", &a).await.unwrap();
    assert_eq!((deployments.len(), complete), (1, true));
    let status = api
        .deployment_status("pat", "Acme/Widgets", 20)
        .await
        .unwrap();
    assert_eq!(status.unwrap()["state"], "success");
    assert!(
        api.deployment_status("pat", "Acme/Widgets", 21)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        api.deployment_status("pat", "Acme/Widgets", 99)
            .await
            .unwrap()
            .is_none()
    );

    fake.with(|s| {
        let repo = s.repos.get_mut(&1).unwrap();
        for id in 100..400 {
            repo.runs.push(run_json(1, id, &a, "main", "queued", None));
        }
    });
    let (runs, complete) = api.workflow_runs("pat", "Acme/Widgets", &a).await.unwrap();
    assert_eq!((runs.len(), complete), (300, false));
    let paths = fake.with(|s| {
        s.requests
            .iter()
            .map(|r| r.path_and_query.clone())
            .collect::<Vec<_>>()
    });
    assert!(paths.iter().any(|p| p.contains("/actions/runs?head_sha=")));
    assert!(paths.iter().any(|p| p.contains("/deployments?sha=")));
}
