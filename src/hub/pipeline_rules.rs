//! Operator-local repository rules feed the existing productive workflow journal.
//! Forge hints require a live read; labels describe observation time, not merge time.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::connection::ConnectedRepository;
use super::forge_api::ForgeApi;
use crate::skill_workflow::{
    self, SkillReference, StepAction, StepDefinition, WorkflowDefinition, WorkflowSource,
};
use crate::{Error, Result};

/// The forge event a rule fires on. Omitted means `merge`, so earlier rules keep their bytes.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TriggerEvent {
    /// A provider-confirmed merge into `target`.
    #[default]
    Merge,
    /// An open, non-draft pull request into `target` whose head is in this repository,
    /// once per head commit. GitHub only.
    PullRequest,
}
impl TriggerEvent {
    fn is_merge(&self) -> bool {
        *self == Self::Merge
    }
}

/// Every predicate must hold. The path and size predicates apply to pull request heads only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MergeTrigger {
    pub target: String,
    #[serde(default)]
    pub labels_all: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "TriggerEvent::is_merge")]
    pub event: TriggerEvent,
    /// Whole-path globs (`src/**`, `**/*.lock`); at least one changed path must match one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths_any: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_changed_files: Option<u64>,
    /// Additions plus deletions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_changed_lines: Option<u64>,
    /// Run when a predicate cannot be evaluated; otherwise that is reported and the rule does not run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run_when_unknown: bool,
}

/// Strict graph template. The observer supplies exact source; no native target is changed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PipelineRecipe {
    pub version: u32,
    pub name: String,
    pub skill: SkillReference,
    pub steps: Vec<StepDefinition>,
}
impl PipelineRecipe {
    pub fn digest(&self) -> Result<String> {
        Ok(crate::store::digest(&serde_json::to_vec(self)?))
    }
    fn definition(&self, source: WorkflowSource) -> WorkflowDefinition {
        WorkflowDefinition {
            version: self.version,
            name: self.name.clone(),
            source,
            skill: self.skill.clone(),
            steps: self.steps.clone(),
        }
    }

    pub(crate) fn validate_structure(&self, policy_epoch: u64) -> Result<()> {
        skill_workflow::compiler::validate_definition(&self.definition(WorkflowSource {
            repository: "00000000000000000000000000000000".into(),
            revision: "0000000000000000000000000000000000000000000000000000000000000000".into(),
            policy_epoch,
        }))?;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PipelineRule {
    pub repository: String,
    pub provider: String,
    pub host: String,
    pub provider_repository_id: i64,
    pub rule_id: String,
    pub generation: i64,
    pub enabled: bool,
    pub trigger: MergeTrigger,
    pub recipe: PipelineRecipe,
    pub recipe_digest: String,
    pub skill_digest: String,
    pub profile_id: String,
    pub profile_digest: String,
    /// An explicit operator file, outside candidate source. Removal revokes future delivery.
    pub profile_path: PathBuf,
    /// This initial authority ceiling permits productive local actions only.
    pub authority_ceiling: String,
    pub git: PathBuf,
    pub git_identity: crate::execution::executable::ExecutableIdentity,
    pub git_repository: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedMerge {
    pub provider: String,
    pub host: String,
    pub repository: String,
    pub provider_repository_id: i64,
    pub proposal_number: u64,
    pub accepted_commit: String,
    pub target: String,
    pub labels: BTreeSet<String>,
    pub observed_at: i64,
    pub delivery_id: Option<String>,
    /// For a pull request head, `accepted_commit` is the head commit, not a merge.
    #[serde(default, skip_serializing_if = "TriggerEvent::is_merge")]
    pub kind: TriggerEvent,
    /// Pull request heads only: the change as the forge reported it when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<ObservedChanges>,
}

/// `None` is unknown, never zero or empty.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObservedChanges {
    pub files: Option<u64>,
    /// Additions plus deletions.
    pub lines: Option<u64>,
    /// Every changed path, a rename's old path included; `None` when the forge's list was
    /// incomplete or larger than the retained bound.
    pub paths: Option<Vec<String>>,
}

const MAX_PATH_GLOBS: usize = 32;
const MAX_PATH_GLOB_BYTES: usize = 256;
/// Journal row and total limits. Writes refuse what `validate_recovery` would refuse on open,
/// so no stored row can stop the journal from opening.
const MAX_EVENT_BODY: usize = 65536;
const MAX_OBSERVATION_REASONS: usize = 4;
const MAX_REASON_CHARS: usize = 1024;
const MAX_JOURNAL_PAYLOAD: i64 = 128 * 1024 * 1024;
/// Git's own path limit on most systems; it also bounds one glob match's work.
const MAX_CHANGED_PATH_LEN: usize = 4096;
/// Matching work per preview, in the glob matcher's units; past it the paths are unknown.
const MAX_PATH_MATCH_WORK: u64 = 50_000_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MatchPreview {
    pub matches: bool,
    pub reasons: Vec<String>,
    /// Predicates that could not be evaluated. With `run_when_unknown` the rule still matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingDispatch {
    pub dispatch_id: String,
    pub run_id: String,
    pub event: ConfirmedMerge,
    /// Frozen winning configuration; later edits cannot change this run.
    pub rule: PipelineRule,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchView {
    /// SQLite insertion sequence for bounded descending status pagination.
    pub sequence: i64,
    pub dispatch: PendingDispatch,
    pub state: String,
    pub claim_generation: i64,
    pub reason: Option<String>,
}
#[derive(Clone, Debug)]
pub struct DispatchClaim {
    pub dispatch: PendingDispatch,
    pub generation: i64,
}

/// Re-read a numbered proposal using the configured provider and stable repository.
/// GitLab fast-forward proof is accepted only while the target tip still equals its head.
pub async fn confirm_merge(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    number: i64,
    observed_at: i64,
    delivery_id: Option<String>,
) -> Result<Option<ConfirmedMerge>> {
    if number < 1 {
        return Err(Error::Invalid("proposal number must be positive".into()));
    }
    verify_repository(api, token, repository)
        .await
        .map_err(observation_error)?;
    confirm_in_repository(
        api,
        token,
        repository,
        number,
        observed_at,
        delivery_id,
        false,
    )
    .await
    .map_err(observation_error)
}

/// Like [`confirm_merge`], but an open, non-draft GitHub pull request whose head is in this
/// repository is confirmed as a pull request head event, with its change read live.
pub async fn confirm_proposal(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    number: i64,
    observed_at: i64,
    delivery_id: Option<String>,
) -> Result<Option<ConfirmedMerge>> {
    if number < 1 {
        return Err(Error::Invalid("proposal number must be positive".into()));
    }
    verify_repository(api, token, repository)
        .await
        .map_err(observation_error)?;
    confirm_in_repository(
        api,
        token,
        repository,
        number,
        observed_at,
        delivery_id,
        true,
    )
    .await
    .map_err(observation_error)
}

enum ObservationError {
    Forge(super::github::GhError),
    Invalid(Error),
    /// This proposal only: read it again next poll; others are unaffected.
    Retry(String),
}
impl From<super::github::GhError> for ObservationError {
    fn from(e: super::github::GhError) -> Self {
        Self::Forge(e)
    }
}
impl From<Error> for ObservationError {
    fn from(e: Error) -> Self {
        Self::Invalid(e)
    }
}
fn observation_error(error: ObservationError) -> Error {
    match error {
        ObservationError::Invalid(e) => e,
        ObservationError::Retry(reason) => Error::Conflict(reason),
        ObservationError::Forge(error) => Error::Conflict(match error {
            super::github::GhError::Auth(_) => {
                "forge authentication failed; no event accepted".into()
            }
            super::github::GhError::Limited(at) => {
                format!("forge rate limited until {at}; no event accepted")
            }
            super::github::GhError::Failed(_) | super::github::GhError::TooLarge(_) => {
                "forge read failed; no event accepted".into()
            }
        }),
    }
}
async fn verify_repository(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
) -> std::result::Result<(), ObservationError> {
    let Some(info) = api.repo(token, &repository.full_name).await? else {
        return Err(Error::NotFound("configured forge repository".into()).into());
    };
    if info.repository_id != repository.repository_id || info.full_name != repository.full_name {
        return Err(Error::Conflict("configured forge repository identity changed".into()).into());
    }
    Ok(())
}
async fn confirm_in_repository(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    number: i64,
    observed_at: i64,
    delivery_id: Option<String>,
    heads: bool,
) -> std::result::Result<Option<ConfirmedMerge>, ObservationError> {
    if number < 1 {
        return Err(Error::Invalid("proposal number must be positive".into()).into());
    }
    let provider = match api {
        ForgeApi::Github(_) => "github",
        ForgeApi::Gitlab(_) => "gitlab",
    };
    let Some(pull) = api.pull(token, repository, number).await? else {
        return Ok(None);
    };
    let merged = pull.get("merged").and_then(|v| v.as_bool()) == Some(true);
    if pull.get("number").and_then(|v| v.as_i64()) != Some(number) {
        return Err(Error::Conflict("forge proposal identity differs".into()).into());
    }
    let target_identity_matches = if provider == "github" {
        pull.pointer("/base/repo/id").and_then(|v| v.as_i64()) == Some(repository.repository_id)
            && pull
                .pointer("/base/repo/full_name")
                .and_then(|v| v.as_str())
                == Some(repository.full_name.as_str())
    } else {
        pull.get("target_project_id").and_then(|v| v.as_i64()) == Some(repository.repository_id)
    };
    if !target_identity_matches {
        return Err(Error::Conflict(
            "forge proposal target repository differs or is missing".into(),
        )
        .into());
    }
    if !merged {
        if !heads || provider != "github" {
            return Ok(None);
        }
        return open_head(
            api,
            token,
            repository,
            &pull,
            number,
            observed_at,
            delivery_id,
        )
        .await;
    }
    let target = target_of(&pull)?;
    let mut accepted = pull
        .get("merge_commit_sha")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    if provider == "gitlab" && accepted.is_none() {
        accepted = pull
            .get("squash_commit_sha")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        if accepted.is_none() {
            let head = pull
                .pointer("/head/sha")
                .and_then(|v| v.as_str())
                .filter(|v| is_oid(v));
            let tip = api.ref_sha(token, repository, &target).await?;
            if head.is_some() && tip.as_deref() == head {
                accepted = head.map(str::to_owned);
            }
        }
    }
    let accepted_commit = accepted.filter(|v| is_oid(v)).ok_or_else(|| Error::Conflict(
        "merged proposal has no verifiable accepted commit (fast-forward target may have advanced)".into()))?;
    let event = ConfirmedMerge {
        provider: provider.into(),
        host: repository.host.clone(),
        repository: repository.full_name.clone(),
        provider_repository_id: repository.repository_id,
        proposal_number: number as u64,
        accepted_commit,
        target,
        labels: labels_of(&pull),
        observed_at,
        delivery_id,
        kind: TriggerEvent::Merge,
        changes: None,
    };
    validate_event(&event)?;
    Ok(Some(event))
}

fn target_of(pull: &serde_json::Value) -> std::result::Result<String, ObservationError> {
    Ok(pull
        .pointer("/base/ref")
        .or_else(|| pull.get("target_branch"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::Invalid("proposal has no target".into()))?
        .to_owned())
}

fn labels_of(pull: &serde_json::Value) -> BTreeSet<String> {
    pull.get("labels")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.as_str()
                .or_else(|| v.get("name").and_then(|n| n.as_str()))
        })
        .map(str::to_owned)
        .collect()
}

/// A GitHub pull request that is open, not a draft, and whose head is in this repository (a
/// fork's head is never run).
async fn open_head(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    pull: &serde_json::Value,
    number: i64,
    observed_at: i64,
    delivery_id: Option<String>,
) -> std::result::Result<Option<ConfirmedMerge>, ObservationError> {
    if pull.get("state").and_then(|v| v.as_str()) != Some("open")
        || pull.get("draft").and_then(|v| v.as_bool()) != Some(false)
        || pull.pointer("/head/repo/id").and_then(|v| v.as_i64()) != Some(repository.repository_id)
    {
        return Ok(None);
    }
    let head = pull
        .pointer("/head/sha")
        .and_then(|v| v.as_str())
        .filter(|v| is_oid(v))
        .ok_or_else(|| Error::Invalid("open pull request has no verifiable head commit".into()))?
        .to_owned();
    let count = |key: &str| pull.get(key).and_then(|v| v.as_u64());
    let (paths, truncated) = api.pull_files(token, repository, number).await?;
    // The file list is not pinned to a commit: re-read the head and retry next poll if it moved.
    let after = api.pull(token, repository, number).await?;
    if after
        .as_ref()
        .and_then(|p| p.pointer("/head/sha")?.as_str())
        != Some(head.as_str())
    {
        return Err(ObservationError::Retry(
            "pull request head moved while its files were read; it is read again next poll".into(),
        ));
    }
    let complete = !truncated && paths.iter().all(|p| p.len() <= MAX_CHANGED_PATH_LEN);
    let mut event = ConfirmedMerge {
        provider: "github".into(),
        host: repository.host.clone(),
        repository: repository.full_name.clone(),
        provider_repository_id: repository.repository_id,
        proposal_number: number as u64,
        accepted_commit: head,
        target: target_of(pull)?,
        labels: labels_of(pull),
        observed_at,
        delivery_id,
        kind: TriggerEvent::PullRequest,
        changes: Some(ObservedChanges {
            files: count("changed_files"),
            lines: count("additions")
                .zip(count("deletions"))
                .map(|(a, d)| a.saturating_add(d)),
            paths: complete.then_some(paths),
        }),
    };
    // A list too large to retain is unknown, never "no match".
    if serde_json::to_vec(&event).map_err(Error::from)?.len() > MAX_EVENT_BODY
        && let Some(changes) = event.changes.as_mut()
    {
        changes.paths = None;
    }
    validate_event(&event)?;
    Ok(Some(event))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollBlocked {
    pub kind: String,
    pub reason: String,
    /// Validated provider retry time in Unix seconds, at most one day ahead.
    pub retry_at: Option<i64>,
}
#[derive(Clone, Debug, Serialize)]
pub struct PollReport {
    pub observations: Vec<serde_json::Value>,
    pub skipped_confirmed: usize,
    pub observed_at: i64,
    pub unread_pages: Option<u32>,
    pub checkpoint_advanced: bool,
    pub blocked: Option<PollBlocked>,
    pub coverage: &'static str,
    /// Pull request heads a rule did not run on because a predicate could not be evaluated.
    pub not_evaluated: usize,
}
impl PollReport {
    fn block(&mut self, error: ObservationError) {
        use super::github::GhError;
        if self.blocked.is_some() && matches!(&error, ObservationError::Invalid(_)) {
            return;
        }
        self.blocked = Some(match error {
            ObservationError::Forge(GhError::Auth(_)) => PollBlocked {
                kind: "authentication".into(),
                reason:
                    "forge authentication failed; restart observation after fixing the credential"
                        .into(),
                retry_at: None,
            },
            ObservationError::Forge(GhError::Limited(at)) => PollBlocked {
                kind: "rate_limited".into(),
                reason: "forge rate limited; successful checkpoint unchanged".into(),
                retry_at: if at > self.observed_at / 1000 && at <= self.observed_at / 1000 + 86400 {
                    Some(at)
                } else {
                    None
                },
            },
            ObservationError::Forge(GhError::Failed(_) | GhError::TooLarge(_)) => PollBlocked {
                kind: "unavailable".into(),
                reason: "forge read failed; successful checkpoint unchanged".into(),
                retry_at: None,
            },
            ObservationError::Retry(reason) => PollBlocked {
                kind: "unverifiable".into(),
                reason,
                retry_at: None,
            },
            ObservationError::Invalid(error) => PollBlocked {
                kind: "unverifiable".into(),
                reason: error.to_string(),
                retry_at: None,
            },
        });
    }
}

/// Why a re-read proposal produced no event.
pub const NOT_OBSERVED: &str =
    "proposal is neither confirmed merged nor an open, non-draft head from this repository";

/// Listings are discovery hints only. A hint may suppress a read only when its exact
/// semantic event was already confirmed. Unconfirmed proposals are always re-read;
/// local observation timestamps never exclude changed/reopened proposals.
pub async fn poll_merges(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    journal: &mut RuleJournal,
    observed_at: i64,
) -> Result<PollReport> {
    let provider = match api {
        ForgeApi::Github(_) => "github",
        ForgeApi::Gitlab(_) => "gitlab",
    };
    journal.assert_repository(provider, &repository.host, repository.repository_id)?;
    let mut report = PollReport {
        observations: vec![],
        skipped_confirmed: 0,
        observed_at,
        unread_pages: None,
        checkpoint_advanced: false,
        blocked: None,
        not_evaluated: 0,
        coverage: "newest 100 updated proposals; known confirmed events are skipped, unconfirmed candidates are re-read; labels are observation-time",
    };
    let (merges, pulls) = journal.legacy_events(&repository.full_name)?;
    if !merges && !pulls {
        report.coverage = "no legacy-eligible rules; use operating-policy observe for owned rules";
        return Ok(report);
    }
    if pulls {
        report.coverage = if merges {
            "newest 100 updated proposals and the open pull requests the forge lists; known confirmed events and observed heads are skipped, others are re-read; labels are observation-time"
        } else {
            "the open pull requests the forge lists; observed heads are skipped, others are re-read with their file lists; labels are observation-time"
        };
    }
    if let Err(error) = verify_repository(api, token, repository).await {
        report.block(error);
        return Ok(report);
    }
    let listing = if merges {
        match api.recent_closed_pulls(token, repository).await {
            Ok(value) => value,
            Err(error) => {
                report.block(error.into());
                return Ok(report);
            }
        }
    } else {
        super::github::Paged {
            items: vec![],
            etag: None,
            pages: 0,
            unread: 0,
        }
    };
    report.unread_pages = Some(listing.unread);
    let mut unread = listing.unread;
    for (listing_index, candidate) in listing.items.iter().take(100).enumerate() {
        let Some(number) = candidate
            .get("number")
            .and_then(|v| v.as_i64())
            .filter(|v| *v > 0)
        else {
            let error = Error::Invalid("forge list has no proposal number".into());
            report.observations.push(serde_json::json!({"listing_index":listing_index,"accepted":[],"blocked":error.to_string()}));
            report.block(error.into());
            continue;
        };
        // A fallback head may only skip an already-confirmed GitLab fast-forward;
        // it can never authorize the initial event without live target-tip proof.
        let commit = candidate
            .get("merge_commit_sha")
            .and_then(|v| v.as_str())
            .filter(|v| is_oid(v))
            .or_else(|| {
                candidate
                    .get("squash_commit_sha")
                    .and_then(|v| v.as_str())
                    .filter(|v| is_oid(v))
            })
            .or_else(|| {
                if provider == "gitlab"
                    && candidate.get("merged").and_then(|v| v.as_bool()) == Some(true)
                {
                    candidate
                        .pointer("/head/sha")
                        .and_then(|v| v.as_str())
                        .filter(|v| is_oid(v))
                } else {
                    None
                }
            });
        if let Some(commit) = commit
            && journal.confirmed_hint(provider, repository, number, commit)?
        {
            report.skipped_confirmed += 1;
            continue;
        }
        match confirm_in_repository(api,token,repository,number,observed_at,None,false).await {
            Ok(Some(event))=>{
                let accepted=journal.accept(&event)?.into_iter().map(|d|serde_json::json!({"dispatch_id":d.dispatch_id,"run_id":d.run_id})).collect::<Vec<_>>();
                report.observations.push(serde_json::json!({"proposal":number,"event":event,"accepted":accepted}));
            }
            Ok(None)=>report.observations.push(serde_json::json!({"proposal":number,"accepted":[],"reason":"proposal not confirmed merged"})),
            Err(ObservationError::Invalid(error))=>{
                report.observations.push(serde_json::json!({"proposal":number,"accepted":[],"blocked":error.to_string()}));
                report.block(error.into());
            }
            Err(error)=>{report.block(error);return Ok(report);}
        }
    }
    if pulls && provider == "github" {
        let listing = match api.open_pulls(token, repository, None).await {
            Ok(Some(value)) => value,
            Ok(None) => {
                report.block(ObservationError::Forge(super::github::GhError::Failed(
                    "unexpected 304 from pulls".into(),
                )));
                return Ok(report);
            }
            Err(error) => {
                report.block(error.into());
                return Ok(report);
            }
        };
        unread += listing.unread;
        report.unread_pages = Some(unread);
        for candidate in &listing.items {
            let Some(number) = candidate
                .get("number")
                .and_then(|v| v.as_i64())
                .filter(|v| *v > 0)
            else {
                let error = Error::Invalid("forge list has no proposal number".into());
                report
                    .observations
                    .push(serde_json::json!({"accepted":[],"blocked":error.to_string()}));
                report.block(error.into());
                continue;
            };
            // The listing is a hint: a draft or fork here is not read; the full read re-checks the rest.
            if candidate.get("draft").and_then(|v| v.as_bool()) == Some(true)
                || candidate.pointer("/head/repo/id").and_then(|v| v.as_i64())
                    != Some(repository.repository_id)
            {
                report.observations.push(serde_json::json!({"proposal":number,"accepted":[],"reason":"draft or fork head; not read"}));
                continue;
            }
            if let Some(head) = candidate
                .pointer("/head/sha")
                .and_then(|v| v.as_str())
                .filter(|v| is_oid(v))
                && let Ok(target) = target_of(candidate)
            {
                let proposal = proposal_key(
                    provider,
                    &repository.host,
                    repository.repository_id,
                    number as u64,
                    head,
                );
                let key = head_key(&proposal, &target, &labels_of(candidate));
                if journal.head_settled(&proposal, &key, &repository.full_name)? {
                    report.skipped_confirmed += 1;
                    continue;
                }
            }
            match confirm_in_repository(api, token, repository, number, observed_at, None, true)
                .await
            {
                Ok(Some(event)) => {
                    let previews: Vec<_> = journal
                        .rules()?
                        .iter()
                        .filter(|r| {
                            r.repository == repository.full_name
                                && r.trigger.event == TriggerEvent::PullRequest
                        })
                        .map(|rule| (rule.rule_id.clone(), preview(rule, &event)))
                        .collect();
                    if previews
                        .iter()
                        .any(|(_, p)| !p.matches && !p.unknown.is_empty())
                    {
                        report.not_evaluated += 1;
                    }
                    let accepted = journal
                        .accept(&event)?
                        .into_iter()
                        .map(|d| serde_json::json!({"dispatch_id":d.dispatch_id,"run_id":d.run_id}))
                        .collect::<Vec<_>>();
                    let previews: Vec<_> = previews
                        .into_iter()
                        .map(|(rule_id, preview)| serde_json::json!({"rule_id":rule_id,"preview":preview}))
                        .collect();
                    report.observations.push(
                        serde_json::json!({"proposal":number,"event":event,"accepted":accepted,"previews":previews}),
                    );
                }
                Ok(None) => report.observations.push(
                    serde_json::json!({"proposal":number,"accepted":[],"reason":NOT_OBSERVED}),
                ),
                Err(ObservationError::Retry(reason)) => report
                    .observations
                    .push(serde_json::json!({"proposal":number,"accepted":[],"retry":reason})),
                Err(ObservationError::Invalid(error)) => {
                    report.observations.push(serde_json::json!({"proposal":number,"accepted":[],"blocked":error.to_string()}));
                    report.block(error.into());
                }
                Err(error) => {
                    report.block(error);
                    return Ok(report);
                }
            }
        }
        // Only a complete listing proves which pull requests are no longer open.
        if listing.unread == 0 {
            let open: BTreeSet<u64> = listing
                .items
                .iter()
                .filter_map(|c| c.get("number").and_then(|v| v.as_u64()))
                .collect();
            journal.prune_closed_heads(provider, repository, &open)?;
        }
    }
    if report.blocked.is_none() {
        journal.record_poll(
            &format!(
                "{provider}://{}/{}#{}",
                repository.host, repository.full_name, repository.repository_id
            ),
            observed_at,
            unread,
        )?;
        report.checkpoint_advanced = true;
    }
    Ok(report)
}

const MAX_REPORT_ERROR: usize = 1024;
/// Attempts before a post that got an unchanging answer (HTTP 422, an unsupported commit) is
/// given up; it stays listed in `status`.
const MAX_PERMANENT_ATTEMPTS: i64 = 3;
const REPORTS_PER_POLL: usize = 64;

/// The commit status context a pull request rule posts on the head it ran.
pub fn report_context(rule_id: &str) -> String {
    format!("agentscm/pipeline/{rule_id}")
}

/// What the runs of one rule on one commit tell the pull request: failure if any failed,
/// pending while any is unfinished, success only when every one succeeded. GitHub keeps one
/// status per commit and context, so no single run may decide it alone.
fn combined_state(run_states: &[String]) -> &'static str {
    if run_states.iter().any(|s| s == "blocked") {
        "failure"
    } else if run_states.iter().any(|s| s != "complete") {
        "pending"
    } else {
        "success"
    }
}

/// The status for a combined state. Fixed text only: nothing from the pull request reaches it.
fn report_state(state: &str) -> (super::github::StatusState, &'static str) {
    use super::github::StatusState;
    match state {
        "success" => (
            StatusState::Success,
            "AgentSCM rule run succeeded on this commit",
        ),
        "failure" => (
            StatusState::Failure,
            "AgentSCM rule run failed or was blocked; see pipeline status",
        ),
        _ => (
            StatusState::Pending,
            "AgentSCM rule fired on this commit; the run has not finished",
        ),
    }
}

/// Post each pull request run's current state as a commit status on the exact head it ran,
/// once per state. A failed post is kept as unposted, retried on the next call and shown by
/// [`RuleJournal::report_failures`]. Statuses never feed observation, so they cannot re-trigger
/// a rule.
pub async fn report_results(
    api: ForgeApi<'_>,
    token: &str,
    repository: &ConnectedRepository,
    journal: &mut RuleJournal,
) -> Result<Vec<serde_json::Value>> {
    use super::github::GhError;
    // Pull request rules are GitHub only.
    if !matches!(api, ForgeApi::Github(_)) {
        return Ok(Vec::new());
    }
    journal.assert_repository("github", &repository.host, repository.repository_id)?;
    let mut reports = Vec::new();
    let mut done = BTreeSet::new();
    for dispatch in journal.unreported(REPORTS_PER_POLL)? {
        let event = &dispatch.event;
        let rule_id = &dispatch.rule.rule_id;
        if event.host != repository.host
            || event.provider_repository_id != repository.repository_id
            || !done.insert((rule_id.clone(), event.accepted_commit.clone()))
        {
            continue;
        }
        let runs = journal.runs_on_commit(rule_id, &event.accepted_commit)?;
        let states: Vec<String> = runs.iter().map(|(_, state)| state.clone()).collect();
        let want = combined_state(&states);
        let (status_state, description) = report_state(want);
        let context = report_context(rule_id);
        let mut stop = false;
        // An answer that cannot change on retry; it is given up after a few attempts.
        let mut permanent = false;
        let outcome = match super::github::CommitStatus::new(
            &event.accepted_commit,
            status_state,
            &context,
            description,
        ) {
            Err(_) => {
                permanent = true;
                Err("this commit cannot carry a GitHub status (40-digit commits only)".to_owned())
            }
            Ok(status) => match api
                .post_commit_status(token, repository, &status, &event.target)
                .await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(code)) => {
                    // A token or repository refusal applies to every later post too.
                    stop = matches!(code, 401 | 403 | 404);
                    permanent = code == 422;
                    Err(format!(
                        "forge refused the status (HTTP {code}); check the token can write commit statuses and the commit still exists"
                    ))
                }
                Err(error) => {
                    stop = matches!(error, GhError::Auth(_) | GhError::Limited(_));
                    Err(match error {
                        GhError::Auth(_) => "forge authentication failed".to_owned(),
                        GhError::Limited(_) => "forge rate limited".to_owned(),
                        GhError::Failed(_) | GhError::TooLarge(_) => {
                            "forge write failed".to_owned()
                        }
                    })
                }
            },
        };
        let error = outcome.err();
        for (dispatch_id, run_state) in &runs {
            journal.record_report(dispatch_id, run_state, want, error.as_deref(), permanent)?;
        }
        reports.push(serde_json::json!({
            "head": event.accepted_commit,
            "context": context,
            "state": want,
            "runs": runs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "posted": error.is_none(),
            "error": error,
        }));
        if stop {
            break;
        }
    }
    Ok(reports)
}

pub fn preview(rule: &PipelineRule, event: &ConfirmedMerge) -> MatchPreview {
    let mut reasons = Vec::new();
    if rule.repository != event.repository
        || rule.provider != event.provider
        || rule.host != event.host
        || rule.provider_repository_id != event.provider_repository_id
    {
        reasons.push("repository identity differs".into());
    }
    if !rule.enabled {
        reasons.push("rule is disabled".into());
    }
    if rule.trigger.target != event.target {
        reasons.push("target branch differs".into());
    }
    let missing: Vec<_> = rule
        .trigger
        .labels_all
        .difference(&event.labels)
        .cloned()
        .collect();
    if !missing.is_empty() {
        reasons.push(format!(
            "missing observation-time labels: {}",
            missing.join(", ")
        ));
    }
    let mut unknown = Vec::new();
    match (rule.trigger.event, event.kind) {
        (TriggerEvent::Merge, TriggerEvent::PullRequest) => {
            reasons.push("rule fires on merges; this is a pull request head".into())
        }
        (TriggerEvent::PullRequest, TriggerEvent::Merge) => {
            reasons.push("rule fires on pull request heads; this is a merge".into())
        }
        (TriggerEvent::Merge, TriggerEvent::Merge) => {}
        (TriggerEvent::PullRequest, TriggerEvent::PullRequest) => {
            change_predicates(&rule.trigger, event, &mut reasons, &mut unknown);
            if !unknown.is_empty() && !rule.trigger.run_when_unknown {
                reasons.push(format!("could not evaluate {}", unknown.join(", ")));
            }
        }
    }
    MatchPreview {
        matches: reasons.is_empty(),
        reasons,
        unknown,
    }
}

fn change_predicates(
    trigger: &MergeTrigger,
    event: &ConfirmedMerge,
    reasons: &mut Vec<String>,
    unknown: &mut Vec<String>,
) {
    let changes = event.changes.clone().unwrap_or_default();
    for (minimum, observed, what) in [
        (trigger.min_changed_files, changes.files, "changed files"),
        (trigger.min_changed_lines, changes.lines, "changed lines"),
    ] {
        match (minimum, observed) {
            (None, _) => {}
            (Some(_), None) => unknown.push(format!("the number of {what}")),
            (Some(minimum), Some(observed)) if observed < minimum => {
                reasons.push(format!("{observed} {what}, fewer than {minimum}"))
            }
            (Some(_), Some(_)) => {}
        }
    }
    if trigger.paths_any.is_empty() {
        return;
    }
    let Some(paths) = &changes.paths else {
        unknown.push("paths_any: the changed file list is incomplete or too large".into());
        return;
    };
    // Validated rules parse; an unparseable glob matches nothing.
    let globs: Vec<_> = trigger
        .paths_any
        .iter()
        .filter_map(|glob| crate::workspace::PathGlob::parse(glob))
        .collect();
    let work = std::cell::Cell::new(0);
    for path in paths {
        for glob in &globs {
            if glob.matches(path, &work) {
                return;
            }
            if work.get() > MAX_PATH_MATCH_WORK {
                unknown.push("paths_any: matching exceeded its work limit".into());
                return;
            }
        }
    }
    reasons.push("no changed path matches paths_any".into());
}

/// SQLite outbox. Claims are generation-fenced and intentionally have no automatic lease
/// expiry: an interrupted process may have performed effects. Explicit recovery adopts
/// the same workflow run, whose attempt journal decides whether execution is uncertain.
const SCHEMA:&str="CREATE TABLE pipeline_binding(singleton INTEGER PRIMARY KEY CHECK(singleton=1),native_repository TEXT NOT NULL,provider TEXT NOT NULL,host TEXT NOT NULL,provider_repository_id INTEGER NOT NULL CHECK(provider_repository_id>0)) STRICT;
            CREATE TABLE pipeline_rules(rule_id TEXT PRIMARY KEY,repository TEXT NOT NULL,generation INTEGER NOT NULL CHECK(generation>0),body TEXT NOT NULL) STRICT;
            CREATE TABLE pipeline_events(semantic_key TEXT PRIMARY KEY,body TEXT NOT NULL) STRICT;
            CREATE TABLE pipeline_observations(semantic_key TEXT PRIMARY KEY,event_key TEXT NOT NULL REFERENCES pipeline_events(semantic_key),rule_id TEXT NOT NULL REFERENCES pipeline_rules(rule_id),rule_generation INTEGER NOT NULL CHECK(rule_generation>0),reasons TEXT NOT NULL) STRICT;
            CREATE TABLE pipeline_polls(repository TEXT PRIMARY KEY,observed_at INTEGER NOT NULL CHECK(observed_at>=0),unread_pages INTEGER NOT NULL CHECK(unread_pages>=0)) STRICT;
            CREATE TABLE pipeline_dispatches(dispatch_id TEXT PRIMARY KEY,run_id TEXT NOT NULL UNIQUE,semantic_key TEXT NOT NULL UNIQUE REFERENCES pipeline_observations(semantic_key),event_key TEXT NOT NULL REFERENCES pipeline_events(semantic_key),rule_id TEXT NOT NULL REFERENCES pipeline_rules(rule_id),body TEXT NOT NULL,state TEXT NOT NULL CHECK(state IN ('pending','claimed','complete','blocked')),claim_generation INTEGER NOT NULL DEFAULT 0 CHECK(claim_generation>=0),error TEXT) STRICT;";
/// Version 3: what each pull request run last told the forge, so a status is posted once per
/// state and a failed post is retried and shown.
/// `run_state` is the run's outbox state when last reported; `state` is what was posted for its
/// commit and rule, combined over every run of that rule on that commit.
const REPORTS_SCHEMA: &str = "CREATE TABLE pipeline_reports(dispatch_id TEXT PRIMARY KEY REFERENCES pipeline_dispatches(dispatch_id),run_state TEXT NOT NULL CHECK(run_state IN ('pending','claimed','complete','blocked')),state TEXT NOT NULL CHECK(state IN ('pending','success','failure')),posted INTEGER NOT NULL CHECK(posted IN (0,1)),attempts INTEGER NOT NULL CHECK(attempts>=0),gave_up INTEGER NOT NULL CHECK(gave_up IN (0,1)),error TEXT) STRICT;";
/// Runs that already existed when the journal moved to version 3 count as reported, so an
/// upgrade posts nothing on old (often closed) pull requests.
const REPORTS_SEED: &str = "INSERT INTO pipeline_reports(dispatch_id,run_state,state,posted,attempts,gave_up,error)
  SELECT dispatch_id,state,CASE state WHEN 'complete' THEN 'success' WHEN 'blocked' THEN 'failure' ELSE 'pending' END,1,0,0,NULL
  FROM pipeline_dispatches WHERE instr(CAST(event_key AS BLOB),CAST(char(0)||'pull_request'||char(0) AS BLOB))>0;";
const APPLICATION_ID: i64 = 0x4153_5052;
const SCHEMA_VERSION: i64 = 3;
pub struct RuleJournal {
    pub(crate) db: Connection,
    native_repository: String,
    quarantine: PathBuf,
    _access: crate::local_recovery::AccessGuard,
}
impl RuleJournal {
    pub fn open(path: &Path) -> Result<Self> {
        let directory = path
            .parent()
            .ok_or_else(|| Error::Invalid("pipeline journal needs operator root".into()))?;
        if path.file_name() != Some(std::ffi::OsStr::new("state.sqlite"))
            || directory.file_name() != Some(std::ffi::OsStr::new("pipeline-rules"))
        {
            return Err(Error::Invalid(
                "pipeline journal must live at pipeline-rules/state.sqlite".into(),
            ));
        }
        let root = directory
            .parent()
            .ok_or_else(|| Error::Invalid("pipeline journal needs native root".into()))?;
        let access = crate::local_recovery::AccessGuard::shared_existing(root)?;
        let native_repository =
            crate::authority::Authority::open_read_only(root)?.repository_id()?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let tables: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if app == 0 && version == 0 && tables == 0 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(crate::operating_policy::SCHEMA)?;
            tx.execute_batch(REPORTS_SCHEMA)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        // Each step validates the version it starts from, then adds the next one's tables.
        for (from, added) in [(1, crate::operating_policy::SCHEMA), (2, REPORTS_SCHEMA)] {
            let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if app != APPLICATION_ID || version != from {
                continue;
            }
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            quarantine_rows(&tx, &native_repository, &directory.join(QUARANTINE_FILE))?;
            validate_recovery(&tx, &native_repository)?;
            tx.execute_batch(added)?;
            if from == 2 {
                tx.execute_batch(REPORTS_SEED)?;
            }
            tx.pragma_update(None, "user_version", from + 1)?;
            tx.commit()?;
        }
        let quarantine = directory.join(QUARANTINE_FILE);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        quarantine_rows(&tx, &native_repository, &quarantine)?;
        validate_recovery(&tx, &native_repository)?;
        tx.commit()?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
        )?;
        Ok(Self {
            db,
            native_repository,
            quarantine,
            _access: access,
        })
    }
    /// Reserve one stable forge/native binding before any source import. A failed first
    /// installation deliberately leaves this empty root bound; it is never rebound silently.
    pub fn bind_repository(&mut self, rule: &PipelineRule) -> Result<()> {
        validate_rule(rule)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO pipeline_binding VALUES(1,?1,?2,?3,?4)",
            params![
                self.native_repository,
                rule.provider,
                rule.host,
                rule.provider_repository_id
            ],
        )?;
        ensure_binding(
            &tx,
            &self.native_repository,
            &rule.provider,
            &rule.host,
            rule.provider_repository_id,
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn install(&mut self, rule: &PipelineRule, expected_generation: Option<i64>) -> Result<()> {
        validate_rule(rule)?;
        ensure_binding(
            &self.db,
            &self.native_repository,
            &rule.provider,
            &rule.host,
            rule.provider_repository_id,
        )?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if crate::operating_policy::owned(&tx, &rule.rule_id)? {
            return Err(Error::Conflict("policy-owned installation is immutable; revoke it and install/review a separate rule for a different workflow".into()));
        }
        let old: Option<String> = tx
            .query_row(
                "SELECT body FROM pipeline_rules WHERE rule_id=?1",
                params![rule.rule_id],
                |r| r.get(0),
            )
            .optional()?;
        let old: Option<PipelineRule> = old.map(|v| serde_json::from_str(&v)).transpose()?;
        if old.as_ref().map(|v| v.generation) != expected_generation
            || rule.generation
                != expected_generation
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| Error::Limit("rule generation exhausted".into()))?
        {
            return Err(Error::Conflict("pipeline rule generation conflict".into()));
        }
        if old.as_ref().is_some_and(|v| {
            v.provider != rule.provider
                || v.host != rule.host
                || v.provider_repository_id != rule.provider_repository_id
        }) {
            return Err(Error::Conflict(
                "stable rule cannot change repository identity".into(),
            ));
        }
        let count: i64 = tx.query_row("SELECT count(*) FROM pipeline_rules", [], |r| r.get(0))?;
        if old.is_none() && count >= 256 {
            return Err(Error::Limit("local rule limit is 256".into()));
        }
        tx.execute("INSERT INTO pipeline_rules(repository,rule_id,generation,body) VALUES(?1,?2,?3,?4)
          ON CONFLICT(rule_id) DO UPDATE SET repository=excluded.repository,generation=excluded.generation,body=excluded.body",
          params![rule.repository,rule.rule_id,rule.generation,serde_json::to_string(rule)?])?;
        tx.commit()?;
        Ok(())
    }
    pub fn assert_repository(&self, provider: &str, host: &str, id: i64) -> Result<()> {
        ensure_binding(&self.db, &self.native_repository, provider, host, id)
    }
    /// A retained observation checkpoint, not a claim of complete provider history.
    pub fn record_poll(
        &mut self,
        identity: &str,
        observed_at: i64,
        unread_pages: u32,
    ) -> Result<()> {
        let (provider, host, id): (String, String, i64) = self.db.query_row(
            "SELECT provider,host,provider_repository_id FROM pipeline_binding WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if observed_at < 0
            || !identity.starts_with(&format!("{provider}://{host}/"))
            || !identity.ends_with(&format!("#{id}"))
        {
            return Err(Error::Invalid(
                "pipeline poll belongs to another repository".into(),
            ));
        }
        self.db.execute("INSERT INTO pipeline_polls(repository,observed_at,unread_pages) VALUES(?1,?2,?3) ON CONFLICT(repository) DO UPDATE SET observed_at=excluded.observed_at,unread_pages=excluded.unread_pages", params![identity,observed_at,unread_pages])?;
        Ok(())
    }
    fn confirmed_hint(
        &self,
        provider: &str,
        repository: &ConnectedRepository,
        number: i64,
        commit: &str,
    ) -> Result<bool> {
        self.assert_repository(provider, &repository.host, repository.repository_id)?;
        let key = proposal_key(
            provider,
            &repository.host,
            repository.repository_id,
            number as u64,
            commit,
        );
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pipeline_observations o WHERE o.event_key=?1 AND NOT EXISTS(SELECT 1 FROM operating_state s WHERE s.rule_id=o.rule_id))",
            [key],
            |r| r.get(0),
        )?)
    }
    /// Whether every pull request rule that is not policy-owned has evaluated this head, base
    /// and label set at its current generation; an edited or re-enabled rule evaluates again.
    fn head_settled(&self, proposal: &str, key: &str, repository: &str) -> Result<bool> {
        for (rule_id, generation) in self.legacy_head_rules(repository)? {
            if head_ran(&self.db, &head_prefix(proposal), &rule_id)? {
                continue;
            }
            let observed: Option<i64> = self
                .db
                .query_row(
                    "SELECT rule_generation FROM pipeline_observations WHERE semantic_key=?1",
                    [format!("{key}\0{rule_id}")],
                    |r| r.get(0),
                )
                .optional()?;
            if observed != Some(generation) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn legacy_head_rules(&self, repository: &str) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.db.prepare("SELECT body FROM pipeline_rules r WHERE repository=?1 AND NOT EXISTS(SELECT 1 FROM operating_state s WHERE s.rule_id=r.rule_id)")?;
        let bodies = stmt
            .query_map([repository], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut rules = Vec::new();
        for body in bodies {
            let rule: PipelineRule = serde_json::from_str(&body)?;
            if rule.trigger.event == TriggerEvent::PullRequest {
                rules.push((rule.rule_id, rule.generation));
            }
        }
        Ok(rules)
    }
    /// Drop head events, with their observations, of pull requests that are no longer open and
    /// started no run. `open` must come from a complete listing.
    fn prune_closed_heads(
        &mut self,
        provider: &str,
        repository: &ConnectedRepository,
        open: &BTreeSet<u64>,
    ) -> Result<()> {
        let prefix = format!(
            "{provider}\0{}\0{}\0",
            repository.host, repository.repository_id
        );
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare("SELECT semantic_key FROM pipeline_events WHERE substr(CAST(semantic_key AS BLOB),1,length(CAST(?1 AS BLOB)))=CAST(?1 AS BLOB) AND NOT EXISTS(SELECT 1 FROM pipeline_dispatches d WHERE d.event_key=pipeline_events.semantic_key)")?;
        let keys = stmt
            .query_map([&prefix], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        for key in keys {
            let number = key[prefix.len()..]
                .split('\0')
                .next()
                .and_then(|v| v.parse::<u64>().ok());
            if key.contains("\0pull_request\0") && number.is_some_and(|n| !open.contains(&n)) {
                tx.execute(
                    "DELETE FROM pipeline_observations WHERE event_key=?1",
                    [&key],
                )?;
                tx.execute("DELETE FROM pipeline_events WHERE semantic_key=?1", [&key])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    /// Rows moved out of the journal on open: how many, and the newest few without their bodies.
    pub fn quarantined(&self) -> Result<serde_json::Value> {
        use std::io::BufRead;
        let file = match std::fs::File::open(&self.quarantine) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::json!({"count":0,"newest":[]}));
            }
            Err(e) => return Err(e.into()),
        };
        let mut count = 0u64;
        let mut newest = std::collections::VecDeque::new();
        for line in std::io::BufReader::new(file).lines() {
            let mut entry: serde_json::Value = serde_json::from_str(&line?)?;
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("body");
            }
            count += 1;
            newest.push_back(entry);
            if newest.len() > 8 {
                newest.pop_front();
            }
        }
        Ok(serde_json::json!({"count":count,"newest":newest,"file":QUARANTINE_FILE}))
    }
    /// Pull request runs whose state changed since it was last reported, or whose post failed
    /// and is not given up. Runs that never failed come first, so failing posts cannot starve
    /// new heads.
    fn unreported(&self, limit: usize) -> Result<Vec<PendingDispatch>> {
        let mut stmt = self.db.prepare(
            "SELECT d.body FROM pipeline_dispatches d LEFT JOIN pipeline_reports r ON r.dispatch_id=d.dispatch_id
             WHERE instr(CAST(d.event_key AS BLOB),CAST(?1 AS BLOB))>0
               AND (r.dispatch_id IS NULL OR r.run_state<>d.state OR (r.posted=0 AND r.gave_up=0))
             ORDER BY coalesce(r.attempts,0)>0, d.rowid LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params!["\0pull_request\0", limit as i64], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|body| Ok(serde_json::from_str(&body)?))
            .collect()
    }
    /// Every run of `rule_id` on head `commit`, under any pull request, base or labels.
    fn runs_on_commit(&self, rule_id: &str, commit: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.db.prepare(
            "SELECT dispatch_id,state FROM pipeline_dispatches WHERE rule_id=?1 AND instr(CAST(event_key AS BLOB),CAST(?2 AS BLOB))>0 ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map(
                params![rule_id, format!("\0{commit}\0pull_request\0")],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    fn record_report(
        &mut self,
        dispatch_id: &str,
        run_state: &str,
        state: &str,
        error: Option<&str>,
        permanent: bool,
    ) -> Result<()> {
        // Bytes, cut on a character boundary: the same measure `validate_recovery` uses.
        let error = error.map(|e| {
            let mut end = e.len().min(MAX_REPORT_ERROR);
            while !e.is_char_boundary(end) {
                end -= 1;
            }
            e[..end].to_owned()
        });
        // A new failure, or a changed run state, starts counting attempts again.
        self.db.execute(
            "INSERT INTO pipeline_reports(dispatch_id,run_state,state,posted,attempts,gave_up,error) VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(dispatch_id) DO UPDATE SET
               attempts=CASE WHEN excluded.posted=1 THEN 0
                 WHEN pipeline_reports.run_state<>excluded.run_state THEN 1
                 ELSE pipeline_reports.attempts+1 END,
               gave_up=CASE WHEN excluded.posted=1 THEN 0
                 WHEN pipeline_reports.run_state<>excluded.run_state THEN excluded.gave_up
                 ELSE (?8 AND pipeline_reports.attempts+1>=?9) END,
               run_state=excluded.run_state,state=excluded.state,posted=excluded.posted,error=excluded.error",
            params![
                dispatch_id,
                run_state,
                state,
                error.is_none(),
                i64::from(error.is_some()),
                permanent && MAX_PERMANENT_ATTEMPTS <= 1,
                error,
                permanent,
                MAX_PERMANENT_ATTEMPTS,
            ],
        )?;
        Ok(())
    }
    /// Pull request runs whose latest state is not posted, newest first. `gave_up` marks an
    /// answer that cannot change, no longer retried until the run's state changes.
    pub fn report_failures(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.db.prepare("SELECT dispatch_id,state,attempts,gave_up,error FROM pipeline_reports WHERE posted=0 ORDER BY rowid DESC LIMIT ?1")?;
        let rows = stmt
            .query_map([limit.min(256) as i64], |r| {
                Ok(serde_json::json!({
                    "dispatch_id": r.get::<_, String>(0)?,
                    "state": r.get::<_, String>(1)?,
                    "attempts": r.get::<_, i64>(2)?,
                    "gave_up": r.get::<_, bool>(3)?,
                    "error": r.get::<_, Option<String>>(4)?,
                }))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    /// Pull request heads a rule could not evaluate, newest first.
    pub fn unevaluated(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.db.prepare("SELECT o.rule_id,o.reasons,e.body FROM pipeline_observations o JOIN pipeline_events e ON e.semantic_key=o.event_key WHERE o.reasons LIKE '%could not evaluate%' ORDER BY o.rowid DESC LIMIT ?1")?;
        let rows = stmt
            .query_map([limit.min(256) as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(rule_id, reasons, body)| {
                let event: ConfirmedMerge = serde_json::from_str(&body)?;
                let reasons: Vec<String> = serde_json::from_str(&reasons)?;
                Ok(serde_json::json!({"rule_id":rule_id,"proposal":event.proposal_number,"head":event.accepted_commit,"target":event.target,"reasons":reasons}))
            })
            .collect()
    }
    /// Whether rules that are not policy-owned fire on merges and on pull request heads.
    fn legacy_events(&self, repository: &str) -> Result<(bool, bool)> {
        let mut stmt = self.db.prepare("SELECT body FROM pipeline_rules r WHERE repository=?1 AND NOT EXISTS(SELECT 1 FROM operating_state s WHERE s.rule_id=r.rule_id)")?;
        let bodies = stmt
            .query_map([repository], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let (mut merges, mut pulls) = (false, false);
        for body in bodies {
            match serde_json::from_str::<PipelineRule>(&body)?.trigger.event {
                TriggerEvent::Merge => merges = true,
                TriggerEvent::PullRequest => pulls = true,
            }
        }
        Ok((merges, pulls))
    }
    pub fn polls(&self) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.db.prepare(
            "SELECT repository,observed_at,unread_pages FROM pipeline_polls ORDER BY repository",
        )?;
        Ok(stmt.query_map([],|r|Ok(serde_json::json!({"repository":r.get::<_,String>(0)?,"observed_at":r.get::<_,i64>(1)?,"unread_pages":r.get::<_,u32>(2)?})))?.collect::<std::result::Result<Vec<_>,_>>()?)
    }
    pub fn rules(&self) -> Result<Vec<PipelineRule>> {
        let mut stmt = self
            .db
            .prepare("SELECT body FROM pipeline_rules ORDER BY repository,rule_id")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|v| Ok(serde_json::from_str(&v)?))
            .collect()
    }
    pub fn rule(&self, repository: &str, id: &str) -> Result<PipelineRule> {
        self.rules()?
            .into_iter()
            .find(|r| r.repository == repository && r.rule_id == id)
            .ok_or_else(|| Error::NotFound("pipeline rule".into()))
    }
    pub fn accept(&mut self, event: &ConfirmedMerge) -> Result<Vec<PendingDispatch>> {
        self.accept_with_actor(event, None)
    }
    /// The caller authenticates this actor through the checkout's current Hub connection.
    /// An absent actor cannot admit operating-policy-owned rules.
    pub fn accept_with_actor(
        &mut self,
        event: &ConfirmedMerge,
        actor: Option<&str>,
    ) -> Result<Vec<PendingDispatch>> {
        self.accept_selected(event, actor, None)
    }
    pub fn accept_operating_event(
        &mut self,
        rule_id: &str,
        event: &ConfirmedMerge,
        actor: &str,
    ) -> Result<Vec<PendingDispatch>> {
        if !crate::operating_policy::owned(&self.db, rule_id)? {
            return Err(Error::Invalid(
                "rule has no reviewed operating contract".into(),
            ));
        }
        self.accept_selected(event, Some(actor), Some(rule_id))
    }
    fn accept_selected(
        &mut self,
        event: &ConfirmedMerge,
        actor: Option<&str>,
        only_rule: Option<&str>,
    ) -> Result<Vec<PendingDispatch>> {
        validate_event(event)?;
        ensure_binding(
            &self.db,
            &self.native_repository,
            &event.provider,
            &event.host,
            event.provider_repository_id,
        )?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt =
            tx.prepare("SELECT body FROM pipeline_rules WHERE repository=?1 ORDER BY rule_id")?;
        let rows = stmt
            .query_map([&event.repository], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut selected = Vec::new();
        for body in rows {
            let rule: PipelineRule = serde_json::from_str(&body)?;
            if only_rule.is_some_and(|id| id != rule.rule_id)
                || actor.is_none() && crate::operating_policy::owned(&tx, &rule.rule_id)?
            {
                continue;
            }
            selected.push(rule);
        }
        if selected.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        let event_body = serde_json::to_string(event)?;
        tx.execute(
            "INSERT OR IGNORE INTO pipeline_events(semantic_key,body) VALUES(?1,?2)",
            params![event_key(event), event_body],
        )?;
        let stored: String = tx.query_row(
            "SELECT body FROM pipeline_events WHERE semantic_key=?1",
            [event_key(event)],
            |r| r.get(0),
        )?;
        let event: ConfirmedMerge = serde_json::from_str(&stored)?;
        let event = &event;
        if event.kind == TriggerEvent::PullRequest {
            prune_superseded_heads(&tx, event)?;
        }
        let mut accepted = Vec::new();
        for mut rule in selected {
            // A rule never fires on the other event kind; recording that would only grow the journal.
            if rule.trigger.event != event.kind {
                continue;
            }
            let mut matched = preview(&rule, event);
            // A different repository is rejected before any observation is retained.
            if rule.provider != event.provider
                || rule.host != event.host
                || rule.provider_repository_id != event.provider_repository_id
            {
                continue;
            }
            let semantic = semantic_key(event, &rule.rule_id);
            if event.kind == TriggerEvent::PullRequest {
                // A head seen by an older generation (edited, re-enabled) is evaluated again,
                // unless it already dispatched.
                tx.execute(
                    "DELETE FROM pipeline_observations WHERE semantic_key=?1 AND rule_generation<>?2 AND NOT EXISTS(SELECT 1 FROM pipeline_dispatches d WHERE d.semantic_key=?1)",
                    params![semantic, rule.generation],
                )?;
                let prefix = head_prefix(&proposal_key(
                    &event.provider,
                    &event.host,
                    event.provider_repository_id,
                    event.proposal_number,
                    &event.accepted_commit,
                ));
                if matched.matches && head_ran(&tx, &prefix, &rule.rule_id)? {
                    matched.matches = false;
                    matched.reasons = vec!["this head already ran for this rule".into()];
                }
            }
            matched.reasons.truncate(MAX_OBSERVATION_REASONS);
            for reason in &mut matched.reasons {
                if reason.len() > MAX_REASON_CHARS {
                    *reason = reason.chars().take(MAX_REASON_CHARS).collect();
                }
            }
            let duplicate: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pipeline_observations WHERE semantic_key=?1)",
                [&semantic],
                |r| r.get(0),
            )?;
            let mut operating = None;
            if let Some((trace, accepted)) =
                crate::operating_policy::admit(&tx, &rule, event, actor, duplicate)?
            {
                matched.matches = accepted.is_some();
                matched.reasons = if matched.matches {
                    vec![]
                } else {
                    trace.reasons
                };
                operating = accepted;
                // The immutable dispatch is runnable only through the operating-policy guard.
                rule.enabled = matched.matches;
            }
            let first = tx.execute("INSERT OR IGNORE INTO pipeline_observations(semantic_key,event_key,rule_id,rule_generation,reasons) VALUES(?1,?2,?3,?4,?5)",
                params![semantic,event_key(event),rule.rule_id,rule.generation,serde_json::to_string(&matched.reasons)?])?;
            if first == 0 || !matched.matches {
                continue;
            }
            let dispatch = PendingDispatch {
                dispatch_id: format!("pds_{}", &digest(b"dispatch", &semantic)[..32]),
                run_id: format!("pipeline-{}", &digest(b"run", &semantic)[..32]),
                event: event.clone(),
                rule,
            };
            tx.execute(
                "INSERT OR IGNORE INTO pipeline_events(semantic_key,body) VALUES(?1,?2)",
                params![event_key(event), serde_json::to_string(event)?],
            )?;
            let changed = tx.execute("INSERT OR IGNORE INTO pipeline_dispatches(dispatch_id,run_id,semantic_key,event_key,rule_id,body,state)
              VALUES(?1,?2,?3,?4,?5,?6,'pending')", params![dispatch.dispatch_id,dispatch.run_id,semantic,event_key(event),dispatch.rule.rule_id,serde_json::to_string(&dispatch)?])?;
            if changed == 1 {
                if let Some(contract) = operating {
                    crate::operating_policy::reserve(
                        &tx,
                        &dispatch.dispatch_id,
                        &contract,
                        actor.ok_or_else(|| Error::Invalid("operating actor missing".into()))?,
                    )?;
                }
                accepted.push(dispatch);
            }
        }
        // Refuse here, rolling back, what opening the journal would later refuse.
        if payload_bytes(&tx)? > MAX_JOURNAL_PAYLOAD || over_row_caps(&tx)? {
            return Err(Error::Limit(
                "pipeline journal row or payload budget reached; no event accepted".into(),
            ));
        }
        tx.commit()?;
        Ok(accepted)
    }
    pub fn dispatches(&self, limit: usize) -> Result<Vec<DispatchView>> {
        self.dispatches_page(limit, None)
    }
    pub fn dispatches_page(&self, limit: usize, before: Option<i64>) -> Result<Vec<DispatchView>> {
        let mut stmt=self.db.prepare("SELECT rowid,body,state,claim_generation,error FROM pipeline_dispatches WHERE (?1 IS NULL OR rowid<?1) ORDER BY rowid DESC LIMIT ?2")?;
        let rows = stmt
            .query_map(params![before, limit.min(256) as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(sequence, body, state, claim_generation, reason)| {
                Ok(DispatchView {
                    sequence,
                    dispatch: serde_json::from_str(&body)?,
                    state,
                    claim_generation,
                    reason,
                })
            })
            .collect()
    }
    pub fn dispatch(&self, id: &str) -> Result<DispatchView> {
        let row=self.db.query_row("SELECT rowid,body,state,claim_generation,error FROM pipeline_dispatches WHERE dispatch_id=?1",[id],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
        let Some((sequence, body, state, claim_generation, reason)) = row else {
            return Err(Error::NotFound("pipeline dispatch".into()));
        };
        Ok(DispatchView {
            sequence,
            dispatch: serde_json::from_str(&body)?,
            state,
            claim_generation,
            reason,
        })
    }
    pub fn pending(&self, limit: usize) -> Result<Vec<PendingDispatch>> {
        self.pending_selected(limit, false)
    }
    /// Legacy pickup never takes responsibility for a policy-owned dispatch.
    pub fn pending_legacy(&self, limit: usize) -> Result<Vec<PendingDispatch>> {
        self.pending_selected(limit, true)
    }
    fn pending_selected(&self, limit: usize, legacy: bool) -> Result<Vec<PendingDispatch>> {
        let mut stmt = self.db.prepare(
            "SELECT body FROM pipeline_dispatches d WHERE state='pending' AND (?2=0 OR NOT EXISTS(SELECT 1 FROM operating_state s WHERE s.rule_id=d.rule_id)) ORDER BY rowid LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.min(256) as i64, legacy], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|body| Ok(serde_json::from_str(&body)?))
            .collect()
    }
    pub fn claim(&mut self, id: &str) -> Result<DispatchClaim> {
        self.claim_selected(id, false)?
            .ok_or_else(|| Error::Conflict("dispatch is policy-owned".into()))
    }
    pub fn claim_legacy(&mut self, id: &str) -> Result<Option<DispatchClaim>> {
        self.claim_selected(id, true)
    }
    fn claim_selected(&mut self, id: &str, legacy: bool) -> Result<Option<DispatchClaim>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if legacy && tx.query_row("SELECT EXISTS(SELECT 1 FROM pipeline_dispatches d JOIN operating_state s ON s.rule_id=d.rule_id WHERE d.dispatch_id=?1)", [id], |r| r.get::<_,bool>(0))? { return Ok(None); }
        if tx.execute("UPDATE pipeline_dispatches SET state='claimed',claim_generation=claim_generation+1,error=NULL WHERE dispatch_id=?1 AND state='pending'",[id])?!=1 {
            return Err(Error::Conflict("dispatch is not pending; explicit generation-fenced recovery required".into()));
        }
        let (body, generation): (String, i64) = tx.query_row(
            "SELECT body,claim_generation FROM pipeline_dispatches WHERE dispatch_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.commit()?;
        Ok(Some(DispatchClaim {
            dispatch: serde_json::from_str(&body)?,
            generation,
        }))
    }
    pub fn finish(
        &mut self,
        claim: &DispatchClaim,
        state: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        if !matches!(state, "pending" | "complete" | "blocked") {
            return Err(Error::Invalid("invalid outbox outcome".into()));
        }
        if self.db.execute("UPDATE pipeline_dispatches SET state=?1,error=?2 WHERE dispatch_id=?3 AND state='claimed' AND claim_generation=?4",
            params![state,reason.map(|v|v.chars().take(1024).collect::<String>()),claim.dispatch.dispatch_id,claim.generation])?!=1 {
            return Err(Error::Conflict("dispatch claim generation changed".into()));
        }
        Ok(())
    }
    /// Caller must hold the local runner lease; a live owner is never displaced.
    pub fn recover(&mut self, id: &str, expected_generation: i64) -> Result<()> {
        self.recover_selected(id, expected_generation, false)
    }
    /// Legacy recovery cannot requeue Work that requires operating-policy reconciliation.
    pub fn recover_legacy(&mut self, id: &str, expected_generation: i64) -> Result<()> {
        self.recover_selected(id, expected_generation, true)
    }
    fn recover_selected(&mut self, id: &str, expected_generation: i64, legacy: bool) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if legacy && tx.query_row("SELECT EXISTS(SELECT 1 FROM pipeline_dispatches d JOIN operating_state s ON s.rule_id=d.rule_id WHERE d.dispatch_id=?1)", [id], |r| r.get::<_,bool>(0))? {
            return Err(Error::Conflict("dispatch is policy-owned; use operating-policy recover to reconcile its Work".into()));
        }
        if tx.execute("UPDATE pipeline_dispatches SET state='pending',claim_generation=claim_generation+1,error='explicit recovery; reuse retained workflow run' WHERE dispatch_id=?1 AND state IN ('claimed','blocked') AND claim_generation=?2",params![id,expected_generation])?!=1 {
            return Err(Error::Conflict("dispatch recovery generation conflict".into()));
        }
        tx.commit()?;
        Ok(())
    }
}

/// Older heads (or base and labels) of the same pull request that started no run are dropped
/// with their observations, so pushes to one pull request do not grow the journal.
fn prune_superseded_heads(db: &Connection, event: &ConfirmedMerge) -> Result<()> {
    let proposal = format!(
        "{}\0{}\0{}\0{}\0",
        event.provider, event.host, event.provider_repository_id, event.proposal_number
    );
    let current = event_key(event);
    let mut stmt = db.prepare("SELECT semantic_key FROM pipeline_events WHERE substr(CAST(semantic_key AS BLOB),1,length(CAST(?1 AS BLOB)))=CAST(?1 AS BLOB) AND NOT EXISTS(SELECT 1 FROM pipeline_dispatches d WHERE d.event_key=pipeline_events.semantic_key)")?;
    let keys = stmt
        .query_map([&proposal], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for key in keys
        .into_iter()
        .filter(|key| *key != current && key.contains("\0pull_request\0"))
    {
        db.execute(
            "DELETE FROM pipeline_observations WHERE event_key=?1",
            [&key],
        )?;
        db.execute("DELETE FROM pipeline_events WHERE semantic_key=?1", [&key])?;
    }
    Ok(())
}
/// Whether this rule already dispatched this head under any base or label set.
fn head_ran(db: &Connection, prefix: &str, rule_id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pipeline_dispatches WHERE rule_id=?1 AND substr(CAST(event_key AS BLOB),1,length(CAST(?2 AS BLOB)))=CAST(?2 AS BLOB))",
        params![rule_id, prefix],
        |r| r.get(0),
    )?)
}
const QUARANTINE_FILE: &str = "quarantine.jsonl";
/// Event, observation and dispatch rows that `validate_recovery` would refuse one at a time
/// (oversized, unparseable, invalid or unbound) are appended to `quarantine.jsonl` and removed
/// with the rows that depend on them, so one bad row never stops the journal from opening.
/// Whole-journal problems (identity, schema, integrity, binding, rules) still refuse.
fn quarantine_rows(db: &Connection, native: &str, file: &Path) -> Result<usize> {
    let tables: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('pipeline_rules','pipeline_events','pipeline_observations','pipeline_dispatches')",
        [],
        |r| r.get(0),
    )?;
    if tables != 4 {
        return Ok(0);
    }
    let mut rules = std::collections::BTreeMap::new();
    let mut stmt = db.prepare("SELECT rule_id,body FROM pipeline_rules")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (id, body) = row?;
        // A bad rule is the operator's to fix; the strict check reports it.
        let Ok(rule) = serde_json::from_str::<PipelineRule>(&body) else {
            return Ok(0);
        };
        rules.insert(id, rule.generation);
    }
    drop(stmt);
    let rows = |sql: &str| -> Result<Vec<(String, String, Vec<u8>)>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    };
    let mut moved: Vec<(&str, String, &str, Vec<u8>)> = Vec::new();
    let mut bad_events = BTreeSet::new();
    for (key, _, body) in rows("SELECT semantic_key,'',CAST(body AS BLOB) FROM pipeline_events")? {
        let reason = if body.len() > MAX_EVENT_BODY {
            "oversized"
        } else {
            match serde_json::from_slice::<ConfirmedMerge>(&body) {
                Err(_) => "malformed",
                Ok(e)
                    if validate_event(&e).is_err()
                        || event_key(&e) != key
                        || ensure_binding(
                            db,
                            native,
                            &e.provider,
                            &e.host,
                            e.provider_repository_id,
                        )
                        .is_err() =>
                {
                    "invalid"
                }
                Ok(_) => continue,
            }
        };
        bad_events.insert(key.clone());
        moved.push(("pipeline_events", key, reason, body));
    }
    let mut bad_observations = BTreeSet::new();
    for (key, event, reasons) in
        rows("SELECT semantic_key,event_key,CAST(reasons AS BLOB) FROM pipeline_observations")?
    {
        let rule = key
            .strip_prefix(&format!("{event}\0"))
            .and_then(|id| rules.get(id));
        let generation: i64 = db.query_row(
            "SELECT rule_generation FROM pipeline_observations WHERE semantic_key=?1",
            [&key],
            |r| r.get(0),
        )?;
        let parsed = serde_json::from_slice::<Vec<String>>(&reasons);
        let reason = if bad_events.contains(&event) {
            "event quarantined"
        } else if reasons.len() > 32768 {
            "oversized"
        } else if parsed
            .as_ref()
            .map_or(true, |r| r.len() > MAX_OBSERVATION_REASONS)
        {
            "malformed"
        } else if rule.is_none_or(|current| generation < 1 || generation > *current) {
            "invalid"
        } else {
            continue;
        };
        bad_observations.insert(key.clone());
        moved.push(("pipeline_observations", key, reason, reasons));
    }
    for (key, event, body) in
        rows("SELECT semantic_key,event_key,CAST(body AS BLOB) FROM pipeline_dispatches")?
    {
        let reason = if bad_events.contains(&event) || bad_observations.contains(&key) {
            "observation quarantined"
        } else if body.len() > 524288 {
            "oversized"
        } else if serde_json::from_slice::<PendingDispatch>(&body).is_err() {
            "malformed"
        } else {
            continue;
        };
        moved.push(("pipeline_dispatches", key, reason, body));
    }
    if moved.is_empty() {
        return Ok(0);
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(file)?;
    for (table, key, reason, body) in &moved {
        let line = serde_json::json!({"table":table,"key":key.replace('\0', "/"),"reason":reason,"bytes":body.len(),"body":String::from_utf8_lossy(body)});
        writeln!(out, "{line}")?;
    }
    out.sync_all()?;
    // Dependents first, so no reference is left dangling.
    let reports: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='pipeline_reports')",
        [],
        |r| r.get(0),
    )?;
    for (_, key, _, _) in moved
        .iter()
        .filter(|m| reports && m.0 == "pipeline_dispatches")
    {
        db.execute(
            "DELETE FROM pipeline_reports WHERE dispatch_id IN (SELECT dispatch_id FROM pipeline_dispatches WHERE semantic_key=?1)",
            [key],
        )?;
    }
    for table in [
        "pipeline_dispatches",
        "pipeline_observations",
        "pipeline_events",
    ] {
        for (_, key, _, _) in moved.iter().filter(|m| m.0 == table) {
            db.execute(&format!("DELETE FROM {table} WHERE semantic_key=?1"), [key])?;
        }
    }
    Ok(moved.len())
}
/// Row caps `validate_recovery` enforces; `accept` checks them before it commits.
const ROW_CAPS: [(&str, i64); 5] = [
    ("pipeline_rules", 256),
    ("pipeline_events", 100_000),
    ("pipeline_observations", 100_000),
    ("pipeline_dispatches", 100_000),
    ("pipeline_polls", 256),
];
fn over_row_caps(db: &Connection) -> Result<bool> {
    for (table, limit) in ROW_CAPS {
        let count: i64 =
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
        if count > limit {
            return Ok(true);
        }
    }
    Ok(false)
}
const PAYLOAD_COLUMNS: [(&str, &str, i64); 4] = [
    ("pipeline_rules", "body", 262144),
    ("pipeline_events", "body", MAX_EVENT_BODY as i64),
    ("pipeline_observations", "reasons", 32768),
    ("pipeline_dispatches", "body", 524288),
];
fn payload_bytes(db: &Connection) -> Result<i64> {
    let mut bytes = 0i64;
    for (table, column, _) in PAYLOAD_COLUMNS {
        let sum: i64 = db.query_row(
            &format!("SELECT coalesce(sum(length(CAST({column} AS BLOB))),0) FROM {table}"),
            [],
            |r| r.get(0),
        )?;
        bytes = bytes.saturating_add(sum);
    }
    Ok(bytes)
}
fn event_key(event: &ConfirmedMerge) -> String {
    let key = proposal_key(
        &event.provider,
        &event.host,
        event.provider_repository_id,
        event.proposal_number,
        &event.accepted_commit,
    );
    match event.kind {
        TriggerEvent::Merge => key,
        TriggerEvent::PullRequest => head_key(&key, &event.target, &event.labels),
    }
}
fn proposal_key(
    provider: &str,
    host: &str,
    repository_id: i64,
    number: u64,
    commit: &str,
) -> String {
    [
        provider,
        host,
        &repository_id.to_string(),
        &number.to_string(),
        commit,
    ]
    .join("\0")
}
/// A head is keyed apart from a merge of the same commit, and by the base and labels a rule
/// reads, so a retarget or relabel is evaluated again. Merge keys are unchanged.
fn head_key(proposal: &str, target: &str, labels: &BTreeSet<String>) -> String {
    format!(
        "{}{}",
        head_prefix(proposal),
        serde_json::json!([target, labels])
    )
}
fn head_prefix(proposal: &str) -> String {
    format!("{proposal}\0pull_request\0")
}
fn semantic_key(event: &ConfirmedMerge, rule_id: &str) -> String {
    format!("{}\0{rule_id}", event_key(event))
}
fn digest(domain: &[u8], value: &str) -> String {
    let mut h = Sha256::new();
    h.update(domain);
    h.update([0]);
    h.update(value);
    crate::store::hex_encode(&h.finalize())
}
fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
fn validate_rule(r: &PipelineRule) -> Result<()> {
    if r.repository.is_empty()
        || r.repository.len() > 512
        || r.rule_id.is_empty()
        || r.rule_id.len() > 64
        || !r
            .rule_id
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'-' | b'_'))
        || r.generation < 1
        || !matches!(r.provider.as_str(), "github" | "gitlab")
        || r.provider_repository_id < 1
        || r.host.is_empty()
        || r.trigger.target.is_empty()
        || r.trigger.labels_all.len() > 64
        || r.trigger.labels_all.iter().any(|v| v.len() > 256)
        || r.recipe.digest()? != r.recipe_digest
        || r.skill_digest.is_empty()
        || r.profile_digest.len() != 64
        || r.profile_id.is_empty()
        || !r.profile_path.is_absolute()
        || !r.git.is_absolute()
        || r.git_identity.path != r.git
        || r.git_identity.sha256.len() != 64
        || !r
            .git_identity
            .sha256
            .bytes()
            .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
        || r.git_identity.size > 512 * 1024 * 1024
        || r.git_identity.mode & 0o111 == 0
        || r.git_identity.mode & 0o022 != 0
        || !r.git_repository.is_absolute()
        || r.authority_ceiling != "productive_local"
        || r.recipe.steps.iter().any(|s| {
            !matches!(
                s.action,
                StepAction::AgentAction { .. } | StepAction::SourcePaths { .. }
            )
        })
    {
        return Err(Error::Invalid(
            "invalid local pipeline rule or unsupported authority ceiling".into(),
        ));
    }
    validate_trigger(&r.trigger, &r.provider)
}
fn validate_trigger(t: &MergeTrigger, provider: &str) -> Result<()> {
    let change_predicates = !t.paths_any.is_empty()
        || t.min_changed_files.is_some()
        || t.min_changed_lines.is_some()
        || t.run_when_unknown;
    match t.event {
        TriggerEvent::Merge if change_predicates => Err(Error::Invalid(
            "paths_any, min_changed_files, min_changed_lines and run_when_unknown need event pull_request".into(),
        )),
        TriggerEvent::PullRequest if provider != "github" => Err(Error::Invalid(
            "the pull_request trigger is GitHub only".into(),
        )),
        _ if t.paths_any.len() > MAX_PATH_GLOBS
            || t.paths_any.iter().any(|glob| {
                glob.len() > MAX_PATH_GLOB_BYTES
                    || crate::workspace::PathGlob::parse(glob).is_none()
            }) =>
        {
            Err(Error::Invalid(format!(
                "paths_any takes at most {MAX_PATH_GLOBS} globs of at most {MAX_PATH_GLOB_BYTES} bytes, each a whole-path glob that does not start or end with / (use dir/** for a directory)"
            )))
        }
        _ => Ok(()),
    }
}
fn validate_event(e: &ConfirmedMerge) -> Result<()> {
    if !matches!(e.provider.as_str(), "github" | "gitlab")
        || e.host.is_empty()
        || e.repository.is_empty()
        || e.provider_repository_id < 1
        || e.proposal_number == 0
        || !is_oid(&e.accepted_commit)
        || e.target.is_empty()
        || e.labels.len() > 256
        || e.labels.iter().any(|v| v.len() > 256)
        || e.delivery_id.as_ref().is_some_and(|v| v.len() > 512)
        || (e.kind == TriggerEvent::Merge && e.changes.is_some())
        || e.changes
            .as_ref()
            .and_then(|c| c.paths.as_ref())
            .is_some_and(|paths| {
                paths
                    .iter()
                    .any(|p| p.is_empty() || p.len() > MAX_CHANGED_PATH_LEN || p.contains('\0'))
            })
    {
        return Err(Error::Invalid("invalid confirmed merge".into()));
    }
    if serde_json::to_vec(e)?.len() > MAX_EVENT_BODY {
        return Err(Error::Limit(format!(
            "confirmed event exceeds {MAX_EVENT_BODY} bytes"
        )));
    }
    Ok(())
}

/// Compare only identity, without echoing a potentially authenticated URL.
fn origin_matches(remote: &str, host: &str, repository: &str) -> bool {
    if remote.contains(['\n', '\r', '\0']) {
        return false;
    }
    let identity = if let Ok(url) = reqwest::Url::parse(remote) {
        if !matches!(url.scheme(), "https" | "ssh")
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port().is_some()
            || (url.scheme() == "https" && !url.username().is_empty())
        {
            return false;
        }
        (
            url.host_str().unwrap_or("").to_owned(),
            url.path().trim_start_matches('/').to_owned(),
        )
    } else if let Some((authority, path)) = remote.split_once(':') {
        let host = authority.strip_prefix("git@").unwrap_or(authority);
        if host.contains(['@', '/', '\\']) {
            return false;
        }
        (host.to_owned(), path.to_owned())
    } else {
        return false;
    };
    identity.0 == host && identity.1.strip_suffix(".git").unwrap_or(&identity.1) == repository
}
#[cfg(unix)]
fn verify_origin(rule: &PipelineRule) -> Result<()> {
    use std::os::unix::process::CommandExt;
    crate::execution::executable::verify(&rule.git_identity, &[&rule.git_repository])?;
    let mut command = std::process::Command::new(&rule.git_identity.path);
    command
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(&rule.git_repository)
        .args([
            "--no-lazy-fetch",
            "--no-optional-locks",
            "-c",
            "core.hooksPath=/dev/null",
            "remote",
            "get-url",
            "--",
            "origin",
        ])
        .process_group(0);
    let out = crate::execution::process::capture_with_input(
        &mut command,
        None,
        Duration::from_secs(10),
        4096,
        &crate::execution::Cancellation::default(),
    )?;
    let remote = std::str::from_utf8(&out.stdout)
        .ok()
        .and_then(|v| v.strip_suffix('\n'));
    if out.stop.is_some()
        || out.code != Some(0)
        || remote.is_none_or(|v| !origin_matches(v, &rule.host, &rule.repository))
    {
        return Err(Error::Conflict(
            "local Git origin does not identify the installed forge repository".into(),
        ));
    }
    Ok(())
}

/// Resolve checkout/common metadata without running a repository-selected program.
pub fn executable_exclusions(data: &Path, source: &Path) -> Result<Vec<PathBuf>> {
    let source = source.canonicalize()?;
    let mut roots = vec![data.canonicalize()?];
    for parent in source.ancestors() {
        let control = parent.join(".git");
        let meta = match std::fs::symlink_metadata(&control) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let read_path = |path: &Path| -> Result<String> {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(4097)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 4096 {
                return Err(Error::Limit("Git metadata pointer exceeds bound".into()));
            }
            String::from_utf8(bytes)
                .map_err(|_| Error::Invalid("Git metadata pointer is not UTF-8".into()))
        };
        let git_dir = if meta.is_dir() && !meta.file_type().is_symlink() {
            control.canonicalize()?
        } else if meta.is_file() && !meta.file_type().is_symlink() {
            let text = read_path(&control)?;
            let path = text
                .trim_end_matches(['\r', '\n'])
                .strip_prefix("gitdir: ")
                .ok_or_else(|| Error::Invalid("unsupported Git pointer".into()))?;
            parent.join(path).canonicalize()?
        } else {
            return Err(Error::Invalid("unsupported Git metadata path".into()));
        };
        roots.push(parent.to_owned());
        roots.push(git_dir.clone());
        let common = git_dir.join("commondir");
        if common.try_exists()? {
            let text = read_path(&common)?;
            roots.push(
                git_dir
                    .join(text.trim_end_matches(['\r', '\n']))
                    .canonicalize()?,
            );
        }
        return Ok(roots);
    }
    Err(Error::Invalid(
        "pipeline source requires an existing Git checkout".into(),
    ))
}

/// Resolve only locally available exact Git objects; never fetch or alter a checkout.
/// The caller owns this operator data directory and its source connection.
#[cfg(unix)]
pub fn compile_source(
    data_dir: &Path,
    rule: &PipelineRule,
    commit: &str,
) -> Result<skill_workflow::CompiledPlan> {
    validate_rule(rule)?;
    let exclusions = executable_exclusions(data_dir, &rule.git_repository)?;
    let exclusions: Vec<&Path> = exclusions.iter().map(PathBuf::as_path).collect();
    crate::execution::executable::verify(&rule.git_identity, &exclusions)?;
    read_profile(rule)?.executable_identities(&exclusions)?;
    let git_repository = rule.git_repository.canonicalize()?;
    let data = data_dir.canonicalize()?;
    let journal = RuleJournal::open(&data.join("pipeline-rules/state.sqlite"))?;
    ensure_binding(
        &journal.db,
        &journal.native_repository,
        &rule.provider,
        &rule.host,
        rule.provider_repository_id,
    )?;
    if data.starts_with(&git_repository) || git_repository.starts_with(&data) {
        return Err(Error::Invalid(
            "pipeline state and Git checkout must be separate non-nested directories".into(),
        ));
    }
    let request = crate::git_snapshot::SnapshotRequest {
        git: rule.git.clone(),
        repository: git_repository,
        revision: commit.into(),
        exclude: vec![],
    };
    // Resolve the actual top-level/common Git directory before writing native objects.
    let report = crate::git_snapshot::preflight(&request)?;
    for source in [Path::new(&report.repository), Path::new(&report.git_dir)] {
        let source = source.canonicalize()?;
        if data.starts_with(&source) || source.starts_with(&data) {
            return Err(Error::Invalid(
                "pipeline state and Git directories must be separate".into(),
            ));
        }
    }
    let toplevel = Path::new(&report.repository).canonicalize()?;
    if rule.profile_path.canonicalize()?.starts_with(&toplevel) {
        return Err(Error::Invalid(
            "operator profile must be outside the actual source checkout".into(),
        ));
    }
    crate::execution::executable::verify(
        &rule.git_identity,
        &[&data, &toplevel, Path::new(&report.git_dir)],
    )?;
    verify_origin(rule)?;
    let authority = crate::authority::Authority::open_read_only(&data)?;
    let repository = authority.repository_id()?;
    let engine = crate::store::Engine::open(&data)?;
    let (revision, _) = crate::git_snapshot::capture_immutable(&engine, &repository, &request)?;
    let source = WorkflowSource {
        repository,
        revision,
        policy_epoch: authority.policy_epoch()?,
    };
    skill_workflow::compile(&data, &rule.recipe.definition(source))
}

#[cfg(unix)]
pub fn read_profile_configuration(path: &Path) -> Result<skill_workflow::action::ActionProfile> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    // Open without following a final symlink or waiting on a substituted FIFO. Check
    // the opened descriptor before reading; a concurrent growth still hits take().
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Invalid(
            "profile must be a regular operator file".into(),
        ));
    }
    let canonical = path.canonicalize()?;
    // geteuid reads process metadata and takes no pointers.
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o022 != 0
        || canonical
            .ancestors()
            .any(|parent| std::fs::symlink_metadata(parent.join(".git")).is_ok())
    {
        return Err(Error::Invalid("action profile must be operator-owned, not writable by others, and outside Git checkouts".into()));
    }
    if metadata.len() > 64 * 1024 {
        return Err(Error::Limit("action profile exceeds 64 KiB".into()));
    }
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(Error::Limit("action profile exceeds 64 KiB".into()));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(unix)]
fn verify_profile_configuration(
    path: &Path,
    expected: &skill_workflow::action::ActionProfile,
) -> Result<()> {
    // Configuration is compared semantically, so whitespace/key order alone does not
    // revoke it. Executable content checks belong to dispatch boundaries, not polling.
    if read_profile_configuration(path)? != *expected {
        return Err(Error::Conflict(
            "installed profile revoked or changed".into(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn read_profile(rule: &PipelineRule) -> Result<skill_workflow::action::ActionProfile> {
    let profile = read_profile_configuration(&rule.profile_path)?;
    if profile.id != rule.profile_id || profile.digest()? != rule.profile_digest {
        return Err(Error::Conflict(
            "installed profile revoked or changed".into(),
        ));
    }
    Ok(profile)
}

/// Deliver one generation-fenced claim via the existing workflow start/attempt journal.
#[cfg(unix)]
pub fn deliver(
    data_dir: &Path,
    journal: &mut RuleJournal,
    claim: &DispatchClaim,
    work_dir: &Path,
) -> Result<skill_workflow::RunView> {
    let cancellation = crate::execution::Cancellation::default();
    deliver_with_cancellation(data_dir, journal, claim, work_dir, &cancellation)
}
#[cfg(unix)]
pub fn deliver_with_cancellation(
    data_dir: &Path,
    journal: &mut RuleJournal,
    claim: &DispatchClaim,
    work_dir: &Path,
    cancellation: &crate::execution::Cancellation,
) -> Result<skill_workflow::RunView> {
    deliver_guarded(data_dir, journal, claim, work_dir, cancellation, None)
}

/// Additional authenticated Work guard for operating-policy dispatch, checked at every action.
#[cfg(unix)]
pub fn deliver_with_operating_guard(
    data_dir: &Path,
    journal: &mut RuleJournal,
    claim: &DispatchClaim,
    work_dir: &Path,
    cancellation: &crate::execution::Cancellation,
    authority_guard: &(dyn Fn() -> Result<()> + Send + Sync),
) -> Result<skill_workflow::RunView> {
    deliver_guarded(
        data_dir,
        journal,
        claim,
        work_dir,
        cancellation,
        Some(authority_guard),
    )
}

#[cfg(unix)]
fn deliver_guarded(
    data_dir: &Path,
    journal: &mut RuleJournal,
    claim: &DispatchClaim,
    work_dir: &Path,
    cancellation: &crate::execution::Cancellation,
    authority_guard: Option<&(dyn Fn() -> Result<()> + Send + Sync)>,
) -> Result<skill_workflow::RunView> {
    use skill_workflow::runtime;
    ensure_binding(
        &journal.db,
        &journal.native_repository,
        &claim.dispatch.rule.provider,
        &claim.dispatch.rule.host,
        claim.dispatch.rule.provider_repository_id,
    )?;
    let result = (|| {
        let policy_owned =
            crate::operating_policy::owned(&journal.db, &claim.dispatch.rule.rule_id)?;
        if policy_owned && authority_guard.is_none() {
            return Err(Error::Conflict(
                "operating work requires its authenticated Work guard; use operating-policy run"
                    .into(),
            ));
        }
        if let Some(guard) = authority_guard {
            guard()?;
        }
        if policy_owned {
            crate::operating_policy::action_guard(
                &journal.db,
                &claim.dispatch.dispatch_id,
                &claim.dispatch.rule,
                &claim.dispatch.event,
            )?;
        }
        let current = journal.rule(
            &claim.dispatch.rule.repository,
            &claim.dispatch.rule.rule_id,
        )?;
        if !current.enabled && !policy_owned {
            return Err(Error::Conflict("rule is disabled".into()));
        }
        let rule = &claim.dispatch.rule;
        let profile = read_profile(rule)?;
        // A restarted delivery adopts the retained plan, even if policy or source later changed.
        // advance_with_actions revalidates that plan and never retries an interrupted attempt.
        let existing = data_dir.join("skill-workflows/state.sqlite").exists();
        let view = if existing {
            match runtime::status(data_dir, &claim.dispatch.run_id) {
                Ok(view) => Some(view),
                Err(Error::NotFound(_)) => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        if view.is_none() {
            let plan = compile_source(data_dir, rule, &claim.dispatch.event.accepted_commit)?;
            if plan.skill_digest() != rule.skill_digest {
                return Err(Error::Conflict(
                    "pinned recipe resources changed at accepted commit".into(),
                ));
            }
            runtime::start(data_dir, &claim.dispatch.run_id, &plan)?;
        }
        let event = &claim.dispatch.event;
        let mut inputs = std::collections::BTreeMap::from([
            ("accepted_commit".into(), event.accepted_commit.clone()),
            ("proposal_number".into(), event.proposal_number.to_string()),
            ("target".into(), event.target.clone()),
            ("labels".into(), serde_json::to_string(&event.labels)?),
            ("repository".into(), event.repository.clone()),
            ("provider".into(), event.provider.clone()),
            ("host".into(), event.host.clone()),
            ("observed_at".into(), event.observed_at.to_string()),
        ]);
        // Merge inputs keep their pinned bytes; only a head says what it is.
        if event.kind == TriggerEvent::PullRequest {
            inputs.insert("event".into(), "pull_request".into());
        }
        runtime::bind_inputs(data_dir, &claim.dispatch.run_id, &inputs)?;

        let db_path = journal
            .db
            .path()
            .ok_or_else(|| Error::Invalid("delivery needs a durable rule journal".into()))?
            .to_owned();
        let native_repository = journal.native_repository.clone();
        let guard = || -> Result<()> {
            let db =
                Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.busy_timeout(Duration::from_secs(5))?;
            ensure_binding(
                &db,
                &native_repository,
                &rule.provider,
                &rule.host,
                rule.provider_repository_id,
            )?;
            let body: String = db.query_row(
                "SELECT body FROM pipeline_rules WHERE repository=?1 AND rule_id=?2",
                params![rule.repository, rule.rule_id],
                |r| r.get(0),
            )?;
            let current: PipelineRule = serde_json::from_str(&body)?;
            if !current.enabled && !policy_owned {
                return Err(Error::Conflict("rule disabled during delivery".into()));
            }
            let owns:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM pipeline_dispatches WHERE dispatch_id=?1 AND state='claimed' AND claim_generation=?2)",params![claim.dispatch.dispatch_id,claim.generation],|r|r.get(0))?;
            if !owns {
                return Err(Error::Conflict(
                    "dispatch claim changed during delivery".into(),
                ));
            }
            let currently_owned = crate::operating_policy::owned(&db, &rule.rule_id)?;
            if currently_owned && authority_guard.is_none() {
                return Err(Error::Conflict("operating policy attached during legacy execution; authenticated Work required".into()));
            }
            if currently_owned {
                crate::operating_policy::action_guard(
                    &db,
                    &claim.dispatch.dispatch_id,
                    rule,
                    event,
                )?;
            }
            if let Some(guard) = authority_guard {
                guard()?;
            }
            verify_profile_configuration(&rule.profile_path, &profile)?;
            Ok(())
        };
        let view = runtime::advance_actions_guarded(
            data_dir,
            &claim.dispatch.run_id,
            32,
            &skill_workflow::action::ActionExecutor {
                profile: &profile,
                work_dir,
                cancellation,
            },
            &guard,
        )?;
        guard()?;
        Ok(view)
    })();
    match result {
        Ok(view) => {
            let succeeded = view.state == skill_workflow::RunState::Succeeded;
            let reason = if succeeded {
                None
            } else {
                Some(format!(
                    "workflow outcome {}; inspect retained run before recovery; reserved attempts are never replayed",
                    serde_json::to_value(view.state)?
                ))
            };
            journal.finish(
                claim,
                if succeeded { "complete" } else { "blocked" },
                reason.as_deref(),
            )?;
            Ok(view)
        }
        Err(error) => {
            journal.finish(claim, "blocked", Some(&error.to_string()))?;
            Err(error)
        }
    }
}

fn ensure_binding(
    db: &Connection,
    native: &str,
    provider: &str,
    host: &str,
    id: i64,
) -> Result<()> {
    let bound:Option<(String,String,String,i64)>=db.query_row("SELECT native_repository,provider,host,provider_repository_id FROM pipeline_binding WHERE singleton=1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    if bound != Some((native.into(), provider.into(), host.into(), id)) {
        return Err(Error::Conflict(
            "pipeline root is unbound or belongs to a different forge repository".into(),
        ));
    }
    Ok(())
}

/// Read-only typed validation, including frozen payload and semantic/FK bindings.
/// Recovery must call this without opening runtime services or probing executables.
pub(crate) fn validate_recovery(db: &Connection, native: &str) -> Result<()> {
    let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if app != APPLICATION_ID || !(1..=SCHEMA_VERSION).contains(&version) {
        return Err(Error::Invalid(
            "unsupported pipeline journal identity/schema".into(),
        ));
    }
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" || db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Invalid(
            "pipeline journal integrity/foreign-key check failed".into(),
        ));
    }
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let full_schema = match version {
        1 => SCHEMA.to_owned(),
        2 => format!("{SCHEMA}{}", crate::operating_policy::SCHEMA),
        _ => format!(
            "{SCHEMA}{}{REPORTS_SCHEMA}",
            crate::operating_policy::SCHEMA
        ),
    };
    for ddl in full_schema
        .split(';')
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let name = ddl
            .strip_prefix("CREATE TABLE ")
            .and_then(|v| v.split('(').next())
            .ok_or_else(|| Error::Invalid("pipeline schema declaration".into()))?;
        let sql: String = db.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get(0),
        )?;
        if normalize(ddl) != normalize(&sql) {
            return Err(Error::Invalid("unsupported pipeline table shape".into()));
        }
    }
    let count: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    if count != [6, 12, 13][version as usize - 1] {
        return Err(Error::Invalid(
            "unsupported extra pipeline relations".into(),
        ));
    }
    if version >= 2 {
        crate::operating_policy::validate_retained(db)?;
    }
    if version >= 3 {
        let (count, oversized): (i64, bool) = db.query_row(
            "SELECT count(*),coalesce(max(length(CAST(error AS BLOB))),0)>?1 FROM pipeline_reports",
            [MAX_REPORT_ERROR as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count > 100_000 || oversized {
            return Err(Error::Invalid("oversized pipeline report table".into()));
        }
    }
    let bound:Option<(String,String,String,i64)>=db.query_row("SELECT native_repository,provider,host,provider_repository_id FROM pipeline_binding WHERE singleton=1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let mut bytes = 0i64;
    for (table, limit) in ROW_CAPS {
        let count: i64 =
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
        if count > limit || (bound.is_none() && count != 0) {
            return Err(Error::Invalid(
                "unbound or oversized pipeline journal".into(),
            ));
        }
    }
    let Some((repository, provider, host, id)) = bound else {
        return Ok(());
    };
    if repository != native
        || !matches!(provider.as_str(), "github" | "gitlab")
        || host.is_empty()
        || id < 1
    {
        return Err(Error::Invalid(
            "pipeline native/forge binding differs".into(),
        ));
    }
    for (table, column, limit) in PAYLOAD_COLUMNS {
        let (max,sum):(i64,i64)=db.query_row(&format!("SELECT coalesce(max(length(CAST({column} AS BLOB))),0),coalesce(sum(length(CAST({column} AS BLOB))),0) FROM {table}"),[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        bytes = bytes
            .checked_add(sum)
            .ok_or_else(|| Error::Limit("pipeline payload overflow".into()))?;
        if max > limit || bytes > MAX_JOURNAL_PAYLOAD {
            return Err(Error::Limit(
                "pipeline recovery payload budget exceeded".into(),
            ));
        }
    }
    let mut rules = std::collections::BTreeMap::new();
    let mut stmt = db.prepare("SELECT repository,rule_id,generation,body FROM pipeline_rules")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    })? {
        let (name, rule_id, generation, body) = row?;
        let rule: PipelineRule = serde_json::from_str(&body)?;
        validate_rule(&rule)?;
        ensure_binding(
            db,
            native,
            &rule.provider,
            &rule.host,
            rule.provider_repository_id,
        )?;
        if rule.repository != name || rule.rule_id != rule_id || rule.generation != generation {
            return Err(Error::Invalid(
                "pipeline rule payload binding differs".into(),
            ));
        }
        rules.insert(rule_id, rule);
    }
    let mut events = std::collections::BTreeMap::new();
    let mut stmt = db.prepare("SELECT semantic_key,body FROM pipeline_events")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (key, body) = row?;
        let event: ConfirmedMerge = serde_json::from_str(&body)?;
        validate_event(&event)?;
        ensure_binding(
            db,
            native,
            &event.provider,
            &event.host,
            event.provider_repository_id,
        )?;
        if key != event_key(&event) {
            return Err(Error::Invalid(
                "pipeline event payload binding differs".into(),
            ));
        }
        events.insert(key, event);
    }
    let mut observations = std::collections::BTreeMap::new();
    let mut stmt = db.prepare(
        "SELECT semantic_key,event_key,rule_id,rule_generation,reasons FROM pipeline_observations",
    )?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
        ))
    })? {
        let (key, event_id, rule_id, generation, reasons) = row?;
        let rule = rules
            .get(&rule_id)
            .ok_or_else(|| Error::Invalid("pipeline observation rule missing".into()))?;
        let event = events
            .get(&event_id)
            .ok_or_else(|| Error::Invalid("pipeline observation event missing".into()))?;
        let reasons: Vec<String> = serde_json::from_str(&reasons)?;
        if key != semantic_key(event, &rule_id)
            || generation < 1
            || generation > rule.generation
            || reasons.len() > MAX_OBSERVATION_REASONS
        {
            return Err(Error::Invalid(
                "pipeline observation binding differs".into(),
            ));
        }
        observations.insert(key, (generation, reasons));
    }
    let mut stmt=db.prepare("SELECT dispatch_id,run_id,semantic_key,event_key,rule_id,body,state,claim_generation,error FROM pipeline_dispatches")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let d: PendingDispatch = serde_json::from_str(&row.get::<_, String>(5)?)?;
        validate_rule(&d.rule)?;
        validate_event(&d.event)?;
        ensure_binding(
            db,
            native,
            &d.rule.provider,
            &d.rule.host,
            d.rule.provider_repository_id,
        )?;
        let semantic = semantic_key(&d.event, &d.rule.rule_id);
        let observed = observations
            .get(&semantic)
            .ok_or_else(|| Error::Invalid("dispatch observation missing".into()))?;
        let state: String = row.get(6)?;
        let generation: i64 = row.get(7)?;
        let reason: Option<String> = row.get(8)?;
        if d.dispatch_id != format!("pds_{}", &digest(b"dispatch", &semantic)[..32])
            || d.run_id != format!("pipeline-{}", &digest(b"run", &semantic)[..32])
            || row.get::<_, String>(0)? != d.dispatch_id
            || row.get::<_, String>(1)? != d.run_id
            || row.get::<_, String>(2)? != semantic
            || row.get::<_, String>(3)? != event_key(&d.event)
            || row.get::<_, String>(4)? != d.rule.rule_id
            || events.get(&event_key(&d.event)) != Some(&d.event)
            || observed.0 != d.rule.generation
            || !observed.1.is_empty()
            || !preview(&d.rule, &d.event).matches
            || !matches!(
                state.as_str(),
                "pending" | "claimed" | "complete" | "blocked"
            )
            || generation < 0
            || (state != "pending" && generation == 0)
            || reason.as_ref().is_some_and(|v| v.len() > 4096)
        {
            return Err(Error::Invalid(
                "pipeline frozen dispatch/claim binding differs".into(),
            ));
        }
    }
    let prefix = format!("{provider}://{host}/");
    let suffix = format!("#{id}");
    let mut stmt = db.prepare("SELECT repository,observed_at,unread_pages FROM pipeline_polls")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (key, time, unread) = row?;
        if !key.starts_with(&prefix) || !key.ends_with(&suffix) || time < 0 || unread < 0 {
            return Err(Error::Invalid("pipeline poll binding differs".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::origin_matches;
    #[test]
    fn ssh_and_https_origins_match_only_the_exact_forge_repository() {
        for remote in [
            "https://forge.invalid/acme/widgets.git",
            "https://forge.invalid/acme/widgets",
            "git@forge.invalid:acme/widgets.git",
            "ssh://git@forge.invalid/acme/widgets.git",
        ] {
            assert!(origin_matches(remote, "forge.invalid", "acme/widgets"));
        }
        for remote in [
            "https://other.invalid/acme/widgets.git",
            "https://forge.invalid/other/widgets.git",
            "https://token@forge.invalid/acme/widgets.git",
            "https://forge.invalid/acme/widgets.git?x=1",
            "/local/acme/widgets",
            "git@forge.invalid:acme/widgets-evil.git",
        ] {
            assert!(!origin_matches(remote, "forge.invalid", "acme/widgets"));
        }
    }
    #[test]
    fn frequent_profile_guard_is_bounded_and_never_reads_executable_contents() {
        use super::{read_profile_configuration, verify_profile_configuration};
        use crate::skill_workflow::action::{ActionProfile, CommandProfile};
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join("operator-command");
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let profile = ActionProfile {
            version: 1,
            id: "local".into(),
            provider: "claude_code".into(),
            claude_executable: None,
            model: None,
            commands: BTreeMap::from([(
                "command".into(),
                CommandProfile {
                    executable: executable.clone(),
                    args: vec![],
                },
            )]),
            timeout_ms: 1000,
            max_output_bytes: 1024,
        };
        let path = root.path().join("profile.json");
        std::fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
        let accepted = read_profile_configuration(&path).unwrap();
        // Sparse oversized contents make full identity capture fail immediately; the
        // frequent guard must still inspect only the bounded configuration file.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&executable)
            .unwrap()
            .set_len(512 * 1024 * 1024 + 1)
            .unwrap();
        assert!(accepted.digest().is_err());
        for _ in 0..100 {
            verify_profile_configuration(&path, &accepted).unwrap();
        }
        std::fs::remove_file(&executable).unwrap();
        verify_profile_configuration(&path, &accepted).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&profile).unwrap()).unwrap();
        verify_profile_configuration(&path, &accepted).unwrap();
        let mut changed = profile;
        changed.timeout_ms += 1;
        std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(verify_profile_configuration(&path, &accepted).is_err());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(64 * 1024 + 1)
            .unwrap();
        assert!(verify_profile_configuration(&path, &accepted).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(verify_profile_configuration(&path, &accepted).is_err());
        std::os::unix::fs::symlink(&executable, &path).unwrap();
        assert!(verify_profile_configuration(&path, &accepted).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(verify_profile_configuration(&path, &accepted).is_err());
    }
    #[test]
    fn operator_profile_rejects_other_writers_and_any_git_ancestor() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.json");
        std::fs::write(&path,r#"{"version":1,"id":"local","provider":"claude_code","claude_executable":null,"model":null,"commands":{},"timeout_ms":1000,"max_output_bytes":1024}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::read_profile_configuration(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o622)).unwrap();
        assert!(super::read_profile_configuration(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        assert!(super::read_profile_configuration(&path).is_err());
    }
}
