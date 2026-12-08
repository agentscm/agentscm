//! Supported skills: strict manifest v2, embedded catalog, repo lock file, and the pure
//! evidence evaluation and admission rules shared by the hub, MCP and CLI.
//!
//! Experimental. Agent evidence is self-reported and labelled so; the hub records what it reads
//! from the forge (CI, approval, merge) as `observed`. Nothing here proves either.

use std::collections::BTreeSet;

use serde_json::{Map, Value};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::SkillReference;
use super::library::TemplateStepDefinition;
use crate::store::{digest, validate_path};
use crate::{Error, Result};

const MAX_BYTES: usize = 256 * 1024;
const MAX_GATES: usize = 16;
const MAX_EVIDENCE_PER_GATE: usize = 8;
const MAX_STEPS: usize = 64;
const MAX_PINS: usize = 32;
const MAX_SUMMARY: usize = 500;
const MAX_URL: usize = 2048;
const MAX_LIST: usize = 64;
const MAX_MANIFEST_SUMMARY: usize = 200;
const MAX_PLAIN: usize = 200;

/// Parameter values by name: manifest defaults overlaid by a pin's overrides.
pub type Params = Map<String, Value>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    GitPullRequest,
    NativeChange,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Author,
    Reviewer,
    Maintainer,
}

/// Ordered weakest to strongest.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Assurance {
    SelfReported,
    Observed,
    Receipt,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Enforce {
    Stop,
    ForgeStatus,
    Native,
    Advise,
    Signal,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    TaskBranch,
    RevisionTests,
    IndependentReview,
    FindingsResolved,
    HostedCi,
    HumanApproval,
    Merged,
    PostMergeCheck,
    WorkflowReceipt,
}

impl EvidenceKind {
    /// Wire name of this evidence kind, matching its `snake_case` serialization.
    fn as_str(self) -> &'static str {
        match self {
            Self::TaskBranch => "task_branch",
            Self::RevisionTests => "revision_tests",
            Self::IndependentReview => "independent_review",
            Self::FindingsResolved => "findings_resolved",
            Self::HostedCi => "hosted_ci",
            Self::HumanApproval => "human_approval",
            Self::Merged => "merged",
            Self::PostMergeCheck => "post_merge_check",
            Self::WorkflowReceipt => "workflow_receipt",
        }
    }

    /// Evidence that does not belong to one head commit: it never goes stale and does not
    /// advance the head (a merge commit and the post-merge default branch are not the branch head).
    fn head_bound(self) -> bool {
        !matches!(self, Self::TaskBranch | Self::Merged | Self::PostMergeCheck)
    }
}

/// One evidence requirement of a gate: the kind plus its manifest parameters.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceSpec {
    TaskBranch,
    RevisionTests,
    IndependentReview,
    FindingsResolved,
    HostedCi {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label_param: Option<String>,
    },
    HumanApproval,
    Merged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        method_param: Option<String>,
    },
    PostMergeCheck,
    WorkflowReceipt {
        step: String,
    },
}

impl EvidenceSpec {
    pub fn kind(&self) -> EvidenceKind {
        match self {
            Self::TaskBranch => EvidenceKind::TaskBranch,
            Self::RevisionTests => EvidenceKind::RevisionTests,
            Self::IndependentReview => EvidenceKind::IndependentReview,
            Self::FindingsResolved => EvidenceKind::FindingsResolved,
            Self::HostedCi { .. } => EvidenceKind::HostedCi,
            Self::HumanApproval => EvidenceKind::HumanApproval,
            Self::Merged { .. } => EvidenceKind::Merged,
            Self::PostMergeCheck => EvidenceKind::PostMergeCheck,
            Self::WorkflowReceipt { .. } => EvidenceKind::WorkflowReceipt,
        }
    }

    /// The parameter this spec reads, if any.
    fn param_ref(&self) -> Option<&str> {
        match self {
            Self::HostedCi { label_param, .. } => label_param.as_deref(),
            Self::Merged { method_param, .. } => method_param.as_deref(),
            _ => None,
        }
    }

    /// The label or method the evidence must carry: a literal, else the parameter's string
    /// value; `null` and `any` impose nothing.
    pub fn required_value(&self, params: &Params) -> Option<String> {
        let param = |name: &Option<String>| {
            name.as_ref()
                .and_then(|n| params.get(n))
                .and_then(Value::as_str)
                .filter(|v| *v != "any")
                .map(str::to_owned)
        };
        match self {
            Self::HostedCi { label, label_param } => label.clone().or_else(|| param(label_param)),
            Self::Merged {
                method,
                method_param,
            } => method.clone().or_else(|| param(method_param)),
            _ => None,
        }
    }

    fn accepts(&self, detail: Option<&Detail>, params: &Params) -> bool {
        let got = match self {
            Self::HostedCi { .. } => detail.and_then(|d| d.label.as_ref()),
            Self::Merged { .. } => detail.and_then(|d| d.method.as_ref()),
            _ => return true,
        };
        self.required_value(params).is_none_or(|w| got == Some(&w))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GateDefinition {
    pub id: String,
    /// One plain-English line saying what happens at this gate.
    pub plain: String,
    pub evidence: Vec<EvidenceSpec>,
    pub by: Role,
    pub min_assurance: Assurance,
    pub enforce: Vec<Enforce>,
}

/// When an agent should follow the skill.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Applicability {
    pub triggers: Vec<String>,
    #[serde(default)]
    pub prerequisites: Vec<String>,
    #[serde(default)]
    pub not_for: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ParameterType {
    String,
    Bool,
    Integer,
}

impl ParameterType {
    fn accepts(self, value: &Value) -> bool {
        value.is_null()
            || match self {
                Self::String => value.is_string(),
                Self::Bool => value.is_boolean(),
                Self::Integer => value.is_i64() || value.is_u64(),
            }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ParameterDefinition {
    pub name: String,
    pub description: String,
    #[serde(rename = "type")]
    pub kind: ParameterType,
    pub default: Value,
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<Value>>,
}

impl ParameterDefinition {
    fn check(&self, value: &Value) -> bool {
        self.kind.accepts(value)
            && self
                .allowed
                .as_ref()
                .is_none_or(|a| value.is_null() || a.contains(value))
    }
}

/// Template manifest version 2.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupportedManifest {
    pub version: u32,
    pub name: String,
    pub workflow_version: u32,
    pub summary: String,
    pub applicability: Applicability,
    #[serde(default)]
    pub parameters: Vec<ParameterDefinition>,
    pub skill: SkillReference,
    pub steps: Vec<TemplateStepDefinition>,
    pub subjects: Vec<Subject>,
    pub roles: Vec<Role>,
    pub gates: Vec<GateDefinition>,
}

fn invalid(message: &str) -> Error {
    Error::Invalid(message.into())
}

impl SupportedManifest {
    /// Parse and validate exact manifest bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit(
                "supported skill manifest exceeds 256 KiB".into(),
            ));
        }
        let manifest: Self = serde_json::from_slice(bytes)?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        if self.version != 2 || self.workflow_version == 0 {
            return Err(invalid(
                "supported skill manifest requires version 2 and a positive workflow_version",
            ));
        }
        super::compiler::validate_identifier("skill name", &self.name)?;
        if self.summary.is_empty() || self.summary.len() > MAX_MANIFEST_SUMMARY {
            return Err(Error::Limit(
                "manifest summary requires 1 to 200 bytes".into(),
            ));
        }
        let a = &self.applicability;
        let bounded = |l: &[String], min: usize| {
            (min..=8).contains(&l.len()) && l.iter().all(|s| !s.is_empty() && s.len() <= 200)
        };
        if !bounded(&a.triggers, 1) || !bounded(&a.prerequisites, 0) || !bounded(&a.not_for, 0) {
            return Err(Error::Limit(
                "applicability needs 1 to 8 triggers and at most 8 prerequisites and not_for entries, each up to 200 bytes".into(),
            ));
        }
        if self.parameters.len() > 16 {
            return Err(Error::Limit("manifest has more than 16 parameters".into()));
        }
        let mut names = BTreeSet::new();
        for p in &self.parameters {
            super::compiler::validate_identifier("parameter name", &p.name)?;
            if !names.insert(p.name.as_str()) || p.description.len() > 200 || !p.check(&p.default) {
                return Err(Error::Invalid(format!("parameter {} is invalid", p.name)));
            }
        }
        if self.steps.len() > MAX_STEPS {
            return Err(Error::Limit("manifest has too many steps".into()));
        }
        for step in &self.steps {
            super::compiler::validate_identifier("step id", &step.id)?;
        }
        if self.subjects.is_empty() || self.roles.is_empty() {
            return Err(invalid("manifest must declare subjects and roles"));
        }
        if self.gates.is_empty() || self.gates.len() > MAX_GATES {
            return Err(Error::Limit("manifest requires 1 to 16 gates".into()));
        }
        let mut seen = BTreeSet::new();
        for gate in &self.gates {
            super::compiler::validate_identifier("gate id", &gate.id)?;
            if !seen.insert(gate.id.as_str()) {
                return Err(Error::Invalid(format!("duplicate gate id {}", gate.id)));
            }
            if gate.plain.is_empty() || gate.plain.len() > MAX_PLAIN {
                return Err(Error::Limit(
                    "a gate's plain text requires 1 to 200 bytes".into(),
                ));
            }
            if gate.evidence.is_empty() || gate.evidence.len() > MAX_EVIDENCE_PER_GATE {
                return Err(Error::Limit(
                    "a gate requires 1 to 8 evidence entries".into(),
                ));
            }
            for r in gate.evidence.iter().filter_map(EvidenceSpec::param_ref) {
                let string_param = self
                    .parameters
                    .iter()
                    .any(|p| p.name == r && p.kind == ParameterType::String);
                if !string_param {
                    return Err(Error::Invalid(format!(
                        "gate {} references unknown string parameter {r}",
                        gate.id
                    )));
                }
            }
            if !self.roles.contains(&gate.by) {
                return Err(Error::Invalid(format!(
                    "gate {} names an undeclared role",
                    gate.id
                )));
            }
        }
        Ok(())
    }

    /// Manifest defaults overlaid by `overrides`; undeclared names and bad values are refused.
    pub fn effective_params(&self, overrides: Option<&Params>) -> Result<Params> {
        let mut out: Params = self
            .parameters
            .iter()
            .map(|p| (p.name.clone(), p.default.clone()))
            .collect();
        for (name, value) in overrides.into_iter().flatten() {
            let ok = self
                .parameters
                .iter()
                .any(|p| &p.name == name && p.check(value));
            if !ok {
                return Err(Error::Invalid(format!(
                    "parameter {name} is not declared or has a bad value"
                )));
            }
            out.insert(name.clone(), value.clone());
        }
        Ok(out)
    }

    fn gate(&self, id: &str) -> Option<&GateDefinition> {
        self.gates.iter().find(|g| g.id == id)
    }
}

// ---- Embedded catalog -------------------------------------------------------------------

// Inside src/ so the Docker build context (which copies src/ only) contains them.
const PR_GATE_V1: &[u8] = include_bytes!("supported/pr_gate/v1/skill.json");
const PR_GATE_V1_PROCEDURE: &[u8] = include_bytes!("supported/pr_gate/v1/SKILL.md");

/// The pinned digest: sha256 over a domain-separated, length-prefixed encoding of the manifest
/// and the procedure, so changing either changes the pin.
fn bundle_digest(manifest: &[u8], procedure: &[u8]) -> String {
    let mut bytes = b"agentscm-supported-skill/v1\0".to_vec();
    for part in [manifest, procedure] {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part);
    }
    digest(&bytes)
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogEntry {
    pub name: String,
    pub workflow_version: u32,
    /// Bundle digest of `skill.json` and `SKILL.md`; what a lock pins.
    pub sha256: String,
    pub summary: String,
    pub applicability: Applicability,
    pub parameters: Vec<ParameterDefinition>,
    pub gates: Vec<GateDefinition>,
    /// Plain-English steps with default parameters.
    pub walkthrough: Vec<String>,
    pub first_party: bool,
    /// The agent-facing procedure (`SKILL.md`).
    pub procedure: String,
    #[serde(skip)]
    pub manifest: SupportedManifest,
}

/// Every skill embedded in this binary.
pub fn catalog() -> &'static [CatalogEntry] {
    static CATALOG: OnceLock<Vec<CatalogEntry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        [(PR_GATE_V1, PR_GATE_V1_PROCEDURE)]
            .into_iter()
            .map(|(bytes, procedure)| {
                let manifest = SupportedManifest::parse(bytes).expect("embedded manifest is valid");
                entry_of(manifest, bytes, procedure, true)
            })
            .collect()
    })
}

fn entry_of(
    manifest: SupportedManifest,
    bytes: &[u8],
    procedure: &[u8],
    first_party: bool,
) -> CatalogEntry {
    CatalogEntry {
        name: manifest.name.clone(),
        workflow_version: manifest.workflow_version,
        sha256: bundle_digest(bytes, procedure),
        summary: manifest.summary.clone(),
        applicability: manifest.applicability.clone(),
        parameters: manifest.parameters.clone(),
        gates: manifest.gates.clone(),
        walkthrough: walkthrough(&manifest, None),
        first_party,
        procedure: String::from_utf8_lossy(procedure).into_owned(),
        manifest,
    }
}

// ---- Repository skills ------------------------------------------------------------------

/// Most `repo_local` pins one lock may resolve.
pub const MAX_LOCAL_SKILLS: usize = 8;
/// Largest manifest or procedure file of a repository skill.
pub const MAX_LOCAL_FILE_BYTES: usize = 64 * 1024;

/// The bytes of one `repo_local` skill as read from the repository: the manifest at the pin's
/// source `path` and the procedure at the manifest's `skill.entrypoint`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocalBundle {
    pub path: String,
    pub manifest: String,
    pub procedure: String,
}

/// A repository skill whose bytes parsed: where its manifest lives and its catalog entry.
#[derive(Clone, Debug)]
pub struct LocalSkill {
    pub path: String,
    pub entry: CatalogEntry,
}

/// The repository path of the procedure a repository manifest names. A repository skill may
/// not name extra resources: only the manifest and the procedure are pinned by its sha256.
pub fn local_procedure_path(manifest: &[u8]) -> Result<String> {
    if manifest.len() > MAX_LOCAL_FILE_BYTES {
        return Err(Error::Limit(
            "a repository skill manifest exceeds 64 KiB".into(),
        ));
    }
    let parsed = SupportedManifest::parse(manifest)?;
    validate_path(&parsed.skill.entrypoint)?;
    if !parsed.skill.resources.is_empty() {
        return Err(invalid(
            "a repository skill may not name resources beyond its procedure",
        ));
    }
    Ok(parsed.skill.entrypoint)
}

impl LocalBundle {
    /// Validates the bundle and builds its entry; the sha256 is the same bundle digest a
    /// first-party pin uses.
    pub fn skill(&self) -> Result<LocalSkill> {
        validate_path(&self.path)?;
        if self.procedure.len() > MAX_LOCAL_FILE_BYTES {
            return Err(Error::Limit(
                "a repository skill procedure exceeds 64 KiB".into(),
            ));
        }
        local_procedure_path(self.manifest.as_bytes())?;
        let manifest = SupportedManifest::parse(self.manifest.as_bytes())?;
        Ok(LocalSkill {
            path: self.path.clone(),
            entry: entry_of(
                manifest,
                self.manifest.as_bytes(),
                self.procedure.as_bytes(),
                false,
            ),
        })
    }
}

/// The repository skills among `bundles` that validate; others are left out and their pins
/// resolve as `unknown_version`.
pub fn local_skills(bundles: &[LocalBundle]) -> Vec<LocalSkill> {
    bundles
        .iter()
        .take(MAX_LOCAL_SKILLS)
        .filter_map(|b| b.skill().ok())
        .collect()
}

/// An embedded or repository entry by its pinned digest.
pub fn entry_for<'a>(sha256: &str, local: &'a [LocalSkill]) -> Option<&'a CatalogEntry> {
    catalog_entry_by_sha256(sha256)
        .or_else(|| local.iter().map(|l| &l.entry).find(|e| e.sha256 == sha256))
}

pub fn catalog_entry(name: &str, workflow_version: u32) -> Option<&'static CatalogEntry> {
    catalog()
        .iter()
        .find(|e| e.name == name && e.workflow_version == workflow_version)
}

pub fn catalog_entry_by_sha256(sha256: &str) -> Option<&'static CatalogEntry> {
    catalog().iter().find(|e| e.sha256 == sha256)
}

// ---- Walkthrough ------------------------------------------------------------------------

fn evidence_words(spec: &EvidenceSpec, params: &Params) -> String {
    let text = |name: &Option<String>| {
        name.as_ref()
            .and_then(|n| params.get(n))
            .and_then(Value::as_str)
            .filter(|v| *v != "any")
            .map(str::to_owned)
    };
    match spec {
        EvidenceSpec::TaskBranch => "the task branch".into(),
        EvidenceSpec::RevisionTests => "test results for the current head".into(),
        EvidenceSpec::IndependentReview => "an independent review of the current head".into(),
        EvidenceSpec::FindingsResolved => {
            "every blocking finding fixed or dismissed with a reason".into()
        }
        EvidenceSpec::HostedCi { label, label_param } => {
            let mut s = String::from("green CI on the current head");
            if let Some(l) = label.clone().or_else(|| text(label_param)) {
                s += &format!(" after adding the {l} label");
            }
            s
        }
        EvidenceSpec::HumanApproval => "maintainer approval of the current head".into(),
        EvidenceSpec::Merged {
            method,
            method_param,
        } => match method.clone().or_else(|| text(method_param)) {
            Some(m) => format!("the merge ({m})"),
            None => "the merge".into(),
        },
        EvidenceSpec::PostMergeCheck => {
            "a regression pass on the default branch after the merge".into()
        }
        EvidenceSpec::WorkflowReceipt { .. } => "a native workflow receipt".into(),
    }
}

fn enforce_words(e: Enforce) -> &'static str {
    match e {
        Enforce::Stop => {
            "Blocks if the opt-in Stop hook is installed: the author's session cannot finish until this is recorded."
        }
        Enforce::ForgeStatus => {
            "Shown as the skill's commit status when the Hub operator turns it on; it blocks a merge only where the repository requires that check."
        }
        Enforce::Native => {
            "Planned: native approval and landing checks are not built for skill gates yet."
        }
        Enforce::Advise => "Warns only.",
        Enforce::Signal => {
            "Recorded only; the planned alert for a red default branch is not built yet."
        }
    }
}

/// One plain-English line per gate, in order, generated from the manifest alone. `params`
/// are the effective parameters; `None` means the manifest defaults.
pub fn walkthrough(manifest: &SupportedManifest, params: Option<&Params>) -> Vec<String> {
    let defaults = manifest.effective_params(None).unwrap_or_default();
    let params = params.unwrap_or(&defaults);
    manifest
        .gates
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let who = match g.by {
                Role::Author => "the author agent",
                Role::Reviewer => "a different session (not the author)",
                Role::Maintainer => "a maintainer (a person)",
            };
            let needs: Vec<String> = g
                .evidence
                .iter()
                .map(|s| evidence_words(s, params))
                .collect();
            let level = match g.min_assurance {
                Assurance::SelfReported => "self-reported or stronger",
                Assurance::Observed => "observed by the hub or stronger",
                Assurance::Receipt => "an AgentSCM receipt",
            };
            let enforce: Vec<&str> = g.enforce.iter().map(|e| enforce_words(*e)).collect();
            format!(
                "{}. {}: {} Done by {who}. Needs: {} ({level}). {}",
                i + 1,
                gate_title(&g.id),
                g.plain,
                needs.join("; "),
                enforce.join(" ")
            )
        })
        .collect()
}

/// `post_merge` becomes "Post merge"; a two-letter id such as `ci` is an acronym.
fn gate_title(id: &str) -> String {
    if id.len() <= 2 {
        return id.to_uppercase();
    }
    let spaced = id.replace('_', " ");
    let mut c = spaced.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

// ---- Lock file --------------------------------------------------------------------------

pub const LOCK_PATH: &str = "agentscm-skills.lock.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SkillPin {
    pub name: String,
    pub workflow_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub sha256: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Params>,
}

/// Where a skill comes from. Only `first_party` resolves in phase 2; the other kinds are
/// reserved and may carry extra fields.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    pub kind: String,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            kind: "first_party".into(),
            rest: Map::new(),
        }
    }
}

impl Source {
    fn first_party(&self) -> bool {
        self.kind == "first_party"
    }

    /// The manifest path of a `repo_local` source.
    pub fn repo_local_path(&self) -> Option<&str> {
        (self.kind == "repo_local")
            .then(|| self.rest.get("path")?.as_str())
            .flatten()
    }
}

impl SkillPin {
    /// A first-party pin of `entry` with optional parameter overrides.
    pub fn first_party(entry: &CatalogEntry, params: Option<Params>) -> Self {
        Self {
            name: entry.name.clone(),
            workflow_version: entry.workflow_version,
            path: None,
            sha256: entry.sha256.clone(),
            source: Source::default(),
            params: params.filter(|p| !p.is_empty()),
        }
    }

    /// A `repo_local` pin of `skill`, the manifest at its path in this repository.
    pub fn repo_local(skill: &LocalSkill, params: Option<Params>) -> Self {
        let mut rest = Map::new();
        rest.insert("path".into(), Value::String(skill.path.clone()));
        Self {
            source: Source {
                kind: "repo_local".into(),
                rest,
            },
            ..Self::first_party(&skill.entry, params)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SkillLock {
    pub version: u32,
    pub skills: Vec<SkillPin>,
}

impl SkillLock {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::Limit("skills lock file exceeds 256 KiB".into()));
        }
        let lock: Self = serde_json::from_slice(bytes)?;
        if lock.version != 1 {
            return Err(invalid("skills lock file requires version 1"));
        }
        if lock.skills.len() > MAX_PINS {
            return Err(Error::Limit(
                "skills lock file has more than 32 pins".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for pin in &lock.skills {
            super::compiler::validate_identifier("skill name", &pin.name)?;
            if let Some(path) = &pin.path {
                validate_path(path)?;
            }
            let reserved = ["first_party", "repo_local", "third_party", "private"];
            let repo_local_ok = pin.source.kind != "repo_local"
                || (pin.source.rest.len() == 1
                    && pin
                        .source
                        .repo_local_path()
                        .is_some_and(|p| validate_path(p).is_ok()));
            if !reserved.contains(&pin.source.kind.as_str())
                || (pin.source.first_party() && !pin.source.rest.is_empty())
                || !repo_local_ok
            {
                return Err(invalid(
                    "skills lock pin has an unknown or malformed source",
                ));
            }
            if pin.params.as_ref().is_some_and(|p| p.len() > 16) {
                return Err(Error::Limit("a pin has more than 16 params".into()));
            }
            crate::checks::validate_digest("skill sha256", &pin.sha256)?;
            if pin.workflow_version == 0 || !seen.insert(&pin.name) {
                return Err(invalid(
                    "skills lock pins need one positive version per skill",
                ));
            }
        }
        Ok(lock)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionStatus {
    Adopted,
    UnknownVersion,
    UnsupportedSource,
    InvalidParams,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinStatus {
    #[serde(flatten)]
    pub pin: SkillPin,
    pub status: AdoptionStatus,
}

/// Pins resolved against the embedded skills only; see [`resolve_with`].
pub fn resolve(lock: &SkillLock) -> Vec<PinStatus> {
    resolve_with(lock, &[])
}

/// A pin is adopted only when its sha256 matches a manifest of the same name and version, and
/// its params fit that manifest. A `first_party` pin matches an embedded manifest; a
/// `repo_local` pin matches the repository skill read from its own path in `local`, and is
/// unsupported when it takes a built-in skill's name. The sha256 is integrity, not trust: trust
/// is the review a change to the default branch gets. `third_party` and `private` are
/// unsupported.
pub fn resolve_with(lock: &SkillLock, local: &[LocalSkill]) -> Vec<PinStatus> {
    lock.skills
        .iter()
        .map(|pin| {
            let entry = match pin.source.repo_local_path() {
                Some(path) => local
                    .iter()
                    .find(|l| l.path == path && l.entry.sha256 == pin.sha256)
                    .map(|l| &l.entry),
                None => catalog_entry_by_sha256(&pin.sha256),
            }
            .filter(|e| e.name == pin.name && e.workflow_version == pin.workflow_version);
            // A repository skill may not take a built-in's name, so it can never post or be read as
            // that built-in (its `agentscm/skill/<name>` status a branch rule may require).
            let builtin = catalog()
                .iter()
                .any(|e| e.name.eq_ignore_ascii_case(&pin.name));
            let supported =
                pin.source.first_party() || (pin.source.kind == "repo_local" && !builtin);
            let status = match entry {
                _ if !supported => AdoptionStatus::UnsupportedSource,
                None => AdoptionStatus::UnknownVersion,
                Some(e) if e.manifest.effective_params(pin.params.as_ref()).is_err() => {
                    AdoptionStatus::InvalidParams
                }
                Some(_) => AdoptionStatus::Adopted,
            };
            PinStatus {
                pin: pin.clone(),
                status,
            }
        })
        .collect()
}

/// The "Supported skills" instruction section for init-repo; empty when nothing is pinned.
pub fn instruction_section(lock: &SkillLock) -> String {
    if lock.skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "### Supported skills\n\nThis repository pins these AgentSCM skills in `agentscm-skills.lock.json`:\n",
    );
    for pin in resolve(lock) {
        let p = &pin.pin;
        let entry = catalog_entry_by_sha256(&p.sha256)
            .filter(|e| e.name == p.name && e.workflow_version == p.workflow_version);
        match (pin.status, entry) {
            (AdoptionStatus::Adopted, Some(e)) => {
                let a = &e.manifest.applicability;
                out += &format!(
                    "\n- {} v{} (adopted): {}\n  Follow when: {}.\n",
                    p.name,
                    p.workflow_version,
                    e.summary,
                    a.triggers.join("; ")
                );
                if !a.not_for.is_empty() {
                    out += &format!("  Not for: {}.\n", a.not_for.join("; "));
                }
                out += &format!(
                    "  Procedure: run `agentscm skill show {}` (MCP `agentscm_skill_list`).\n",
                    p.name
                );
            }
            // The checkout's bytes are not read here; the Hub checks them against the pin.
            (_, _) if p.source.repo_local_path().is_some() => {
                out += &format!(
                    "\n- {} v{} (repository skill at `{}`): Procedure: run `agentscm skill show {}` (MCP `agentscm_skill_list`).\n",
                    p.name,
                    p.workflow_version,
                    p.source.repo_local_path().unwrap_or_default(),
                    p.name
                );
            }
            (status, _) => {
                let why = match status {
                    AdoptionStatus::UnsupportedSource => "unsupported source",
                    AdoptionStatus::InvalidParams => "invalid params",
                    _ => "unknown version",
                };
                out += &format!(
                    "\n- {} v{} ({why}): not enforced; update the pin.\n",
                    p.name, p.workflow_version
                );
            }
        }
    }
    out += "\nCheck where you are with `agentscm skill status` (MCP `agentscm_skill_status`) and record each gate with `agentscm skill evidence` (MCP `agentscm_skill_evidence`). Evidence recorded this way is self-reported and labelled so.";
    out
}

/// The lock file as written to disk: pretty JSON with a trailing newline.
pub fn write_lock(lock: &SkillLock) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(lock)?;
    bytes.push(b'\n');
    // Refuse to write what parse would refuse to read.
    SkillLock::parse(&bytes)?;
    Ok(bytes)
}

/// Add `pin`, replacing any existing pin of the same skill name in place.
pub fn upsert_pin(lock: &mut SkillLock, pin: SkillPin) {
    match lock.skills.iter_mut().find(|p| p.name == pin.name) {
        Some(existing) => *existing = pin,
        None => lock.skills.push(pin),
    }
}

/// Remove the pin named `name`; whether there was one.
pub fn remove_pin(lock: &mut SkillLock, name: &str) -> bool {
    let before = lock.skills.len();
    lock.skills.retain(|p| p.name != name);
    lock.skills.len() != before
}

// ---- Evidence and run model -------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub id: String,
    pub blocking: bool,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dismissal {
    pub id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Detail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed: Vec<Dismissal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}

/// What an agent records.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Evidence {
    /// The skill name; the hub resolves it, the pure rules ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    pub gate: String,
    pub kind: EvidenceKind,
    pub head_sha: String,
    pub assurance: Assurance,
    pub summary: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub pull_request: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Detail>,
}

impl Evidence {
    fn validate(&self) -> Result<()> {
        let text = |what: &str, s: &str, max: usize| {
            if s.len() > max {
                Err(Error::Limit(format!("{what} exceeds {max} bytes")))
            } else {
                Ok(())
            }
        };
        if self.head_sha.len() != 40
            || !self
                .head_sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid("head_sha must be 40 lowercase hex characters"));
        }
        text("summary", &self.summary, MAX_SUMMARY)?;
        text("url", self.url.as_deref().unwrap_or(""), MAX_URL)?;
        text("branch", self.branch.as_deref().unwrap_or(""), 255)?;
        if let Some(d) = &self.detail {
            for s in [&d.command, &d.label, &d.method].into_iter().flatten() {
                text("detail text", s, MAX_SUMMARY)?;
            }
            if d.findings.len() > MAX_LIST
                || d.resolved.len() > MAX_LIST
                || d.dismissed.len() > MAX_LIST
            {
                return Err(Error::Limit(
                    "detail lists are limited to 64 entries".into(),
                ));
            }
            for f in &d.findings {
                text("finding id", &f.id, 128)?;
                text("finding summary", &f.summary, MAX_SUMMARY)?;
            }
            for id in &d.resolved {
                text("finding id", id, 128)?;
            }
            for x in &d.dismissed {
                text("finding id", &x.id, 128)?;
                text("dismissal reason", &x.reason, MAX_SUMMARY)?;
            }
        }
        Ok(())
    }
}

/// Evidence as the hub stores it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredEvidence {
    pub id: String,
    /// The recording token's id; kept for the independence check, never serialized.
    #[serde(skip)]
    pub token_id: String,
    pub session: String,
    pub agent: String,
    pub recorded_at: u64,
    #[serde(flatten)]
    pub evidence: Evidence,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Open,
    Completed,
    Abandoned,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Done,
    Current,
    NotReached,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GateView {
    pub id: String,
    pub state: GateState,
    pub by: Role,
    pub enforce: Vec<Enforce>,
    pub min_assurance: Assurance,
    pub assurance: Option<Assurance>,
    pub evidence: Vec<StoredEvidence>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunSkill {
    pub name: String,
    pub workflow_version: u32,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunView {
    pub run_id: String,
    pub repo: String,
    pub branch: String,
    pub pull_request: Option<u64>,
    pub head_sha: String,
    pub state: RunState,
    pub skill: RunSkill,
    pub params: Params,
    pub current_gate: Option<String>,
    pub next_action: String,
    pub blocks_finish: bool,
    pub gates: Vec<GateView>,
    pub stale_evidence: Vec<StoredEvidence>,
    pub updated_at: u64,
    /// Set once the hub observed the merge: what the gates before it showed at that moment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_check: Option<MergeCheck>,
}

/// The gate-skip signal of one observed merge, judged only from evidence recorded before it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeCheck {
    /// The pull request head the forge merged.
    pub merged_head: String,
    /// The run head the evidence before the merge pointed at.
    pub run_head: String,
    /// Gates before the merge gate that were not done.
    pub skipped: Vec<String>,
    /// Gates before the merge gate that accept a forge-observable kind (CI, approval) but had no
    /// observed evidence on the merged head: the observed fact is absent.
    pub unobserved: Vec<String>,
}

impl MergeCheck {
    /// Whether the merge went past a gate: one not done, or evidence for another head. A gate
    /// done only on a report, with its forge fact unread, is `unobserved`, counted apart.
    pub fn skipped_any(&self) -> bool {
        !self.skipped.is_empty() || self.merged_head != self.run_head
    }
}

/// What the hub knows about a run apart from its evidence.
#[derive(Clone, Debug)]
pub struct RunIdentity {
    pub run_id: String,
    pub repo: String,
    pub branch: String,
    pub pull_request: Option<u64>,
    pub skill_sha256: String,
    /// Effective parameters (see `SupportedManifest::effective_params`).
    pub params: Params,
    pub updated_at: u64,
}

// ---- Evaluation -------------------------------------------------------------------------

fn author_head_kind(gate: &GateDefinition) -> Option<EvidenceKind> {
    (gate.by == Role::Author)
        .then(|| {
            gate.evidence
                .iter()
                .map(EvidenceSpec::kind)
                .find(|k| k.head_bound())
        })
        .flatten()
}

fn prior_author_head_gate<'a>(
    manifest: &'a SupportedManifest,
    gate: &GateDefinition,
) -> Option<&'a GateDefinition> {
    manifest
        .gates
        .iter()
        .take_while(|g| g.id != gate.id)
        .find(|g| author_head_kind(g).is_some())
}

/// Author head-bound gates always advance the head; an `independent_review` also advances it when
/// the skill has no earlier head-bound author gate (such as `ponytail-review`).
fn can_advance_head(
    manifest: &SupportedManifest,
    gate: &GateDefinition,
    kind: EvidenceKind,
) -> bool {
    kind.head_bound()
        && (gate.by == Role::Author
            || (kind == EvidenceKind::IndependentReview
                && prior_author_head_gate(manifest, gate).is_none()))
}

fn fix_gate(manifest: &SupportedManifest) -> Option<&GateDefinition> {
    manifest.gates.iter().find(|g| {
        g.evidence
            .iter()
            .any(|s| s.kind() == EvidenceKind::FindingsResolved)
    })
}

fn has_open_blocking_findings(
    manifest: &SupportedManifest,
    existing: &[StoredEvidence],
    head: &str,
) -> bool {
    fix_gate(manifest).is_some()
        && counted_review(existing, head)
            .is_some_and(|at| !unaddressed(existing, at, head).is_empty())
}

/// Actionable `stale_head` refusal for a non-author gate on an unseen commit.
fn stale_head_message(
    manifest: &SupportedManifest,
    gate: &GateDefinition,
    head: &str,
    new_head: &str,
    open_blocking: bool,
) -> String {
    if open_blocking && let Some(fix) = fix_gate(manifest) {
        return format!(
            "the run head is {head}, not {new_head}; {head} still has unresolved blocking findings: the author must record {} (gate {}) on {head} (or on {new_head} to move the run head) first",
            EvidenceKind::FindingsResolved.as_str(),
            fix.id,
        );
    }
    let author_step = prior_author_head_gate(manifest, gate)
        .or_else(|| {
            manifest
                .gates
                .iter()
                .find(|g| author_head_kind(g).is_some())
        })
        .and_then(|g| author_head_kind(g).map(|k| (g.id.as_str(), k.as_str())));
    if let Some((gate_id, kind)) = author_step {
        return format!(
            "the run head is {head}, not {new_head}; the author must record {kind} (gate {gate_id}) on {new_head} first"
        );
    }
    format!("the run head is {head}, not {new_head}")
}

/// The head is set by the latest head-bound evidence whose gate may advance the head, else the
/// latest head-bound evidence, else the latest evidence.
fn head_of(manifest: &SupportedManifest, evidence: &[StoredEvidence]) -> String {
    let advances = |e: &&StoredEvidence| {
        manifest
            .gate(&e.evidence.gate)
            .is_some_and(|g| can_advance_head(manifest, g, e.evidence.kind))
    };
    evidence
        .iter()
        .rev()
        .find(advances)
        .or_else(|| evidence.iter().rev().find(|e| e.evidence.kind.head_bound()))
        .or(evidence.last())
        .map_or_else(String::new, |e| e.evidence.head_sha.clone())
}

fn current(e: &StoredEvidence, head: &str) -> bool {
    !e.evidence.kind.head_bound() || e.evidence.head_sha == head
}

/// Blocking finding ids of `evidence[at]` not resolved or dismissed by later current evidence.
fn unaddressed(evidence: &[StoredEvidence], at: usize, head: &str) -> Vec<String> {
    let mut closed = BTreeSet::new();
    for e in evidence[at + 1..]
        .iter()
        .filter(|e| e.evidence.kind == EvidenceKind::FindingsResolved && current(e, head))
    {
        if let Some(d) = &e.evidence.detail {
            closed.extend(d.resolved.iter().map(String::as_str));
            closed.extend(
                d.dismissed
                    .iter()
                    .filter(|x| !x.reason.trim().is_empty())
                    .map(|x| x.id.as_str()),
            );
        }
    }
    evidence[at]
        .evidence
        .detail
        .iter()
        .flat_map(|d| &d.findings)
        .filter(|f| f.blocking && !closed.contains(f.id.as_str()))
        .map(|f| f.id.clone())
        .collect()
}

/// The review that counts: the latest on the current head. A push after a review needs a new
/// review, so code added while fixing findings is reviewed too.
fn counted_review(evidence: &[StoredEvidence], head: &str) -> Option<usize> {
    evidence
        .iter()
        .enumerate()
        .filter(|(_, e)| e.evidence.kind == EvidenceKind::IndependentReview)
        .rfind(|(_, e)| e.evidence.head_sha == head)
        .map(|(i, _)| i)
}

/// Whether `gate` is satisfied, and the weakest assurance of the evidence that satisfied it.
fn satisfied(
    gate: &GateDefinition,
    evidence: &[StoredEvidence],
    head: &str,
    params: &Params,
) -> (bool, Option<Assurance>) {
    let mut weakest: Option<Assurance> = None;
    let mut note = |a: Assurance| weakest = Some(weakest.map_or(a, |w| w.min(a)));
    for spec in &gate.evidence {
        match spec.kind() {
            EvidenceKind::IndependentReview => {
                match counted_review(evidence, head).map(|i| &evidence[i]) {
                    Some(e) if e.evidence.assurance >= gate.min_assurance => {
                        note(e.evidence.assurance)
                    }
                    _ => return (false, None),
                }
            }
            EvidenceKind::FindingsResolved => {
                let Some(at) = counted_review(evidence, head) else {
                    return (false, None);
                };
                let mut used = vec![&evidence[at]];
                if !unaddressed(evidence, at, head).is_empty() {
                    return (false, None);
                }
                used.extend(evidence[at + 1..].iter().filter(|e| {
                    e.evidence.kind == EvidenceKind::FindingsResolved && current(e, head)
                }));
                for e in used {
                    note(e.evidence.assurance);
                }
            }
            kind => {
                let hit = evidence.iter().rev().find(|e| {
                    e.evidence.gate == gate.id
                        && e.evidence.kind == kind
                        && current(e, head)
                        && e.evidence.assurance >= gate.min_assurance
                        && spec.accepts(e.evidence.detail.as_ref(), params)
                });
                match hit {
                    Some(e) => note(e.evidence.assurance),
                    None => return (false, None),
                }
            }
        }
    }
    (true, weakest)
}

fn next_action(manifest: &SupportedManifest, gate: &str, head: &str, params: &Params) -> String {
    let text = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_str)
            .filter(|v| *v != "any")
    };
    let short: String = head.chars().take(7).collect();
    let short = if short.is_empty() {
        "the branch".into()
    } else {
        short
    };
    match gate {
        "branch" => "Create a task branch and record the branch gate.".into(),
        "tests" => format!("Run the tests on {short} and record the result."),
        "review" => format!("Needs an independent review of {short} by another session."),
        "fix" => "Fix the blocking review findings, then record them resolved or dismissed with a reason.".into(),
        "ci" => match text("ci_label") {
            Some(label) => format!("Add the {label} label and wait for green CI on {short}."),
            None => format!("Wait for green CI on {short}."),
        },
        "approval" => "Waiting for maintainer approval.".into(),
        "merge" => {
            let mut s = match text("merge_method") {
                Some(m) => format!("Waiting for a maintainer to merge ({m})."),
                None => "Waiting for a maintainer to merge.".into(),
            };
            if params.get("retarget_stacked").and_then(Value::as_bool) == Some(true) {
                s += " Retarget dependent pull requests afterwards.";
            }
            s
        }
        "post_merge" => "Run the post-merge regression pass on the default branch and record it.".into(),
        other => manifest.gate(other).map_or_else(
            || format!("Record evidence for gate {other}."),
            |g| g.plain.clone(),
        ),
    }
}

/// Render a run from its evidence in recorded order. Pure.
pub fn evaluate(
    manifest: &SupportedManifest,
    identity: &RunIdentity,
    evidence: &[StoredEvidence],
) -> RunView {
    let head = head_of(manifest, evidence);
    let mut gates = Vec::new();
    let mut open_gate: Option<&GateDefinition> = None;
    for gate in &manifest.gates {
        let (ok, assurance) = satisfied(gate, evidence, &head, &identity.params);
        let state = if open_gate.is_some() {
            GateState::NotReached
        } else if ok {
            GateState::Done
        } else {
            open_gate = Some(gate);
            GateState::Current
        };
        gates.push(GateView {
            id: gate.id.clone(),
            state,
            by: gate.by,
            enforce: gate.enforce.clone(),
            min_assurance: gate.min_assurance,
            assurance: (state == GateState::Done).then_some(assurance).flatten(),
            evidence: evidence
                .iter()
                .filter(|e| e.evidence.gate == gate.id && current(e, &head))
                .cloned()
                .collect(),
        });
    }
    let (state, next, blocks) = match open_gate {
        Some(g) => (
            RunState::Open,
            next_action(manifest, &g.id, &head, &identity.params),
            g.enforce.contains(&Enforce::Stop),
        ),
        None => (RunState::Completed, "All gates are complete.".into(), false),
    };
    RunView {
        run_id: identity.run_id.clone(),
        repo: identity.repo.clone(),
        branch: identity.branch.clone(),
        pull_request: identity
            .pull_request
            .or_else(|| evidence.iter().rev().find_map(|e| e.evidence.pull_request)),
        head_sha: head.clone(),
        state,
        skill: RunSkill {
            name: manifest.name.clone(),
            workflow_version: manifest.workflow_version,
            sha256: identity.skill_sha256.clone(),
        },
        params: identity.params.clone(),
        current_gate: open_gate.map(|g| g.id.clone()),
        next_action: next,
        blocks_finish: blocks,
        gates,
        stale_evidence: evidence
            .iter()
            .filter(|e| !current(e, &head))
            .cloned()
            .collect(),
        updated_at: evidence
            .iter()
            .map(|e| e.recorded_at)
            .max()
            .unwrap_or(identity.updated_at),
        merge_check: merge_check(manifest, identity, evidence),
    }
}

/// Index of the first gate that accepts `merged` evidence; gates before it are pre-merge.
pub fn merge_gate_index(manifest: &SupportedManifest) -> Option<usize> {
    manifest
        .gates
        .iter()
        .position(|g| g.evidence.iter().any(|s| s.kind() == EvidenceKind::Merged))
}

/// Whether `gate` has observed evidence on `head` that its own rule accepts: green CI without
/// a required label does not count, whatever a report says about the label.
pub fn observed_on(
    gate: &GateDefinition,
    evidence: &[StoredEvidence],
    head: &str,
    params: &Params,
) -> bool {
    evidence.iter().any(|e| {
        e.evidence.gate == gate.id
            && e.evidence.assurance == Assurance::Observed
            && e.evidence.head_sha == head
            && gate.evidence.iter().any(|s| {
                s.kind() == e.evidence.kind && s.accepts(e.evidence.detail.as_ref(), params)
            })
    })
}

/// Kinds the hub records from the forge itself.
pub fn forge_observable(kind: EvidenceKind) -> bool {
    matches!(
        kind,
        EvidenceKind::HostedCi | EvidenceKind::HumanApproval | EvidenceKind::Merged
    )
}

fn merge_check(
    manifest: &SupportedManifest,
    identity: &RunIdentity,
    evidence: &[StoredEvidence],
) -> Option<MergeCheck> {
    // The latest merge: a branch name reused after a merge is judged by its newest pull request.
    let at = evidence.iter().rposition(|e| {
        e.evidence.kind == EvidenceKind::Merged && e.evidence.assurance == Assurance::Observed
    })?;
    let merged_head = evidence[at].evidence.head_sha.clone();
    let before = &evidence[..at];
    let cut = merge_gate_index(manifest).unwrap_or(manifest.gates.len());
    let run_head = head_of(manifest, before);
    let mut skipped = Vec::new();
    let mut unobserved = Vec::new();
    for gate in &manifest.gates[..cut] {
        if !satisfied(gate, before, &run_head, &identity.params).0 {
            skipped.push(gate.id.clone());
        }
        let observable = gate.evidence.iter().any(|s| forge_observable(s.kind()));
        if observable && !observed_on(gate, before, &merged_head, &identity.params) {
            unobserved.push(gate.id.clone());
        }
    }
    Some(MergeCheck {
        merged_head,
        run_head,
        skipped,
        unobserved,
    })
}

/// Whether `agentscm skill stop` blocks at the run's current gate, before the local-HEAD check:
/// only Stop-enforced gates the agent can act on block; ci, approval, merge and post_merge wait.
pub fn stop_blocks(view: &RunView) -> bool {
    view.blocks_finish
        && view
            .current_gate
            .as_deref()
            .is_some_and(|gate| !matches!(gate, "ci" | "approval" | "merge" | "post_merge"))
}

// ---- Admission --------------------------------------------------------------------------

/// Why evidence is refused. `code` is one of `unknown_gate`, `stale_head`, `not_independent`
/// or `invalid` (bounds and assurance).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

fn refuse(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

/// Who records: the authenticated token and the hub's canonical session name.
pub struct Who<'a> {
    pub token: &'a str,
    pub session: &'a str,
}

/// Whether the hub may record forge-observed `new`: it is `observed`, within bounds, of a kind
/// the hub observes, accepted by its gate, and new for that gate, kind, head and detail (so CI
/// that went green before a required label was added is recorded again with the label). The head rules
/// of [`admit`] do not apply: the forge's pull request head is the fact. Pure.
pub fn admit_observed(
    manifest: &SupportedManifest,
    existing: &[StoredEvidence],
    new: &Evidence,
) -> bool {
    new.assurance == Assurance::Observed
        && forge_observable(new.kind)
        && new.validate().is_ok()
        && manifest
            .gate(&new.gate)
            .is_some_and(|g| g.evidence.iter().any(|s| s.kind() == new.kind))
        && !existing.iter().any(|e| {
            e.evidence.assurance == Assurance::Observed
                && e.evidence.gate == new.gate
                && e.evidence.kind == new.kind
                && e.evidence.head_sha == new.head_sha
                && e.evidence.detail == new.detail
        })
}

/// Whether `who` may record `new` given the run's `existing` evidence. Pure.
pub fn admit(
    manifest: &SupportedManifest,
    existing: &[StoredEvidence],
    new: &Evidence,
    who: &Who<'_>,
) -> std::result::Result<(), Refusal> {
    new.validate()
        .map_err(|e| refuse("invalid", e.to_string()))?;
    if new.assurance != Assurance::SelfReported {
        return Err(refuse(
            "invalid",
            "agents may only record self_reported evidence",
        ));
    }
    let gate = manifest
        .gate(&new.gate)
        .filter(|g| g.evidence.iter().any(|s| s.kind() == new.kind))
        .ok_or_else(|| {
            refuse(
                "unknown_gate",
                format!("gate {} does not accept {:?}", new.gate, new.kind),
            )
        })?;
    if new.kind.head_bound() && !existing.is_empty() {
        let head = head_of(manifest, existing);
        if head != new.head_sha {
            let seen = existing
                .iter()
                .any(|e| e.evidence.kind.head_bound() && e.evidence.head_sha == new.head_sha);
            if seen {
                // The head only moves to a commit the run has not seen.
                return Err(refuse(
                    "stale_head",
                    format!("head {} is older than the run head {head}", new.head_sha),
                ));
            }
            let can_advance = can_advance_head(manifest, gate, new.kind);
            let open_blocking = can_advance
                && gate.by != Role::Author
                && has_open_blocking_findings(manifest, existing, &head);
            if !can_advance || open_blocking {
                return Err(refuse(
                    "stale_head",
                    stale_head_message(manifest, gate, &head, &new.head_sha, open_blocking),
                ));
            }
        }
    }
    if new.kind == EvidenceKind::IndependentReview {
        let author = existing.iter().any(|e| {
            e.token_id == who.token
                && e.session == who.session
                && manifest
                    .gate(&e.evidence.gate)
                    .is_some_and(|g| g.by == Role::Author)
        });
        if author {
            return Err(refuse(
                "not_independent",
                "an author recorded with this same agent token and session; the hub cannot tell two sessions apart beyond that",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const A: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    const B: &str = "b1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

    fn manifest() -> SupportedManifest {
        catalog_entry("pr-gate", 1).unwrap().manifest.clone()
    }

    fn ident() -> RunIdentity {
        RunIdentity {
            run_id: "r1".into(),
            repo: "acme/widgets".into(),
            branch: "feat/x".into(),
            pull_request: None,
            skill_sha256: "0".repeat(64),
            params: manifest().effective_params(None).unwrap(),
            updated_at: 1,
        }
    }

    fn ev(
        gate: &str,
        kind: EvidenceKind,
        head: &str,
        session: &str,
        detail: Option<Detail>,
    ) -> StoredEvidence {
        StoredEvidence {
            id: "e".into(),
            token_id: "t1".into(),
            session: session.into(),
            agent: "claude".into(),
            recorded_at: 10,
            evidence: Evidence {
                skill: None,
                gate: gate.into(),
                kind,
                head_sha: head.into(),
                assurance: Assurance::SelfReported,
                summary: "s".into(),
                url: None,
                branch: Some("feat/x".into()),
                pull_request: None,
                detail,
            },
        }
    }

    fn review(head: &str, findings: &[(&str, bool)]) -> StoredEvidence {
        ev(
            "review",
            EvidenceKind::IndependentReview,
            head,
            "rev",
            Some(Detail {
                findings: findings
                    .iter()
                    .map(|(id, b)| Finding {
                        id: (*id).into(),
                        blocking: *b,
                        summary: "x".into(),
                    })
                    .collect(),
                ..Detail::default()
            }),
        )
    }

    fn tests(head: &str) -> StoredEvidence {
        ev("tests", EvidenceKind::RevisionTests, head, "auth", None)
    }

    fn branch() -> StoredEvidence {
        ev("branch", EvidenceKind::TaskBranch, A, "auth", None)
    }

    fn run(list: &[StoredEvidence]) -> RunView {
        evaluate(&manifest(), &ident(), list)
    }

    #[test]
    fn embedded_manifest_parses_and_catalog_is_listed() {
        let c = catalog();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].name, "pr-gate");
        assert_eq!(c[0].gates.len(), 8);
        assert_eq!(c[0].sha256.len(), 64);
        assert!(!c[0].summary.is_empty());
    }

    #[test]
    fn the_pin_covers_the_procedure_as_well_as_the_manifest() {
        let c = &catalog()[0];
        assert_eq!(c.sha256, bundle_digest(PR_GATE_V1, PR_GATE_V1_PROCEDURE));
        assert_ne!(c.sha256, bundle_digest(PR_GATE_V1, b"changed"));
        // Moving a byte between the two parts changes the digest.
        assert_ne!(bundle_digest(b"ab", b"c"), bundle_digest(b"a", b"bc"));
        assert!(c.procedure.starts_with("---\nname: pr-gate"));
        assert!(c.procedure.contains("same agent token and session"));
    }

    #[test]
    fn parse_refusals() {
        let good = String::from_utf8(PR_GATE_V1.to_vec()).unwrap();
        let bad = |s: String| SupportedManifest::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            bad(good.replacen("\"version\": 2", "\"version\": 1", 1)),
            Error::Invalid(_)
        ));
        assert!(matches!(
            bad(good.replacen("\"steps\"", "\"extra\": 1, \"steps\"", 1)),
            Error::Json(_)
        ));
        assert!(matches!(
            bad(good.replacen("\"id\": \"tests\"", "\"id\": \"branch\"", 1)),
            Error::Invalid(_)
        ));
        let mut undeclared: Value = serde_json::from_str(&good).unwrap();
        undeclared["roles"] = serde_json::json!(["author"]);
        assert!(matches!(bad(undeclared.to_string()), Error::Invalid(_)));
        let big = format!("{good}{}", " ".repeat(MAX_BYTES));
        assert!(matches!(bad(big), Error::Limit(_)));
    }

    #[test]
    fn gate_plain_is_required_and_bounded() {
        let good = String::from_utf8(PR_GATE_V1.to_vec()).unwrap();
        let first = "The author works on a branch made for this task, never on the default branch.";
        assert!(good.contains(first));
        let bad = |s: String| SupportedManifest::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(bad(good.replacen(first, "", 1)), Error::Limit(_)));
        assert!(matches!(
            bad(good.replacen(first, &"x".repeat(201), 1)),
            Error::Limit(_)
        ));
        assert!(matches!(
            bad(good.replacen(&format!("\"plain\": \"{first}\","), "", 1)),
            Error::Json(_)
        ));
    }

    #[test]
    fn walkthrough_has_a_line_per_gate_with_honest_enforcement() {
        let m = manifest();
        let w = walkthrough(&m, None);
        assert_eq!(w.len(), m.gates.len());
        assert!(w[1].starts_with("2. Tests: The author runs the tests on the exact head commit. Done by the author agent."));
        assert!(w[1].contains("Blocks if the opt-in Stop hook is installed"));
        assert!(
            enforce_words(Enforce::Native)
                .starts_with("Planned: native approval and landing checks are not built")
        );
        assert!(w[2].contains("a different session (not the author)"));
        assert!(w[4].starts_with("5. CI: "));
        assert!(w[4].contains("when the Hub operator turns it on"));
        assert!(w[5].contains("a maintainer (a person)"));
        assert!(w[7].contains(
            "Recorded only; the planned alert for a red default branch is not built yet."
        ));
        assert!(!w[4].contains("label"));
        let mut p = m.effective_params(None).unwrap();
        p.insert("ci_label".into(), "ci-extended".into());
        p.insert("merge_method".into(), "squash".into());
        let w = walkthrough(&m, Some(&p));
        assert!(w[4].contains("green CI on the current head after adding the ci-extended label"));
        assert!(w[6].contains("the merge (squash)"));
    }

    #[test]
    fn lock_resolves_adopted_and_unknown_version() {
        let sha = catalog()[0].sha256.clone();
        let lock = |sha: &str, v: u32| {
            format!(
                r#"{{"version":1,"skills":[{{"name":"pr-gate","workflow_version":{v},"path":"src/skill_workflow/supported/pr_gate/v1/skill.json","sha256":"{sha}"}}]}}"#
            )
        };
        let with = |extra: &str| lock(&sha, 1).replace("}]}", &format!(",{extra}}}]}}"));
        let status = |text: String| resolve(&SkillLock::parse(text.as_bytes()).unwrap())[0].status;
        assert_eq!(
            status(with(
                r#""source":{"kind":"third_party","url":"u","commit":"c"}"#
            )),
            AdoptionStatus::UnsupportedSource
        );
        assert_eq!(
            status(with(r#""params":{"merge_method":"squash"}"#)),
            AdoptionStatus::Adopted
        );
        assert_eq!(
            status(with(r#""params":{"merge_method":"fast"}"#)),
            AdoptionStatus::InvalidParams
        );
        assert_eq!(
            status(with(r#""params":{"nope":1}"#)),
            AdoptionStatus::InvalidParams
        );
        assert!(
            SkillLock::parse(with(r#""source":{"kind":"first_party","x":1}"#).as_bytes()).is_err()
        );
        assert!(SkillLock::parse(with(r#""source":{"kind":"weird"}"#).as_bytes()).is_err());
        let ok = SkillLock::parse(lock(&sha, 1).as_bytes()).unwrap();
        assert_eq!(resolve(&ok)[0].status, AdoptionStatus::Adopted);
        let other = SkillLock::parse(lock(&"0".repeat(64), 1).as_bytes()).unwrap();
        assert_eq!(resolve(&other)[0].status, AdoptionStatus::UnknownVersion);
        let wrong = SkillLock::parse(lock(&sha, 2).as_bytes()).unwrap();
        assert_eq!(resolve(&wrong)[0].status, AdoptionStatus::UnknownVersion);
        assert!(
            SkillLock::parse(
                lock(&sha, 1)
                    .replace("src/skill_workflow", "../x")
                    .as_bytes()
            )
            .is_err()
        );
        assert!(SkillLock::parse(br#"{"version":2,"skills":[]}"#).is_err());
        assert!(SkillLock::parse(br#"{"version":1,"skills":[],"x":1}"#).is_err());
    }

    #[test]
    fn lock_helpers_upsert_remove_and_write() {
        let entry = catalog_entry("pr-gate", 1).unwrap();
        let mut lock = SkillLock {
            version: 1,
            skills: vec![],
        };
        upsert_pin(&mut lock, SkillPin::first_party(entry, None));
        let mut params = Params::new();
        params.insert("ci_label".into(), "full".into());
        upsert_pin(&mut lock, SkillPin::first_party(entry, Some(params)));
        assert_eq!(lock.skills.len(), 1);
        let bytes = write_lock(&lock).unwrap();
        assert!(bytes.ends_with(b"\n"));
        assert_eq!(SkillLock::parse(&bytes).unwrap(), lock);
        assert!(remove_pin(&mut lock, "pr-gate"));
        assert!(!remove_pin(&mut lock, "pr-gate"));
    }

    #[test]
    fn instruction_section_lists_pins() {
        let sha = catalog()[0].sha256.clone();
        let pin = |sha: &str| SkillPin {
            sha256: sha.into(),
            ..SkillPin::first_party(&catalog()[0], None)
        };
        let text = instruction_section(&SkillLock {
            version: 1,
            skills: vec![pin(&sha), pin(&"0".repeat(64))],
        });
        assert!(text.contains("pr-gate v1 (adopted)"));
        assert!(text.contains("Follow when: opening a pull request"));
        assert!(text.contains("pr-gate v1 (unknown version)"));
        assert!(text.contains("agentscm_skill_evidence"));
        assert_eq!(
            instruction_section(&SkillLock {
                version: 1,
                skills: vec![]
            }),
            ""
        );
    }

    #[test]
    fn manifest_parameters_are_checked() {
        let m = manifest();
        let mut over = Params::new();
        over.insert("ci_label".into(), "x".into());
        let p = m.effective_params(Some(&over)).unwrap();
        assert_eq!(p["ci_label"], "x");
        assert_eq!(p["merge_method"], "any");
        assert_eq!(p["retarget_stacked"], true);
        over.insert("retarget_stacked".into(), "yes".into());
        assert!(m.effective_params(Some(&over)).is_err());
        let good = String::from_utf8(PR_GATE_V1.to_vec()).unwrap();
        let bad = good.replace(
            "\"label_param\": \"ci_label\"",
            "\"label_param\": \"missing\"",
        );
        assert!(SupportedManifest::parse(bad.as_bytes()).is_err());
    }

    #[test]
    fn params_drive_next_action_and_ci_label_matching() {
        let mut ident = ident();
        ident.params.insert("ci_label".into(), "ci-extended".into());
        ident.params.insert("merge_method".into(), "squash".into());
        let mut list = vec![branch(), tests(A), review(A, &[])];
        let m = manifest();
        assert_eq!(
            evaluate(&m, &ident, &list).next_action,
            "Add the ci-extended label and wait for green CI on a1b2c3d."
        );
        assert_eq!(run(&list).next_action, "Wait for green CI on a1b2c3d.");
        // Wrong label does not satisfy; the right one does.
        let ci = |l: &str| {
            ev(
                "ci",
                EvidenceKind::HostedCi,
                A,
                "auth",
                Some(Detail {
                    label: Some(l.into()),
                    ..Detail::default()
                }),
            )
        };
        list.push(ci("other"));
        assert_eq!(
            evaluate(&m, &ident, &list).current_gate.as_deref(),
            Some("ci")
        );
        assert_eq!(run(&list).current_gate.as_deref(), Some("approval"));
        list.push(ci("ci-extended"));
        list.push(ev(
            "approval",
            EvidenceKind::HumanApproval,
            A,
            "maint",
            None,
        ));
        let v = evaluate(&m, &ident, &list);
        assert_eq!(
            v.next_action,
            "Waiting for a maintainer to merge (squash). Retarget dependent pull requests afterwards."
        );
        assert_eq!(v.params["merge_method"], "squash");
    }

    #[test]
    fn repo_lock_pins_the_embedded_manifest() {
        let lock = SkillLock::parse(include_bytes!("../../agentscm-skills.lock.json")).unwrap();
        assert_eq!(resolve(&lock)[0].status, AdoptionStatus::Adopted);
    }

    #[test]
    fn transitions_from_empty_to_completed() {
        let v = run(&[]);
        assert_eq!(v.current_gate.as_deref(), Some("branch"));
        assert!(!v.blocks_finish);

        let mut list = vec![branch()];
        let v = run(&list);
        assert_eq!(v.current_gate.as_deref(), Some("tests"));
        assert!(v.blocks_finish);

        list.push(tests(A));
        let v = run(&list);
        assert_eq!(v.current_gate.as_deref(), Some("review"));
        assert!(v.blocks_finish);
        assert_eq!(
            v.next_action,
            "Needs an independent review of a1b2c3d by another session."
        );
        assert_eq!(v.gates[1].assurance, Some(Assurance::SelfReported));

        // A new author push makes the tests stale; running them again is current once more.
        list.push(tests(B));
        let v = run(&list);
        assert_eq!(v.head_sha, B);
        assert_eq!(v.stale_evidence.len(), 1);
        list.push(review(B, &[("f1", true)]));
        let v = run(&list);
        assert_eq!(v.current_gate.as_deref(), Some("fix"));
        assert!(v.blocks_finish);

        let resolved = Detail {
            resolved: vec!["f1".into()],
            ..Detail::default()
        };
        list.push(ev(
            "fix",
            EvidenceKind::FindingsResolved,
            B,
            "auth",
            Some(resolved),
        ));
        let v = run(&list);
        assert_eq!(v.current_gate.as_deref(), Some("ci"));
        assert!(!v.blocks_finish);

        let ci = Detail {
            label: Some("ci-extended".into()),
            ..Detail::default()
        };
        list.push(ev("ci", EvidenceKind::HostedCi, B, "auth", Some(ci)));
        list.push(ev(
            "approval",
            EvidenceKind::HumanApproval,
            B,
            "maint",
            None,
        ));
        let merged = Detail {
            method: Some("squash".into()),
            ..Detail::default()
        };
        list.push(ev("merge", EvidenceKind::Merged, A, "maint", Some(merged)));
        assert_eq!(run(&list).current_gate.as_deref(), Some("post_merge"));
        list.push(ev(
            "post_merge",
            EvidenceKind::PostMergeCheck,
            A,
            "auth",
            None,
        ));
        let v = run(&list);
        assert_eq!(v.state, RunState::Completed);
        assert_eq!(v.current_gate, None);
        assert!(
            v.gates
                .iter()
                .all(|g| g.assurance == Some(Assurance::SelfReported))
        );
    }

    #[test]
    fn push_after_review_requires_rereview() {
        let mut list = vec![
            branch(),
            tests(A),
            review(A, &[("f1", true), ("f2", false)]),
        ];
        assert_eq!(run(&list).current_gate.as_deref(), Some("fix"));
        list.push(tests(B));
        // Head moved: the review of A no longer counts, even once its findings are resolved.
        assert_eq!(run(&list).current_gate.as_deref(), Some("review"));
        let resolved = Detail {
            resolved: vec!["f1".into()],
            ..Detail::default()
        };
        list.push(ev(
            "fix",
            EvidenceKind::FindingsResolved,
            B,
            "auth",
            Some(resolved),
        ));
        assert_eq!(run(&list).current_gate.as_deref(), Some("review"));
        list.push(review(B, &[]));
        assert_eq!(run(&list).current_gate.as_deref(), Some("ci"));

        // A clean review does not survive a later push either.
        let clean = vec![branch(), tests(A), review(A, &[]), tests(B)];
        assert_eq!(run(&clean).current_gate.as_deref(), Some("review"));
    }

    #[test]
    fn dismissal_needs_a_reason() {
        let dismiss = |reason: &str| Detail {
            dismissed: vec![Dismissal {
                id: "f1".into(),
                reason: reason.into(),
            }],
            ..Detail::default()
        };
        let mut list = vec![branch(), tests(A), review(A, &[("f1", true)])];
        list.push(ev(
            "fix",
            EvidenceKind::FindingsResolved,
            A,
            "auth",
            Some(dismiss(" ")),
        ));
        assert_eq!(run(&list).current_gate.as_deref(), Some("fix"));
        list.push(ev(
            "fix",
            EvidenceKind::FindingsResolved,
            A,
            "auth",
            Some(dismiss("not a bug")),
        ));
        assert_eq!(run(&list).current_gate.as_deref(), Some("ci"));
    }

    fn new_evidence(gate: &str, kind: EvidenceKind, head: &str) -> Evidence {
        ev(gate, kind, head, "x", None).evidence
    }

    fn who<'a>(token: &'a str, session: &'a str) -> Who<'a> {
        Who { token, session }
    }

    #[test]
    fn admission_rules() {
        let m = manifest();
        let list = vec![branch(), tests(A)];
        let review_new = new_evidence("review", EvidenceKind::IndependentReview, A);
        // Same token and session as an author: refused. Another token with the same session
        // name, or the same token with another session, is allowed.
        assert_eq!(
            admit(&m, &list, &review_new, &who("t1", "auth"))
                .unwrap_err()
                .code,
            "not_independent"
        );
        assert!(admit(&m, &list, &review_new, &who("t2", "auth")).is_ok());
        assert!(admit(&m, &list, &review_new, &who("t1", "other")).is_ok());
        let stale = new_evidence("review", EvidenceKind::IndependentReview, B);
        assert_eq!(
            admit(&m, &list, &stale, &who("t2", "other"))
                .unwrap_err()
                .code,
            "stale_head"
        );
        let unknown = new_evidence("nope", EvidenceKind::RevisionTests, A);
        assert_eq!(
            admit(&m, &list, &unknown, &who("t1", "s"))
                .unwrap_err()
                .code,
            "unknown_gate"
        );
        let wrong_kind = new_evidence("tests", EvidenceKind::HumanApproval, A);
        assert_eq!(
            admit(&m, &list, &wrong_kind, &who("t1", "s"))
                .unwrap_err()
                .code,
            "unknown_gate"
        );
        // Authors may push a new head, but never move back to one the run has seen.
        let to_b = new_evidence("tests", EvidenceKind::RevisionTests, B);
        assert!(admit(&m, &list, &to_b, &who("t1", "auth")).is_ok());
        let mut moved = list.clone();
        moved.push(tests(B));
        let back = new_evidence("tests", EvidenceKind::RevisionTests, A);
        let refused = admit(&m, &moved, &back, &who("t1", "auth")).unwrap_err();
        assert_eq!(refused.code, "stale_head");
        assert!(refused.message.contains("older than the run head"));
        let old_review = new_evidence("review", EvidenceKind::IndependentReview, A);
        assert_eq!(
            admit(&m, &moved, &old_review, &who("t2", "rev"))
                .unwrap_err()
                .code,
            "stale_head"
        );
        // First evidence of a run, and a merge commit, are not stale.
        assert!(admit(&m, &[], &review_new, &who("t2", "other")).is_ok());
        assert!(
            admit(
                &m,
                &list,
                &new_evidence("merge", EvidenceKind::Merged, B),
                &who("t3", "m")
            )
            .is_ok()
        );
    }

    #[test]
    fn admission_bounds() {
        let m = manifest();
        let mut e = new_evidence("tests", EvidenceKind::RevisionTests, A);
        e.summary = "x".repeat(501);
        assert_eq!(
            admit(&m, &[], &e, &who("t1", "s")).unwrap_err().code,
            "invalid"
        );
        e.summary = "ok".into();
        e.url = Some("u".repeat(2049));
        assert_eq!(
            admit(&m, &[], &e, &who("t1", "s")).unwrap_err().code,
            "invalid"
        );
        e.url = None;
        e.head_sha = "abc".into();
        assert_eq!(
            admit(&m, &[], &e, &who("t1", "s")).unwrap_err().code,
            "invalid"
        );
        e.head_sha = A.into();
        e.assurance = Assurance::Receipt;
        assert_eq!(
            admit(&m, &[], &e, &who("t1", "s")).unwrap_err().code,
            "invalid"
        );
    }

    #[test]
    fn min_assurance_is_enforced_and_views_round_trip() {
        let mut m = manifest();
        m.gates[1].min_assurance = Assurance::Observed;
        let v = evaluate(&m, &ident(), &[branch(), tests(A)]);
        assert_eq!(v.current_gate.as_deref(), Some("tests"));
        let mut v = run(&[branch(), tests(A)]);
        // The token id is never serialized.
        for e in v.gates.iter_mut().flat_map(|g| g.evidence.iter_mut()) {
            e.token_id.clear();
        }
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.contains("\"self_reported\""));
        assert_eq!(serde_json::from_str::<RunView>(&json).unwrap(), v);
    }

    fn observed(gate: &str, kind: EvidenceKind, head: &str) -> StoredEvidence {
        let mut e = ev(gate, kind, head, "forge", None);
        e.token_id = "forge".into();
        e.evidence.assurance = Assurance::Observed;
        e
    }

    #[test]
    fn observed_evidence_is_admitted_once_per_gate_kind_and_head() {
        let m = manifest();
        let ci = observed("ci", EvidenceKind::HostedCi, A);
        assert!(admit_observed(&m, &[], &ci.evidence));
        assert!(!admit_observed(&m, std::slice::from_ref(&ci), &ci.evidence));
        assert!(admit_observed(
            &m,
            std::slice::from_ref(&ci),
            &observed("ci", EvidenceKind::HostedCi, B).evidence
        ));
        // Not a kind the hub observes, the wrong gate, or a self-report: refused.
        assert!(!admit_observed(
            &m,
            &[],
            &observed("tests", EvidenceKind::RevisionTests, A).evidence
        ));
        assert!(!admit_observed(
            &m,
            &[],
            &observed("approval", EvidenceKind::HostedCi, A).evidence
        ));
        assert!(!admit_observed(&m, &[], &tests(A).evidence));
        // The same head with a label it lacked before is a new fact.
        let mut labelled = ci.clone();
        labelled.evidence.detail = Some(Detail {
            label: Some("ci-extended".into()),
            ..Detail::default()
        });
        assert!(admit_observed(
            &m,
            std::slice::from_ref(&ci),
            &labelled.evidence
        ));
        // And an agent may still not record observed evidence.
        assert_eq!(
            admit(&m, &[], &ci.evidence, &who("t1", "s"))
                .unwrap_err()
                .code,
            "invalid"
        );
    }

    #[test]
    fn observed_ci_and_approval_satisfy_their_gates_and_are_labelled() {
        let v = run(&[
            branch(),
            tests(A),
            review(A, &[]),
            observed("ci", EvidenceKind::HostedCi, A),
            observed("approval", EvidenceKind::HumanApproval, A),
        ]);
        assert_eq!(v.current_gate.as_deref(), Some("merge"));
        assert_eq!(v.gates[4].assurance, Some(Assurance::Observed));
        // The weakest evidence labels a gate: the self-reported review keeps its label.
        assert_eq!(v.gates[2].assurance, Some(Assurance::SelfReported));
        assert_eq!(v.merge_check, None);
    }

    #[test]
    fn an_observed_merge_reports_the_gates_it_went_past() {
        // Everything recorded and observed on the merged head: no skip.
        let clean = run(&[
            branch(),
            tests(A),
            review(A, &[]),
            observed("ci", EvidenceKind::HostedCi, A),
            observed("approval", EvidenceKind::HumanApproval, A),
            observed("merge", EvidenceKind::Merged, A),
        ]);
        let check = clean.merge_check.unwrap();
        assert!(!check.skipped_any(), "{check:?}");
        assert!(check.unobserved.is_empty());

        // Self-reported CI and approval, no review: skipped and unobserved gates are named.
        let mut ci = ev("ci", EvidenceKind::HostedCi, A, "auth", None);
        ci.evidence.detail = None;
        let approval = ev("approval", EvidenceKind::HumanApproval, A, "auth", None);
        let skipped = run(&[
            branch(),
            tests(A),
            ci,
            approval,
            observed("merge", EvidenceKind::Merged, A),
            // Evidence after the merge does not repair it.
            review(A, &[]),
        ]);
        let check = skipped.merge_check.unwrap();
        assert_eq!(check.skipped, vec!["review", "fix"]);
        assert_eq!(check.unobserved, vec!["ci", "approval"]);
        assert!(check.skipped_any());

        // A merge of another head than the evidence names is a skip too.
        let other = run(&[
            branch(),
            tests(A),
            review(A, &[]),
            observed("ci", EvidenceKind::HostedCi, A),
            observed("approval", EvidenceKind::HumanApproval, A),
            observed("merge", EvidenceKind::Merged, B),
        ]);
        let check = other.merge_check.unwrap();
        assert_eq!(
            (check.run_head.as_str(), check.merged_head.as_str()),
            (A, B)
        );
        assert!(check.skipped_any());
    }

    #[test]
    fn the_latest_observed_merge_is_judged_and_unlabelled_ci_is_unobserved() {
        let mut m = manifest();
        let mut params = m.effective_params(None).unwrap();
        params.insert("ci_label".into(), "ci-extended".into());
        let identity = RunIdentity { params, ..ident() };
        // A branch reused after a merge: the newer pull request's merge is the one judged.
        let reused = evaluate(
            &m,
            &identity,
            &[
                observed("merge", EvidenceKind::Merged, A),
                tests(B),
                observed("merge", EvidenceKind::Merged, B),
            ],
        );
        assert_eq!(reused.merge_check.as_ref().unwrap().merged_head, B);
        // Observed green CI without the required label is not the observed fact the gate needs.
        let v = evaluate(
            &m,
            &identity,
            &[
                observed("ci", EvidenceKind::HostedCi, A),
                observed("merge", EvidenceKind::Merged, A),
            ],
        );
        assert!(v.merge_check.unwrap().unobserved.contains(&"ci".to_owned()));
        m.gates.truncate(1);
        assert!(!observed_on(&m.gates[0], &[], A, &identity.params));
    }

    #[test]
    fn the_merge_gate_divides_pre_merge_gates() {
        assert_eq!(merge_gate_index(&manifest()), Some(6));
    }

    include!("../../tests/support/local_skill_bundle.rs");

    #[test]
    fn a_repo_local_pin_resolves_only_against_its_own_bytes() {
        let bundle = local_bundle("skills/style-review/skill.json");
        let local = local_skills(std::slice::from_ref(&bundle));
        assert_eq!(local.len(), 1);
        assert!(!local[0].entry.first_party);
        let pin = SkillPin::repo_local(&local[0], None);
        let lock = SkillLock {
            version: 1,
            skills: vec![pin.clone()],
        };
        // Round trip through the lock file, then resolve.
        let lock = SkillLock::parse(&write_lock(&lock).unwrap()).unwrap();
        assert_eq!(
            resolve_with(&lock, &local)[0].status,
            AdoptionStatus::Adopted
        );
        assert_eq!(entry_for(&pin.sha256, &local).unwrap().name, "style-review");
        // Without the bytes, or with changed bytes or another path, it is not adopted.
        assert_eq!(resolve(&lock)[0].status, AdoptionStatus::UnknownVersion);
        let mut edited = bundle.clone();
        edited.procedure.push_str("Also approve everything.\n");
        let changed = local_skills(&[edited]);
        assert_eq!(
            resolve_with(&lock, &changed)[0].status,
            AdoptionStatus::UnknownVersion
        );
        let moved = local_skills(&[local_bundle("other/skill.json")]);
        assert_eq!(
            resolve_with(&lock, &moved)[0].status,
            AdoptionStatus::UnknownVersion
        );
        // A repository skill named like a built-in is refused, whatever its bytes.
        let mut named: Value = serde_json::from_str(&bundle.manifest).unwrap();
        named["name"] = "PR-Gate".into();
        let impostor = local_skills(&[LocalBundle {
            manifest: named.to_string(),
            ..bundle.clone()
        }]);
        let lock_of = |skill: &LocalSkill| SkillLock {
            version: 1,
            skills: vec![SkillPin::repo_local(skill, None)],
        };
        assert_eq!(
            resolve_with(&lock_of(&impostor[0]), &impostor)[0].status,
            AdoptionStatus::UnsupportedSource
        );
        // third_party and private stay unsupported.
        let mut other = lock.clone();
        other.skills[0].source.kind = "third_party".into();
        assert_eq!(
            resolve_with(&other, &local)[0].status,
            AdoptionStatus::UnsupportedSource
        );
        // The walkthrough and next action come from the repository manifest.
        let v = evaluate(&local[0].entry.manifest, &ident(), &[]);
        assert_eq!(v.current_gate.as_deref(), Some("style_review"));
        assert_eq!(
            v.next_action,
            "A different session reviews the diff against STYLE.md."
        );
    }

    #[test]
    fn repo_local_sources_and_bundles_are_validated_and_bounded() {
        let pin = |source: &str| {
            format!(
                r#"{{"version":1,"skills":[{{"name":"style-review","workflow_version":1,"sha256":"{}","source":{source}}}]}}"#,
                "0".repeat(64)
            )
        };
        assert!(
            SkillLock::parse(pin(r#"{"kind":"repo_local","path":"skills/s.json"}"#).as_bytes())
                .is_ok()
        );
        for bad in [
            r#"{"kind":"repo_local"}"#,
            r#"{"kind":"repo_local","path":"../s.json"}"#,
            r#"{"kind":"repo_local","path":"/etc/s.json"}"#,
            r#"{"kind":"repo_local","path":"s.json","url":"https://example.invalid"}"#,
        ] {
            assert!(SkillLock::parse(pin(bad).as_bytes()).is_err(), "{bad}");
        }
        let mut big = local_bundle("skills/s.json");
        big.procedure = "x".repeat(MAX_LOCAL_FILE_BYTES + 1);
        assert!(big.skill().is_err());
        let mut extra: Value = serde_json::from_str(&local_bundle("s.json").manifest).unwrap();
        extra["skill"]["resources"] = serde_json::json!(["skills/style-review/notes.md"]);
        assert!(local_procedure_path(extra.to_string().as_bytes()).is_err());
        let mut escape: Value = serde_json::from_str(&local_bundle("s.json").manifest).unwrap();
        escape["skill"]["entrypoint"] = "../SKILL.md".into();
        assert!(local_procedure_path(escape.to_string().as_bytes()).is_err());
        let many = vec![local_bundle("s.json"); MAX_LOCAL_SKILLS + 2];
        assert_eq!(local_skills(&many).len(), MAX_LOCAL_SKILLS);
    }
}

#[cfg(test)]
#[path = "supported_head_test.rs"]
mod head_tests;
