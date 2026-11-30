//! Source identities shared by native workflow intake and Hub change records.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactMediaV1 {
    Json,
    Text,
    JsonLines,
    Binary,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RetentionClassV1 {
    EphemeralLocal,
    WorkLocal,
    SharedApproved,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContentAvailabilityV1 {
    Local,
    Shared,
    External,
    Missing,
    Expired,
    Deleted,
    Denied,
    IntegrityFailure,
    Mixed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRefV1 {
    /// SHA-256 of the retained bytes. It is an identity, not evidence that content is available.
    pub digest: String,
    pub size_bytes: u64,
    pub media: ArtifactMediaV1,
    pub retention: RetentionClassV1,
    pub availability: ContentAvailabilityV1,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptureOmissionV1 {
    UntrackedContent,
    IgnoredContent,
    WorkingTreeContent,
    IndexState,
    SubmoduleContent,
    SymlinkTarget,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceBindingV1 {
    Native {
        repository: String,
        revision: String,
        change_id: String,
        context_digest: String,
        source_generation: u64,
    },
    Git {
        repository: String,
        worktree_id: String,
        head: String,
        tree: String,
        base: String,
        dirty: bool,
        untracked_count: u32,
        omissions: Vec<CaptureOmissionV1>,
        /// Content-addressed manifest of the captured working source, never a host path.
        captured_snapshot: Option<ArtifactRefV1>,
        snapshot_coverage: CoverageV1,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AssuranceBasisV1 {
    CallerAsserted,
    ObservedTrustedLocal,
    ProtectedExecution,
    IndependentVerification,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoverageV1 {
    Complete,
    Partial,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKindV1 {
    Native,
    Git,
}

impl SourceBindingV1 {
    pub fn stable_id(&self) -> crate::Result<String> {
        let encoded = serde_json::to_vec(self)
            .map_err(|_| crate::Error::Invalid("source binding could not be encoded".into()))?;
        Ok(crate::store::digest(&encoded))
    }

    pub fn kind(&self) -> SubjectKindV1 {
        match self {
            Self::Native { .. } => SubjectKindV1::Native,
            Self::Git { .. } => SubjectKindV1::Git,
        }
    }

    pub fn repository(&self) -> &str {
        match self {
            Self::Native { repository, .. } | Self::Git { repository, .. } => repository,
        }
    }

    pub fn coverage(&self) -> CoverageV1 {
        match self {
            Self::Native { .. } => CoverageV1::Complete,
            Self::Git {
                dirty,
                untracked_count,
                omissions,
                captured_snapshot,
                snapshot_coverage,
                ..
            } => {
                if !dirty && *untracked_count == 0 && omissions.is_empty() {
                    CoverageV1::Complete
                } else if captured_snapshot.is_some() {
                    *snapshot_coverage
                } else {
                    CoverageV1::Partial
                }
            }
        }
    }
}
