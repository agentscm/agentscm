//! Facts for deciding whether a Work's file hold outlived its work: the linked pull request
//! merged and the source issue was closed as completed by that same pull request.
//!
//! The closure is a provider fact the sync stores as an observation. Missing, unreadable or
//! undecodable facts classify as `Unknown` or `MergedOnly`, never as `Settled`. A merge alone
//! never settles a Work: a "Part of" pull request merges while its issue stays open.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::connection::ConnectedRepository;
use super::github::{Gh, GhError};
use super::store::{ForgeIdentity, Principal, Store, User};
use super::work::{MAX_WORK_PAGE, WorkItem, WorkOverviewQuery, WorkSource, WorkState};
use super::work_lifecycle::OutcomeValue;
use super::work_reconcile::{WorkStage, WorkStageV1, work_stages_detailed};
use super::work_transition::{OperationalSelect, WorkLifecycleReader};
use crate::third_party::ThirdPartyText;

/// Observation kind and key prefix of one issue's closure fact.
pub const OBSERVATION_KIND: &str = "issue_closure";

/// The observation key of an issue.
pub fn observation_key(issue: u64) -> String {
    format!("issue:{issue}")
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    Completed,
    NotPlanned,
    /// Duplicate, reopened, absent or any reason this model does not name.
    Other,
}

/// How a source issue stands, as of one provider read.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IssueClosure {
    pub state: IssueState,
    pub reason: CloseReason,
    /// The pull request that closed the issue, when its latest closing event names one.
    #[serde(default)]
    pub closer_pull: Option<u64>,
    /// The provider id of the repository that pull request belongs to. An observation stored
    /// before it was read has none, and never settles a Work: it is read again instead.
    #[serde(default)]
    pub closer_repository_id: Option<i64>,
    /// When the issue closed, in Unix seconds. An observation stored before this was read has
    /// none, and then no Work is known to have begun before the close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
}

impl IssueClosure {
    /// Strict decode of a stored observation; `None` when it does not fit the model.
    pub fn decode(data: &str) -> Option<Self> {
        serde_json::from_str(data).ok()
    }

    /// A close by a pull request, with every field recorded, which the poll need not read again.
    /// An observation stored before a field was read lacks it, so it is read again instead.
    pub fn recorded_pull_close(&self) -> bool {
        self.state == IssueState::Closed
            && self.reason == CloseReason::Completed
            && self.closer_pull.is_some()
            && self.closer_repository_id.is_some()
            && self.closed_at.is_some()
    }

    /// Decode a GitHub GraphQL reply for the one-issue query. Anything unexpected is an
    /// error, so a partial reply can never be stored as a fact.
    pub fn from_graphql(body: &Value) -> Gh<Self> {
        let bad = || GhError::Failed("unreadable issue closure reply".into());
        let issue = &body["data"]["repository"]["issue"];
        let state = match issue["state"].as_str().ok_or_else(bad)? {
            "OPEN" => IssueState::Open,
            "CLOSED" => IssueState::Closed,
            _ => return Err(bad()),
        };
        if state == IssueState::Open {
            return Ok(Self {
                state,
                reason: CloseReason::Other,
                closer_pull: None,
                closer_repository_id: None,
                closed_at: None,
            });
        }
        let reason = match issue["stateReason"].as_str() {
            Some("COMPLETED") => CloseReason::Completed,
            Some("NOT_PLANNED") => CloseReason::NotPlanned,
            _ => CloseReason::Other,
        };
        let nodes = issue["timelineItems"]["nodes"].as_array().ok_or_else(bad)?;
        // Only the latest closing event counts; a Commit or other closer names no pull request.
        let closer = nodes.last().map(|node| &node["closer"]);
        let (closer_pull, closer_repository_id) = match closer {
            Some(closer) if closer["__typename"].as_str() == Some("PullRequest") => (
                Some(
                    closer["number"]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .ok_or_else(bad)?,
                ),
                Some(
                    closer["repository"]["databaseId"]
                        .as_i64()
                        .filter(|n| *n > 0)
                        .ok_or_else(bad)?,
                ),
            ),
            _ => (None, None),
        };
        Ok(Self {
            state,
            reason,
            closer_pull,
            closer_repository_id,
            closed_at: issue["closedAt"]
                .as_str()
                .and_then(super::github::parse_rfc3339),
        })
    }
}

/// What the merged facts of one Work say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergedHold {
    /// Linked pull request merged and it closed the source issue as completed.
    Settled { pull: u64, issue: u64 },
    /// Linked pull request merged and the source issue is still open ("Part of").
    MergedIssueOpen { pull: u64, issue: u64 },
    /// Linked pull request merged; the issue is absent, unknown or closed some other way.
    MergedOnly { pull: u64 },
    /// The Work has a known link that is not merged.
    NotMerged,
    /// Not enough is known.
    Unknown,
}

/// Classify. `merged_pull` is the Work's linked pull request when it merged; `closure` is the
/// stored fact for `issue`, if any; `repository_id` is the Work's repository, which the closing
/// pull request must belong to (a pull request of another repository with the same number is
/// not it).
pub fn classify(
    merged_pull: Option<u64>,
    issue: Option<u64>,
    closure: Option<&IssueClosure>,
    repository_id: i64,
) -> MergedHold {
    let Some(pull) = merged_pull else {
        return MergedHold::Unknown;
    };
    let (Some(issue), Some(closure)) = (issue, closure) else {
        return MergedHold::MergedOnly { pull };
    };
    match closure.state {
        IssueState::Open => MergedHold::MergedIssueOpen { pull, issue },
        IssueState::Closed
            if closure.reason == CloseReason::Completed
                && closure.closer_pull == Some(pull)
                && closure.closer_repository_id == Some(repository_id) =>
        {
            MergedHold::Settled { pull, issue }
        }
        IssueState::Closed => MergedHold::MergedOnly { pull },
    }
}

/// The merged facts of one Work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedFacts {
    pub merged_pull: Option<u64>,
    pub issue: Option<u64>,
    pub closure: Option<IssueClosure>,
    pub hold: MergedHold,
    /// The Work is listed only because it is unreserved and its branch merged: it holds nothing.
    pub unreserved: bool,
    /// Its linked pull request merged and its read established that every pull request of the
    /// Work merged: no limit on the read, no declared pull request not known merged, and no other
    /// open pull request on its branch.
    pub all_merged: bool,
    /// The Work names no branch and its read found no pull request of it open or unknown. It may
    /// still declare pull requests, all of them merged.
    pub no_pull: bool,
    /// Its read settled at `Working` on one branch or none: no pull request open, merged or
    /// unknown on its branch. Declared pull requests, all merged if any, are the caller's to check.
    pub working: bool,
}

/// The Work's source issue number in `repository_id`/`full_name`, from its forge source or its
/// declared issue link. A source in another repository names no issue here.
pub fn source_issue(
    item: &WorkItem,
    provider: &str,
    full_name: &str,
    repository_id: i64,
) -> Option<u64> {
    if let WorkSource::Forge {
        provider: p,
        repository,
        issue,
        ..
    } = &item.source
        && p == provider
        && repository == full_name
    {
        return issue
            .trim_start_matches('#')
            .parse()
            .ok()
            .filter(|n| *n > 0);
    }
    let link = item.issue_link.as_ref()?;
    (link.provider == provider && link.repository_id == repository_id)
        .then(|| u64::try_from(link.number).ok().filter(|n| *n > 0))
        .flatten()
}

/// How long Work must be quiet before the issue its title names stands in for a link.
const TITLE_ISSUE_QUIET_SECONDS: i64 = 24 * 60 * 60;

/// The one issue of `full_name` that `item`'s title names (`#N` or `owner/name#N`), for Work
/// that names no issue otherwise: native, with no issue link, branch or issue choice by its
/// agent, and quiet for a day. It stands in for a link only when an issue's close is read and
/// acted on, and nothing is stored. "Clean up after #491" would match too; the issue must still
/// close as completed after the Work began, and the Work can be reopened.
pub fn title_issue(item: &WorkItem, full_name: &str, now: i64) -> Option<u64> {
    if !matches!(item.source, WorkSource::Native { .. })
        || item.issue_link.is_some()
        || item.branch.is_some()
        || !item.branches.is_empty()
        || !matches!(
            item.initial_issue_choice,
            super::work_issues::WorkIssueChoice::NotProvided {}
        )
        || item.last_checkin_at > now - TITLE_ISSUE_QUIET_SECONDS
    {
        return None;
    }
    let numbers = super::planned_issues::exact_issue_numbers(&item.title, full_name, None);
    (numbers.len() == 1)
        .then(|| numbers.first().and_then(|n| u64::try_from(*n).ok()))
        .flatten()
}

/// Merged facts for `item`. `stage` is its entry from `work_reconcile::work_stages_detailed`
/// and `unsettled` whether that read could not establish that every pull request of the Work
/// merged (a limit on its own read, a declared pull request not known merged, or another open
/// candidate on its branch); such a Work is never `Settled`. `observation_repo` is the connected repository's observation scope (`rep_…`). An unreadable
/// or undecodable closure is treated as unknown. `now` decides whether `title_issue` applies.
#[allow(clippy::too_many_arguments)]
pub fn facts(
    store: &dyn Store,
    observation_repo: &str,
    item: &WorkItem,
    stage: Option<&WorkStageV1>,
    unsettled: bool,
    provider: &str,
    (full_name, repository_id): (&str, i64),
    now: i64,
) -> MergedFacts {
    let merged_pull = stage
        .filter(|s| s.stage == WorkStage::PullRequestMerged)
        .and_then(|s| s.pull_request)
        .and_then(|n| u64::try_from(n).ok());
    // A title stands in only for Work its read shows has no pull request (`Working`): one with a
    // pull request completes on its merge.
    let issue = source_issue(item, provider, full_name, repository_id).or_else(|| {
        stage
            .filter(|s| s.stage == WorkStage::Working)
            .and_then(|_| title_issue(item, full_name, now))
    });
    let closure = issue.and_then(|issue| {
        store
            .observation(observation_repo, OBSERVATION_KIND, &observation_key(issue))
            .ok()
            .flatten()
            .and_then(|row| IssueClosure::decode(&row.data))
    });
    let hold = match (stage, merged_pull) {
        (Some(s), None) if matches!(s.stage, WorkStage::Working | WorkStage::PullRequestOpen) => {
            MergedHold::NotMerged
        }
        _ => classify(merged_pull, issue, closure.as_ref(), repository_id),
    };
    let hold = match hold {
        MergedHold::Settled { pull, .. } if unsettled => MergedHold::MergedOnly { pull },
        other => other,
    };
    MergedFacts {
        merged_pull,
        issue,
        closure,
        hold,
        unreserved: false,
        all_merged: merged_pull.is_some() && !unsettled,
        no_pull: !unsettled
            && item.branch.is_none()
            && stage.is_some_and(|s| s.stage == WorkStage::Working),
        working: !unsettled
            && stage.is_some_and(|s| s.stage == WorkStage::Working && s.branches.is_empty()),
    }
}

/// The issue whose close says this Work is done, and when it closed: closed as completed, by
/// anyone, after the Work began, while every pull request of the Work merged or it never had one.
/// The Work must also be active or paused. Whether a session still holds it is the caller's to
/// check, and a stored closure can be older than the issue's present state.
pub fn closed_issue(item: &WorkItem, facts: &MergedFacts) -> Option<(u64, i64)> {
    if !matches!(item.state, WorkState::Active | WorkState::Paused)
        || !(facts.all_merged || facts.no_pull)
    {
        return None;
    }
    let (issue, closure) = (facts.issue?, facts.closure?);
    let at = closure.closed_at.filter(|at| *at > item.created_at)?;
    (closure.state == IssueState::Closed && closure.reason == CloseReason::Completed)
        .then_some((issue, at))
}

/// How long Work must be quiet before the Hub proposes abandoning it.
pub const QUIET_WEEK_SECONDS: i64 = 7 * 24 * 60 * 60;

/// How long merged Work the Hub could not end on its merge stays open after it went quiet. For
/// active or paused Work whose owner has an idle session, `settle_shipped` asks after a week, and
/// the owner has a second week to answer. Blocked or handed-over Work, and Work of an owner with
/// no idle session, is not asked and simply waits the two weeks.
pub const UNSETTLED_SECONDS: i64 = 2 * QUIET_WEEK_SECONDS;

/// Pages of unfinished Work, of each list, one merged-facts read takes: 2,000 Work. A
/// repository with more is read in part, and the read logs it.
const MAX_FACT_PAGES: usize = 20;

/// When active or paused Work was last heard from (check-in or checkpoint), if that was at least
/// a week before `now` and nothing says it shipped: its read settled with no pull request open,
/// merged or unknown (`facts.working`), it declares no pull request (`declared`), and its source
/// issue's stored close is not "completed". Work that shipped without the Hub seeing it is left to
/// its owner. Its `next_action` does not keep it. Blocked and handed-over Work stays.
pub fn quiet_week(item: &WorkItem, facts: &MergedFacts, declared: bool, now: i64) -> Option<i64> {
    let completed = facts
        .closure
        .is_some_and(|c| c.state == IssueState::Closed && c.reason == CloseReason::Completed);
    if !matches!(item.state, WorkState::Active | WorkState::Paused)
        || !facts.working
        || declared
        || completed
    {
        return None;
    }
    let last = quiet_since(item);
    (last <= now - QUIET_WEEK_SECONDS).then_some(last)
}

/// When Work was last heard from: its last check-in or checkpoint.
fn quiet_since(item: &WorkItem) -> i64 {
    item.current
        .as_ref()
        .map(|c| c.at)
        .into_iter()
        .fold(item.last_checkin_at, i64::max)
}

/// Whether the poll reads the source issue of this Work: its pull request merged, it has none
/// and nobody is on it, or it has been quiet for a week (`quiet_week` reads the close).
pub fn reads_closure(item: &WorkItem, facts: &MergedFacts, now: i64) -> bool {
    let stale = item.claim_status == super::work::ClaimStatus::Stale;
    facts.merged_pull.is_some()
        || (facts.no_pull && stale)
        // ponytail: also re-reads quiet Work that will never lapse (already lapsed once, or
        // declaring a pull request), inside the poll's 50-read cap; upgrade: skip `hub_lapse`.
        || (facts.working && stale && item.last_checkin_at <= now - QUIET_WEEK_SECONDS)
}

/// Whether the stored closure of `item`'s source issue says it is closed as completed by a pull
/// request. A cheap, necessary condition for `Settled` that reads one observation and no stages.
pub fn closed_by_pull(
    store: &dyn Store,
    repo: &ConnectedRepository,
    item: &WorkItem,
    provider: &str,
) -> bool {
    source_issue(item, provider, &repo.full_name, repo.repository_id)
        .and_then(|issue| {
            store
                .observation(&repo.id, OBSERVATION_KIND, &observation_key(issue))
                .ok()
                .flatten()
        })
        .and_then(|row| IssueClosure::decode(&row.data))
        .is_some_and(|c| {
            c.state == IssueState::Closed
                && c.reason == CloseReason::Completed
                && c.closer_pull.is_some()
        })
}

/// The merged facts of the unfinished Work of one connected repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepositoryFacts {
    /// Ordered by Work id. Work the overview did not list is absent, which is safe: an unlisted
    /// Work is never considered. A limit on one Work's read keeps only that Work from `Settled`.
    pub work: Vec<(WorkItem, MergedFacts)>,
}

/// The repository's own scope as a `Principal`, for the stage logic that reads by repository
/// name and id. It holds no token and cannot write; it is never handed to a caller.
fn repository_principal(provider: &str, repo: &ConnectedRepository) -> Principal {
    Principal {
        token_id: String::new(),
        name: String::new(),
        repository: repo.full_name.clone(),
        repository_id: Some(repo.repository_id),
        expires_at: i64::MAX,
        read_only: true,
        owner: User {
            id: String::new(),
            identity: ForgeIdentity {
                provider: provider.to_owned(),
                host: repo.host.clone(),
                user_id: 0,
            },
            login: String::new(),
            name: None,
            disabled: false,
        },
    }
}

/// Merged facts for every unfinished Work in `repo` that the repository overview lists: Work
/// holding a reservation, and Work whose branch has not merged. `provider` is the connection's
/// provider (`github`). Callers run this in the Hub, where the repository scope needs no token.
pub fn repository_facts(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    now: i64,
) -> super::Result<RepositoryFacts> {
    repository_facts_where(store, provider, repo, now, |_| true)
}

/// `repository_facts` for the listed Work `keep` accepts; the stage read, the costly part, runs
/// only for those.
pub fn repository_facts_where(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    now: i64,
    keep: impl Fn(&WorkItem) -> bool,
) -> super::Result<RepositoryFacts> {
    let principal = repository_principal(provider, repo);
    let mut all = Vec::new();
    let mut after = None;
    let mut complete = false;
    for _ in 0..MAX_FACT_PAGES {
        let page = store.repository_work_overview(
            &principal.owner,
            &repo.full_name,
            repo.repository_id,
            &WorkOverviewQuery {
                recent_since: None,
                limit: MAX_WORK_PAGE,
                after: after.take(),
            },
            now,
        )?;
        let last = page.current.last().map(|item| item.id.clone());
        all.extend(page.current);
        if page.current_complete || last.is_none() {
            complete = true;
            break;
        }
        after = last;
    }
    after = None;
    // The overview hides unreserved Work whose branch merged; the merged facts are about it.
    let mut hidden = BTreeSet::new();
    let mut hidden_complete = false;
    for _ in 0..MAX_FACT_PAGES {
        let page = store.repository_unreserved_merged_work(
            &principal.owner,
            &repo.full_name,
            repo.repository_id,
            MAX_WORK_PAGE,
            after.as_deref(),
            now,
        )?;
        let full = page.len() == MAX_WORK_PAGE;
        after = page.last().map(|item| item.id.clone());
        hidden.extend(page.iter().map(|item| item.id.clone()));
        all.extend(page);
        if !full {
            hidden_complete = true;
            break;
        }
    }
    if !complete || !hidden_complete {
        super::error_envelope::log_internal(&format!(
            "merged facts for {} read only the first {MAX_FACT_PAGES} pages of Work",
            repo.full_name
        ));
    }
    let listed: Vec<&WorkItem> = all.iter().filter(|item| keep(item)).collect();
    let items: Vec<_> = listed
        .iter()
        .map(|item| (*item, OutcomeValue::None))
        .collect();
    let reader = WorkLifecycleReader::Person {
        owner: &principal.owner,
        repository: &repo.full_name,
        repository_id: repo.repository_id,
    };
    let (stages, _, unsettled) = work_stages_detailed(store, &principal, &reader, &items, now);
    let mut work: Vec<_> = listed
        .iter()
        .map(|item| {
            let mut facts = facts(
                store,
                &repo.id,
                item,
                stages.get(&item.id),
                unsettled.contains(&item.id),
                provider,
                (&repo.full_name, repo.repository_id),
                now,
            );
            facts.unreserved = hidden.contains(&item.id);
            ((*item).clone(), facts)
        })
        .collect();
    work.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    Ok(RepositoryFacts { work })
}

/// Merged facts of one Work for a caller holding a `Principal` (an MCP or hook request). The
/// observation scope is the connected repository found by the principal's host, repository name
/// and id (`sync::find_repository`), whose `rep_` id keys the closure observation. `None` when
/// that repository is not connected.
pub fn work_facts(
    store: &dyn Store,
    principal: &Principal,
    item: &WorkItem,
    now: i64,
) -> Option<MergedFacts> {
    let repo = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    )
    .ok()??;
    work_facts_in(store, principal, &repo, item, now)
}

fn work_facts_in(
    store: &dyn Store,
    principal: &Principal,
    repo: &ConnectedRepository,
    item: &WorkItem,
    now: i64,
) -> Option<MergedFacts> {
    let reader = WorkLifecycleReader::Token(&principal.token_id);
    let (stages, _, unsettled) = work_stages_detailed(
        store,
        principal,
        &reader,
        &[(item, OutcomeValue::None)],
        now,
    );
    Some(facts(
        store,
        &repo.id,
        item,
        stages.get(&item.id),
        unsettled.contains(&item.id),
        &principal.owner.identity.provider,
        (&repo.full_name, repo.repository_id),
        now,
    ))
}

fn release_key(host: &str, repository_id: i64) -> String {
    format!(
        "merged_release:repo:{}",
        super::store::repository_scope(host, "", Some(repository_id))
    )
}

/// Whether the repository opted in to releasing the hold of Work its merged pull request
/// finished. Off unless the stored value is exactly `on`; a missing or unreadable value is off.
pub fn merged_release_enabled(store: &dyn Store, host: &str, repository_id: i64) -> bool {
    store
        .get_setting(&release_key(host, repository_id))
        .ok()
        .flatten()
        .as_deref()
        == Some("on")
}

/// Switches the repository's automatic release on or off; the caller has checked that `actor`
/// may.
pub fn set_merged_release(
    store: &dyn Store,
    host: &str,
    repository_id: i64,
    enabled: bool,
    actor: &str,
) -> super::Result<()> {
    let value = if enabled { "on" } else { "off" };
    store.set_setting(&release_key(host, repository_id), value, actor)
}

/// The audience under which a policy release is claimed, once per Work ever.
const POLICY_RELEASE: &str = "policy_release";

/// The audience under which the Hub's completion of merged Work is claimed, once per Work ever.
pub(super) const HUB_COMPLETE: &str = "hub_complete";

/// The audience under which the Hub's abandoning of quiet Work is claimed, once per Work ever.
pub(super) const HUB_LAPSE: &str = "hub_lapse";

/// The once-ever marker a policy `transition` claims inside its transaction, and what it did.
pub(crate) fn hub_end_marker(
    transition: super::work_transition::WorkTransitionKind,
) -> Option<(&'static str, &'static str)> {
    use super::work_transition::WorkTransitionKind::{Abandon, Complete};
    match transition {
        Complete => Some((HUB_COMPLETE, "completed")),
        Abandon => Some((HUB_LAPSE, "abandoned")),
        _ => None,
    }
}

/// After a refused policy release: keeps the `policy_release` claim when a re-read shows the
/// Work's hold is gone (someone else released it), else gives the claim back so a later run can
/// release. An unreadable Work counts as still holding. Returns whether the claim was kept.
pub fn settle_refused_release(
    store: &dyn Store,
    reader: &WorkLifecycleReader<'_>,
    work: &str,
    now: i64,
) -> bool {
    let gone = store
        .work_operational(reader, &OperationalSelect::One(work), now)
        .ok()
        .and_then(|o| o.work.first().map(|w| w.reservation.basis.is_none()))
        .unwrap_or(false);
    if !gone {
        let _ = store.unclaim_merge_prompt(work, POLICY_RELEASE);
    }
    gone
}

/// For a repository that opted in, releases the hold of each unfinished Work whose every linked
/// pull request merged and whose source issue the Work's linked pull request closed as completed
/// (`MergedHold::Settled`), when that issue's closure was read and stored in this poll (`read`). It
/// releases the hold only: the Work stays unfinished with no outcome. Returns the ids released.
///
/// The policy releases a Work at most once. It claims the `policy_release` marker (the same
/// once-ever claim the finish prompts use) before it releases, so a lead or owner who then
/// resumes the Work keeps the hold: later polls find the marker taken. The claim comes before the
/// transition so two pollers cannot both release. It is given back when the transition fails
/// with a store error, and when it is refused as stale (the Work changed in some unrelated way)
/// but a re-read still shows the hold, so a later run can release; it is kept only when that
/// re-read shows the hold is gone. A crash between the claim and the transition spends it, which
/// only leaves the hold to lapse by itself, as it would without the policy.
///
/// A Work whose own read hit a limit, that declares a pull request not known merged, or that has
/// another open pull request on its branch is never `Settled`, whatever the rest of the
/// repository looks like. A missing or unreadable closure, an open issue, or an issue closed
/// another way is never `Settled` either, so the Work keeps its hold.
///
/// The release is a transition by the policy actor, fenced by the Work's generation and
/// sequence, so a lead acting at the same moment changes nothing twice: a Work no longer holding
/// is skipped and a stale fence is refused and skipped. A failure on one Work is logged and does
/// not stop the others.
pub fn release_settled(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    read: &BTreeSet<u64>,
    now: i64,
) -> super::Result<Vec<String>> {
    use super::work_transition::{WorkTransitionActor, WorkTransitionKind, WorkTransitionRequest};
    let mut released = Vec::new();
    if read.is_empty() || !merged_release_enabled(store, &repo.host, repo.repository_id) {
        return Ok(released);
    }
    // A closure this poll did not read again may be stale (the issue reopened), so only Work whose
    // issue was read now is released.
    let found = repository_facts_where(store, provider, repo, now, |item| {
        source_issue(item, provider, &repo.full_name, repo.repository_id)
            .is_some_and(|issue| read.contains(&issue))
    })?;
    for (item, facts) in &found.work {
        let MergedHold::Settled { pull, issue } = facts.hold else {
            continue;
        };
        let attempt = || -> super::Result<bool> {
            let Some(owner) = store.user_by_id(&item.owner)?.filter(|u| !u.disabled) else {
                return Ok(false);
            };
            let reader = WorkLifecycleReader::Person {
                owner: &owner,
                repository: &repo.full_name,
                repository_id: repo.repository_id,
            };
            let overview =
                store.work_operational(&reader, &OperationalSelect::One(&item.id), now)?;
            let Some(current) = overview
                .work
                .first()
                .filter(|w| w.reservation.basis.is_some())
            else {
                return Ok(false);
            };
            if !store.claim_merge_prompt(&item.id, POLICY_RELEASE, now)? {
                return Ok(false);
            }
            let request = WorkTransitionRequest {
                work_id: item.id.clone(),
                operation_id: format!(
                    "repository-policy:{}:{}:{}",
                    item.id, current.generation, current.updated_seq
                ),
                generation: current.generation,
                expected_updated_seq: current.updated_seq,
                session: None,
                transition: WorkTransitionKind::Release,
                reason: format!(
                    "Released by repository policy: pull request #{pull} merged and closed #{issue} as completed."
                ),
                superseded_by: None,
                participants: Vec::new(),
                paths: Vec::new(),
            };
            let actor = WorkTransitionActor::Policy {
                owner: &owner,
                repository: &repo.full_name,
                repository_id: repo.repository_id,
            };
            match store.work_transition(&actor, &request, now) {
                Ok(_) => Ok(true),
                // The fence moved or the Work no longer holds. The claim stays only when a
                // re-read shows the hold is gone; otherwise it is given back for a later run.
                Err(error @ (super::HubError::Invalid(_) | super::HubError::Transition(..))) => {
                    settle_refused_release(store, &reader, &item.id, now);
                    Err(error)
                }
                Err(error) => {
                    let _ = store.unclaim_merge_prompt(&item.id, POLICY_RELEASE);
                    Err(error)
                }
            }
        };
        match attempt() {
            Ok(true) => released.push(item.id.clone()),
            Ok(false) => {}
            // A fence the Work moved past, or a hold already gone: nothing to release.
            Err(super::HubError::Invalid(_) | super::HubError::Transition(..)) => {}
            Err(error) => super::error_envelope::log_internal(&error),
        }
    }
    Ok(released)
}

/// Whether the Hub completes `facts`' Work on its observed merge: every pull request of the Work
/// merged, and its source issue, when it has one, was closed as completed by that pull request.
/// A "Part of" pull request merges while its issue stays open, so a Work with an issue that is
/// open, unread or closed another way is never completed.
fn completes_on_merge(facts: &MergedFacts) -> Option<u64> {
    if !facts.all_merged {
        return None;
    }
    match facts.hold {
        MergedHold::Settled { pull, .. } => Some(pull),
        MergedHold::MergedOnly { pull } if facts.issue.is_none() => Some(pull),
        _ => None,
    }
}

/// The branches of a Work with no merged pull request yet, as safe text.
pub(super) fn unmerged_branches(stage: Option<&WorkStageV1>) -> Vec<String> {
    stage
        .into_iter()
        .flat_map(|s| &s.branches)
        .filter(|b| b.merged_pull_request.is_none())
        .map(|b| ThirdPartyText::new(&b.branch, 120).to_string())
        .collect()
}

/// Some of the Work's branches merged and others did not.
pub(super) fn partly_merged(stage: Option<&WorkStageV1>) -> bool {
    stage.is_some_and(|s| s.branches.iter().any(|b| b.merged_pull_request.is_some()))
        && !unmerged_branches(stage).is_empty()
}

/// Why a status row's Work is still open: a reason naming the specifics, and what happens next
/// (`None` keeps the row's own action). Read from the same facts and once-ever markers as
/// [`complete_merged`]. `freshness` is the row's claim: when `Unknown`, the row's action stands
/// and nothing says the lead is gone. `held` is a reservation.
pub(super) fn reassessment(
    store: &dyn Store,
    provider: &str,
    item: &WorkItem,
    stage: Option<&WorkStageV1>,
    facts: &MergedFacts,
    (freshness, held): (super::work::ClaimStatus, bool),
) -> Option<(String, Option<String>)> {
    let claimed = |marker: &str| {
        store
            .merge_prompt_claimed(&item.id, marker)
            .unwrap_or(false)
    };
    use super::work::ClaimStatus;
    let live = freshness == ClaimStatus::Active;
    let say = |reason: String, next: &str| {
        let next = (freshness != ClaimStatus::Unknown).then(|| next.to_owned());
        Some((reason, next))
    };
    let quiet_two_weeks = "After two quiet weeks with no live session the Hub completes it; its lead can complete it sooner.";
    let unmerged = unmerged_branches(stage);
    let closed = closed_issue(item, facts);
    // The two cases `complete_one` never completes, whatever else holds.
    if facts.merged_pull.is_some() || closed.is_some() {
        if claimed(HUB_COMPLETE) {
            return say(
                "The Hub completed it once and it was reopened.".to_owned(),
                "The Hub will not complete it again: its lead completes it when the work is done.",
            );
        }
        if held && claimed(POLICY_RELEASE) {
            return say(
                "It was resumed after the automatic release of its hold.".to_owned(),
                "The Hub leaves it to its lead, who completes it when the work is done.",
            );
        }
    }
    if !unmerged.is_empty() {
        return say(
            format!("No merged pull request for branch {}.", unmerged.join(", ")),
            "The Hub completes it once every listed branch merged; its lead drops an abandoned branch from `branches`.",
        );
    }
    let Some(pull) = facts.merged_pull else {
        if let Some((issue, _)) = closed {
            return say(
                format!(
                    "Issue #{issue} was closed as completed{}.",
                    if live {
                        " while its lead is still live"
                    } else {
                        ""
                    }
                ),
                "The Hub completes it on a poll that reads the close and finds no live session.",
            );
        }
        return (freshness == ClaimStatus::Stale && (facts.working || facts.no_pull)).then(|| {
            (
                "Its claim is quiet and no pull request of it is open or merged.".to_owned(),
                None,
            )
        });
    };
    if !facts.all_merged {
        return say(
            "Not every pull request of this Work is known to have merged (a declared or another open one, or an incomplete read).".to_owned(),
            "The Hub completes it once it knows they all merged.",
        );
    }
    if completes_on_merge(facts).is_some() {
        return say(
            format!("Pull request #{pull} merged; the Hub has not completed it yet."),
            "The Hub completes it on its next sync of the repository.",
        );
    }
    // Only a Work with a source issue declines here.
    let issue = facts.issue?;
    let live_note = if live { " Its lead is still live." } else { "" };
    let Some(closure) = facts.closure else {
        return if provider == "github" {
            say(
                format!("The Hub has not read whether issue #{issue} is closed.{live_note}"),
                &format!(
                    "The Hub reads it on its next sync and completes this Work if pull request #{pull} closed the issue as completed."
                ),
            )
        } else {
            say(
                format!(
                    "The Hub reads no issue close on this forge, so issue #{issue} is unconfirmed.{live_note}"
                ),
                quiet_two_weeks,
            )
        };
    };
    if closure.state == IssueState::Open {
        return say(
            format!("Issue #{issue} is still open.{live_note}"),
            quiet_two_weeks,
        );
    }
    let by = match closure.closer_pull {
        Some(other) if other != pull => format!("by pull request #{other}, not #{pull}"),
        _ if closure.reason != CloseReason::Completed => "but not as completed".to_owned(),
        Some(_) => format!(
            "by a pull request #{pull} whose repository is different or unconfirmed, so not by this Work's"
        ),
        None => format!("but not by pull request #{pull}"),
    };
    say(
        format!("Issue #{issue} was closed {by}.{live_note}"),
        if closed.is_some() {
            "The Hub completes it on the issue's close, on a poll that reads it and finds no live session."
        } else {
            quiet_two_weeks
        },
    )
}

/// Completes each unfinished Work of `repo` whose pull request the Hub observed merge, so Work
/// whose agent ended its turn before the merge queue merged does not stay open holding files.
/// It also completes Work that `closed_issue` says its issue's close finished, when that closure
/// was read in this poll (`fresh`), so an issue reopened since an older read is not trusted.
/// Returns the ids completed.
///
/// A Work is completed when `completes_on_merge` accepts its facts and it is unfinished, even
/// while its lead is live: a live session reads as an active claim, so waiting for it could hold
/// the Work forever. A blocked or handed-over Work whose pull requests all merged is completed
/// too: the change shipped, and otherwise it waits on a person or a next lead who may never
/// come. Every other completion here (long quiet, or the issue's close) leaves Work with an
/// active claim to its lead. The Hub completes a Work at most once ever (the `hub_complete` marker), so a
/// lead who reopens it keeps it open, and it leaves alone a Work its lead resumed after the
/// opted-in policy released it.
///
/// A Work whose pull requests all merged but that `completes_on_merge` declines (a "Part of"
/// pull request, or an issue closed another way) is completed once it has been quiet for
/// [`UNSETTLED_SECONDS`], whether or not `settle_shipped` could ask its owner in between.
///
/// The completion is a `complete` transition by the policy actor for the Work's owner, fenced
/// by the Work's generation and sequence, with an operation id naming both, so a lead finishing
/// at the same moment changes nothing twice and a retry replays. The outcome reads
/// `hub_observed_merge`, or `hub_observed_issue_close` for a completion by the issue's close. A
/// failure on one Work is logged and does not stop the others.
pub fn complete_merged(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    fresh: &BTreeSet<u64>,
    now: i64,
) -> super::Result<Vec<String>> {
    let found = repository_facts_where(store, provider, repo, now, |item| {
        item.state != WorkState::Finished
    })?;
    let mut completed = Vec::new();
    for (item, facts) in &found.work {
        let long_quiet = facts.all_merged && quiet_since(item) <= now - UNSETTLED_SECONDS;
        let cause = match (completes_on_merge(facts), facts.merged_pull) {
            (Some(pull), _) => Completion::Merge(pull),
            (None, Some(pull)) if long_quiet => Completion::Merge(pull),
            (None, _) => match closed_issue(item, facts) {
                Some((issue, _)) if fresh.contains(&issue) => Completion::IssueClose(issue),
                _ => continue,
            },
        };
        let quiet_only = completes_on_merge(facts).is_none();
        if complete_one(store, repo, item, cause, quiet_only, None, now) {
            completed.push(item.id.clone());
        }
    }
    Ok(completed)
}

/// Abandons each unfinished Work of `repo` that `quiet_week` says nothing has kept for a week:
/// no check-in, checkpoint or lease renewal, no pull request open, merged, unknown or declared,
/// and a source issue, when it has one, read this poll (`fresh`) and not closed as completed.
/// Run after `complete_merged`, so Work an issue's close finished is completed first. Returns the
/// ids abandoned.
///
/// The Work must be active or paused with no live session. As with `complete_merged`, the
/// transition is the policy actor's for the Work's owner, fenced by generation and sequence,
/// and the Hub abandons a Work at most once ever (the `hub_lapse` marker), so a reopened Work
/// stays open. The outcome reads `hub_lapsed`. Abandoned Work can be reopened.
pub fn lapse_quiet(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    fresh: &BTreeSet<u64>,
    now: i64,
) -> super::Result<Vec<String>> {
    let found = repository_facts_where(store, provider, repo, now, |item| {
        matches!(item.state, WorkState::Active | WorkState::Paused)
            && item.last_checkin_at <= now - QUIET_WEEK_SECONDS
            && !store
                .merge_prompt_claimed(&item.id, HUB_LAPSE)
                .unwrap_or(true)
    })?;
    let principal = repository_principal(provider, repo);
    let reader = WorkLifecycleReader::Person {
        owner: &principal.owner,
        repository: &repo.full_name,
        repository_id: repo.repository_id,
    };
    let mut lapsed = Vec::new();
    for (item, facts) in &found.work {
        // An issue this poll did not read may have closed as completed since the stored read.
        if facts.issue.is_some_and(|issue| !fresh.contains(&issue)) {
            continue;
        }
        let Ok(Some(declared)) = store.work_declared_links_scoped(&reader, &item.id, now) else {
            continue;
        };
        // The lease renewal is checked against the current read in `complete_one`.
        let Some(since) = quiet_week(item, facts, !declared.is_empty(), now) else {
            continue;
        };
        if complete_one(store, repo, item, Completion::Lapse(since), true, None, now) {
            lapsed.push(item.id.clone());
        }
    }
    Ok(lapsed)
}

/// Asks an idle session of its owner to settle each unfinished Work of `repo` that has been quiet
/// for a week and shipped, but that the Hub could not end itself: its pull request merged, or its
/// source issue is stored as closed as completed. Run after `lapse_quiet`. `idle` gives the
/// owner's idle sessions in `repo` as (agent token, session), best first; the first one gets the
/// message, through [`send_from_hub`], so the owner's `ignore` mode and the daily cap hold. The
/// agent completes or abandons the Work, or leaves it open with a next step. Returns the ids asked
/// about.
///
/// The Hub asks once per change in evidence (the `settle:<digest>` marker over the merged pull
/// request, the issue's close and when the Work went quiet), never about Work it already ended
/// once, never about Work a live session or a lease renewed within the week holds, and only the
/// Work's own owner. With no idle session, or a message not sent, nothing is claimed, so a later
/// poll asks again. Merged Work still open after [`UNSETTLED_SECONDS`] `complete_merged` ends.
pub fn settle_shipped(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    idle: impl Fn(&User) -> Vec<(String, String)>,
    now: i64,
) -> super::Result<Vec<String>> {
    settle_shipped_for(store, provider, repo, None, idle, now)
}

/// Queue settlement for the owner's newly prompted session through the regular delivery path.
pub fn settle_at_prompt(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
    now: i64,
) -> super::Result<()> {
    if principal.read_only {
        return Ok(());
    }
    let Some(repo) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    )?
    else {
        return Ok(());
    };
    settle_shipped_for(
        store,
        &principal.owner.identity.provider,
        &repo,
        Some(&principal.owner.id),
        |_| vec![(principal.token_id.clone(), session.to_owned())],
        now,
    )?;
    Ok(())
}

fn settle_shipped_for(
    store: &dyn Store,
    provider: &str,
    repo: &ConnectedRepository,
    owner_id: Option<&str>,
    idle: impl Fn(&User) -> Vec<(String, String)>,
    now: i64,
) -> super::Result<Vec<String>> {
    use super::work::ClaimStatus;
    use sha2::{Digest, Sha256};
    let found = repository_facts_where(store, provider, repo, now, |item| {
        owner_id.is_none_or(|id| item.owner == id)
            && matches!(item.state, WorkState::Active | WorkState::Paused)
            && item.last_checkin_at <= now - QUIET_WEEK_SECONDS
            && [HUB_COMPLETE, HUB_LAPSE]
                .iter()
                .all(|m| !store.merge_prompt_claimed(&item.id, m).unwrap_or(true))
    })?;
    let mut asked = Vec::new();
    for (item, facts) in &found.work {
        let closed = facts
            .closure
            .filter(|c| c.state == IssueState::Closed && c.reason == CloseReason::Completed);
        let shipped = match (facts.merged_pull, facts.issue.filter(|_| closed.is_some())) {
            (Some(pull), Some(issue)) => {
                format!("pull request #{pull} merged and issue #{issue} closed as completed")
            }
            (Some(pull), None) => format!("pull request #{pull} merged"),
            (None, Some(issue)) => format!("issue #{issue} closed as completed"),
            (None, None) => continue,
        };
        let Some(owner) = store.user_by_id(&item.owner)?.filter(|u| !u.disabled) else {
            continue;
        };
        let reader = WorkLifecycleReader::Person {
            owner: &owner,
            repository: &repo.full_name,
            repository_id: repo.repository_id,
        };
        let overview = store.work_operational(&reader, &OperationalSelect::One(&item.id), now)?;
        let Some(_current) = overview.work.first().filter(|w| {
            matches!(w.state, WorkState::Active | WorkState::Paused)
                && w.freshness != ClaimStatus::Active
        }) else {
            continue;
        };
        let since = quiet_since(item);
        if since > now - QUIET_WEEK_SECONDS {
            continue;
        }
        let evidence = serde_json::to_vec(&(facts.merged_pull, facts.issue, closed, since))
            .unwrap_or_default();
        let digest = Sha256::digest(&evidence);
        let marker = format!(
            "settle:{}",
            digest
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        // Before the session scan, which every poll would otherwise repeat.
        if store.merge_prompt_claimed(&item.id, &marker)? {
            continue;
        }
        let Some((token, session)) = idle(&owner).into_iter().next() else {
            continue;
        };
        let note = format!(
            "Work {id} has been quiet since Unix {since}, and {shipped}, but nothing ended it. Read it with agentscm_work_status (work_id {id}). If it is done, complete it with agentscm_work_transition; if it was dropped, abandon it; cite this message and the evidence in the reason. If work remains, leave it open and checkpoint the next step.",
            id = item.id,
        );
        if !store.claim_merge_prompt(&item.id, &marker, now)? {
            continue;
        }
        match super::agent_messages::send_from_hub(
            store,
            &owner.id,
            repo.repository_id,
            (&token, &session),
            &item.id,
            note,
            now,
        ) {
            Ok(Some(_)) => asked.push(item.id.clone()),
            Ok(None) => {
                let _ = store.unclaim_merge_prompt(&item.id, &marker);
            }
            Err(error) => {
                let _ = store.unclaim_merge_prompt(&item.id, &marker);
                return Err(error);
            }
        }
    }
    Ok(asked)
}

/// Completes the Work that `session` of `principal` leads whose pull request merged, as
/// `complete_merged` does on a merge: the session is ending its turn having asked nothing, or
/// ending. Returns the ids completed.
pub fn complete_led_merged(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
    now: i64,
) -> Vec<String> {
    complete_led_merged_for(store, principal, session, None, now)
}

/// A native callback retains its original transport identity through the policy transaction.
pub fn complete_led_merged_with_transport(
    store: &dyn Store,
    principal: &Principal,
    native: &str,
    incarnation: Option<&str>,
    now: i64,
) -> Vec<String> {
    let Ok(session) = store.session_name_for(&principal.token_id, Some(native), now) else {
        return Vec::new();
    };
    complete_led_merged_for(
        store,
        principal,
        &session,
        Some((&principal.token_id, Some(native), incarnation)),
        now,
    )
}

fn complete_led_merged_for(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
    guard: Option<(&str, Option<&str>, Option<&str>)>,
    now: i64,
) -> Vec<String> {
    if principal.read_only {
        return Vec::new();
    }
    let Ok(led) = store.session_led_work(&principal.token_id, session) else {
        return Vec::new();
    };
    // Cheapest first: Work the Hub already completed once is its lead's.
    let led: Vec<_> = led
        .into_iter()
        .filter(|item| matches!(item.state, WorkState::Active | WorkState::Paused))
        .filter(|item| {
            !store
                .merge_prompt_claimed(&item.id, HUB_COMPLETE)
                .unwrap_or(true)
        })
        .collect();
    if led.is_empty() {
        return Vec::new();
    }
    let Ok(Some(repo)) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    ) else {
        return Vec::new();
    };
    led.into_iter()
        .filter(|item| {
            work_facts_in(store, principal, &repo, item, now)
                .and_then(|facts| completes_on_merge(&facts))
                .is_some_and(|pull| {
                    complete_one(
                        store,
                        &repo,
                        item,
                        Completion::Merge(pull),
                        false,
                        guard,
                        now,
                    )
                })
        })
        .map(|item| item.id)
        .collect()
}

/// Why the Hub ends a Work: its pull request merged or its issue closed as completed (it
/// completes it), or it was quiet for a week since the time given (it abandons it).
#[derive(Clone, Copy)]
enum Completion {
    Merge(u64),
    IssueClose(u64),
    Lapse(i64),
}

/// The operation id prefix of a completion by an issue's close; the outcome's provenance reads it.
pub(super) const ISSUE_CLOSE_OPERATION: &str = "hub-observed-issue-close:";

/// The operation id prefix of the Hub abandoning quiet Work; the outcome's provenance reads it.
pub(super) const LAPSE_OPERATION: &str = "hub-lapsed:";

/// Ends one Work for `cause`, once ever, as the policy actor for its owner. With `quiet_only` a
/// Work with an active claim is left to its lead. True when it ended.
fn complete_one(
    store: &dyn Store,
    repo: &ConnectedRepository,
    item: &WorkItem,
    cause: Completion,
    quiet_only: bool,
    guard: Option<(&str, Option<&str>, Option<&str>)>,
    now: i64,
) -> bool {
    use super::work::ClaimStatus;
    use super::work_transition::{WorkTransitionActor, WorkTransitionKind, WorkTransitionRequest};
    let attempt = || -> super::Result<bool> {
        let Some(owner) = store.user_by_id(&item.owner)?.filter(|u| !u.disabled) else {
            return Ok(false);
        };
        let reader = WorkLifecycleReader::Person {
            owner: &owner,
            repository: &repo.full_name,
            repository_id: repo.repository_id,
        };
        let overview = store.work_operational(&reader, &OperationalSelect::One(&item.id), now)?;
        let lapse = matches!(cause, Completion::Lapse(_));
        // Quiet Work lapses only while active or paused; a merge ends blocked and handed-over
        // Work too.
        let open = |w: &super::work_lifecycle::WorkOperationalV1| {
            matches!(w.state, WorkState::Active | WorkState::Paused)
                || (!lapse && w.state != WorkState::Finished)
        };
        let Some(current) = overview
            .work
            .first()
            .filter(|w| open(w) && !(quiet_only && w.freshness == ClaimStatus::Active))
        else {
            return Ok(false);
        };
        // A Work its lead resumed after the policy released it holds again on purpose; a week of
        // quiet since is new evidence.
        if !lapse
            && current.reservation.basis.is_some()
            && store.merge_prompt_claimed(&item.id, POLICY_RELEASE)?
        {
            return Ok(false);
        }
        let (prefix, reason) = match cause {
            Completion::Merge(pull) => (
                "hub-observed-merge:",
                format!("Completed by the Hub: it observed pull request #{pull} merge."),
            ),
            Completion::IssueClose(issue) => (
                ISSUE_CLOSE_OPERATION,
                format!(
                    "Completed by the Hub: issue #{issue} was closed as completed after this Work began."
                ),
            ),
            Completion::Lapse(since) => (
                LAPSE_OPERATION,
                format!(
                    "Abandoned by the Hub after 7 quiet days: nothing checked in or checkpointed on this Work since Unix {since}, and it has no pull request open or merged."
                ),
            ),
        };
        let request = WorkTransitionRequest {
            work_id: item.id.clone(),
            operation_id: format!(
                "{prefix}{}:{}:{}",
                item.id, current.generation, current.updated_seq
            ),
            generation: current.generation,
            expected_updated_seq: current.updated_seq,
            session: None,
            transition: if lapse {
                WorkTransitionKind::Abandon
            } else {
                WorkTransitionKind::Complete
            },
            reason,
            superseded_by: None,
            participants: Vec::new(),
            paths: Vec::new(),
        };
        let actor = WorkTransitionActor::Policy {
            owner: &owner,
            repository: &repo.full_name,
            repository_id: repo.repository_id,
        };
        let done = store.work_transition_with_guard(&actor, &request, guard, now);
        done.map(|_| true)
    };
    match attempt() {
        Ok(done) => done,
        // The fence moved or the Work finished meanwhile: a later call reads it again.
        Err(super::HubError::Invalid(_) | super::HubError::Transition(..)) => false,
        Err(error) => {
            super::error_envelope::log_internal(&error);
            false
        }
    }
}

/// The most owner start lines one session start carries.
// ponytail: ten lines, oldest Work id first; upgrade: a count line and a page when more wait.
const MAX_START_LINES: usize = 10;

pub(super) fn merged_line(item: &WorkItem, pull: u64, issue: u64, ending: &str) -> String {
    format!(
        "AgentSCM: pull request #{pull} for Work {id} \"{title}\" merged and #{issue} is closed{ending}",
        id = item.id,
        title = ThirdPartyText::new(&item.title, 80),
    )
}

/// A notice not yet delivered: `claim` it, and show the line only when the claim is won.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedNotice {
    work: String,
    /// The audience the line is for (`lead`, `owner`, or `conflict:<merge commit>`).
    audience: String,
    /// Audiences claimed with it, so the same session is not told twice.
    also: Option<&'static str>,
    line: String,
}

impl MergedNotice {
    /// The text this notice shows once claimed.
    pub fn line(&self) -> &str {
        &self.line
    }
}

/// Claims each notice once ever and returns the lines of those this call won. Run it only when
/// the lines will be delivered: the claim is the delivery.
pub fn claim_notices(store: &dyn Store, notices: Vec<MergedNotice>, now: i64) -> Vec<String> {
    let mut lines = Vec::new();
    for notice in notices {
        if !store
            .claim_merge_prompt(&notice.work, &notice.audience, now)
            .unwrap_or(false)
        {
            continue;
        }
        if let Some(also) = notice.also {
            let _ = store.claim_merge_prompt(&notice.work, also, now);
        }
        lines.push(notice.line);
    }
    lines
}

/// Observation kind of an open pull request's merge state against its base, keyed by its head
/// branch, as read after the last merge into that base.
pub const MERGE_STATE_KIND: &str = "merge_state";

/// One read of an open pull request's merge state, taken after `since_pull` merged into `base`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MergeState {
    pub pull: i64,
    pub head_sha: String,
    pub conflicting: bool,
    pub since_pull: i64,
    pub merge_commit_sha: String,
    pub base: String,
}

/// The conflict recorded for `branch`, while its pull request is still open at the head that was
/// read. A push moves the head and hides it; the next merge into the base reads it again.
pub fn branch_conflict(store: &dyn Store, repo: &str, branch: &str) -> Option<MergeState> {
    let state: MergeState = serde_json::from_str(
        &store
            .observation(repo, MERGE_STATE_KIND, branch)
            .ok()??
            .data,
    )
    .ok()?;
    let pull: Value = serde_json::from_str(
        &store
            .observation(repo, "pull_request", &state.pull.to_string())
            .ok()??
            .data,
    )
    .ok()?;
    (state.conflicting && pull["head_sha"] == state.head_sha.as_str()).then_some(state)
}

/// The unclaimed conflict note for each branch of Work that `session` of `principal` leads whose
/// open pull request the last merge into its base left conflicting. Claimed once per Work and
/// merge commit.
pub fn conflict_notices(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
) -> Vec<MergedNotice> {
    let Ok(led) = store.session_led_work(&principal.token_id, session) else {
        return Vec::new();
    };
    if led.iter().all(|item| item.branch_list().is_empty()) {
        return Vec::new();
    }
    let Ok(Some(repo)) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    ) else {
        return Vec::new();
    };
    led.iter()
        .flat_map(|item| {
            item.branch_list()
                .into_iter()
                .filter_map(|branch| branch_conflict(store, &repo.id, branch))
                .map(|state| (item.id.clone(), state))
                .collect::<Vec<_>>()
        })
        .map(|(work, state)| MergedNotice {
            audience: format!("conflict:{}", state.merge_commit_sha),
            also: None,
            line: conflict_line(&state),
            work,
        })
        .filter(|notice| {
            !store
                .merge_prompt_claimed(&notice.work, &notice.audience)
                .unwrap_or(true)
        })
        .collect()
}

/// The imperative note for a conflict. Numbers and a plain ref name only: a base the forge names
/// with anything else reads as "its base branch".
fn conflict_line(state: &MergeState) -> String {
    let plain = !state.base.is_empty()
        && state.base.len() <= 100
        && state
            .base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b));
    let (name, remote) = if plain {
        (state.base.as_str(), format!("origin/{}", state.base))
    } else {
        ("its base branch", "origin/<base>".to_owned())
    };
    let fetch = remote.strip_prefix("origin/").unwrap_or(&remote);
    format!(
        "AgentSCM: {name} moved: #{} merged and your branch now conflicts with {name}. Run `git fetch origin {fetch} && git merge {remote}`, resolve, re-run the checks, then push. Run `agentscm collisions` for the files.",
        state.since_pull
    )
}

/// The unclaimed notice for each unfinished Work that `session` of `principal` leads whose merged
/// pull request closed its source issue.
pub fn lead_notices(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
    now: i64,
) -> Vec<MergedNotice> {
    let Ok(led) = store.session_led_work(&principal.token_id, session) else {
        return Vec::new();
    };
    // Cheapest first: Work already told, then Work whose stored issue closure cannot settle it.
    let led: Vec<_> = led
        .into_iter()
        .filter(|item| !store.merge_prompt_claimed(&item.id, "lead").unwrap_or(true))
        .collect();
    if led.is_empty() {
        return Vec::new();
    }
    let Ok(Some(repo)) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    ) else {
        return Vec::new();
    };
    led.into_iter()
        .filter(|item| closed_by_pull(store, &repo, item, &principal.owner.identity.provider))
        .filter_map(|item| {
            let hold = work_facts(store, principal, &item, now)?.hold;
            let MergedHold::Settled { pull, issue } = hold else {
                return None;
            };
            Some(MergedNotice {
                work: item.id.clone(),
                audience: "lead".into(),
                also: None,
                line: merged_line(
                    &item,
                    pull,
                    issue,
                    " as completed by it. Complete it (agentscm_done with outcome complete), or if work remains, release the hold and continue later.",
                ),
            })
        })
        .collect()
}

/// The unclaimed notice for each unfinished Work in the principal's repository that its owner
/// owns, held or not, whose merged pull request closed its source issue. `session` is the session
/// that is starting: when it leads such Work, the lead notice is claimed with the owner's.
pub fn owner_start_notices(
    store: &dyn Store,
    principal: &Principal,
    session: &str,
    now: i64,
) -> Vec<MergedNotice> {
    let Ok(Some(repo)) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    ) else {
        return Vec::new();
    };
    let provider = &principal.owner.identity.provider;
    // Work this owner owns that is not yet told and whose stored closure could settle it; only
    // those have their stages read.
    let Ok(facts) = repository_facts_where(store, provider, &repo, now, |item| {
        item.owner == principal.owner.id
            && !store
                .merge_prompt_claimed(&item.id, "owner")
                .unwrap_or(true)
            && closed_by_pull(store, &repo, item, provider)
    }) else {
        return Vec::new();
    };
    facts
        .work
        .into_iter()
        .filter_map(|(item, facts)| {
            let MergedHold::Settled { pull, issue } = facts.hold else {
                return None;
            };
            let leads = item.lead_token == principal.token_id && item.lead_session == session;
            Some(MergedNotice {
                work: item.id.clone(),
                audience: "owner".into(),
                also: leads.then_some("lead"),
                line: merged_line(&item, pull, issue, "; complete it or say what is left."),
            })
        })
        .take(MAX_START_LINES)
        .collect()
}

/// The sentence a refusal adds when the holding Work's linked pull request merged. Numbers only:
/// nothing user-controlled enters the text. `None` when no linked pull request merged.
pub fn merged_sentence(hold: &MergedHold) -> Option<String> {
    match *hold {
        MergedHold::Settled { pull, issue } => Some(format!(
            "Its pull request #{pull} merged and #{issue} is closed as completed by it."
        )),
        MergedHold::MergedIssueOpen { pull, issue } => Some(format!(
            "Its pull request #{pull} merged; #{issue} is still open, so work may remain."
        )),
        MergedHold::MergedOnly { pull } => Some(format!("Its pull request #{pull} merged.")),
        MergedHold::NotMerged | MergedHold::Unknown => None,
    }
}

/// The most conflicts `annotate_conflicts` reads facts for.
// ponytail: five conflicts, lowest Work id first; upgrade: a count line when more are held.
const MAX_ANNOTATED_CONFLICTS: usize = 5;

/// Adds the merged facts to the `next` text of each conflict whose holding Work has a merged
/// linked pull request, for at most the first few conflicts by Work id. When a caller that can
/// write owns that Work (`mine`), it also names the direct release remedy: preview, then apply,
/// with no join request. Other conflicts are unchanged, and a Work that cannot be read or has no
/// connected repository adds nothing.
pub fn annotate_conflicts(
    store: &dyn Store,
    principal: &Principal,
    recovery: &mut super::work_recovery::WorkRecoveryV1,
    now: i64,
) {
    let Ok(Some(repo)) = super::sync::find_repository(
        store,
        &principal.owner.identity.host,
        &principal.repository,
        principal.repository_id,
    ) else {
        return;
    };
    let mut order: Vec<usize> = (0..recovery.conflicts.len()).collect();
    order.sort_by(|a, b| {
        recovery.conflicts[*a]
            .work_id
            .cmp(&recovery.conflicts[*b].work_id)
    });
    for index in order.into_iter().take(MAX_ANNOTATED_CONFLICTS) {
        let conflict = &mut recovery.conflicts[index];
        let Ok(Some(item)) = store.work_get(&principal.token_id, &conflict.work_id, now) else {
            continue;
        };
        let Some(hold) = work_facts_in(store, principal, &repo, &item, now).map(|facts| facts.hold)
        else {
            continue;
        };
        let Some(sentence) = merged_sentence(&hold) else {
            continue;
        };
        conflict.next.push(' ');
        conflict.next.push_str(&sentence);
        if conflict.mine && !principal.read_only {
            let obsolete = if matches!(hold, MergedHold::MergedIssueOpen { .. }) {
                "Only if it is obsolete, release"
            } else {
                "To free these paths, release"
            };
            conflict.next.push_str(&format!(
                " {obsolete} it without a join request using agentscm_work_transition (work_id {id}, transition release).",
                id = conflict.work_id
            ));
        }
    }
}

/// Whose reads `annotate_findings` makes: an agent's token, or a signed-in person in one
/// connected repository.
pub enum FindingsReader<'a> {
    Agent(&'a Principal),
    Person {
        user: &'a User,
        repository: &'a ConnectedRepository,
    },
}

/// Adds what the Work stage read establishes to the findings of the first
/// `MAX_RECOVERY_PAGE` Work (by id) that carry one it can use: names the merged pull request on
/// a `hidden_hold`, and appends `no_pr_link` to a `lapsed_hold` or `abandoned_session` Work whose
/// link is known absent, `issue_completed` to one whose issue's close says it is done
/// (`closed_issue`), and otherwise `quiet_week` to one nothing has kept for a week (`quiet_week`). A Work that cannot be read, a repository that is not connected, a limit
/// on the read or an unreadable link adds nothing, so absence is never claimed without a read.
/// This is a later read than the recovery transaction, not part of its snapshot.
pub fn annotate_findings(
    store: &dyn Store,
    reader: &FindingsReader<'_>,
    recovery: &mut super::work_recovery::WorkRecoveryV1,
    now: i64,
) {
    use super::work_recovery::{FindingKind, FindingV1, MAX_RECOVERY_PAGE, RemedyKind};
    let wants = |work: &super::work_recovery::RecoveryWorkV1| {
        work.findings.iter().any(|f| {
            matches!(
                f.kind,
                FindingKind::HiddenHold | FindingKind::AbandonedSession
            )
        })
    };
    let mut ids: Vec<String> = recovery
        .work
        .iter()
        .filter(|work| wants(work))
        .map(|work| work.work_id.clone())
        .collect();
    ids.sort();
    ids.truncate(MAX_RECOVERY_PAGE);
    if ids.is_empty() {
        return;
    }
    let (principal, lifecycle, repo);
    match reader {
        FindingsReader::Agent(caller) => {
            let Ok(Some(found)) = super::sync::find_repository(
                store,
                &caller.owner.identity.host,
                &caller.repository,
                caller.repository_id,
            ) else {
                return;
            };
            repo = found;
            principal = (*caller).clone();
            lifecycle = WorkLifecycleReader::Token(&principal.token_id);
        }
        FindingsReader::Person { user, repository } => {
            let Ok(Some(connection)) = store.connection(&repository.connection) else {
                return;
            };
            repo = (*repository).clone();
            principal = repository_principal(&connection.provider, repository);
            lifecycle = WorkLifecycleReader::Person {
                owner: user,
                repository: &repository.full_name,
                repository_id: repository.repository_id,
            };
        }
    }
    let items: Vec<WorkItem> = ids
        .iter()
        .filter_map(|id| store.work_get_scoped(&lifecycle, id, now).ok().flatten())
        .collect();
    if items.is_empty() {
        return;
    }
    let pairs: Vec<_> = items.iter().map(|i| (i, OutcomeValue::None)).collect();
    let (stages, _, unsettled) = work_stages_detailed(store, &principal, &lifecycle, &pairs, now);
    for work in &mut recovery.work {
        let Some(stage) = stages.get(&work.work_id) else {
            continue;
        };
        for finding in &mut work.findings {
            if finding.kind == FindingKind::HiddenHold
                && stage.stage == WorkStage::PullRequestMerged
                && let Some(number) = stage.pull_request
            {
                finding.name_merged_pull(number);
            }
        }
        let retained = work
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::AbandonedSession);
        // `Working` is only reached from a link read as absent with no limit; a declared link
        // or another open candidate still leaves the Work unsettled.
        // A declared link (kept apart from the explicit target) is a link too, merged or not.
        if retained
            && stage.stage == WorkStage::Working
            && !unsettled.contains(&work.work_id)
            && matches!(
                store.work_declared_links_scoped(&lifecycle, &work.work_id, now),
                Ok(Some(links)) if links.is_empty()
            )
        {
            work.findings.push(FindingV1::no_pr_link());
        }
        if retained
            && let Some(item) = items.iter().find(|item| item.id == work.work_id)
            && let Ok(Some(declared)) =
                store.work_declared_links_scoped(&lifecycle, &work.work_id, now)
        {
            let facts = facts(
                store,
                &repo.id,
                item,
                Some(stage),
                unsettled.contains(&item.id),
                &principal.owner.identity.provider,
                (&repo.full_name, repo.repository_id),
                now,
            );
            let permitted = |remedy| {
                work.remedies
                    .iter()
                    .any(|r| r.remedy == remedy && r.permitted)
            };
            let finding = if completes_on_merge(&facts).is_some() {
                None
            } else if let Some((issue, at)) = closed_issue(item, &facts) {
                Some(FindingV1::issue_completed(
                    (issue, at),
                    facts.merged_pull,
                    !declared.is_empty(),
                    (true, permitted(RemedyKind::Complete)),
                ))
            } else {
                quiet_week(item, &facts, !declared.is_empty(), now)
                    .map(|at| FindingV1::quiet_week(at, (true, permitted(RemedyKind::Abandon))))
            };
            work.findings.extend(finding);
        }
    }
}

#[cfg(test)]
#[path = "merged_holds_reason_test.rs"]
mod reason_tests;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const REPO: i64 = 42;

    const fn closed(reason: CloseReason, closer: Option<u64>) -> IssueClosure {
        IssueClosure {
            state: IssueState::Closed,
            reason,
            closer_pull: closer,
            closer_repository_id: match closer {
                Some(_) => Some(REPO),
                None => None,
            },
            closed_at: None,
        }
    }

    #[test]
    fn settled_only_when_the_merged_pull_closed_the_issue_as_completed() {
        let c = closed(CloseReason::Completed, Some(7));
        assert_eq!(
            classify(Some(7), Some(3), Some(&c), REPO),
            MergedHold::Settled { pull: 7, issue: 3 }
        );
    }

    #[test]
    fn a_closer_of_another_repository_or_unread_repository_never_settles() {
        let mut c = closed(CloseReason::Completed, Some(7));
        c.closer_repository_id = Some(REPO + 1);
        assert_eq!(
            classify(Some(7), Some(3), Some(&c), REPO),
            MergedHold::MergedOnly { pull: 7 }
        );
        // An observation stored before the repository was read decodes without it.
        let old =
            IssueClosure::decode(r#"{"state":"closed","reason":"completed","closer_pull":7}"#)
                .unwrap();
        assert_eq!(old.closer_repository_id, None);
        assert_eq!(
            classify(Some(7), Some(3), Some(&old), REPO),
            MergedHold::MergedOnly { pull: 7 }
        );
    }

    #[test]
    fn part_of_pull_leaves_the_issue_open_and_unprompted() {
        let open = IssueClosure {
            state: IssueState::Open,
            reason: CloseReason::Other,
            closer_pull: None,
            closer_repository_id: None,
            closed_at: None,
        };
        assert_eq!(
            classify(Some(7), Some(3), Some(&open), REPO),
            MergedHold::MergedIssueOpen { pull: 7, issue: 3 }
        );
    }

    #[test]
    fn closed_otherwise_is_merged_only() {
        for c in [
            closed(CloseReason::NotPlanned, Some(7)),
            closed(CloseReason::Other, Some(7)),
            closed(CloseReason::Completed, Some(8)),
            closed(CloseReason::Completed, None),
        ] {
            assert_eq!(
                classify(Some(7), Some(3), Some(&c), REPO),
                MergedHold::MergedOnly { pull: 7 },
                "{c:?}"
            );
        }
    }

    #[test]
    fn missing_facts_never_settle() {
        assert_eq!(
            classify(Some(7), Some(3), None, REPO),
            MergedHold::MergedOnly { pull: 7 }
        );
        assert_eq!(
            classify(
                Some(7),
                None,
                Some(&closed(CloseReason::Completed, Some(7))),
                REPO
            ),
            MergedHold::MergedOnly { pull: 7 }
        );
        assert_eq!(
            classify(
                None,
                Some(3),
                Some(&closed(CloseReason::Completed, Some(7))),
                REPO
            ),
            MergedHold::Unknown
        );
        assert_eq!(classify(None, None, None, REPO), MergedHold::Unknown);
    }

    fn reply(state: &str, reason: Value, nodes: Value) -> Value {
        json!({"data": {"repository": {"issue": {
            "state": state, "stateReason": reason,
            "timelineItems": {"nodes": nodes}}}}})
    }

    fn merged(hold: MergedHold, issue: Option<u64>, all_merged: bool) -> MergedFacts {
        MergedFacts {
            merged_pull: Some(7),
            issue,
            closure: None,
            hold,
            unreserved: false,
            all_merged,
            no_pull: false,
            working: false,
        }
    }

    #[test]
    fn completes_only_a_fully_merged_work_whose_issue_it_closed_or_that_has_none() {
        let settled = MergedHold::Settled { pull: 7, issue: 3 };
        let only = MergedHold::MergedOnly { pull: 7 };
        assert_eq!(completes_on_merge(&merged(settled, Some(3), true)), Some(7));
        assert_eq!(completes_on_merge(&merged(only, None, true)), Some(7));
        // Another pull request open or unread, an issue left open, unread or closed otherwise.
        assert_eq!(completes_on_merge(&merged(only, None, false)), None);
        assert_eq!(completes_on_merge(&merged(only, Some(3), true)), None);
        let open = MergedHold::MergedIssueOpen { pull: 7, issue: 3 };
        assert_eq!(completes_on_merge(&merged(open, Some(3), true)), None);
        for hold in [MergedHold::NotMerged, MergedHold::Unknown] {
            assert_eq!(completes_on_merge(&merged(hold, None, true)), None);
        }
    }

    #[test]
    fn decodes_a_pull_request_closer() {
        let body = reply(
            "CLOSED",
            json!("COMPLETED"),
            json!([{"closer": {"__typename": "PullRequest", "number": 12,
                "repository": {"databaseId": 42}}}]),
        );
        assert_eq!(
            IssueClosure::from_graphql(&body).unwrap(),
            closed(CloseReason::Completed, Some(12))
        );
    }

    #[test]
    fn decodes_when_the_issue_closed_and_reads_older_observations() {
        let mut body = reply("CLOSED", json!("COMPLETED"), json!([]));
        body["data"]["repository"]["issue"]["closedAt"] = json!("2026-11-30T03:29:58Z");
        let closure = IssueClosure::from_graphql(&body).unwrap();
        assert_eq!(
            closure.closed_at,
            crate::hub::github::parse_rfc3339("2026-11-30T03:29:58Z")
        );
        assert!(closure.closed_at.is_some());
        let stored = serde_json::to_string(&closure).unwrap();
        assert_eq!(IssueClosure::decode(&stored), Some(closure));
        let older =
            r#"{"state":"closed","reason":"completed","closer_pull":12,"closer_repository_id":42}"#;
        let older = IssueClosure::decode(older).unwrap();
        assert_eq!(older.closed_at, None);
        // It is read again: only a close with every field recorded is stable, and only by a pull.
        assert!(!older.recorded_pull_close());
        assert!(
            IssueClosure {
                closed_at: Some(1),
                ..older
            }
            .recorded_pull_close()
        );
        assert!(!closure.recorded_pull_close());
    }

    #[test]
    fn a_commit_or_null_closer_names_no_pull_request() {
        for node in [
            json!({"closer": {"__typename": "Commit"}}),
            json!({"closer": null}),
            json!({}),
        ] {
            let body = reply("CLOSED", json!("NOT_PLANNED"), json!([node]));
            assert_eq!(
                IssueClosure::from_graphql(&body).unwrap(),
                closed(CloseReason::NotPlanned, None)
            );
        }
        let body = reply("CLOSED", Value::Null, json!([]));
        assert_eq!(
            IssueClosure::from_graphql(&body).unwrap(),
            closed(CloseReason::Other, None)
        );
    }

    #[test]
    fn open_issue_and_malformed_replies() {
        let open = reply("OPEN", Value::Null, json!([]));
        assert_eq!(
            IssueClosure::from_graphql(&open).unwrap().state,
            IssueState::Open
        );
        for bad in [
            json!({"data": {"repository": {"issue": null}}}),
            json!({"errors": [{"type": "NOT_FOUND"}]}),
            reply("MERGED", Value::Null, json!([])),
            reply("CLOSED", json!("COMPLETED"), Value::Null),
            reply(
                "CLOSED",
                json!("COMPLETED"),
                json!([{"closer": {"__typename": "PullRequest"}}]),
            ),
            reply(
                "CLOSED",
                json!("COMPLETED"),
                json!([{"closer": {"__typename": "PullRequest", "number": 12}}]),
            ),
        ] {
            assert!(IssueClosure::from_graphql(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stored_closure_decoding_is_strict() {
        let ok = serde_json::to_string(&closed(CloseReason::Completed, Some(7))).unwrap();
        assert_eq!(
            IssueClosure::decode(&ok),
            Some(closed(CloseReason::Completed, Some(7)))
        );
        assert_eq!(
            IssueClosure::decode(r#"{"state":"closed","reason":"completed","extra":1}"#),
            None
        );
        assert_eq!(
            IssueClosure::decode(r#"{"state":"gone","reason":"completed"}"#),
            None
        );
    }
}
