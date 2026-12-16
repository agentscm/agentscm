//! Bounded, private and crash-safe local capture spool.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::change_capture::{CaptureError, Result};
use crate::change_record::{
    ActionFinishV1, ActionKindV1, ActionStartV1, ArtifactMediaV1, ArtifactRefV1, CaptureBatchV1,
    CaptureEnvelopeV1, CaptureModeV1, CapturedEventKindV1, CapturedEventV1, ContentAvailabilityV1,
    CoverageV1, GapFactV1, GapReasonV1, RetentionClassV1, SourceBindingV1, ToolKindV1,
};
use crate::checks::sha256;

const MAX_PENDING_PAGE: usize = 100;
const MAX_DELIVERY_PAGE: usize = 10;
const MAX_SEQUENCE_EVENTS: usize = 16_384;
const MAX_SEQUENCE_BYTES: u64 = 2 * 1024 * 1024;
/// Most tool calls on secret files remembered per session; see `remember_withheld_tool`.
const MAX_WITHHELD_TOOLS: usize = 64;
/// Paths kept per remembered call, each cut to `MAX_WITHHELD_PATH_BYTES`, so the state stays
/// far below `MAX_SEQUENCE_BYTES`.
const MAX_WITHHELD_PATHS: usize = 4;
const MAX_WITHHELD_PATH_BYTES: usize = 512;
/// Derived causal-order index of the outbox, one JSON record per line.
const DELIVERY_INDEX: &str = "delivery-index-v1.jsonl";
/// One session sequence-log record: 64 hex digest, space, 20 decimal digits, newline.
const SEQUENCE_LOG_RECORD: usize = 86;
const MAX_PHYSICAL_RECORDS: usize = 65_536;
const ACTION_FINISH_RESERVE_BYTES: u64 = 16 * 1024;
pub const MIN_ACTION_CAPTURE_RECORDS: usize = 48;
pub const MIN_ACTION_CAPTURE_BYTES: u64 = 64 * 1024;
const BASE_METADATA_RESERVE_BYTES: u64 = 2 * 1024 * 1024;
const BASE_METADATA_RESERVE_RECORDS: usize = 256;
const MAX_DEFERRED_BYTES: u64 = 64 * 1024;
const MAX_COMPACTION_PAGE: usize = 500;
/// Root ledger of shared conversation bodies; see `LocalSpool::free_uploaded_bodies`.
const BODY_LEDGER: &str = "bodies-v1.log";
const MAX_BODY_REMOVALS: usize = 500;
const MAX_OBSERVATION_REMOVALS: usize = 500;
const DELIVERY_STATUS_FILE: &str = "delivery-status-v1.json";
const RETENTION_EVICTION: &str = "retention-eviction-v1.json";
const RETENTION_GAP_PREFIX: &str = "retention:gap:";
const CAPACITY_EVICTION_REASON: &str = "evicted locally at capture spool capacity limit";

/// A bounded write-ahead record for removing one undelivered envelope or a complete action pair.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RetentionEviction {
    keys: Vec<String>,
    previous_gap: Option<String>,
    gap: Option<CaptureBatchV1>,
    start_operation: Option<String>,
    observations: Vec<String>,
    at: i64,
}

impl RetentionEviction {
    fn valid(&self) -> bool {
        (1..=2).contains(&self.keys.len())
            && self
                .keys
                .iter()
                .chain(&self.previous_gap)
                .all(|key| valid_digest(key))
            && self.gap.as_ref().is_none_or(|gap| {
                gap.validate().is_ok() && gap.operation_id.starts_with(RETENTION_GAP_PREFIX)
            })
            && self
                .start_operation
                .as_ref()
                .is_none_or(|id| bounded_identifier(id, 255))
            && self.observations.len() <= 2
            && self.observations.iter().all(|key| valid_digest(key))
            && self.at >= 0
    }
}
/// Per-record refusal counts and backoff, kept apart from the 64-entry display list in the status
/// file so every record in a full spool is tracked.
const DELIVERY_REFUSALS_FILE: &str = "delivery-refusals-v1.json";
const MAX_REFUSAL_BYTES_PER_RECORD: u64 = 256;
const MAX_DELIVERY_FAILURE_ENTRIES: usize = 64;
const MAX_DELIVERY_REASON_BYTES: usize = 256;
/// The refusals of a spool with no room left, as opposed to any other bound.
const STORE_RECORDS_FULL: &str = "local capture spool record limit reached after reclamation";
const STORE_BYTES_FULL: &str = "local capture spool byte limit reached after reclamation";
const MAX_EXPORT_ANCHOR_ATTEMPTS: usize = 8;
const SPOOL_DIRECTORIES: [&str; 11] = [
    "artifacts",
    "outbox",
    "acknowledged",
    "sessions",
    "associations",
    "deferred",
    "observations",
    "managed-invocations",
    "recipe-attempts",
    "recipe-fences",
    "quarantine",
];
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
static INIT_BEFORE_MUTATION_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_BEFORE_INSTALL_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_AFTER_INSTALL_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_AFTER_ANCHOR_CREATE_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_AFTER_CHILD_OPEN_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_BEFORE_DESTINATION_REOPEN_BARRIER: std::sync::Mutex<
    Option<(PathBuf, std::sync::Arc<std::sync::Barrier>)>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
static FAIL_EXPORT_SYNC_FOR: std::sync::Mutex<Option<(PathBuf, &'static str)>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static FAIL_EXPORT_READDIR_FOR: std::sync::Mutex<Option<(FileIdentityV1, usize)>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static EXPORT_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
thread_local! {
    static FAIL_DIRECTORY_SYNC_FOR: std::cell::RefCell<Option<PathBuf>> = const {
        std::cell::RefCell::new(None)
    };
    static FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
    static COMPACTION_VERIFICATIONS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    static SEQUENCE_LOG_PARSES: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    static OUTBOX_ENVELOPE_READS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    static FAIL_EXPORT_ACL_CLEAR: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
}

/// What a spool holds now, against its limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpoolUsage {
    pub records: usize,
    pub bytes: u64,
    pub limits: SpoolLimits,
}

impl SpoolUsage {
    /// Past 80% of usable record or byte capacity (before the metadata headroom), or full.
    pub fn needs_upkeep(&self) -> bool {
        let usable_records = self
            .limits
            .max_records
            .saturating_sub(BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4));
        let usable_bytes = self
            .limits
            .max_total_bytes
            .saturating_sub(BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4));
        self.records as u64 * 5 >= usable_records as u64 * 4
            || self.bytes.saturating_mul(5) >= usable_bytes.saturating_mul(4)
            || self.is_full()
    }

    /// Inside ordinary capture’s metadata headroom, where upkeep should run before admission.
    /// A lower bound because admission also reserves room for every outstanding action finish.
    pub fn is_full(&self) -> bool {
        let records = BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4);
        let bytes = BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4);
        self.records.saturating_add(records) >= self.limits.max_records
            || self.bytes.saturating_add(bytes) >= self.limits.max_total_bytes
    }
}

/// The reason a gap gives for an event the spool refused with `CaptureError::Limit(message)`:
/// `local_retention_expired` when the spool had no room, so the Hub can say this computer's store
/// was full, and `capture_interrupted` for any other bound.
pub(crate) fn limit_gap_reason(message: &str) -> GapReasonV1 {
    if message == STORE_RECORDS_FULL || message == STORE_BYTES_FULL {
        GapReasonV1::LocalRetentionExpired
    } else {
        GapReasonV1::CaptureInterrupted
    }
}

/// Sanitized deferred hooks kept for diagnosis, and for how long; ones bound to an aliased target
/// are kept until their session can have emitted its gap. See `LocalSpool::prune_deferred`.
pub const DEFERRED_KEEP: usize = 256;
pub const DEFERRED_KEEP_SECONDS: i64 = 24 * 60 * 60;
pub const DEFERRED_GAP_SECONDS: i64 = 7 * 24 * 60 * 60;
/// How long a tool call's claim waits for its other phase. See `LocalSpool::expire_claims`.
pub const CLAIM_KEEP_SECONDS: i64 = 24 * 60 * 60;
/// How long a shared body nothing retained again stays before upkeep may free it; a capture
/// retains a body and appends the envelope naming it within seconds.
pub const BODY_GRACE_SECONDS: i64 = 60 * 60;
/// How long an unreferenced observation file stays before upkeep may prune it; a capture binds an
/// observation and appends the envelope naming it within seconds.
pub const OBSERVATION_GRACE_SECONDS: i64 = 60 * 60;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolLimits {
    pub max_records: usize,
    pub max_total_bytes: u64,
    pub max_artifact_bytes: u64,
}

impl Default for SpoolLimits {
    fn default() -> Self {
        Self {
            max_records: 4_096,
            max_total_bytes: 64 * 1024 * 1024,
            max_artifact_bytes: 16 * 1024 * 1024,
        }
    }
}

impl SpoolLimits {
    /// Validates the structural bounds accepted by the private spool implementation.
    pub fn validate(self) -> Result<()> {
        if self.max_records == 0
            || self.max_records > 65_536
            || self.max_total_bytes < 4_096
            || self.max_total_bytes > 1024 * 1024 * 1024
            || self.max_artifact_bytes == 0
            || self.max_artifact_bytes > self.max_total_bytes
        {
            return Err(CaptureError::Invalid(
                "capture spool limits are invalid".into(),
            ));
        }
        Ok(())
    }

    /// Rejects configured limits that cannot retain one action and its reserved terminal receipt.
    /// Smaller limits remain useful only for internal quota fault tests.
    pub fn validate_action_capture(self) -> Result<()> {
        self.validate()?;
        if self.max_records < MIN_ACTION_CAPTURE_RECORDS
            || self.max_total_bytes < MIN_ACTION_CAPTURE_BYTES
        {
            return Err(CaptureError::Invalid(format!(
                "configured capture spool requires at least {MIN_ACTION_CAPTURE_RECORDS} records and {MIN_ACTION_CAPTURE_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendOutcome {
    Stored,
    Duplicate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceBindOutcome {
    Stored,
    Duplicate,
    Conflict,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactionReport {
    pub envelopes: usize,
    pub bytes_reclaimed: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuarantineEntryV1 {
    pub name: String,
    pub size_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuarantinePruneReport {
    pub records: usize,
    pub bytes_reclaimed: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpoolClassificationV1 {
    V4IdentityMatch,
    V4IdentityMismatch,
    V3,
    V2,
    PristinePartialV4,
    EvidencePartial,
    UnknownNonempty,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpoolProbeStateV1 {
    Busy,
    ClearDirectoryLocal,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpoolDigestV1 {
    Available(String),
    Unreadable,
    OversizedUnhashed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolEntryInspectionV1 {
    pub relative_path: Option<String>,
    pub relative_path_hex: String,
    pub size_bytes: Option<u64>,
    pub digest: SpoolDigestV1,
    pub regular_file: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolAttemptInspectionV1 {
    pub fence_id: String,
    pub action_id: String,
    pub work_id: String,
    pub generation: i64,
    pub recipe_id: String,
    pub root_device: u64,
    pub root_inode: u64,
    pub host_id: Option<String>,
    pub boot_id: Option<String>,
    pub phase: String,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub start_present: Option<bool>,
    pub finish_present: Option<bool>,
    pub resolution: String,
}

const MAX_INSPECTION_RETURNED: usize = 100;
const MAX_INSPECTION_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_INSPECTION_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_INSPECTION_DEPTH: usize = 32;
const MAX_READ_ONLY_ENVELOPES: usize = 8_192;
const MAX_READ_ONLY_EVENTS: usize = 100_000;
const MAX_READ_ONLY_ENVELOPE_BYTES: u64 = 1024 * 1024;
const MAX_READ_ONLY_COMPACTION_BYTES: u64 = 32 * 1024 * 1024;
const MAX_READ_ONLY_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const READ_ONLY_SCAN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BoundedCountV1 {
    pub present: usize,
    pub returned: usize,
    pub omitted: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeliveryFailureV1 {
    pub envelope_key: String,
    pub status: Option<u16>,
    pub reason: String,
    pub attempts: u32,
    pub last_attempted_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeliveryRefusalV1 {
    refusals: u32,
    next_attempt_at: i64,
}

type DeliveryRefusals = BTreeMap<String, DeliveryRefusalV1>;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolDeliveryStatusV1 {
    pub version: u8,
    pub last_attempt_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
    pub failed_records: Vec<DeliveryFailureV1>,
    pub failed_records_omitted: usize,
    #[serde(default)]
    pub rejected_records: Vec<DeliveryFailureV1>,
    #[serde(default)]
    pub rejected_records_omitted: usize,
}

impl SpoolDeliveryStatusV1 {
    /// Retained tombstones of records evicted locally at the spool limit, which the Hub never
    /// refused. Bounded by the tombstone list, so older evictions roll out of the count.
    pub fn evicted_records(&self) -> usize {
        self.rejected_records
            .iter()
            .filter(|record| record.status.is_none())
            .count()
    }

    /// Classifies delivery health from persisted delivery status and the pending outbox count:
    /// `"idle"`, `"healthy"`, `"pending"`, `"never_attempted"`, `"failing"`, or `"blocked"`.
    pub fn classify(delivery: Option<&Self>, pending_present: usize) -> &'static str {
        if pending_present == 0 {
            if delivery.is_some_and(|record| record.last_attempt_at.is_some()) {
                "healthy"
            } else {
                "idle"
            }
        } else if delivery.is_none_or(|record| record.last_attempt_at.is_none()) {
            "never_attempted"
        } else if delivery.is_some_and(|record| record.last_error.is_some()) {
            "failing"
        } else if delivery.is_some_and(|record| {
            !record.failed_records.is_empty() || record.failed_records_omitted > 0
        }) {
            "blocked"
        } else {
            "pending"
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpoolInspectionV1 {
    pub version: u8,
    pub mode: String,
    pub classification: SpoolClassificationV1,
    pub observed_root: FileIdentityV1,
    pub committed_identity: Option<SpoolIdentityV1>,
    pub namespace: Option<SpoolNamespaceV1>,
    pub physical_records: usize,
    pub physical_bytes: u64,
    pub entries: Vec<SpoolEntryInspectionV1>,
    pub entry_count: BoundedCountV1,
    pub pending: Vec<CaptureEnvelopeV1>,
    pub pending_count: BoundedCountV1,
    pub deferred: Vec<DeferredHookV1>,
    pub deferred_count: BoundedCountV1,
    pub quarantine: Vec<QuarantineEntryV1>,
    pub quarantine_count: BoundedCountV1,
    pub attempts: Vec<SpoolAttemptInspectionV1>,
    pub attempt_count: BoundedCountV1,
    pub acknowledged_count: BoundedCountV1,
    pub live_claim_count: BoundedCountV1,
    pub temp_count: BoundedCountV1,
    pub probe: SpoolProbeStateV1,
    pub cannot_observe_original_holders: bool,
    pub resumable: bool,
    pub authority: String,
    pub completeness: String,
    pub issues: Vec<String>,
    pub issues_omitted: usize,
    pub recovery: Vec<String>,
    #[serde(default)]
    pub delivery: Option<SpoolDeliveryStatusV1>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SpoolExportManifestV1 {
    pub version: u8,
    pub source_path: String,
    pub observed_root: FileIdentityV1,
    pub classification: SpoolClassificationV1,
    pub entries: Vec<SpoolEntryInspectionV1>,
    pub entry_count: BoundedCountV1,
    pub attempts: Vec<SpoolAttemptInspectionV1>,
    pub attempt_count: BoundedCountV1,
    pub probe_start: SpoolProbeStateV1,
    pub probe_end: SpoolProbeStateV1,
    pub source_in_use: bool,
    pub resumable: bool,
    pub authority: String,
    pub completeness: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactedEnvelopeV1 {
    #[serde(default, skip_serializing_if = "zero_ordinal")]
    ordinal: u64,
    digest: String,
    /// Action receipts, native occurrence events, and provider-history gaps stay available for
    /// replay-safe state transitions. Ordinary event batches need only their exact digest after
    /// Hub acknowledgement.
    envelope: Option<CaptureEnvelopeV1>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentityV1 {
    pub device: u64,
    pub inode: u64,
}

/// The same file is the same inode. The device is recorded but not compared: macOS can give the
/// same volume a new device number at boot, and a replaced file or directory gets a new inode.
impl PartialEq for FileIdentityV1 {
    fn eq(&self, other: &Self) -> bool {
        self.inode == other.inode
    }
}

impl Eq for FileIdentityV1 {}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolIdentityV1 {
    pub version: u8,
    pub root: FileIdentityV1,
    pub spool_lock: FileIdentityV1,
    pub managed_lock: FileIdentityV1,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactionStateV1 {
    version: u8,
    entries: BTreeMap<String, CompactedEnvelopeV1>,
    /// Operation-id hashes mapped to their exact private observation fingerprints. Completed
    /// native action pairs can reclaim the one-file-per-observation form without weakening replay
    /// conflict detection.
    #[serde(default)]
    observations: BTreeMap<String, String>,
    /// Bounded original routing facts for native provider occurrences whose per-occurrence claim
    /// file was consumed after a durable terminal receipt.
    #[serde(default)]
    native_occurrences: BTreeMap<String, NativeOccurrenceReceiptV1>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    observation_order: VecDeque<String>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    occurrence_order: VecDeque<String>,
}

impl CompactionStateV1 {
    fn restore_fifo_order(&mut self) {
        fn fill<T>(order: &mut VecDeque<String>, items: &BTreeMap<String, T>) {
            if order.len() != items.len() {
                let known: BTreeSet<_> = order.iter().cloned().collect();
                let mut legacy: VecDeque<_> = items
                    .keys()
                    .filter(|key| !known.contains(*key))
                    .cloned()
                    .collect();
                legacy.append(order);
                *order = legacy;
            }
        }
        // Legacy receipts have no insertion time. Keep their deterministic order ahead of new receipts.
        fill(&mut self.observation_order, &self.observations);
        fill(&mut self.occurrence_order, &self.native_occurrences);
    }

    fn receipt_count(&self) -> usize {
        self.entries.len() + self.observations.len() + self.native_occurrences.len()
    }

    fn bounded_bytes(
        &mut self,
        max_entries: usize,
        max_bytes: u64,
        protected: &BTreeSet<String>,
        protected_observations: &BTreeSet<String>,
    ) -> Result<Vec<u8>> {
        self.trim_entries(self.entries.len().saturating_sub(max_entries), protected);
        trim_fifo(
            &mut self.observation_order,
            &mut self.observations,
            protected_observations,
            65_536,
        );
        loop {
            let bytes = serde_json::to_vec(self)?;
            if bytes.len() as u64 <= max_bytes
                && self.entries.len() <= max_entries
                && self.observations.len() <= 65_536
                && self.native_occurrences.len() <= MAX_SEQUENCE_EVENTS
            {
                return Ok(bytes);
            }
            let count = (self.receipt_count() / 8).max(1);
            if self.trim_receipts(count, protected, protected_observations) == 0 {
                return Err(CaptureError::Limit(
                    "protected capture receipts exceed the compaction bound".into(),
                ));
            }
        }
    }

    fn trim_receipts(
        &mut self,
        count: usize,
        protected: &BTreeSet<String>,
        protected_observations: &BTreeSet<String>,
    ) -> usize {
        let before = self.receipt_count();
        self.trim_entries(count, protected);
        let limit = self.observations.len().saturating_sub(count);
        trim_fifo(
            &mut self.observation_order,
            &mut self.observations,
            protected_observations,
            limit,
        );
        let limit = self.native_occurrences.len().saturating_sub(count);
        trim_fifo(
            &mut self.occurrence_order,
            &mut self.native_occurrences,
            &BTreeSet::new(),
            limit,
        );
        before - self.receipt_count()
    }

    fn trim_entries(&mut self, count: usize, protected: &BTreeSet<String>) {
        if count == 0 {
            return;
        }
        let mut starts = BTreeMap::new();
        let mut finishes = BTreeMap::new();
        for (key, entry) in &self.entries {
            match &entry.envelope {
                Some(CaptureEnvelopeV1::ActionStart(start)) => {
                    starts.insert(action_key_start(start), key.clone());
                }
                Some(CaptureEnvelopeV1::ActionFinish(finish)) => {
                    finishes.insert(action_key_finish(finish), key.clone());
                }
                _ => {}
            }
        }
        let mut removed = BTreeSet::new();
        let mut fifo: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.ordinal, key))
            .collect();
        fifo.sort_unstable();
        for (_, key) in fifo {
            if removed.len() >= count {
                break;
            }
            if protected.contains(key) || removed.contains(key) {
                continue;
            }
            let pair = match self
                .entries
                .get(key)
                .and_then(|entry| entry.envelope.as_ref())
            {
                Some(CaptureEnvelopeV1::ActionStart(start)) => {
                    let Some(finish) = finishes.get(&action_key_start(start)) else {
                        continue;
                    };
                    Some(finish)
                }
                Some(CaptureEnvelopeV1::ActionFinish(finish)) => {
                    starts.get(&action_key_finish(finish))
                }
                _ => None,
            };
            if let Some(pair) = pair {
                if protected.contains(pair) {
                    continue;
                }
                removed.insert(pair.clone());
            }
            removed.insert(key.clone());
        }
        for key in removed {
            self.entries.remove(&key);
        }
    }
}

fn trim_fifo<T>(
    order: &mut VecDeque<String>,
    items: &mut BTreeMap<String, T>,
    protected: &BTreeSet<String>,
    limit: usize,
) {
    order.retain(|key| {
        if items.len() > limit && !protected.contains(key) {
            items.remove(key);
            false
        } else {
            true
        }
    });
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpoolNamespaceV1 {
    pub version: u8,
    pub hub: String,
    pub repository: String,
    pub worktree_id: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeferredReasonV1 {
    TargetLookupUnavailable,
    NoCurrentAuthorizedWork,
}

/// A sanitized local record of a hook that could not be associated with an exact authorized
/// target when it arrived. Deferred records are never rewritten into Hub envelopes.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeferredHookV1 {
    pub occurrence_id: String,
    /// Durable order reserved in the observed native session even when no Hub target was reachable.
    #[serde(default)]
    pub reserved_sequence: Option<u64>,
    pub session_id: String,
    pub hook_event_name: String,
    pub observed_at: i64,
    pub reason: DeferredReasonV1,
    pub input_digest: String,
    pub event_kind: Option<CapturedEventKindV1>,
    pub tool_kind: Option<ToolKindV1>,
    pub source: Option<SourceBindingV1>,
    pub recipe_digest: Option<String>,
    pub action_kind: Option<ActionKindV1>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeferredRecordV1 {
    receipt_order: u64,
    hook: DeferredHookV1,
    #[serde(default)]
    target: Option<SessionAssociationV1>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionAssociationV1 {
    pub observed_session_id: String,
    pub canonical_session_id: String,
    pub work_id: String,
    pub generation: i64,
    pub parent_session_id: Option<String>,
    pub capture_mode: CaptureModeV1,
    /// The mode this session was first seen with. Absent in older records, which count as
    /// originally in `capture_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_capture_mode: Option<CaptureModeV1>,
}

#[derive(Clone, Debug)]
pub(crate) struct DeferredGapV1 {
    pub occurrence_id: String,
    pub reserved_sequence: u64,
    pub observed_at: i64,
    pub target: SessionAssociationV1,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeliveryCursorV1 {
    version: u8,
    envelope_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ObservationScopeV1 {
    version: u8,
    id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedInvocationV1 {
    pub version: u8,
    pub marker_id: String,
    #[serde(default)]
    pub operation_prefix: Option<String>,
    pub observed_session_id: String,
    pub canonical_session_id: String,
    pub work_id: String,
    pub generation: i64,
    pub tool_use_id: String,
    pub command_digest: String,
    pub repository: String,
    pub worktree_id: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub root_path: Option<String>,
    pub root_device: u64,
    pub root_inode: u64,
    #[serde(default)]
    pub source: Option<SourceBindingV1>,
    #[serde(default)]
    pub setup_digest: Option<String>,
    #[serde(default)]
    pub recipe_digest: Option<String>,
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub capture_mode: Option<CaptureModeV1>,
    pub observed_at: i64,
    #[serde(default)]
    pub pre_fingerprint: Option<String>,
    #[serde(default)]
    pub post_fingerprint: Option<String>,
    #[serde(default)]
    pub route: Option<NativeOccurrenceRouteV1>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "route", deny_unknown_fields)]
pub(crate) enum NativeOccurrenceRouteV1 {
    Managed,
    OrdinaryEvent,
    OrdinaryAction {
        kind: ActionKindV1,
        recipe_provenance: crate::change_record::RecipeProvenanceV1,
        coverage: CoverageV1,
        result_source: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeOccurrenceReceiptV1 {
    pub version: u8,
    pub marker_id: String,
    pub observed_session_id: String,
    pub canonical_session_id: String,
    pub work_id: String,
    pub generation: i64,
    pub tool_use_id: String,
    pub route: NativeOccurrenceRouteV1,
    pub pre_fingerprint: Option<String>,
    pub post_fingerprint: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RecipeFenceBindingV1 {
    version: u8,
    fence_id: String,
    repository: String,
    worktree_id: String,
    root_path: String,
    lock_device: u64,
    lock_inode: u64,
    #[serde(default)]
    work_id: Option<String>,
    #[serde(default)]
    root_device: Option<u64>,
    #[serde(default)]
    root_inode: Option<u64>,
    #[serde(default)]
    recipe_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub(crate) enum RecipeAttemptPhaseV1 {
    Reserved,
    Spawned { pid: u32, pgid: u32 },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecipeAttemptV1 {
    pub version: u8,
    pub fence_id: String,
    pub marker_id: String,
    pub work_id: String,
    pub generation: i64,
    pub observed_session_id: String,
    pub canonical_session_id: String,
    pub repository: String,
    pub worktree_id: String,
    pub root_path: String,
    pub root_device: u64,
    pub root_inode: u64,
    pub base_ref: String,
    pub recipe_id: String,
    pub recipe_digest: String,
    pub setup_digest: String,
    pub coverage: CoverageV1,
    pub host_id: Option<String>,
    pub boot_id: Option<String>,
    pub start_operation_id: String,
    pub finish_operation_id: String,
    pub action_id: String,
    pub phase: RecipeAttemptPhaseV1,
}

#[derive(Clone, Debug)]
pub(crate) struct RecipeAttemptReservationV1 {
    pub fence_id: String,
    pub work_id: String,
    pub generation: i64,
    pub observed_session_id: String,
    pub canonical_session_id: String,
    pub repository: String,
    pub worktree_id: String,
    pub root_path: String,
    pub root_device: u64,
    pub root_inode: u64,
    pub base_ref: String,
    pub recipe_id: String,
    pub recipe_digest: String,
    pub setup_digest: String,
    pub coverage: CoverageV1,
    pub command_digest: String,
    pub host_id: Option<String>,
    pub boot_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LocalSpool {
    root: PathBuf,
    limits: SpoolLimits,
    identity: SpoolIdentityV1,
    compaction_cache: Arc<CompactionCache>,
    sequence_log_cache: Arc<SequenceLogCache>,
}

type CompactionCache = Mutex<Option<(FileStamp, Arc<CompactionStateV1>)>>;

/// One parsed `.events` log with its path, floor and installed-file stamp. Appends happen under
/// the spool lock, and any write changes the stamp, so an equal stamp means the same records.
type SequenceLogCache = Mutex<Option<(PathBuf, u64, FileStamp, Arc<Vec<(String, u64)>>)>>;

/// Installed-file identity of a parsed and verified compaction index. `atomic_replace` installs a
/// new inode, and any in-place write changes the kernel-maintained ctime, so an equal stamp means
/// the verified bytes are still the installed bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl FileStamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadOnlyEnvelopeState {
    Pending,
    Acknowledged,
    Compacted,
}

#[derive(Clone, Debug)]
pub(crate) struct ReadOnlyEnvelope {
    pub envelope: CaptureEnvelopeV1,
    pub state: ReadOnlyEnvelopeState,
}

#[derive(Clone, Debug)]
pub(crate) struct ReadOnlySpoolProjection {
    pub envelopes: Vec<ReadOnlyEnvelope>,
    pub compacted_event_batches_unattributed: usize,
}

/// Descriptor-pinned reader for an existing private spool.
///
/// This reader never initializes, recovers, locks or rewrites spool state. The namespace and
/// fixed v4 identity are checked before retained facts are interpreted. Child directories remain
/// pinned by descriptor so replacing a pathname after startup cannot redirect evidence reads.
pub(crate) struct ReadOnlySpool {
    root_path: PathBuf,
    root: File,
    outbox: File,
    acknowledged: File,
    artifacts: File,
    outbox_identity: FileIdentityV1,
    acknowledged_identity: FileIdentityV1,
    artifacts_identity: FileIdentityV1,
    identity: SpoolIdentityV1,
    namespace: SpoolNamespaceV1,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SequenceState {
    next: u64,
    events: BTreeMap<String, u64>,
    #[serde(default)]
    uncertain_occurrences: u64,
    #[serde(default)]
    start_observed: bool,
    #[serde(default)]
    provider_history: Option<ProviderHistoryCursorV1>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    visible_history: BTreeMap<String, VisibleHistoryCursorV1>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    history_starts: BTreeMap<String, HistoryStartCursorV1>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    failed_history: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_capture_mode: Option<crate::change_record::CaptureModeV1>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pinned_identities: BTreeMap<String, SessionAssociationV1>,
    /// Tool calls that named secret files, as (provider tool id, paths) in the order they were
    /// remembered, so a result read later from history (which carries only the id) is withheld
    /// too. Bounded by `MAX_WITHHELD_TOOLS`; the earliest remembered call gives way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    withheld_tools: Vec<(String, Vec<String>)>,
    /// Set before the session's first append-only sequence record. `next` and `events` then hold
    /// only the frozen whole-map allocations of earlier releases, and binaries that know only
    /// that format refuse the state instead of reallocating logged sequences.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    event_log: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderHistoryCursorV1 {
    pub path_digest: String,
    pub file_device: u64,
    pub file_inode: u64,
    pub work_id: String,
    pub generation: i64,
    pub canonical_session_id: String,
    pub offset: u64,
}

/// One explicitly associated Work's progress through a native session. Each Work reads
/// the session independently; a cursor from another Work must never hide its earlier context.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct VisibleHistoryCursorV1 {
    pub harness: crate::change_record::AgentHarnessV1,
    pub file: ProviderHistoryCursorV1,
    pub header_digest: String,
    pub line_number: u64,
    pub model: Option<String>,
    pub questions: crate::hub::session_waiting::QuestionSnapshot,
    pub questions_complete: bool,
}

/// Metadata-only evidence that this native file explicitly started one Work.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryStartCursorV1 {
    pub harness: crate::change_record::AgentHarnessV1,
    pub file: ProviderHistoryCursorV1,
    pub header_digest: String,
    pub line_number: u64,
    pub authorized: bool,
    pub pending_calls: std::collections::BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ObservedOrderStateV1 {
    version: u8,
    next: u64,
    orders: BTreeMap<String, u64>,
}

struct SpoolLock(File);
struct DirectoryClaim(File);

pub(crate) struct RecipeFenceGuard(File);
pub(crate) struct ManagedCaptureGuard(File);
pub(crate) struct VisibleHistoryGuard {
    _claim: DirectoryClaim,
}

impl DirectoryClaim {
    fn lock(directory: File) -> Result<Self> {
        // SAFETY: `directory` is an owned directory descriptor and remains live in the guard.
        if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(directory))
    }
}

impl Drop for DirectoryClaim {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains owned by `self.0` for this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Drop for SpoolLock {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains owned by `self.0` for this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Drop for RecipeFenceGuard {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains owned by `self.0` for this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Drop for ManagedCaptureGuard {
    fn drop(&mut self) {
        // SAFETY: the descriptor remains owned by `self.0` for this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl ReadOnlySpool {
    pub(crate) fn open(root: impl AsRef<Path>, repository: &str) -> Result<Self> {
        let root = root.as_ref();
        if !root.is_absolute() {
            return Err(CaptureError::Invalid(
                "capture spool directory must be absolute".into(),
            ));
        }
        if !bounded_text(repository, 1_024) {
            return Err(CaptureError::Invalid(
                "capture repository namespace is invalid".into(),
            ));
        }

        let root_directory = open_private_directory(root)?;
        validate_private_metadata(&root_directory.metadata()?, "capture spool root")?;
        let root_identity = file_identity(&root_directory)?;
        if path_identity(root)? != root_identity {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool directory changed during read-only open"
                    .into(),
            ));
        }

        let format: SpoolIdentityV1 = serde_json::from_slice(&read_private_bounded_at(
            &root_directory,
            OsStr::new("capture-spool-v4.json"),
            MAX_DEFERRED_BYTES,
        )?)?;
        validate_format_v4(&format)?;
        if format.root != root_identity {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool root identity changed".into(),
            ));
        }
        for (name, expected) in [
            (OsStr::new("spool.lock"), format.spool_lock),
            (OsStr::new("managed-capture.lock"), format.managed_lock),
        ] {
            let lock = openat_private_regular_read_only(&root_directory, name)?;
            if file_identity(&lock)? != expected {
                return Err(CaptureError::Conflict(format!(
                    "spool_v4_identity_mismatch: {} identity changed",
                    name.to_string_lossy()
                )));
            }
        }

        let namespace: SpoolNamespaceV1 = serde_json::from_slice(&read_private_bounded_at(
            &root_directory,
            OsStr::new("namespace-v1.json"),
            MAX_DEFERRED_BYTES,
        )?)?;
        validate_namespace(&namespace)?;
        if namespace.repository != repository {
            return Err(CaptureError::Conflict(
                "capture spool namespace does not match the selected repository".into(),
            ));
        }

        let open_directory = |name: &'static str| -> Result<File> {
            let directory = openat_file(
                &root_directory,
                OsStr::new(name),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )?;
            validate_private_metadata(
                &directory.metadata()?,
                &format!("capture directory {name}"),
            )?;
            Ok(directory)
        };
        let outbox = open_directory("outbox")?;
        let acknowledged = open_directory("acknowledged")?;
        let artifacts = open_directory("artifacts")?;
        let outbox_identity = file_identity(&outbox)?;
        let acknowledged_identity = file_identity(&acknowledged)?;
        let artifacts_identity = file_identity(&artifacts)?;

        // A valid v4 spool always has this state. Reading it here rejects partial initialization
        // without running the writer's recovery path.
        let compaction: CompactionStateV1 = serde_json::from_slice(&read_private_bounded_at(
            &root_directory,
            OsStr::new("compaction-v1.json"),
            MAX_READ_ONLY_COMPACTION_BYTES,
        )?)?;
        if compaction.entries.len() > MAX_READ_ONLY_ENVELOPES
            || !valid_compaction_state(&compaction)
        {
            return Err(CaptureError::Invalid(
                "capture compaction index is invalid".into(),
            ));
        }

        Ok(Self {
            root_path: root.to_owned(),
            root: root_directory,
            outbox,
            acknowledged,
            artifacts,
            outbox_identity,
            acknowledged_identity,
            artifacts_identity,
            identity: format,
            namespace,
        })
    }

    fn verify_pinned_identity(&self) -> Result<()> {
        if file_identity(&self.root)? != self.identity.root
            || path_identity(&self.root_path)? != self.identity.root
        {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: pinned capture spool identity changed".into(),
            ));
        }
        for (name, pinned, expected) in [
            ("outbox", &self.outbox, self.outbox_identity),
            (
                "acknowledged",
                &self.acknowledged,
                self.acknowledged_identity,
            ),
            ("artifacts", &self.artifacts, self.artifacts_identity),
        ] {
            if file_identity(pinned)? != expected {
                return Err(CaptureError::Conflict(
                    "spool_v4_identity_mismatch: pinned capture directory changed".into(),
                ));
            }
            let current = openat_file(
                &self.root,
                OsStr::new(name),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )?;
            validate_private_metadata(&current.metadata()?, &format!("capture directory {name}"))?;
            if file_identity(&current)? != expected {
                return Err(CaptureError::Conflict(format!(
                    "spool_v4_identity_mismatch: capture directory {name} was replaced"
                )));
            }
        }
        let namespace: SpoolNamespaceV1 = serde_json::from_slice(&read_private_bounded_at(
            &self.root,
            OsStr::new("namespace-v1.json"),
            MAX_DEFERRED_BYTES,
        )?)?;
        validate_namespace(&namespace)?;
        if namespace != self.namespace {
            return Err(CaptureError::Conflict(
                "capture spool namespace changed after read-only open".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn projection(&self) -> Result<ReadOnlySpoolProjection> {
        self.verify_pinned_identity()?;
        let deadline = Instant::now()
            .checked_add(READ_ONLY_SCAN_TIMEOUT)
            .ok_or_else(|| CaptureError::Limit("evidence scan deadline overflowed".into()))?;
        let compaction_bytes = read_private_bounded_at(
            &self.root,
            OsStr::new("compaction-v1.json"),
            MAX_READ_ONLY_COMPACTION_BYTES,
        )?;
        let mut total_bytes = compaction_bytes.len() as u64;
        let compaction: CompactionStateV1 = serde_json::from_slice(&compaction_bytes)?;
        if compaction.entries.len() > MAX_READ_ONLY_ENVELOPES
            || !valid_compaction_state(&compaction)
        {
            return Err(CaptureError::Limit(
                "capture compaction index exceeds the evidence projection bound".into(),
            ));
        }
        let outbox_names =
            read_only_directory_entry_names(&self.outbox, MAX_READ_ONLY_ENVELOPES, deadline)?;
        let acknowledged_names =
            read_only_directory_entry_names(&self.acknowledged, MAX_READ_ONLY_ENVELOPES, deadline)?;
        let acknowledged_keys: BTreeSet<Vec<u8>> = acknowledged_names
            .iter()
            .map(|name| name.as_bytes().to_vec())
            .collect();
        let mut retained = BTreeMap::<String, ReadOnlyEnvelope>::new();
        for name in &outbox_names {
            check_read_only_deadline(deadline)?;
            let name = name.to_str().ok_or_else(|| {
                CaptureError::Invalid("capture outbox filename is not UTF-8".into())
            })?;
            if owned_temp_target(name)
                .is_some_and(|target| target.strip_suffix(".json").is_some_and(valid_digest))
            {
                continue;
            }
            let key = name.strip_suffix(".json").ok_or_else(|| {
                CaptureError::Invalid("capture outbox filename is invalid".into())
            })?;
            if !valid_digest(key) {
                return Err(CaptureError::Invalid(
                    "capture outbox identity is invalid".into(),
                ));
            }
            let bytes = read_private_bounded_at(
                &self.outbox,
                OsStr::new(name),
                MAX_READ_ONLY_ENVELOPE_BYTES,
            )?;
            total_bytes = total_bytes
                .checked_add(bytes.len() as u64)
                .filter(|total| *total <= MAX_READ_ONLY_TOTAL_BYTES)
                .ok_or_else(|| {
                    CaptureError::Limit(
                        "capture evidence projection exceeds its aggregate byte bound".into(),
                    )
                })?;
            let envelope: CaptureEnvelopeV1 = serde_json::from_slice(&bytes)?;
            envelope
                .validate()
                .map_err(|error| CaptureError::Invalid(error.to_string()))?;
            if envelope_key(&envelope) != key {
                return Err(CaptureError::Conflict(
                    "retained envelope filename does not match its identity".into(),
                ));
            }
            let state = if acknowledged_keys.contains(key.as_bytes()) {
                let marker = read_private_bounded_at(&self.acknowledged, OsStr::new(key), 64)?;
                total_bytes = total_bytes
                    .checked_add(marker.len() as u64)
                    .filter(|total| *total <= MAX_READ_ONLY_TOTAL_BYTES)
                    .ok_or_else(|| {
                        CaptureError::Limit(
                            "capture evidence projection exceeds its aggregate byte bound".into(),
                        )
                    })?;
                if marker != sha256(&bytes).as_bytes() {
                    return Err(CaptureError::Conflict(
                        "acknowledgement differs from the retained envelope".into(),
                    ));
                }
                ReadOnlyEnvelopeState::Acknowledged
            } else {
                ReadOnlyEnvelopeState::Pending
            };
            if retained
                .insert(key.to_owned(), ReadOnlyEnvelope { envelope, state })
                .is_some()
            {
                return Err(CaptureError::Conflict(
                    "capture spool contains duplicate envelope identities".into(),
                ));
            }
        }

        let mut compacted_event_batches_unattributed = 0usize;
        for (key, compacted) in compaction.entries {
            check_read_only_deadline(deadline)?;
            let Some(envelope) = compacted.envelope else {
                compacted_event_batches_unattributed =
                    compacted_event_batches_unattributed.saturating_add(1);
                continue;
            };
            if let Some(existing) = retained.get(&key) {
                if sha256(&serde_json::to_vec(&existing.envelope)?) != compacted.digest {
                    return Err(CaptureError::Conflict(
                        "compacted envelope differs from retained bytes".into(),
                    ));
                }
                continue;
            }
            retained.insert(
                key,
                ReadOnlyEnvelope {
                    envelope,
                    state: ReadOnlyEnvelopeState::Compacted,
                },
            );
            if retained.len() > MAX_READ_ONLY_ENVELOPES {
                return Err(CaptureError::Limit(
                    "capture evidence projection contains too many retained envelopes".into(),
                ));
            }
        }

        let final_outbox_names =
            read_only_directory_entry_names(&self.outbox, MAX_READ_ONLY_ENVELOPES, deadline)?;
        let final_acknowledged_names =
            read_only_directory_entry_names(&self.acknowledged, MAX_READ_ONLY_ENVELOPES, deadline)?;
        let final_compaction_bytes = read_private_bounded_at(
            &self.root,
            OsStr::new("compaction-v1.json"),
            MAX_READ_ONLY_COMPACTION_BYTES,
        )?;
        total_bytes = total_bytes
            .checked_add(final_compaction_bytes.len() as u64)
            .filter(|total| *total <= MAX_READ_ONLY_TOTAL_BYTES)
            .ok_or_else(|| {
                CaptureError::Limit(
                    "capture evidence projection exceeds its aggregate byte bound".into(),
                )
            })?;
        debug_assert!(total_bytes <= MAX_READ_ONLY_TOTAL_BYTES);
        let projected_events = retained.values().try_fold(0usize, |total, retained| {
            let events = match &retained.envelope {
                CaptureEnvelopeV1::EventBatch(batch) => batch.events.len(),
                CaptureEnvelopeV1::ActionStart(_)
                | CaptureEnvelopeV1::ActionFinish(_)
                | CaptureEnvelopeV1::Usage(_) => 0,
            };
            total
                .checked_add(events)
                .filter(|count| *count <= MAX_READ_ONLY_EVENTS)
                .ok_or_else(|| {
                    CaptureError::Limit(
                        "capture evidence projection contains too many retained events".into(),
                    )
                })
        })?;
        debug_assert!(projected_events <= MAX_READ_ONLY_EVENTS);
        check_read_only_deadline(deadline)?;
        self.verify_pinned_identity()?;
        if final_outbox_names != outbox_names
            || final_acknowledged_names != acknowledged_names
            || final_compaction_bytes != compaction_bytes
        {
            return Err(CaptureError::Conflict(
                "capture spool changed during evidence projection; retry the read".into(),
            ));
        }

        let mut envelopes: Vec<_> = retained.into_values().collect();
        envelopes.sort_by(|left, right| {
            delivery_key(&left.envelope).cmp(&delivery_key(&right.envelope))
        });
        Ok(ReadOnlySpoolProjection {
            envelopes,
            compacted_event_batches_unattributed,
        })
    }

    pub(crate) fn read_artifact(
        &self,
        reference: &ArtifactRefV1,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        self.verify_pinned_identity()?;
        if reference.availability != ContentAvailabilityV1::Local {
            return Err(CaptureError::NotFound(
                "artifact is not recorded as locally available".into(),
            ));
        }
        if reference.size_bytes > max_bytes {
            return Err(CaptureError::Limit(
                "artifact reference exceeds the evidence read bound".into(),
            ));
        }
        let bytes = read_private_bounded_at(
            &self.artifacts,
            OsStr::new(&reference.digest),
            reference.size_bytes,
        )?;
        if bytes.len() as u64 != reference.size_bytes || sha256(&bytes) != reference.digest {
            return Err(CaptureError::Conflict(
                "local artifact failed size or digest verification".into(),
            ));
        }
        self.verify_pinned_identity()?;
        Ok(bytes)
    }
}

impl LocalSpool {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_limits(root, SpoolLimits::default())
    }

    pub fn open_with_limits(root: impl AsRef<Path>, limits: SpoolLimits) -> Result<Self> {
        Self::open_with_limits_inner(root.as_ref(), limits, None)
    }

    /// Opens a persisted binding only when its complete v4 inode identity still matches. The
    /// expected comparison happens under the directory claim before recovery or any other write.
    pub fn open_with_limits_expected(
        root: impl AsRef<Path>,
        limits: SpoolLimits,
        expected: SpoolIdentityV1,
    ) -> Result<Self> {
        Self::open_with_limits_inner(root.as_ref(), limits, Some(expected))
    }

    fn open_with_limits_inner(
        root: &Path,
        limits: SpoolLimits,
        expected: Option<SpoolIdentityV1>,
    ) -> Result<Self> {
        if !root.is_absolute() {
            return Err(CaptureError::Invalid(
                "capture spool directory must be absolute".into(),
            ));
        }
        limits.validate()?;
        match fs::symlink_metadata(root) {
            Ok(metadata) => {
                if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
                    return Err(CaptureError::Invalid(
                        "capture spool path is not a private directory".into(),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if expected.is_some() {
                    return Err(CaptureError::Conflict(
                        "spool_v4_identity_mismatch: persisted capture spool path is missing"
                            .into(),
                    ));
                }
                if limits.max_records < 6 {
                    return Err(CaptureError::Limit(
                        "capture spool limits cannot admit its fixed v4 metadata".into(),
                    ));
                }
                private_directory(root)?;
            }
            Err(error) => return Err(error.into()),
        }

        let root_directory = open_private_directory(root)?;
        let directory_claim = DirectoryClaim::lock(root_directory)?;
        validate_private_metadata(&directory_claim.0.metadata()?, "capture spool root")?;
        let observed_root = file_identity(&directory_claim.0)?;
        if path_identity(root)? != observed_root {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool directory changed during open".into(),
            ));
        }
        let root_is_empty = directory_entry_names(&directory_claim.0)?.is_empty();

        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|_| {
            CaptureError::Invalid("capture observation-scope randomness unavailable".into())
        })?;
        let observation_scope = serde_json::to_vec(&ObservationScopeV1 {
            version: 1,
            id: random.iter().map(|byte| format!("{byte:02x}")).collect(),
        })?;
        let compaction = serde_json::to_vec(&CompactionStateV1 {
            version: 1,
            ..CompactionStateV1::default()
        })?;
        let order = serde_json::to_vec(&ObservedOrderStateV1 {
            version: 1,
            next: 1,
            orders: BTreeMap::new(),
        })?;
        const FORMAT_V4_ADMISSION_BYTES: u64 = 1_024;
        let initial_records = 6usize;
        let initial_bytes = compaction
            .len()
            .saturating_add(order.len())
            .saturating_add(observation_scope.len())
            .saturating_add(FORMAT_V4_ADMISSION_BYTES as usize) as u64;

        let format_path = root.join("capture-spool-v4.json");
        let format = match read_bounded_at(
            &directory_claim.0,
            OsStr::new("capture-spool-v4.json"),
            MAX_DEFERRED_BYTES,
        ) {
            Ok(bytes) => {
                let format: SpoolIdentityV1 = serde_json::from_slice(&bytes)?;
                validate_format_v4(&format)?;
                validate_bound_layout(root, &directory_claim.0, &format)?;
                if expected.is_some_and(|expected| expected != format) {
                    return Err(CaptureError::Conflict(
                        "spool_v4_identity_mismatch: persisted capture spool identity changed"
                            .into(),
                    ));
                }
                format
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                if expected.is_some() {
                    return Err(CaptureError::Conflict(
                        "spool_v4_identity_mismatch: persisted capture spool identity is missing"
                            .into(),
                    ));
                }
                if !root_is_empty {
                    return Err(CaptureError::Conflict(
                        "spool_legacy_format: capture spool has no valid v4 identity commit; inspect and export it before selecting a new empty path"
                            .into(),
                    ));
                }
                if initial_records > limits.max_records || initial_bytes > limits.max_total_bytes {
                    return Err(CaptureError::Limit(
                        "capture spool limits cannot admit its fixed private metadata".into(),
                    ));
                }
                #[cfg(test)]
                if let Some((_, barrier)) = INIT_BEFORE_MUTATION_BARRIER
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|(target, _)| target == root)
                {
                    barrier.wait();
                    barrier.wait();
                }
                if !directory_entry_names(&directory_claim.0)?.is_empty() {
                    return Err(CaptureError::Conflict(
                        "spool_legacy_format: capture spool changed before v4 initialization"
                            .into(),
                    ));
                }
                for name in SPOOL_DIRECTORIES {
                    private_directory(&root.join(name))?;
                }
                let spool_lock = create_private_lock_file(&root.join("spool.lock"))?;
                let managed_lock = create_private_lock_file(&root.join("managed-capture.lock"))?;
                atomic_write(&root.join("compaction-v1.json"), &compaction)?;
                atomic_write(&root.join("order-v1.json"), &order)?;
                atomic_write(&root.join("observation-scope-v1.json"), &observation_scope)?;
                File::open(root)?.sync_all()?;
                let format = SpoolIdentityV1 {
                    version: 4,
                    root: observed_root,
                    spool_lock: file_identity(&spool_lock)?,
                    managed_lock: file_identity(&managed_lock)?,
                };
                let format_bytes = serde_json::to_vec(&format)?;
                if format_bytes.len() as u64 > FORMAT_V4_ADMISSION_BYTES {
                    return Err(CaptureError::Limit(
                        "capture spool v4 identity commit exceeds its admitted bound".into(),
                    ));
                }
                validate_pristine_v4_layout(&directory_claim.0)?;
                validate_private_authority_layout(&directory_claim.0, true)?;
                // The v4 identity marker is the final durable initialization commit. A crash
                // before this point leaves an inspect-only partial root and is never migrated.
                atomic_write(&format_path, &format_bytes)?;
                File::open(root)?.sync_all()?;
                format
            }
            Err(error) => return Err(error),
        };
        drop(directory_claim);

        let spool = Self {
            root: root.to_owned(),
            limits,
            identity: format,
            compaction_cache: Arc::default(),
            sequence_log_cache: Arc::default(),
        };
        {
            let _lock = spool.lock()?;
            recover_spool_temps(&spool.root, spool.limits)?;
            spool.recover_retention_eviction()?;
            recover_compacted_remainders(&spool)?;
        }
        Ok(spool)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn compaction_state(&self) -> Result<Arc<CompactionStateV1>> {
        load_compaction_state_cached(
            &self.root,
            self.limits.max_total_bytes,
            Some(&self.compaction_cache),
        )
    }

    pub fn identity(&self) -> SpoolIdentityV1 {
        self.identity
    }

    /// Acquires live caller exclusion for one stable configured-recipe fence. The permanent lock
    /// inode and immutable root binding are never used as evidence that an arbitrary child ended.
    pub(crate) fn try_recipe_fence(
        &self,
        reservation: &RecipeAttemptReservationV1,
    ) -> Result<Option<RecipeFenceGuard>> {
        validate_recipe_attempt_reservation(reservation)?;
        let scope_id = recipe_lock_scope_id(
            &reservation.root_path,
            &reservation.repository,
            &reservation.worktree_id,
        );
        let directory = self.root.join("recipe-fences");
        let binding_path = directory.join(format!("{scope_id}.json"));
        let lock_path = directory.join(format!("{scope_id}.lock"));
        let file = {
            let _global = self.lock()?;
            for name in regular_file_names(&directory, self.limits.max_records)? {
                if !name.ends_with(".json") || name == format!("{scope_id}.json") {
                    continue;
                }
                let bytes = read_bounded(&directory.join(name), MAX_DEFERRED_BYTES)?;
                let retained: RecipeFenceBindingV1 = serde_json::from_slice(&bytes)?;
                validate_recipe_fence_binding(&retained)?;
                if retained.version == 1
                    && retained.root_path == reservation.root_path
                    && retained.repository == reservation.repository
                    && retained.worktree_id == reservation.worktree_id
                {
                    return Err(CaptureError::Conflict(
                        "legacy configured-recipe fence is inspect/export only and cannot run from this checkout"
                            .into(),
                    ));
                }
            }
            if !lock_path.exists() {
                self.reserve(0, 1)?;
            }
            let file = open_private_lock_file(&lock_path)?;
            let metadata = file.metadata()?;
            if !metadata.file_type().is_file() {
                return Err(CaptureError::Conflict(
                    "configured recipe lock is not a regular file".into(),
                ));
            }
            let binding = RecipeFenceBindingV1 {
                version: 2,
                fence_id: scope_id,
                repository: reservation.repository.clone(),
                worktree_id: reservation.worktree_id.clone(),
                root_path: reservation.root_path.clone(),
                lock_device: metadata.dev(),
                lock_inode: metadata.ino(),
                work_id: None,
                root_device: None,
                root_inode: None,
                recipe_id: None,
            };
            validate_recipe_fence_binding(&binding)?;
            match read_bounded(&binding_path, MAX_DEFERRED_BYTES) {
                Ok(bytes) => {
                    let retained: RecipeFenceBindingV1 = serde_json::from_slice(&bytes)?;
                    validate_recipe_fence_binding(&retained)?;
                    if retained != binding {
                        return Err(CaptureError::Conflict(
                            "configured recipe root identity differs from its retained fence"
                                .into(),
                        ));
                    }
                }
                Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    let bytes = serde_json::to_vec(&binding)?;
                    self.reserve(bytes.len() as u64, 1)?;
                    atomic_write(&binding_path, &bytes)?;
                }
                Err(error) => return Err(error),
            }
            file
        };
        // SAFETY: `file` owns a stable private descriptor; nonblocking flock is advisory caller
        // exclusion only and is never interpreted as child liveness or termination evidence.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error.into());
        }
        {
            let _global = self.lock()?;
            let current = open_existing_private_file(&lock_path)?;
            if file_identity(&current)? != file_identity(&file)? {
                return Err(CaptureError::Conflict(
                    "configured recipe lock was replaced during acquisition".into(),
                ));
            }
        }
        Ok(Some(RecipeFenceGuard(file)))
    }

    /// Returns the durable random identity of this local observation scope. Orders are comparable
    /// only when this value and the canonical session/generation all match.
    pub fn observation_scope_id(&self) -> Result<String> {
        let _lock = self.lock()?;
        let scope = load_observation_scope(&self.root)?;
        Ok(scope.id)
    }

    pub(crate) fn retain_managed_invocation(
        &self,
        marker: &ManagedInvocationV1,
    ) -> Result<AppendOutcome> {
        validate_managed_invocation(marker)?;
        let path = self
            .root
            .join("managed-invocations")
            .join(format!("{}.json", marker.marker_id));
        let bytes = serde_json::to_vec(marker)?;
        let _lock = self.lock()?;
        match read_bounded(&path, MAX_DEFERRED_BYTES) {
            Ok(existing) => {
                let existing: ManagedInvocationV1 = serde_json::from_slice(&existing)?;
                validate_managed_invocation(&existing)?;
                if existing == *marker {
                    Ok(AppendOutcome::Duplicate)
                } else {
                    Err(CaptureError::Conflict(
                        "managed invocation identity was reused with different facts".into(),
                    ))
                }
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                self.reserve(bytes.len() as u64, 1)?;
                atomic_write(&path, &bytes)?;
                Ok(AppendOutcome::Stored)
            }
            Err(error) => Err(error),
        }
    }

    /// Verifies the initialization-only v4 identity commit. This never creates or migrates it.
    pub(crate) fn ensure_v4_mutation_identity(&self) -> Result<()> {
        let _lock = self.lock()?;
        Ok(())
    }

    /// Serializes all state transitions for native managed occurrences. This is live caller
    /// exclusion only and is never evidence that an arbitrary child process terminated.
    pub(crate) fn lock_managed_capture(&self) -> Result<ManagedCaptureGuard> {
        let file =
            self.acquire_bound_lock("managed-capture.lock", self.identity.managed_lock, false)?;
        Ok(ManagedCaptureGuard(file))
    }

    /// Source-page exclusion is separate from managed capture and spool state locks.
    pub(crate) fn lock_visible_history(&self) -> Result<VisibleHistoryGuard> {
        let root = DirectoryClaim::lock(open_private_directory(&self.root)?)?;
        self.validate_identity_claim(&root.0)?;
        let directory = openat_file(
            &root.0,
            OsStr::new("sessions"),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        let identity = file_identity(&directory)?;
        drop(root);
        let claim = DirectoryClaim::lock(directory)?;
        let root = DirectoryClaim::lock(open_private_directory(&self.root)?)?;
        self.validate_identity_claim(&root.0)?;
        let current = openat_file(
            &root.0,
            OsStr::new("sessions"),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        if file_identity(&current)? != identity {
            return Err(CaptureError::Conflict(
                "native history lock directory changed".into(),
            ));
        }
        Ok(VisibleHistoryGuard { _claim: claim })
    }

    pub(crate) fn visible_history_failed(&self, session: &str, key: &str) -> Result<bool> {
        validate_session_key(session, "visible-history")?;
        let _lock = self.lock()?;
        Ok(load_sequence_state(&self.session_state_path(session))?
            .failed_history
            .contains(key))
    }

    pub(crate) fn fail_visible_history(&self, session: &str, key: &str) -> Result<()> {
        validate_session_key(session, "visible-history")?;
        if !valid_digest(key) {
            return Err(CaptureError::Invalid(
                "native history failure key is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        let path = self.session_state_path(session);
        let mut state = load_sequence_state(&path)?;
        if !state.failed_history.contains(key) && state.failed_history.len() >= 256 {
            return Err(CaptureError::Limit(
                "native history failure association limit reached".into(),
            ));
        }
        state.failed_history.insert(key.to_owned());
        save_sequence_state(&path, &state, self)
    }

    pub(crate) fn managed_invocation_for_occurrence(
        &self,
        observed_session_id: &str,
        tool_use_id: &str,
    ) -> Result<Option<ManagedInvocationV1>> {
        if !bounded_identifier(observed_session_id, 255) || !bounded_identifier(tool_use_id, 255) {
            return Err(CaptureError::Invalid(
                "managed invocation occurrence identity is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        let mut matched = None;
        for name in regular_file_names(
            &self.root.join("managed-invocations"),
            self.limits.max_records,
        )? {
            let bytes = read_bounded(
                &self.root.join("managed-invocations").join(name),
                MAX_DEFERRED_BYTES,
            )?;
            let marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
            validate_managed_invocation(&marker)?;
            if marker.observed_session_id == observed_session_id
                && marker.tool_use_id == tool_use_id
            {
                if matched.is_some() {
                    return Err(CaptureError::Conflict(
                        "managed invocation occurrence has multiple retained bindings".into(),
                    ));
                }
                matched = Some(marker);
            }
        }
        Ok(matched)
    }

    pub(crate) fn managed_invocation_by_id(
        &self,
        marker_id: &str,
    ) -> Result<Option<ManagedInvocationV1>> {
        if !valid_digest(marker_id) {
            return Err(CaptureError::Invalid(
                "managed invocation marker identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("managed-invocations")
            .join(format!("{marker_id}.json"));
        let _lock = self.lock()?;
        match read_bounded(&path, MAX_DEFERRED_BYTES) {
            Ok(bytes) => {
                let marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
                validate_managed_invocation(&marker)?;
                if marker.marker_id != marker_id {
                    return Err(CaptureError::Conflict(
                        "managed invocation filename differs from its identity".into(),
                    ));
                }
                Ok(Some(marker))
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn occurrence_receipt(
        &self,
        observed_session_id: &str,
        tool_use_id: &str,
    ) -> Result<Option<NativeOccurrenceReceiptV1>> {
        if !bounded_identifier(observed_session_id, 255) || !bounded_identifier(tool_use_id, 255) {
            return Err(CaptureError::Invalid(
                "native occurrence identity is invalid".into(),
            ));
        }
        let marker_id = sha256(format!("{observed_session_id}\0{tool_use_id}").as_bytes());
        let _lock = self.lock()?;
        let state = self.compaction_state()?;
        let receipt = state.native_occurrences.get(&marker_id).cloned();
        if receipt.as_ref().is_some_and(|receipt| {
            !validate_occurrence_receipt(receipt)
                || receipt.observed_session_id != observed_session_id
                || receipt.tool_use_id != tool_use_id
        }) {
            return Err(CaptureError::Conflict(
                "compacted native occurrence identity is invalid".into(),
            ));
        }
        if let Some(receipt) = receipt.as_ref() {
            cleanup_compacted_occurrence_marker(&self.root, receipt)?;
        }
        Ok(receipt)
    }

    pub(crate) fn recipe_attempt_references_marker(&self, marker_id: &str) -> Result<bool> {
        if !valid_digest(marker_id) {
            return Err(CaptureError::Invalid(
                "native occurrence marker identity is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        Ok(recipe_attempt_markers(&self.root, self.limits.max_records)?.contains(marker_id))
    }

    /// Revalidates the admitted managed Pre and writes the configured ActionStart while holding
    /// the managed occurrence guard. The guard is released before the child is spawned.
    pub(crate) fn admit_configured_start(
        &self,
        attempt: &RecipeAttemptV1,
        start: ActionStartV1,
    ) -> Result<ActionStartV1> {
        validate_recipe_attempt(attempt)?;
        let _managed = self.lock_managed_capture()?;
        let marker_path = self
            .root
            .join("managed-invocations")
            .join(format!("{}.json", attempt.marker_id));
        let marker: ManagedInvocationV1 = {
            let _lock = self.lock()?;
            serde_json::from_slice(&read_bounded(&marker_path, MAX_DEFERRED_BYTES)?)?
        };
        validate_managed_invocation(&marker)?;
        if marker.marker_id != attempt.marker_id
            || marker.version != 4
            || marker.route != Some(NativeOccurrenceRouteV1::Managed)
            || marker.pre_fingerprint.is_none()
            || marker.source.as_ref() != Some(&start.source)
        {
            return Err(CaptureError::Conflict(
                "configured recipe start differs from its durable managed Pre claim".into(),
            ));
        }
        let pre_operation_id = format!("managed:event:{}:pre", marker.marker_id);
        if !matches!(
            self.replayable_event_batch(&pre_operation_id)?,
            Some(CaptureBatchV1 { .. })
        ) {
            return Err(CaptureError::Conflict(
                "configured recipe invocation has no durable admitted Pre facts".into(),
            ));
        }
        if self
            .action_start(&format!("native:start:{}", marker.marker_id))?
            .is_some()
            || self
                .action_finish(&format!("native:finish:{}", marker.marker_id))?
                .is_some()
        {
            return Err(CaptureError::Conflict(
                "managed occurrence already entered generic fallback".into(),
            ));
        }
        let retained_attempt = self.recipe_attempt(&attempt.fence_id)?.ok_or_else(|| {
            CaptureError::Conflict("configured recipe attempt disappeared".into())
        })?;
        if retained_attempt != *attempt {
            return Err(CaptureError::Conflict(
                "configured recipe attempt changed before start admission".into(),
            ));
        }
        let (_, start) = self.append_action_start_ordered(start)?;
        Ok(start)
    }

    pub(crate) fn bind_managed_phase(
        &self,
        marker_id: &str,
        phase: &str,
        fingerprint: &str,
    ) -> Result<ManagedInvocationV1> {
        if !valid_digest(marker_id)
            || !matches!(phase, "pre" | "post")
            || !valid_digest(fingerprint)
        {
            return Err(CaptureError::Invalid(
                "managed phase identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("managed-invocations")
            .join(format!("{marker_id}.json"));
        let _lock = self.lock()?;
        let bytes = read_bounded(&path, MAX_DEFERRED_BYTES)?;
        let mut marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
        validate_managed_invocation(&marker)?;
        if marker.version != 4 || marker.marker_id != marker_id {
            return Err(CaptureError::Conflict(
                "legacy managed invocation is inspect/export only".into(),
            ));
        }
        let retained = if phase == "pre" {
            &mut marker.pre_fingerprint
        } else {
            &mut marker.post_fingerprint
        };
        match retained {
            Some(existing) if existing != fingerprint => {
                return Err(CaptureError::Conflict(
                    "managed provider occurrence phase was replayed with different native facts"
                        .into(),
                ));
            }
            Some(_) => return Ok(marker),
            None => *retained = Some(fingerprint.to_owned()),
        }
        let replacement = serde_json::to_vec(&marker)?;
        self.reserve_replace(&path, replacement.len() as u64)?;
        atomic_replace(&path, &replacement)?;
        Ok(marker)
    }

    pub(crate) fn enrich_managed_invocation_source(
        &self,
        marker_id: &str,
        source: SourceBindingV1,
    ) -> Result<ManagedInvocationV1> {
        if !valid_digest(marker_id) {
            return Err(CaptureError::Invalid(
                "managed invocation marker identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("managed-invocations")
            .join(format!("{marker_id}.json"));
        let _lock = self.lock()?;
        let bytes = read_bounded(&path, MAX_DEFERRED_BYTES)?;
        let mut marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
        validate_managed_invocation(&marker)?;
        if marker.version != 4 || marker.marker_id != marker_id {
            return Err(CaptureError::Conflict(
                "legacy managed invocation is inspect/export only".into(),
            ));
        }
        match marker.source.as_ref() {
            Some(existing) if existing != &source => {
                return Err(CaptureError::Conflict(
                    "managed invocation source differs from its retained original".into(),
                ));
            }
            Some(_) => return Ok(marker),
            None => marker.source = Some(source),
        }
        let replacement = serde_json::to_vec(&marker)?;
        self.reserve_replace(&path, replacement.len() as u64)?;
        atomic_replace(&path, &replacement)?;
        Ok(marker)
    }

    /// Returns the full retained event facts needed to replay a native occurrence or a
    /// provider-history gap across the following durable state transition and compaction.
    pub(crate) fn replayable_event_batch(
        &self,
        operation_id: &str,
    ) -> Result<Option<CaptureBatchV1>> {
        if !replayable_event_operation(operation_id) {
            return Err(CaptureError::Invalid(
                "replayable event operation identity is invalid".into(),
            ));
        }
        let key = envelope_key_parts("event", operation_id);
        let _lock = self.lock()?;
        let path = self.root.join("outbox").join(format!("{key}.json"));
        match read_bounded(&path, self.limits.max_total_bytes) {
            Ok(bytes) => {
                let envelope: CaptureEnvelopeV1 = serde_json::from_slice(&bytes)?;
                envelope
                    .validate()
                    .map_err(|error| CaptureError::Invalid(error.to_string()))?;
                match envelope {
                    CaptureEnvelopeV1::EventBatch(batch) if batch.operation_id == operation_id => {
                        Ok(Some(batch))
                    }
                    _ => Err(CaptureError::Conflict(
                        "replayable event identity has the wrong retained envelope".into(),
                    )),
                }
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                let state = self.compaction_state()?;
                let Some(compacted) = state.entries.get(&key) else {
                    return Ok(None);
                };
                match compacted.envelope.clone() {
                    Some(CaptureEnvelopeV1::EventBatch(batch))
                        if batch.operation_id == operation_id =>
                    {
                        Ok(Some(batch))
                    }
                    Some(_) => Err(CaptureError::Conflict(
                        "replayable event identity has the wrong compacted envelope".into(),
                    )),
                    None => Err(CaptureError::Conflict(
                        "event replay facts are unavailable; inspect/export the spool and keep it disabled"
                            .into(),
                    )),
                }
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn remove_managed_invocation(&self, marker_id: &str) -> Result<()> {
        if !valid_digest(marker_id) {
            return Err(CaptureError::Invalid(
                "managed invocation marker identity is invalid".into(),
            ));
        }
        let directory = self.root.join("managed-invocations");
        let path = directory.join(format!("{marker_id}.json"));
        let _lock = self.lock()?;
        let bytes = match read_bounded(&path, MAX_DEFERRED_BYTES) {
            Ok(bytes) => bytes,
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
        validate_managed_invocation(&marker)?;
        if marker.version != 4 {
            return Err(CaptureError::Conflict(
                "legacy native occurrence claim requires inspect/export and an explicit new spool identity"
                    .into(),
            ));
        }
        let receipt = occurrence_receipt_from_marker(&marker)?;
        if !validate_occurrence_receipt(&receipt) {
            return Err(CaptureError::Conflict(
                "native occurrence compact receipt is invalid".into(),
            ));
        }
        let compaction_path = self.root.join("compaction-v1.json");
        let mut state = load_compaction_state(&self.root, self.limits.max_total_bytes)?;
        match state.native_occurrences.get(marker_id) {
            Some(existing) if existing != &receipt => {
                return Err(CaptureError::Conflict(
                    "native occurrence compact identity differs from retained claim".into(),
                ));
            }
            Some(_) => {}
            None => {
                state.restore_fifo_order();
                state.occurrence_order.push_back(marker_id.to_owned());
                state
                    .native_occurrences
                    .insert(marker_id.to_owned(), receipt);
                let replacement = state.bounded_bytes(
                    self.limits.max_records.saturating_mul(16).min(65_536),
                    self.limits.max_total_bytes / 2,
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                )?;
                if !state.native_occurrences.contains_key(marker_id) {
                    return Err(CaptureError::Limit(
                        "native occurrence receipt exceeds the compaction bound".into(),
                    ));
                }
                atomic_replace(&compaction_path, &replacement)?;
            }
        }
        #[cfg(test)]
        if FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT.with(std::cell::Cell::get) {
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        fs::remove_file(path)?;
        File::open(directory)?.sync_all()?;
        File::open(&self.root)?.sync_all().map_err(Into::into)
    }

    pub(crate) fn reserve_recipe_attempt(
        &self,
        reservation: &RecipeAttemptReservationV1,
    ) -> Result<(RecipeAttemptV1, bool)> {
        self.ensure_v4_mutation_identity()?;
        validate_recipe_attempt_reservation(reservation)?;
        let _managed = self.lock_managed_capture()?;
        let attempt_path = self
            .root
            .join("recipe-attempts")
            .join(format!("{}.json", reservation.fence_id));
        let _lock = self.lock()?;
        match read_bounded(&attempt_path, MAX_DEFERRED_BYTES) {
            Ok(bytes) => {
                let attempt: RecipeAttemptV1 = serde_json::from_slice(&bytes)?;
                validate_recipe_attempt(&attempt)?;
                validate_recipe_attempt_binding(&attempt, reservation)?;
                return Ok((attempt, false));
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut pending = Vec::new();
        let mut completed = Vec::new();
        let mut unresolved = Vec::new();
        for name in regular_file_names(
            &self.root.join("managed-invocations"),
            self.limits.max_records,
        )? {
            let bytes = read_bounded(
                &self.root.join("managed-invocations").join(&name),
                MAX_DEFERRED_BYTES,
            )?;
            let marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
            validate_managed_invocation(&marker)?;
            if marker.version != 4 || marker.route != Some(NativeOccurrenceRouteV1::Managed) {
                return Err(CaptureError::Conflict(
                    "legacy target-bound managed invocation is inspect/export only".into(),
                ));
            }
            if marker.observed_session_id == reservation.observed_session_id
                && marker.canonical_session_id == reservation.canonical_session_id
                && marker.work_id == reservation.work_id
                && marker.generation == reservation.generation
                && marker.command_digest == reservation.command_digest
                && marker.repository == reservation.repository
                && marker.worktree_id == reservation.worktree_id
                && marker.root_path.as_deref() == Some(reservation.root_path.as_str())
                && marker.root_device == reservation.root_device
                && marker.root_inode == reservation.root_inode
                && marker.setup_digest.as_deref() == Some(reservation.setup_digest.as_str())
                && marker.source.is_some()
                && marker.operation_prefix.is_some()
                && marker.capture_mode.is_some()
            {
                let pre_operation_id = format!("managed:event:{}:pre", marker.marker_id);
                if marker.pre_fingerprint.is_none()
                    || !matches!(
                        retained_envelope(self, "event", &pre_operation_id,)?,
                        Some(CaptureEnvelopeV1::EventBatch(_))
                    )
                {
                    return Err(CaptureError::Conflict(
                        "configured recipe invocation has no durable admitted Pre facts".into(),
                    ));
                }
                let start_operation_id = format!("recipe:start:{}", marker.marker_id);
                let finish_operation_id = format!("recipe:finish:{}", marker.marker_id);
                let start = retained_envelope(self, "start", &start_operation_id)?;
                let finish = retained_envelope(self, "finish", &finish_operation_id)?;
                match (start, finish) {
                    (None, None) => pending.push(marker),
                    (
                        Some(CaptureEnvelopeV1::ActionStart(_)),
                        Some(CaptureEnvelopeV1::ActionFinish(_)),
                    ) => {
                        completed.push(marker);
                    }
                    (Some(CaptureEnvelopeV1::ActionStart(_)), None) => unresolved.push(marker),
                    (None, Some(CaptureEnvelopeV1::ActionFinish(_))) => {
                        return Err(CaptureError::Conflict(
                            "configured recipe finish exists without its managed start".into(),
                        ));
                    }
                    _ => {
                        return Err(CaptureError::Conflict(
                            "configured recipe operation identity has the wrong envelope kind"
                                .into(),
                        ));
                    }
                }
            }
        }
        let mut matches = if !unresolved.is_empty() {
            unresolved
        } else if pending.is_empty() {
            completed
        } else {
            pending
        };
        if matches.len() != 1 {
            return Err(if matches.is_empty() {
                CaptureError::NotFound(
                    "configured recipe has no exact pending managed invocation".into(),
                )
            } else {
                CaptureError::Conflict(
                    "configured recipe has multiple pending managed invocations".into(),
                )
            });
        }
        let marker = matches.pop().expect("one managed invocation match");
        let attempt = RecipeAttemptV1 {
            version: 1,
            fence_id: reservation.fence_id.clone(),
            marker_id: marker.marker_id.clone(),
            work_id: reservation.work_id.clone(),
            generation: reservation.generation,
            observed_session_id: reservation.observed_session_id.clone(),
            canonical_session_id: reservation.canonical_session_id.clone(),
            repository: reservation.repository.clone(),
            worktree_id: reservation.worktree_id.clone(),
            root_path: reservation.root_path.clone(),
            root_device: reservation.root_device,
            root_inode: reservation.root_inode,
            base_ref: reservation.base_ref.clone(),
            recipe_id: reservation.recipe_id.clone(),
            recipe_digest: reservation.recipe_digest.clone(),
            setup_digest: reservation.setup_digest.clone(),
            coverage: reservation.coverage,
            host_id: reservation.host_id.clone(),
            boot_id: reservation.boot_id.clone(),
            start_operation_id: format!("recipe:start:{}", marker.marker_id),
            finish_operation_id: format!("recipe:finish:{}", marker.marker_id),
            action_id: format!("act:{}", marker.marker_id),
            phase: RecipeAttemptPhaseV1::Reserved,
        };
        validate_recipe_attempt(&attempt)?;
        let bytes = serde_json::to_vec(&attempt)?;
        self.reserve(bytes.len() as u64, 1)?;
        atomic_write(&attempt_path, &bytes)?;
        Ok((attempt, true))
    }

    pub(crate) fn mark_recipe_attempt_spawned(
        &self,
        fence_id: &str,
        marker_id: &str,
        pid: u32,
        pgid: u32,
    ) -> Result<()> {
        if !valid_digest(fence_id) || !valid_digest(marker_id) || pid == 0 || pgid == 0 {
            return Err(CaptureError::Invalid(
                "spawned recipe attempt identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("recipe-attempts")
            .join(format!("{fence_id}.json"));
        let _lock = self.lock()?;
        let mut attempt: RecipeAttemptV1 =
            serde_json::from_slice(&read_bounded(&path, MAX_DEFERRED_BYTES)?)?;
        validate_recipe_attempt(&attempt)?;
        if attempt.marker_id != marker_id {
            return Err(CaptureError::Conflict(
                "spawned recipe attempt differs from the retained reservation".into(),
            ));
        }
        match attempt.phase {
            RecipeAttemptPhaseV1::Reserved => {
                attempt.phase = RecipeAttemptPhaseV1::Spawned { pid, pgid };
            }
            RecipeAttemptPhaseV1::Spawned {
                pid: retained_pid,
                pgid: retained_pgid,
            } if retained_pid == pid && retained_pgid == pgid => return Ok(()),
            RecipeAttemptPhaseV1::Spawned { .. } => {
                return Err(CaptureError::Conflict(
                    "spawned recipe process identity changed".into(),
                ));
            }
        }
        let bytes = serde_json::to_vec(&attempt)?;
        self.reserve_replace(&path, bytes.len() as u64)?;
        atomic_replace(&path, &bytes)
    }

    pub(crate) fn recipe_attempt(&self, fence_id: &str) -> Result<Option<RecipeAttemptV1>> {
        if !valid_digest(fence_id) {
            return Err(CaptureError::Invalid(
                "configured recipe fence identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("recipe-attempts")
            .join(format!("{fence_id}.json"));
        let _lock = self.lock()?;
        match read_bounded(&path, MAX_DEFERRED_BYTES) {
            Ok(bytes) => {
                let attempt: RecipeAttemptV1 = serde_json::from_slice(&bytes)?;
                validate_recipe_attempt(&attempt)?;
                Ok(Some(attempt))
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn retained_observed_order(&self, operation_id: &str) -> Result<Option<u64>> {
        if !bounded_identifier(operation_id, 255) {
            return Err(CaptureError::Invalid(
                "observed operation id is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        let state = load_observed_order_state(
            &self.root.join("order-v1.json"),
            self.limits.max_total_bytes,
        )?;
        Ok(state.orders.get(operation_id).copied())
    }

    pub(crate) fn clear_recipe_attempt(&self, attempt: &RecipeAttemptV1) -> Result<()> {
        validate_recipe_attempt(attempt)?;
        let directory = self.root.join("recipe-attempts");
        let path = directory.join(format!("{}.json", attempt.fence_id));
        let _lock = self.lock()?;
        let retained: RecipeAttemptV1 =
            serde_json::from_slice(&read_bounded(&path, MAX_DEFERRED_BYTES)?)?;
        validate_recipe_attempt(&retained)?;
        let mut expected = attempt.clone();
        expected.phase = retained.phase.clone();
        if retained != expected {
            return Err(CaptureError::Conflict(
                "recipe attempt changed before it could be cleared".into(),
            ));
        }
        fs::remove_file(path)?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }

    /// Remembers the last Hub-authoritative target for an observed native session. Deferred
    /// records copy this value when they are created, so a later generation cannot reattribute an
    /// earlier outage.
    pub fn remember_session_association(
        &self,
        observed_session_id: &str,
        canonical_session_id: &str,
        work_id: &str,
        generation: i64,
        parent_session_id: Option<&str>,
        capture_mode: CaptureModeV1,
    ) -> Result<()> {
        let association = SessionAssociationV1 {
            observed_session_id: observed_session_id.to_owned(),
            canonical_session_id: canonical_session_id.to_owned(),
            work_id: work_id.to_owned(),
            generation,
            parent_session_id: parent_session_id.map(str::to_owned),
            capture_mode,
            original_capture_mode: None,
        };
        validate_association(&association)?;
        let path = association_path(&self.root, observed_session_id);
        let _lock = self.lock()?;
        let first = load_sequence_state(&self.session_state_path(observed_session_id))?
            .native_capture_mode
            .or(load_association(&self.root, observed_session_id)?
                .map(|earlier| earlier.first_capture_mode()))
            .unwrap_or(capture_mode);
        let association = SessionAssociationV1 {
            capture_mode: clamp_shared(first, capture_mode),
            original_capture_mode: Some(first),
            ..association
        };
        let bytes = serde_json::to_vec(&association)?;
        if load_association(&self.root, observed_session_id)?.as_ref() == Some(&association) {
            return Ok(());
        }
        self.reserve_replace(&path, bytes.len() as u64)?;
        atomic_replace(&path, &bytes)
    }

    /// Returns the parent session and capture mode that identify this canonical session to the Hub,
    /// pinning the supplied live values the first time the (Work, generation, session) is seen.
    /// The Hub compares both as part of session identity, so a later mode change or a parent id
    /// that appears mid-session must not alter what later batches carry.
    pub fn pin_session_identity(
        &self,
        observed_session_id: &str,
        canonical_session_id: &str,
        work_id: &str,
        generation: i64,
        parent_session_id: Option<&str>,
        capture_mode: CaptureModeV1,
    ) -> Result<(Option<String>, CaptureModeV1)> {
        self.pin_session_identity_mode(
            SessionAssociationV1 {
                observed_session_id: observed_session_id.to_owned(),
                canonical_session_id: canonical_session_id.to_owned(),
                work_id: work_id.to_owned(),
                generation,
                parent_session_id: parent_session_id.map(str::to_owned),
                capture_mode,
                original_capture_mode: Some(capture_mode),
            },
            true,
        )
    }

    /// Pins an explicitly associated Work without changing the native session's default route.
    pub fn pin_associated_session_identity(
        &self,
        observed_session_id: &str,
        canonical_session_id: &str,
        work_id: &str,
        generation: i64,
        parent_session_id: Option<&str>,
        capture_mode: CaptureModeV1,
    ) -> Result<(Option<String>, CaptureModeV1)> {
        self.pin_session_identity_mode(
            SessionAssociationV1 {
                observed_session_id: observed_session_id.to_owned(),
                canonical_session_id: canonical_session_id.to_owned(),
                work_id: work_id.to_owned(),
                generation,
                parent_session_id: parent_session_id.map(str::to_owned),
                capture_mode,
                original_capture_mode: Some(capture_mode),
            },
            false,
        )
    }

    fn pin_session_identity_mode(
        &self,
        mut live: SessionAssociationV1,
        update_route: bool,
    ) -> Result<(Option<String>, CaptureModeV1)> {
        validate_association(&live)?;
        let _lock = self.lock()?;
        let earlier = load_association(&self.root, &live.observed_session_id)?;
        let state_path = self.session_state_path(&live.observed_session_id);
        let mut state = load_sequence_state(&state_path)?;
        let first = state
            .native_capture_mode
            .or(earlier
                .as_ref()
                .map(SessionAssociationV1::first_capture_mode))
            .unwrap_or(live.capture_mode);
        let key = sha256(
            serde_json::to_vec(&(&live.work_id, live.generation, &live.canonical_session_id))?
                .as_slice(),
        );
        let matching = earlier.as_ref().filter(|earlier| {
            earlier.canonical_session_id == live.canonical_session_id
                && earlier.work_id == live.work_id
                && earlier.generation == live.generation
        });
        if let Some(pinned) = state.pinned_identities.get(&key).or(matching) {
            if pinned.observed_session_id != live.observed_session_id
                || pinned.canonical_session_id != live.canonical_session_id
                || pinned.work_id != live.work_id
                || pinned.generation != live.generation
            {
                return Err(CaptureError::Conflict(
                    "native session identity pin names another association".into(),
                ));
            }
            live = pinned.clone();
            validate_association(&live)?;
        }
        live.original_capture_mode = Some(first);
        live.capture_mode = clamp_shared(first, live.capture_mode);
        if !state.pinned_identities.contains_key(&key) && state.pinned_identities.len() >= 256 {
            return Err(CaptureError::Limit(
                "native session identity association limit reached".into(),
            ));
        }
        if state.native_capture_mode != Some(first)
            || state.pinned_identities.get(&key) != Some(&live)
        {
            state.native_capture_mode = Some(first);
            state.pinned_identities.insert(key, live.clone());
            save_sequence_state(&state_path, &state, self)?;
        }
        if update_route && earlier.as_ref() != Some(&live) {
            let bytes = serde_json::to_vec(&live)?;
            let path = association_path(&self.root, &live.observed_session_id);
            self.reserve_replace(&path, bytes.len() as u64)?;
            atomic_replace(&path, &bytes)?;
        }
        Ok((live.parent_session_id, live.capture_mode))
    }

    /// Returns deferred occurrences that were bound to the exact target current when capture was
    /// interrupted. The sanitized deferred facts stay local; callers emit only explicit gaps.
    pub(crate) fn deferred_gaps(&self, observed_session_id: &str) -> Result<Vec<DeferredGapV1>> {
        validate_session_key(observed_session_id, "deferred")?;
        let _lock = self.lock()?;
        let mut records = deferred_records(&self.root, self.limits.max_records)?;
        records.sort_by_key(|record| record.receipt_order);
        Ok(records
            .into_iter()
            .filter(|record| record.hook.session_id == observed_session_id)
            .filter_map(|record| {
                record.target.zip(record.hook.reserved_sequence).map(
                    |(target, reserved_sequence)| DeferredGapV1 {
                        occurrence_id: record.hook.occurrence_id,
                        reserved_sequence,
                        observed_at: record.hook.observed_at,
                        target,
                    },
                )
            })
            .collect())
    }

    /// Binds this private spool to one Hub/repository/worktree namespace. A mismatch is reported
    /// without replacing the durable marker.
    pub fn bind_namespace(&self, namespace: SpoolNamespaceV1) -> Result<NamespaceBindOutcome> {
        validate_namespace(&namespace)?;
        let bytes = serde_json::to_vec(&namespace)?;
        let path = self.root.join("namespace-v1.json");
        let _lock = self.lock()?;
        match read_bounded(&path, MAX_DEFERRED_BYTES) {
            Ok(existing) => {
                let retained: SpoolNamespaceV1 =
                    serde_json::from_slice(&existing).map_err(|_| {
                        CaptureError::Invalid("capture spool namespace is invalid".into())
                    })?;
                validate_namespace(&retained)?;
                if retained == namespace {
                    Ok(NamespaceBindOutcome::Duplicate)
                } else {
                    Ok(NamespaceBindOutcome::Conflict)
                }
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                self.reserve(bytes.len() as u64, 1)?;
                atomic_write(&path, &bytes)?;
                Ok(NamespaceBindOutcome::Stored)
            }
            Err(error) => Err(error),
        }
    }

    /// Retains a sanitized, explicitly unassociated hook. Exact replay is idempotent; reuse of
    /// an occurrence id for different facts is rejected.
    pub fn retain_deferred(&self, deferred: &DeferredHookV1) -> Result<AppendOutcome> {
        validate_deferred(deferred)?;
        if deferred.reserved_sequence.is_none() {
            return Err(CaptureError::Invalid(
                "new deferred capture records require a reserved sequence".into(),
            ));
        }
        let path = self.root.join("deferred").join(format!(
            "{}.json",
            sha256(deferred.occurrence_id.as_bytes())
        ));
        let _lock = self.lock()?;
        if path.exists() {
            let existing = read_bounded(&path, MAX_DEFERRED_BYTES)?;
            let existing = decode_deferred_record(&existing)?;
            // The occurrence id already fixes any provider timestamp; a differing time is only a
            // later receipt of the same hook, so it is the same record.
            let same = DeferredHookV1 {
                observed_at: existing.hook.observed_at,
                ..deferred.clone()
            };
            return if existing.hook == same {
                Ok(AppendOutcome::Duplicate)
            } else {
                Err(CaptureError::Conflict(
                    "deferred occurrence id was reused with different facts".into(),
                ))
            };
        }
        let receipt_order = deferred_records(&self.root, self.limits.max_records)?
            .into_iter()
            .map(|record| record.receipt_order)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| CaptureError::Limit("deferred receipt order overflow".into()))?;
        let target = load_association(&self.root, &deferred.session_id)?;
        let bytes = serde_json::to_vec(&DeferredRecordV1 {
            receipt_order,
            hook: deferred.clone(),
            target,
        })?;
        if bytes.len() as u64 > MAX_DEFERRED_BYTES {
            return Err(CaptureError::Limit(
                "deferred capture record exceeds its byte bound".into(),
            ));
        }
        let outstanding = || outstanding_actions(&self.root, self.limits.max_records);
        self.reserve_with_action_capacity(
            bytes.len() as u64,
            1,
            outstanding,
            BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4),
            BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4),
        )?;
        atomic_write(&path, &bytes)?;
        Ok(AppendOutcome::Stored)
    }

    /// Lists sanitized unassociated hooks for local diagnosis only. There is deliberately no
    /// acknowledgement or reassociation API in schema v1; `upkeep` expires them after
    /// `DEFERRED_KEEP_SECONDS`, or `DEFERRED_GAP_SECONDS` when bound to an aliased target.
    pub fn deferred(&self, limit: usize) -> Result<Vec<DeferredHookV1>> {
        if limit == 0 || limit > MAX_PENDING_PAGE {
            return Err(CaptureError::Invalid(format!(
                "deferred limit must be 1..{MAX_PENDING_PAGE}"
            )));
        }
        let _lock = self.lock()?;
        let mut records = deferred_records(&self.root, self.limits.max_records)?;
        records.sort_by_key(|record| record.receipt_order);
        records.truncate(limit);
        Ok(records.into_iter().map(|record| record.hook).collect())
    }

    /// Whether any outbox envelope lacks an acknowledgement marker: directory reads and one
    /// stat per entry, no lock, no parsing. Anything unreadable counts as pending, so a
    /// delivery worker still looks.
    pub fn has_pending(&self) -> bool {
        let Ok(names) = std::fs::read_dir(self.root.join("outbox")) else {
            return true;
        };
        let acknowledged = self.root.join("acknowledged");
        names.into_iter().any(|entry| {
            entry.map_or(true, |entry| {
                let name = entry.file_name();
                let key = name.to_str().map(|name| name.trim_end_matches(".json"));
                key.is_none_or(|key| !matches!(acknowledged.join(key).try_exists(), Ok(true)))
            })
        })
    }

    /// Physical records and bytes the spool holds now, against its limits.
    pub fn usage(&self) -> Result<SpoolUsage> {
        let _lock = self.lock()?;
        let (records, bytes) = usage(&self.root, self.limits.max_records)?;
        Ok(SpoolUsage {
            records,
            bytes,
            limits: self.limits,
        })
    }

    /// Deletes sanitized deferred hooks that nothing will read again, so a checkout whose sessions
    /// often run without Work cannot fill its spool with them. A hook bound to an aliased target
    /// is kept for `DEFERRED_GAP_SECONDS`, until its session has emitted the gap it stands for;
    /// the newest `DEFERRED_KEEP` others are kept for `DEFERRED_KEEP_SECONDS` for local diagnosis.
    /// Returns how many were deleted.
    pub fn prune_deferred(&self, now: i64) -> Result<usize> {
        let _lock = self.lock()?;
        self.prune_deferred_locked(now)
    }

    fn prune_deferred_locked(&self, now: i64) -> Result<usize> {
        let mut records = deferred_records(&self.root, self.limits.max_records)?;
        records.sort_by_key(|record| std::cmp::Reverse(record.receipt_order));
        let mut unbound = 0usize;
        let mut removed = 0usize;
        for record in records {
            let age = now.saturating_sub(record.hook.observed_at);
            // Only an aliased target turns the hook into a gap. Without an alias its reserved
            // sequence is already a hole the next retained event shows (`ensure_deferred_gaps`),
            // so the hook is only diagnosis, like one without a target.
            let gap_pending = record
                .target
                .as_ref()
                .is_some_and(|target| target.observed_session_id != target.canonical_session_id);
            let keep = if gap_pending {
                age < DEFERRED_GAP_SECONDS
            } else {
                unbound += 1;
                unbound <= DEFERRED_KEEP && age < DEFERRED_KEEP_SECONDS
            };
            if !keep {
                let path = self.root.join("deferred").join(format!(
                    "{}.json",
                    sha256(record.hook.occurrence_id.as_bytes())
                ));
                match std::fs::remove_file(path) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(removed)
    }

    /// Deletes tool-call claims nothing will complete. A claim only pairs a tool call's Pre and
    /// Post hooks and is never sent to the Hub. An ordinary claim that has seen both phases is
    /// done, whether or not its Post got to remove it; any claim older than `CLAIM_KEEP_SECONDS`
    /// lost its other phase (an interrupted tool, a killed hook, an ended session). A phase that
    /// still arrives later starts a new claim. Legacy claims, and claims a recipe attempt names
    /// (its reconciliation needs them), stay. Returns how many were deleted.
    pub fn expire_claims(&self, now: i64) -> Result<usize> {
        // Not the managed-capture lock: a Post hook holds it through a whole Git capture. A Post
        // still running uses its own copy of the claim and treats a removed file as removed.
        let _lock = self.lock()?;
        self.expire_claims_locked(now)
    }

    fn expire_claims_locked(&self, now: i64) -> Result<usize> {
        let attempted = recipe_attempt_markers(&self.root, self.limits.max_records)?;
        let directory = self.root.join("managed-invocations");
        let mut removed = 0usize;
        for name in regular_file_names(&directory, self.limits.max_records)? {
            let path = directory.join(&name);
            let marker: ManagedInvocationV1 =
                serde_json::from_slice(&read_bounded(&path, MAX_DEFERRED_BYTES)?)?;
            validate_managed_invocation(&marker)?;
            let done = marker.pre_fingerprint.is_some()
                && marker.post_fingerprint.is_some()
                && marker.route != Some(NativeOccurrenceRouteV1::Managed);
            let old = now.saturating_sub(marker.observed_at) >= CLAIM_KEEP_SECONDS;
            if marker.version != 4 || !(done || old) || attempted.contains(&marker.marker_id) {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(removed)
    }

    /// Run by the capture hook before it writes an event: past 80% of a limit, deletes deferred
    /// hooks nothing will read (`prune_deferred`) and claims that lost their other phase
    /// (`expire_claims`), compacts one page of envelopes the Hub has accepted
    /// or that were rejected for good (`compact_acknowledged`, which never touches anything else), prunes unreferenced
    /// observation files (`prune_observations`), and frees one page of shared bodies the Hub holds
    /// (`free_uploaded_bodies`). Answers whether the spool is still full afterwards. A failed step
    /// does not stop the later ones; the first error is returned after every step has run.
    pub fn upkeep(&self, now: i64) -> Result<bool> {
        if !self.usage()?.needs_upkeep() {
            return Ok(false);
        }
        let pruned = self.prune_deferred(now);
        let expired = self.expire_claims(now);
        // One page a pass frees up to twice its size in records, enough to take a full spool of
        // accepted records below 80%. Nothing accepted means nothing to compact, so the full scan
        // is skipped.
        let accepted = fs::read_dir(self.root.join("acknowledged"))
            .is_ok_and(|mut entries| entries.next().is_some());
        let compacted = if accepted {
            self.compact_acknowledged(MAX_COMPACTION_PAGE).map(drop)
        } else {
            Ok(())
        };
        // Runs even when acknowledged/ is empty or compaction fails, so orphaned or previously
        // compacted observation files cannot keep a spool full.
        let pruned_observations = self.prune_observations(now);
        // Runs even when compaction fails: a compaction index at its bound must not keep the
        // bodies the Hub holds from being freed.
        let freed = self.free_uploaded_bodies(now);
        pruned?;
        expired?;
        compacted?;
        pruned_observations?;
        freed?;
        Ok(self.usage()?.is_full())
    }

    /// Deletes observation files no pending outbox envelope, live managed-invocation claim, or
    /// retained recipe attempt needs, at most `MAX_OBSERVATION_REMOVALS` a pass. Files younger
    /// than `OBSERVATION_GRACE_SECONDS` stay so an in-flight capture between `bind_observation`
    /// and `append` is never raced. Returns how many files were deleted.
    pub fn prune_observations(&self, now: i64) -> Result<usize> {
        let observations_dir = self.root.join("observations");
        // Fast path: skip the spool lock and full outbox/marker scan when no observation file is
        // old enough to prune.
        let has_aged_candidate = match fs::read_dir(&observations_dir) {
            Ok(entries) => {
                let mut found = false;
                for entry in entries {
                    let Ok(entry) = entry else {
                        continue;
                    };
                    if entry.file_name().to_str().is_some_and(valid_digest)
                        && past_file_grace(&entry.path(), now, OBSERVATION_GRACE_SECONDS)
                            .unwrap_or(false)
                    {
                        found = true;
                        break;
                    }
                }
                found
            }
            Err(_) => false,
        };
        if !has_aged_candidate {
            return Ok(0);
        }
        let _lock = self.lock()?;
        self.prune_observations_locked(now)
    }

    fn prune_observations_locked(&self, now: i64) -> Result<usize> {
        let observations_dir = self.root.join("observations");
        let scan_limit = self.limits.max_records.max(65_536);
        let mut candidates = Vec::new();
        for name in regular_file_names(&observations_dir, scan_limit)? {
            if valid_digest(&name)
                && past_file_grace(
                    &observations_dir.join(&name),
                    now,
                    OBSERVATION_GRACE_SECONDS,
                )?
            {
                candidates.push(name);
            }
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        let mut protected = BTreeSet::new();
        for (_, envelope) in retained_envelopes(&self.root, self.limits)? {
            protected.extend(envelope_observation_keys(&envelope));
        }
        for name in regular_file_names(&self.root.join("managed-invocations"), scan_limit)? {
            let path = self.root.join("managed-invocations").join(&name);
            let marker: ManagedInvocationV1 =
                serde_json::from_slice(&read_bounded(&path, MAX_DEFERRED_BYTES)?)?;
            validate_managed_invocation(&marker)?;
            insert_marker_observation_keys(&mut protected, &marker.marker_id);
        }
        for marker_id in recipe_attempt_markers(&self.root, scan_limit)? {
            insert_marker_observation_keys(&mut protected, &marker_id);
        }
        let mut removed = 0usize;
        for name in candidates {
            if removed >= MAX_OBSERVATION_REMOVALS || protected.contains(&name) {
                continue;
            }
            let path = observations_dir.join(&name);
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if removed > 0 {
            File::open(&observations_dir)?.sync_all()?;
        }
        Ok(removed)
    }

    /// Lists bounded private crash debris for inspection. Entries remain retained until an
    /// explicit named prune; ordinary capture never deletes quarantine evidence automatically.
    pub fn quarantine(&self, limit: usize) -> Result<Vec<QuarantineEntryV1>> {
        if limit == 0 || limit > MAX_PENDING_PAGE {
            return Err(CaptureError::Invalid(format!(
                "quarantine limit must be 1..{MAX_PENDING_PAGE}"
            )));
        }
        let _lock = self.lock()?;
        recover_spool_temps(&self.root, self.limits)?;
        quarantine_entries(&self.root, limit)
    }

    /// Explicitly deletes exact inspected quarantine entries. Only opaque names previously
    /// returned by [`Self::quarantine`] are accepted; active writer temps are outside this path.
    pub fn prune_quarantine(&self, names: &[String]) -> Result<QuarantinePruneReport> {
        if names.is_empty() || names.len() > MAX_PENDING_PAGE {
            return Err(CaptureError::Invalid(format!(
                "quarantine prune must name 1..{MAX_PENDING_PAGE} entries"
            )));
        }
        let mut unique = BTreeSet::new();
        for name in names {
            if !valid_quarantine_name(name) || !unique.insert(name.as_str()) {
                return Err(CaptureError::Invalid(
                    "quarantine prune contains an invalid or duplicate name".into(),
                ));
            }
        }
        let _lock = self.lock()?;
        recover_spool_temps(&self.root, self.limits)?;
        let quarantine = self.root.join("quarantine");
        let mut bytes_reclaimed = 0_u64;
        for name in names {
            let path = quarantine.join(name);
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    CaptureError::NotFound(format!("quarantine entry {name} is no longer retained"))
                } else {
                    error.into()
                }
            })?;
            if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                return Err(CaptureError::Invalid(
                    "quarantine contains a non-regular retained entry".into(),
                ));
            }
            bytes_reclaimed = bytes_reclaimed.saturating_add(metadata.len());
            fs::remove_file(path)?;
        }
        File::open(quarantine)?.sync_all()?;
        Ok(QuarantinePruneReport {
            records: names.len(),
            bytes_reclaimed,
        })
    }

    /// Binds a local-only native observation fingerprint to one operation. The fingerprint is
    /// never included in a Hub envelope, but prevents a provider retry from silently changing raw
    /// native result fields that are outside the shared privacy allowlist.
    pub fn bind_observation(&self, operation_id: &str, fingerprint: &str) -> Result<AppendOutcome> {
        if !bounded_identifier(operation_id, 255) || !valid_digest(fingerprint) {
            return Err(CaptureError::Invalid(
                "native observation identity is invalid".into(),
            ));
        }
        let path = self
            .root
            .join("observations")
            .join(sha256(operation_id.as_bytes()));
        let _lock = self.lock()?;
        if path.exists() {
            return if read_bounded(&path, 64)? == fingerprint.as_bytes() {
                Ok(AppendOutcome::Duplicate)
            } else {
                Err(CaptureError::Conflict(
                    "native operation was replayed with different observed result fields".into(),
                ))
            };
        }
        let observation_key = sha256(operation_id.as_bytes());
        if let Some(existing) = self.compaction_state()?.observations.get(&observation_key) {
            return if existing == fingerprint {
                Ok(AppendOutcome::Duplicate)
            } else {
                Err(CaptureError::Conflict(
                    "native operation was replayed with different observed result fields".into(),
                ))
            };
        }
        self.reserve(fingerprint.len() as u64, 1)?;
        atomic_write(&path, fingerprint.as_bytes())?;
        Ok(AppendOutcome::Stored)
    }

    /// Requires an observation fingerprint that was durably bound before the corresponding
    /// managed event became replayable. Missing facts are uncertainty, not permission to bless a
    /// replay after marker removal.
    pub(crate) fn verify_observation(&self, operation_id: &str, fingerprint: &str) -> Result<()> {
        if !bounded_identifier(operation_id, 255) || !valid_digest(fingerprint) {
            return Err(CaptureError::Invalid(
                "native observation identity is invalid".into(),
            ));
        }
        let key = sha256(operation_id.as_bytes());
        let _lock = self.lock()?;
        match read_bounded(&self.root.join("observations").join(&key), 64) {
            Ok(existing) if existing == fingerprint.as_bytes() => Ok(()),
            Ok(_) => Err(CaptureError::Conflict(
                "native operation was replayed with different observed result fields".into(),
            )),
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                match self.compaction_state()?
                    .observations
                    .get(&key)
                {
                    Some(existing) if existing == fingerprint => Ok(()),
                    Some(_) => Err(CaptureError::Conflict(
                        "native operation was replayed with different observed result fields"
                            .into(),
                    )),
                    None => Err(CaptureError::Conflict(
                        "managed replay fingerprint is unavailable; inspect/export the spool and keep it disabled"
                            .into(),
                    )),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Retains bytes before returning their reference. The caller decides the retention class;
    /// envelope validation rejects `SharedApproved` outside shared-conversation event bodies.
    pub fn retain_artifact(
        &self,
        bytes: &[u8],
        media: ArtifactMediaV1,
        retention: RetentionClassV1,
    ) -> Result<ArtifactRefV1> {
        let mut retained = self.retain_artifacts(&[bytes], media, retention)?;
        Ok(retained.remove(0))
    }

    /// Retains every item, taking the lock and checking the quota once for the items not yet
    /// retained. Fails without writing any of them when they do not fit.
    pub fn retain_artifacts(
        &self,
        items: &[&[u8]],
        media: ArtifactMediaV1,
        retention: RetentionClassV1,
    ) -> Result<Vec<ArtifactRefV1>> {
        let mut references = Vec::with_capacity(items.len());
        for bytes in items {
            let size_bytes = u64::try_from(bytes.len())
                .map_err(|_| CaptureError::Limit("artifact size is out of range".into()))?;
            if size_bytes > self.limits.max_artifact_bytes {
                return Err(CaptureError::Limit(format!(
                    "local artifact exceeds {} bytes",
                    self.limits.max_artifact_bytes
                )));
            }
            references.push(ArtifactRefV1 {
                digest: sha256(bytes),
                size_bytes,
                media,
                retention,
                availability: ContentAvailabilityV1::Local,
            });
        }
        let artifacts = self.root.join("artifacts");
        // Artifacts are installed by rename and never rewritten, so one already retained is
        // verified without the lock; a source snapshot retains hundreds per hook.
        let verify = |path: &Path, bytes: &[u8]| -> Result<()> {
            if read_bounded(path, self.limits.max_artifact_bytes)? != bytes {
                return Err(CaptureError::Conflict(
                    "local artifact digest collides with different bytes".into(),
                ));
            }
            Ok(())
        };
        let mut found = Vec::with_capacity(items.len());
        for (bytes, reference) in items.iter().zip(&references) {
            let path = artifacts.join(&reference.digest);
            // Upkeep in another process may free a body before this read; the locked pass below
            // checks again and writes it.
            let exists = match verify(&path, bytes) {
                Ok(()) => true,
                Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    false
                }
                Err(error) => return Err(error),
            };
            found.push(exists);
        }
        let shared = retention == RetentionClassV1::SharedApproved;
        let ledger_path = self.root.join(BODY_LEDGER);
        // Without a ledger, an existing non-shared body needs no update. A concurrent capture
        // admission can still evict an unreferenced body before this caller appends its envelope.
        if !shared && found.iter().all(|exists| *exists) && !ledger_path.exists() {
            return Ok(references);
        }
        let _lock = self.lock()?;
        let (mut ledger_bytes, ledger) = self.load_body_ledger()?;
        let mut new = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut recorded = BTreeSet::<String>::new();
        let mut records = String::new();
        let mut touched = Vec::new();
        for ((bytes, reference), existed) in items.iter().zip(&references).zip(found) {
            let digest = reference.digest.as_str();
            let path = artifacts.join(digest);
            let freeable = ledger.freeable(digest);
            if path.exists() {
                if !existed {
                    verify(&path, bytes)?;
                }
                if freeable && shared {
                    // A reused body starts its grace again, so upkeep cannot free it before the
                    // envelope that names it is appended.
                    touched.push(path);
                } else if freeable && recorded.insert(digest.to_owned()) {
                    records.push_str(&format!("l {digest}\n"));
                }
            } else if seen.insert(path.clone()) {
                if shared && !ledger.shared.contains(digest) && recorded.insert(digest.to_owned()) {
                    records.push_str(&format!("s {digest}\n"));
                } else if !shared && freeable && recorded.insert(digest.to_owned()) {
                    records.push_str(&format!("l {digest}\n"));
                }
                new.push((path, *bytes));
            }
        }
        if !new.is_empty() || !records.is_empty() {
            let total = new
                .iter()
                .map(|(_, bytes)| bytes.len() as u64)
                .sum::<u64>()
                .saturating_add(records.len() as u64);
            let ledger_record = !records.is_empty() && !ledger_path.exists();
            let reserve = || self.reserve_artifact(total, new.len() + usize::from(ledger_record));
            if self.admit_with_reclamation(reserve, None, || {
                let mut protected = references
                    .iter()
                    .map(|reference| reference.digest.clone())
                    .collect();
                if media == ArtifactMediaV1::Json && retention == RetentionClassV1::WorkLocal {
                    for bytes in items {
                        protect_snapshot_blobs(&mut protected, bytes);
                    }
                }
                protected
            })? {
                (ledger_bytes, _) = self.load_body_ledger()?;
            }
        }
        // Record local retention before returning a tracked body so routine upkeep will keep it.
        append_body_records(&self.root, &ledger_path, &ledger_bytes, &records)?;
        for (path, bytes) in &new {
            atomic_write(path, bytes)?;
        }
        for path in touched {
            OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?
                .set_modified(SystemTime::now())?;
        }
        Ok(references)
    }

    /// Reads the body ledger; the caller holds the spool lock. A ledger that does not parse is
    /// moved to quarantine and an empty one takes its place, which is safe: a body the ledger does
    /// not name is never freed.
    fn load_body_ledger(&self) -> Result<(Vec<u8>, BodyLedger)> {
        let path = self.root.join(BODY_LEDGER);
        let bytes = read_body_ledger(&path, self.limits.max_total_bytes)?;
        match BodyLedger::parse(&bytes) {
            Ok(ledger) => Ok((bytes, ledger)),
            Err(CaptureError::Invalid(_)) => {
                quarantine_entry(&self.root, &path, BODY_LEDGER)?;
                Ok((Vec::new(), BodyLedger::default()))
            }
            Err(error) => Err(error),
        }
    }

    /// Records that the Hub answered 204 to the upload of the shared body `digest` for `work_id`,
    /// the proof `free_uploaded_bodies` needs. Only bodies the ledger tracks are recorded. It
    /// uses the headroom ordinary content cannot, so a full store can still record what frees it.
    pub fn record_body_uploaded(&self, work_id: &str, digest: &str) -> Result<()> {
        if !valid_digest(digest) {
            return Err(CaptureError::Invalid("body digest is invalid".into()));
        }
        let ledger_path = self.root.join(BODY_LEDGER);
        if !ledger_path.exists() {
            return Ok(());
        }
        let work = sha256(work_id.as_bytes());
        let _lock = self.lock()?;
        let (ledger_bytes, ledger) = self.load_body_ledger()?;
        if !ledger.shared.contains(digest)
            || ledger.uploaded.contains(&(digest.to_owned(), work.clone()))
        {
            return Ok(());
        }
        let record = format!("r {digest} {work}\n");
        // Recording a Hub 204 adds zero records and enables `free_uploaded_bodies` to delete a
        // much larger artifact; never block it behind record headroom on an already-full spool.
        append_body_records(&self.root, &ledger_path, &ledger_bytes, &record)
    }

    /// Deletes shared conversation bodies this computer no longer needs, at most
    /// `MAX_BODY_REMOVALS` a pass. A body goes only when all of these hold, checked and removed
    /// under the spool lock: a shared-conversation retain created its file (the ledger's `s`);
    /// nothing ever retained the same bytes as local content (no `l`); nothing retained it for
    /// `BODY_GRACE_SECONDS`; and for every Work an appended event batch declared it for (`d`,
    /// written before the batch), the Hub answered 204 to its upload (`r`). A body no batch ever
    /// declared (its append failed or never came) goes after the grace. An acknowledgement alone
    /// is not proof, and neither is compaction: delivery acknowledges without uploading once a
    /// binding stops sharing, so a body declared without a 204 stays. Bodies retained before the
    /// ledger existed are never freed: nothing says whether local content shares their file.
    /// Returns how many were deleted.
    pub fn free_uploaded_bodies(&self, now: i64) -> Result<usize> {
        let ledger_path = self.root.join(BODY_LEDGER);
        if !ledger_path.exists() {
            return Ok(0);
        }
        let _lock = self.lock()?;
        self.free_uploaded_bodies_locked(now, &BTreeSet::new())
    }

    fn free_uploaded_bodies_locked(&self, now: i64, protected: &BTreeSet<String>) -> Result<usize> {
        let ledger_path = self.root.join(BODY_LEDGER);
        if !ledger_path.exists() {
            return Ok(0);
        }
        let (_, ledger) = self.load_body_ledger()?;
        let artifacts = self.root.join("artifacts");
        let mut candidates = BTreeSet::new();
        for digest in ledger.shared.difference(&ledger.local) {
            if protected.contains(digest) {
                continue;
            }
            let modified = match fs::symlink_metadata(artifacts.join(digest)) {
                Ok(metadata) => metadata.modified()?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let modified = modified
                .duration_since(UNIX_EPOCH)
                .map_or(0, |age| i64::try_from(age.as_secs()).unwrap_or(i64::MAX));
            if now.saturating_sub(modified) >= BODY_GRACE_SECONDS {
                candidates.insert(digest.clone());
            }
        }
        for declared in &ledger.declared {
            if !ledger.uploaded.contains(declared) {
                candidates.remove(&declared.0);
            }
        }
        let removed: BTreeSet<String> = candidates.into_iter().take(MAX_BODY_REMOVALS).collect();
        if removed.is_empty() {
            return Ok(0);
        }
        self.remove_artifacts_locked(&ledger, &removed)?;
        Ok(removed.len())
    }

    fn remove_artifacts_locked(
        &self,
        ledger: &BodyLedger,
        removed: &BTreeSet<String>,
    ) -> Result<()> {
        let mut kept = String::new();
        for digest in ledger.shared.difference(removed) {
            kept.push_str(&format!("s {digest}\n"));
        }
        for digest in ledger.local.difference(removed) {
            kept.push_str(&format!("l {digest}\n"));
        }
        for (tag, facts) in [("d", &ledger.declared), ("r", &ledger.uploaded)] {
            for (digest, work) in facts {
                if ledger.shared.contains(digest) && !removed.contains(digest) {
                    kept.push_str(&format!("{tag} {digest} {work}\n"));
                }
            }
        }
        let ledger_path = self.root.join(BODY_LEDGER);
        if ledger_path.exists() {
            atomic_replace(&ledger_path, kept.as_bytes())?;
        }
        let artifacts = self.root.join("artifacts");
        for digest in removed {
            remove_if_present(&artifacts.join(digest))?;
        }
        File::open(artifacts)?.sync_all()?;
        Ok(())
    }

    /// Returns a non-retained reference for a failed local retention attempt. This keeps content
    /// availability distinct from the observed command result.
    pub fn missing_artifact_reference(
        &self,
        bytes: &[u8],
        media: ArtifactMediaV1,
        retention: RetentionClassV1,
    ) -> ArtifactRefV1 {
        ArtifactRefV1 {
            digest: sha256(bytes),
            size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            media,
            retention,
            availability: ContentAvailabilityV1::Missing,
        }
    }

    /// [`SpoolDeliveryStatusV1::evicted_records`] for this spool, read without the lock.
    pub fn evicted_records(&self) -> usize {
        load_delivery_status_for_write(&self.root).evicted_records()
    }

    pub fn read_artifact(&self, reference: &ArtifactRefV1) -> Result<Vec<u8>> {
        if reference.availability != ContentAvailabilityV1::Local {
            return Err(CaptureError::NotFound(
                "artifact is not recorded as locally available".into(),
            ));
        }
        if reference.size_bytes > self.limits.max_artifact_bytes {
            return Err(CaptureError::Limit(
                "artifact reference exceeds this spool's read bound".into(),
            ));
        }
        let bytes = read_bounded(
            &self.root.join("artifacts").join(&reference.digest),
            reference.size_bytes,
        )?;
        if bytes.len() as u64 != reference.size_bytes || sha256(&bytes) != reference.digest {
            return Err(CaptureError::Conflict(
                "local artifact failed size or digest verification".into(),
            ));
        }
        Ok(bytes)
    }

    pub fn append(&self, envelope: &CaptureEnvelopeV1) -> Result<AppendOutcome> {
        self.append_inner(envelope, false, false)
    }

    /// Atomically admits a new action start together with its durable local observation order.
    /// If start persistence fails, a newly allocated order is rolled back under the same spool
    /// lock using the capacity admitted before either write.
    pub(crate) fn append_action_start_ordered(
        &self,
        mut start: ActionStartV1,
    ) -> Result<(AppendOutcome, ActionStartV1)> {
        if start.observed_order != 0 || start.observation_scope_id.is_some() {
            return Err(CaptureError::Invalid(
                "new action start must not supply a local observation order".into(),
            ));
        }
        let order_path = self.root.join("order-v1.json");
        let key = envelope_key_parts("start", &start.operation_id);
        let path = self.root.join("outbox").join(format!("{key}.json"));
        let _lock = self.lock()?;
        if let Some(CaptureEnvelopeV1::ActionStart(retained)) =
            retained_envelope(self, "start", &start.operation_id)?
        {
            start.observed_order = retained.observed_order;
            start.observation_scope_id = retained.observation_scope_id.clone();
            start.started_at = retained.started_at;
            let candidate = CaptureEnvelopeV1::ActionStart(start);
            return if candidate == CaptureEnvelopeV1::ActionStart(retained.clone()) {
                Ok((AppendOutcome::Duplicate, retained))
            } else {
                Err(CaptureError::Conflict(
                    "capture action start was reused with different facts".into(),
                ))
            };
        }
        let mut state = load_observed_order_state(&order_path, self.limits.max_total_bytes)?;
        let mut original_state = serde_json::to_vec(&state)?;
        let mut allocated = false;
        let order = if let Some(order) = state.orders.get(&start.operation_id) {
            *order
        } else {
            if state.orders.len() >= 65_536 || state.next == 0 {
                return Err(CaptureError::Limit(
                    "observed action order reached its retention bound".into(),
                ));
            }
            let order = state.next;
            state.next = state
                .next
                .checked_add(1)
                .ok_or_else(|| CaptureError::Limit("observed action order overflow".into()))?;
            state.orders.insert(start.operation_id.clone(), order);
            allocated = true;
            order
        };
        start.observed_order = order;
        start.observation_scope_id = Some(load_observation_scope(&self.root)?.id);
        let envelope = CaptureEnvelopeV1::ActionStart(start.clone());
        envelope
            .validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        let envelope_bytes = serde_json::to_vec(&envelope)?;
        if let Some(compacted) = self.compaction_state()?.entries.get(&key) {
            return if compacted.digest == sha256(&envelope_bytes) {
                Ok((AppendOutcome::Duplicate, start))
            } else {
                Err(CaptureError::Conflict(
                    "capture action start differs from compacted history".into(),
                ))
            };
        }
        let mut order_bytes = serde_json::to_vec(&state)?;
        if order_bytes.len() as u64 > self.limits.max_total_bytes / 4 {
            return Err(CaptureError::Limit(
                "observed action order exceeds its byte bound".into(),
            ));
        }
        let outstanding = || {
            let mut outstanding = outstanding_action_keys(&self.root, self.limits.max_records)?;
            outstanding.insert(action_key_start(&start));
            Ok(outstanding.len())
        };
        let reserve = || {
            self.reserve_with_action_capacity(
                (envelope_bytes.len() as u64).saturating_add(if allocated {
                    order_bytes.len() as u64
                } else {
                    0
                }),
                1 + usize::from(allocated),
                outstanding,
                BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4),
                BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4),
            )
        };
        if self.admit_with_reclamation(reserve, Some(&envelope), BTreeSet::new)? && allocated {
            // Compaction and eviction may have removed other orders while making room.
            let mut reclaimed =
                load_observed_order_state(&order_path, self.limits.max_total_bytes)?;
            original_state = serde_json::to_vec(&reclaimed)?;
            reclaimed.next = reclaimed.next.max(state.next);
            reclaimed.orders.insert(start.operation_id.clone(), order);
            order_bytes = serde_json::to_vec(&reclaimed)?;
        }
        if allocated {
            atomic_replace(&order_path, &order_bytes)?;
        }
        if let Err(error) = atomic_write(&path, &envelope_bytes) {
            match read_bounded(&path, self.limits.max_total_bytes) {
                Ok(visible) if visible == envelope_bytes => {
                    // Rename made the exact start visible, but directory durability is uncertain.
                    // Its order must remain reserved and replayable even though this call fails.
                    return Err(error);
                }
                Ok(_) => {
                    return Err(CaptureError::Conflict(
                        "action start write became visible with different bytes".into(),
                    ));
                }
                Err(CaptureError::Io(read_error))
                    if read_error.kind() == std::io::ErrorKind::NotFound =>
                {
                    if allocated {
                        atomic_replace(&order_path, &original_state).map_err(|rollback| {
                            CaptureError::Conflict(format!(
                                "action start failed ({error}); observation-order rollback failed ({rollback})"
                            ))
                        })?;
                    }
                }
                Err(_) => {
                    // Visibility cannot be proved absent. Preserve the mapping and high-water
                    // rather than risk reusing an order that may already be in a visible start.
                    return Err(error);
                }
            }
            return Err(error);
        }
        Ok((AppendOutcome::Stored, start))
    }

    /// Retains a bounded health/gap envelope from the metadata headroom that ordinary content
    /// cannot consume. Callers must not use this path for ordinary events or artifacts.
    pub(crate) fn append_priority(&self, envelope: &CaptureEnvelopeV1) -> Result<AppendOutcome> {
        check_priority_envelope(envelope)?;
        self.append_inner(envelope, true, false)
    }

    /// Appends an event batch whose observation time is only the hook's receipt time. A retained
    /// or compacted batch under the same operation id is a re-delivery of the same hook, so it is
    /// a duplicate even though its receipt time differs. The check and the append share one lock.
    pub(crate) fn append_at_receipt(&self, envelope: &CaptureEnvelopeV1) -> Result<AppendOutcome> {
        self.append_inner(envelope, false, true)
    }

    /// Priority variant of [`Self::append_at_receipt`] for gap events.
    pub(crate) fn append_priority_at_receipt(
        &self,
        envelope: &CaptureEnvelopeV1,
    ) -> Result<AppendOutcome> {
        check_priority_envelope(envelope)?;
        self.append_inner(envelope, true, true)
    }

    fn append_inner(
        &self,
        envelope: &CaptureEnvelopeV1,
        priority: bool,
        receipt_timed: bool,
    ) -> Result<AppendOutcome> {
        envelope
            .validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        let bytes = serde_json::to_vec(envelope)?;
        let key = envelope_key(envelope);
        let path = self.root.join("outbox").join(format!("{key}.json"));
        let _lock = self.lock()?;
        if path.exists() {
            let existing = read_bounded(&path, self.limits.max_total_bytes)?;
            let same_but_time = receipt_timed
                && without_observation_time(&existing)? == without_observation_time(&bytes)?;
            return if existing == bytes || same_but_time {
                Ok(AppendOutcome::Duplicate)
            } else {
                Err(CaptureError::Conflict(
                    "capture operation id was reused with different bytes".into(),
                ))
            };
        }
        if let Some(compacted) = self.compaction_state()?.entries.get(&key) {
            // Digest-only compaction keeps no bytes to compare, so a receipt-timed re-delivery
            // falls back to its operation id; only acknowledged envelopes are compacted.
            let matches = match (&compacted.envelope, receipt_timed) {
                (Some(retained), true) => {
                    without_observation_time(&serde_json::to_vec(retained)?)?
                        == without_observation_time(&bytes)?
                }
                (None, true) => true,
                (_, false) => compacted.digest == sha256(&bytes),
            };
            return if matches {
                Ok(AppendOutcome::Duplicate)
            } else {
                Err(CaptureError::Conflict(
                    "capture operation id was reused with bytes that differ from compacted history"
                        .into(),
                ))
            };
        }
        // The body and its envelope are retained separately. Another admission can reclaim an
        // unreferenced body between those operations. Declare shared bodies for this Work before
        // writing the envelope so routine upkeep waits for the Hub's 204.
        let mut declared = String::new();
        let ledger_path = self.root.join(BODY_LEDGER);
        let mut ledger_bytes = Vec::new();
        if let CaptureEnvelopeV1::EventBatch(batch) = envelope {
            let work = sha256(batch.work_id.as_bytes());
            let mut ledger = None;
            for artifact in batch.events.iter().filter_map(|event| {
                event
                    .artifact
                    .as_ref()
                    .filter(|artifact| artifact.availability == ContentAvailabilityV1::Local)
            }) {
                if !self.root.join("artifacts").join(&artifact.digest).exists() {
                    // A Limit, so the capture hook records a gap for the event.
                    return Err(CaptureError::Limit(
                        "a conversation body this event names is no longer retained".into(),
                    ));
                }
                if artifact.retention != RetentionClassV1::SharedApproved {
                    continue;
                }
                if ledger.is_none() && ledger_path.exists() {
                    let (bytes, loaded) = self.load_body_ledger()?;
                    ledger_bytes = bytes;
                    ledger = Some(loaded);
                }
                let Some(ledger) = ledger.as_mut() else {
                    continue;
                };
                if ledger.freeable(&artifact.digest)
                    && ledger
                        .declared
                        .insert((artifact.digest.clone(), work.clone()))
                {
                    declared.push_str(&format!("d {} {work}\n", artifact.digest));
                }
            }
        }
        let reserve = || {
            self.reserve_envelope(
                envelope,
                (bytes.len() as u64).saturating_add(declared.len() as u64),
                priority,
            )
        };
        if self.admit_with_reclamation(reserve, Some(envelope), BTreeSet::new)?
            && !declared.is_empty()
        {
            (ledger_bytes, _) = self.load_body_ledger()?;
        }
        append_body_records(&self.root, &ledger_path, &ledger_bytes, &declared)?;
        atomic_write(&path, &bytes)?;
        Ok(AppendOutcome::Stored)
    }

    pub fn pending(&self, limit: usize) -> Result<Vec<CaptureEnvelopeV1>> {
        if limit == 0 || limit > MAX_PENDING_PAGE {
            return Err(CaptureError::Invalid(format!(
                "pending limit must be 1..{MAX_PENDING_PAGE}"
            )));
        }
        let _lock = self.lock()?;
        recover_spool_temps(&self.root, self.limits)?;
        self.recover_retention_eviction()?;
        recover_compacted_remainders(self)?;
        let mut names = regular_file_names(&self.root.join("outbox"), self.limits.max_records)?;
        names.sort();
        let mut values = Vec::new();
        for name in names {
            let key = name
                .strip_suffix(".json")
                .ok_or_else(|| CaptureError::Invalid("invalid outbox filename".into()))?;
            let bytes = read_bounded(
                &self.root.join("outbox").join(&name),
                self.limits.max_total_bytes,
            )?;
            if exact_acknowledgement(&self.root, key, &bytes)? {
                continue;
            }
            let envelope: CaptureEnvelopeV1 = serde_json::from_slice(&bytes)?;
            envelope
                .validate()
                .map_err(|error| CaptureError::Invalid(error.to_string()))?;
            values.push(envelope);
        }
        values.sort_by(|left, right| delivery_key(left).cmp(&delivery_key(right)));
        values.truncate(limit);
        Ok(values)
    }

    /// Returns one bounded delivery page after the last durably attempted envelope. A page wraps
    /// once through the retained causal order and skips acknowledged records. Advancing the cursor
    /// is separate so callers can retain an exact blocked envelope without falsely acknowledging it.
    pub fn delivery_page(&self, limit: usize, now: i64) -> Result<Vec<CaptureEnvelopeV1>> {
        if limit == 0 || limit > MAX_DELIVERY_PAGE {
            return Err(CaptureError::Invalid(format!(
                "delivery limit must be 1..{MAX_DELIVERY_PAGE}"
            )));
        }
        let _lock = self.lock()?;
        recover_spool_temps(&self.root, self.limits)?;
        self.recover_retention_eviction()?;
        let cursor = load_delivery_cursor(&self.root)?;
        // Records backing off after a Hub refusal are skipped, not counted, until
        // `next_attempt_at`, so they cannot crowd due records out of the page.
        let backing_off: BTreeSet<String> = load_delivery_refusals(&self.root, self.limits)
            .into_iter()
            .filter(|(_, refusal)| refusal.next_attempt_at > now)
            .map(|(key, _)| key)
            .collect();
        match self.delivery_page_from_index(limit, cursor.as_deref(), true, &backing_off)? {
            Some(page) => Ok(page),
            // The derived index disagreed with a retained envelope or marker; rebuild it.
            None => self
                .delivery_page_from_index(limit, cursor.as_deref(), false, &backing_off)?
                .ok_or_else(|| {
                    CaptureError::Conflict(
                        "rebuilt delivery index disagrees with the outbox".into(),
                    )
                }),
        }
    }

    /// Walks the indexed causal order once from the cursor. Every visited acknowledgement must
    /// equal the indexed digest, and every returned envelope is read, validated and compared with
    /// its index record. With `trust_index` a disagreement returns `None` so the caller rebuilds;
    /// against a freshly rebuilt index an acknowledgement mismatch is the retained-envelope
    /// conflict it always was.
    fn delivery_page_from_index(
        &self,
        limit: usize,
        cursor: Option<&str>,
        trust_index: bool,
        backing_off: &BTreeSet<String>,
    ) -> Result<Option<Vec<CaptureEnvelopeV1>>> {
        let entries = self.delivery_entries(trust_index)?;
        let start = cursor
            .and_then(|cursor| entries.iter().position(|entry| entry.key == cursor))
            .map_or(0, |index| index + 1);
        let mut page = Vec::new();
        for offset in 0..entries.len() {
            let entry = &entries[(start + offset) % entries.len()];
            match acknowledgement_marker(&self.root, &entry.key)? {
                Some(marker) if marker == entry.digest.as_bytes() => continue,
                Some(_) if trust_index => return Ok(None),
                Some(_) => {
                    return Err(CaptureError::Conflict(
                        "acknowledgement differs from the retained envelope".into(),
                    ));
                }
                None => {}
            }
            if backing_off.contains(&entry.key) {
                continue;
            }
            let envelope = read_outbox_envelope(&self.root, self.limits, &entry.key)?;
            if *entry != DeliveryIndexEntryV1::new(entry.key.clone(), &envelope)? {
                return Ok(None);
            }
            page.push(envelope);
            if page.len() == limit {
                break;
            }
        }
        Ok(Some(page))
    }

    /// Retained outbox entries in causal delivery order. Index records are reused for envelopes
    /// still in the outbox; envelopes it does not cover are parsed once and appended. A missing,
    /// torn, malformed or conflicting index, or `trust_index == false`, is rebuilt from the outbox.
    fn delivery_entries(&self, trust_index: bool) -> Result<Vec<DeliveryIndexEntryV1>> {
        let mut names = BTreeSet::new();
        for name in regular_file_names(&self.root.join("outbox"), self.limits.max_records)? {
            let key = name
                .strip_suffix(".json")
                .ok_or_else(|| CaptureError::Invalid("invalid outbox filename".into()))?;
            names.insert(key.to_owned());
        }
        let path = self.root.join(DELIVERY_INDEX);
        let indexed = if trust_index {
            read_delivery_index(&path, self.limits.max_total_bytes)
        } else {
            None
        };
        let mut rewrite = indexed.is_none();
        let mut live = BTreeMap::new();
        for entry in indexed.into_iter().flatten() {
            if !names.contains(&entry.key) {
                // Compacted since it was indexed.
                rewrite = true;
            } else if live
                .get(&entry.key)
                .is_some_and(|existing| *existing != entry)
            {
                live.clear();
                rewrite = true;
                break;
            } else {
                live.insert(entry.key.clone(), entry);
            }
        }
        let mut added = Vec::new();
        for key in names.iter().filter(|key| !live.contains_key(*key)) {
            let envelope = read_outbox_envelope(&self.root, self.limits, key)?;
            added.push(DeliveryIndexEntryV1::new(key.clone(), &envelope)?);
        }
        live.extend(added.iter().map(|entry| (entry.key.clone(), entry.clone())));
        let mut entries: Vec<_> = live.into_values().collect();
        // Best effort: the index only caches facts that every later page re-verifies, and a
        // failed or torn write is detected and rebuilt.
        let _ = if rewrite {
            self.persist_delivery_index(&path, &entries, false)
        } else if !added.is_empty() {
            self.persist_delivery_index(&path, &added, true)
        } else {
            Ok(())
        };
        entries.sort_by(|left, right| left.order.cmp(&right.order));
        Ok(entries)
    }

    fn persist_delivery_index(
        &self,
        path: &Path,
        entries: &[DeliveryIndexEntryV1],
        append: bool,
    ) -> Result<()> {
        let mut bytes = Vec::new();
        for entry in entries {
            serde_json::to_writer(&mut bytes, entry)?;
            bytes.push(b'\n');
        }
        let existing = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => Some(metadata.len()),
            Ok(_) => {
                return Err(CaptureError::Invalid(
                    "delivery index is not a regular file".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let installed = if append {
            existing.unwrap_or(0).saturating_add(bytes.len() as u64)
        } else {
            bytes.len() as u64
        };
        // Derived records use ordinary admission, never the health headroom kept for evidence.
        self.reserve_artifact(
            installed.saturating_sub(existing.unwrap_or(0)),
            usize::from(existing.is_none()),
        )?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .append(append)
            .truncate(!append)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if existing.is_none() {
            File::open(&self.root)?.sync_all()?;
        }
        Ok(())
    }

    /// Durably records that an exact retained envelope was attempted. This is delivery traversal
    /// state only: it does not acknowledge, rewrite or remove the envelope.
    pub fn advance_delivery_cursor(&self, envelope: &CaptureEnvelopeV1) -> Result<()> {
        envelope
            .validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        let bytes = serde_json::to_vec(envelope)?;
        let key = envelope_key(envelope);
        let _lock = self.lock()?;
        let Some(retained) = self.retained_delivery_bytes(&key)? else {
            return Ok(());
        };
        if retained != bytes {
            return Err(CaptureError::Conflict(
                "delivery cursor envelope differs from retained bytes".into(),
            ));
        }
        let cursor = serde_json::to_vec(&DeliveryCursorV1 {
            version: 1,
            envelope_key: key,
        })?;
        atomic_replace(&self.root.join("delivery-cursor-v1.json"), &cursor)
    }

    /// Durably records a successful delivery attempt for `envelope`, clearing any prior failure
    /// recorded for it and any pass-level error. Does not reserve record headroom so a full spool
    /// can still record delivery progress.
    pub fn record_delivery_success(&self, envelope: &CaptureEnvelopeV1, now: i64) -> Result<()> {
        envelope
            .validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        let key = envelope_key(envelope);
        let _lock = self.lock()?;
        let mut status = load_delivery_status_for_write(&self.root);
        prune_missing_delivery_failures(&self.root, &mut status);
        status.last_attempt_at = Some(now);
        status.last_success_at = Some(now);
        status.last_error = None;
        status.last_error_at = None;
        status
            .failed_records
            .retain(|entry| entry.envelope_key != key);
        if status.failed_records.is_empty() {
            status.failed_records_omitted = 0;
        }
        let mut refusals = load_delivery_refusals(&self.root, self.limits);
        if refusals.remove(&key).is_some() {
            persist_delivery_refusals(&self.root, &refusals)?;
        }
        persist_delivery_status(&self.root, &status)
    }

    /// Durably records why `envelope` could not be delivered (e.g. a 4xx rejection, blocked body
    /// upload, or local acknowledgement error). Does not reserve record headroom so a full spool
    /// can still surface why delivery failed.
    pub fn record_delivery_failure(
        &self,
        envelope: &CaptureEnvelopeV1,
        http_status: Option<u16>,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        self.record_failure(envelope, http_status, reason, now, None)
            .map(|_| ())
    }

    /// Like `record_delivery_failure` for a refusal by the Hub: also counts it against the record
    /// and schedules the next attempt with backoff (none after the first refusal, then 60s
    /// doubling to 1h), never sooner than the Hub's `retry_after` seconds. Returns the record's
    /// refusal count; other failures (timeouts, 5xx, auth, blocked uploads) are not counted.
    pub fn record_delivery_retry(
        &self,
        envelope: &CaptureEnvelopeV1,
        http_status: u16,
        reason: &str,
        now: i64,
        retry_after: Option<i64>,
    ) -> Result<u32> {
        self.record_failure(
            envelope,
            Some(http_status),
            reason,
            now,
            Some(retry_after.unwrap_or(0)),
        )
    }

    fn record_failure(
        &self,
        envelope: &CaptureEnvelopeV1,
        http_status: Option<u16>,
        reason: &str,
        now: i64,
        retry_after: Option<i64>,
    ) -> Result<u32> {
        envelope
            .validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        let key = envelope_key(envelope);
        let reason = sanitize_delivery_reason(reason);
        let _lock = self.lock()?;
        if self.retained_delivery_bytes(&key)?.is_none() {
            return Ok(0);
        }
        let mut status = load_delivery_status_for_write(&self.root);
        prune_missing_delivery_failures(&self.root, &mut status);
        status.last_attempt_at = Some(now);
        // The first refusal is retried on the next pass: a page that starts mid-rotation can send
        // a finish before its start. Later refusals wait 60s, doubling to an hour.
        let backoff = |attempts: u32| {
            let base = match attempts {
                0 | 1 => 0,
                n => 60_i64 << (n - 2).min(6),
            };
            now.saturating_add(retry_after.unwrap_or(0).max(base.min(3600)))
        };
        let mut attempts = 1;
        let mut refusal_count = 1;
        if let Some(existing) = status
            .failed_records
            .iter_mut()
            .find(|entry| entry.envelope_key == key)
        {
            existing.status = http_status;
            existing.reason = reason;
            existing.attempts = existing.attempts.saturating_add(1);
            existing.last_attempted_at = now;
            attempts = existing.attempts;
        } else if status.failed_records.len() < MAX_DELIVERY_FAILURE_ENTRIES {
            status.failed_records.push(DeliveryFailureV1 {
                envelope_key: key.clone(),
                status: http_status,
                reason,
                attempts: 1,
                last_attempted_at: now,
            });
        } else {
            status.failed_records_omitted = status.failed_records_omitted.saturating_add(1);
        }
        if retry_after.is_some() {
            // ponytail: every refusal rewrites this whole file (at most `max_records` entries);
            // a spool-wide flood of refusals costs one rewrite each.
            let mut refusals = load_delivery_refusals(&self.root, self.limits);
            prune_missing_delivery_refusals(&self.root, &mut refusals);
            let tracked = refusals.contains_key(&key);
            if tracked || refusals.len() < self.limits.max_records {
                let entry = refusals.entry(key.clone()).or_insert(DeliveryRefusalV1 {
                    refusals: 0,
                    next_attempt_at: 0,
                });
                entry.refusals = entry.refusals.saturating_add(1);
                refusal_count = entry.refusals;
                entry.next_attempt_at = backoff(refusal_count);
                persist_delivery_refusals(&self.root, &refusals)?;
            }
        }
        persist_delivery_status(&self.root, &status)?;
        Ok(if retry_after.is_some() {
            refusal_count
        } else {
            attempts
        })
    }

    /// Marks `envelope` permanently undeliverable because the Hub said it can never be accepted
    /// (e.g. a non-retryable 4xx). It is acknowledged locally so it is no longer pending, offered
    /// for delivery or retained by compaction, and a bounded tombstone keeps the reason visible.
    pub fn reject(
        &self,
        envelope: &CaptureEnvelopeV1,
        http_status: u16,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(envelope)?;
        let key = envelope_key(envelope);
        let _lock = self.lock()?;
        if self.retained_delivery_bytes(&key)?.is_none() {
            return Ok(());
        }
        self.acknowledge_locked(&key, &bytes)?;
        self.tombstone_locked(&[key], None, Some(http_status), reason, now)
    }

    fn tombstone_locked(
        &self,
        keys: &[String],
        superseded: Option<&String>,
        http_status: Option<u16>,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        let mut status = load_delivery_status_for_write(&self.root);
        let mut refusals = load_delivery_refusals(&self.root, self.limits);
        let mut changed_refusals = false;
        for key in keys {
            let last_attempt = status
                .failed_records
                .iter()
                .find(|entry| &entry.envelope_key == key)
                .map_or(0, |entry| entry.last_attempted_at);
            status
                .failed_records
                .retain(|entry| &entry.envelope_key != key);
            let counted = refusals.remove(key);
            changed_refusals |= counted.is_some();
            if status
                .rejected_records
                .iter()
                .any(|entry| &entry.envelope_key == key)
            {
                continue;
            }
            if status.rejected_records.len() >= MAX_DELIVERY_FAILURE_ENTRIES {
                status.rejected_records.remove(0);
                status.rejected_records_omitted = status.rejected_records_omitted.saturating_add(1);
            }
            status.rejected_records.push(DeliveryFailureV1 {
                envelope_key: key.clone(),
                status: http_status,
                reason: sanitize_delivery_reason(reason),
                attempts: counted.map_or(u32::from(http_status.is_some()), |entry| entry.refusals),
                last_attempted_at: if http_status.is_some() {
                    now
                } else {
                    last_attempt
                },
            });
        }
        if let Some(key) = superseded {
            status
                .failed_records
                .retain(|entry| &entry.envelope_key != key);
            changed_refusals |= refusals.remove(key).is_some();
        }
        if http_status.is_some() {
            status.last_attempt_at = Some(now);
        }
        if status.failed_records.is_empty() {
            status.failed_records_omitted = 0;
        }
        persist_delivery_status(&self.root, &status)?;
        if changed_refusals {
            persist_delivery_refusals(&self.root, &refusals)?;
        }
        Ok(())
    }

    fn retained_delivery_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let path = self.root.join("outbox").join(format!("{key}.json"));
        match read_bounded(&path, self.limits.max_total_bytes) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Durably records a pass- or worker-level delivery error (e.g. unreachable Hub, 5xx, auth or
    /// connection error). Does not reserve record headroom so a full spool can still surface it.
    pub fn record_delivery_error(&self, reason: &str, now: i64) -> Result<()> {
        let reason = sanitize_delivery_reason(reason);
        let _lock = self.lock()?;
        let mut status = load_delivery_status_for_write(&self.root);
        prune_missing_delivery_failures(&self.root, &mut status);
        status.last_attempt_at = Some(now);
        status.last_error = Some(reason);
        status.last_error_at = Some(now);
        persist_delivery_status(&self.root, &status)
    }

    pub fn action_start(&self, operation_id: &str) -> Result<Option<ActionStartV1>> {
        match self.envelope("start", operation_id)? {
            Some(CaptureEnvelopeV1::ActionStart(start)) => Ok(Some(start)),
            Some(_) => Err(CaptureError::Conflict(
                "retained action-start key contains another record variant".into(),
            )),
            None => Ok(None),
        }
    }

    pub fn action_finish(&self, operation_id: &str) -> Result<Option<ActionFinishV1>> {
        match self.envelope("finish", operation_id)? {
            Some(CaptureEnvelopeV1::ActionFinish(finish)) => Ok(Some(finish)),
            Some(_) => Err(CaptureError::Conflict(
                "retained action-finish key contains another record variant".into(),
            )),
            None => Ok(None),
        }
    }

    /// Marks an exact local envelope acknowledged without deleting its retained bytes.
    pub fn acknowledge(&self, envelope: &CaptureEnvelopeV1) -> Result<AppendOutcome> {
        let bytes = serde_json::to_vec(envelope)?;
        let key = envelope_key(envelope);
        let _lock = self.lock()?;
        self.acknowledge_locked(&key, &bytes)
    }

    fn acknowledge_locked(&self, key: &str, bytes: &[u8]) -> Result<AppendOutcome> {
        let retained = match read_bounded(
            &self.root.join("outbox").join(format!("{key}.json")),
            self.limits.max_total_bytes,
        ) {
            Ok(retained) => retained,
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                let state = self.compaction_state()?;
                let Some(compacted) = state.entries.get(key) else {
                    if key_was_evicted(&self.root, key) {
                        return Ok(AppendOutcome::Duplicate);
                    }
                    return Err(CaptureError::NotFound(
                        "capture envelope is not retained locally".into(),
                    ));
                };
                return if compacted.digest == sha256(bytes) {
                    Ok(AppendOutcome::Duplicate)
                } else {
                    Err(CaptureError::Conflict(
                        "acknowledgement differs from compacted envelope history".into(),
                    ))
                };
            }
            Err(error) => return Err(error),
        };
        if retained != bytes {
            return Err(CaptureError::Conflict(
                "acknowledgement differs from the retained envelope".into(),
            ));
        }
        if exact_acknowledgement(&self.root, key, bytes)? {
            return Ok(AppendOutcome::Duplicate);
        }
        // Acknowledgement markers are bounded by `outbox/` and enable `compact_acknowledged` to
        // reclaim both the outbox envelope and this marker. Allowing them at or above the record
        // cap prevents a full spool from deadlocking delivery.
        let marker = self.root.join("acknowledged").join(key);
        atomic_write(&marker, sha256(bytes).as_bytes())?;
        Ok(AppendOutcome::Stored)
    }

    /// Compacts acknowledged envelopes, when asked and from `upkeep` before a captured event once
    /// the spool passes 80% of a limit. Ordinary event batches retain an exact
    /// idempotency digest; replayable events and completed action pairs retain their full receipts
    /// so following state transitions and action continuity remain checkable. Pending envelopes,
    /// incomplete action starts, artifacts and deferred diagnostics are never removed.
    pub fn compact_acknowledged(&self, limit: usize) -> Result<CompactionReport> {
        if limit == 0 || limit > MAX_COMPACTION_PAGE {
            return Err(CaptureError::Invalid(format!(
                "compaction limit must be 1..{MAX_COMPACTION_PAGE}"
            )));
        }
        let _lock = self.lock()?;
        self.compact_acknowledged_locked(limit)
    }

    fn compact_acknowledged_locked(&self, limit: usize) -> Result<CompactionReport> {
        recover_spool_temps(&self.root, self.limits)?;
        self.recover_retention_eviction()?;
        recover_compacted_remainders(self)?;
        let acknowledged: BTreeSet<String> =
            regular_file_names(&self.root.join("acknowledged"), self.limits.max_records)?
                .into_iter()
                .collect();
        let retained = retained_envelopes(&self.root, self.limits)?;
        let mut all_retained = Vec::with_capacity(retained.len());
        let mut by_key = BTreeMap::new();
        let mut starts = BTreeMap::new();
        let mut finishes = BTreeMap::new();
        for (key, envelope) in retained {
            if !acknowledged.contains(&key) {
                all_retained.push((key, envelope));
                continue;
            }
            let bytes = serde_json::to_vec(&envelope)?;
            if !exact_acknowledgement(&self.root, &key, &bytes)? {
                all_retained.push((key, envelope));
                continue;
            }
            match &envelope {
                CaptureEnvelopeV1::ActionStart(start) => {
                    starts.insert(action_key_start(start), key.clone());
                }
                CaptureEnvelopeV1::ActionFinish(finish) => {
                    finishes.insert(action_key_finish(finish), key.clone());
                }
                CaptureEnvelopeV1::EventBatch(_) | CaptureEnvelopeV1::Usage(_) => {}
            }
            by_key.insert(key, envelope);
        }
        let state_path = self.root.join("compaction-v1.json");
        let old_state_bytes = fs::metadata(&state_path).map_or(0, |metadata| metadata.len());
        let mut state = load_compaction_state(&self.root, self.limits.max_total_bytes)?;
        let mut selected = BTreeSet::new();
        // A crash can occur after the compact index is durable but before both pair files are
        // removed. Exact indexed remnants are independently safe to finish deleting.
        for (key, envelope) in &by_key {
            let Some(compacted) = state.entries.get(key) else {
                continue;
            };
            let bytes = serde_json::to_vec(envelope)?;
            let expected_envelope = retain_compacted_envelope(envelope).then(|| envelope.clone());
            if compacted.digest != sha256(&bytes)
                || (compacted.envelope.is_some() && compacted.envelope != expected_envelope)
            {
                return Err(CaptureError::Conflict(
                    "compacted envelope identity conflicts with retained bytes".into(),
                ));
            }
            if selected.len() < limit {
                selected.insert(key.clone());
            }
        }
        for (key, envelope) in &by_key {
            if matches!(
                envelope,
                CaptureEnvelopeV1::EventBatch(_) | CaptureEnvelopeV1::Usage(_)
            ) && selected.len() < limit
            {
                selected.insert(key.clone());
            }
        }
        for (identity, start_key) in starts {
            let Some(finish_key) = finishes.get(&identity) else {
                continue;
            };
            if selected.len().saturating_add(2) > limit {
                break;
            }
            selected.insert(start_key);
            selected.insert(finish_key.clone());
        }
        if selected.is_empty() {
            return Ok(CompactionReport::default());
        }

        let max_entries = self.limits.max_records.saturating_mul(16).min(65_536);
        state.restore_fifo_order();
        let mut unselected_observation_keys = BTreeSet::new();
        for (_, envelope) in &all_retained {
            unselected_observation_keys.extend(envelope_observation_keys(envelope));
        }
        for (key, envelope) in &by_key {
            if !selected.contains(key) {
                unselected_observation_keys.extend(envelope_observation_keys(envelope));
            }
        }
        let mut ordinal = state
            .entries
            .values()
            .map(|entry| entry.ordinal)
            .max()
            .unwrap_or(0);
        let mut removed_bytes = 0_u64;
        let mut removed_observations = BTreeSet::new();
        let mut protected_observations = BTreeSet::new();
        let mut removed_ephemeral_observations = BTreeSet::new();
        for key in &selected {
            let envelope = by_key.get(key).ok_or_else(|| {
                CaptureError::Conflict("acknowledged envelope disappeared during compaction".into())
            })?;
            let bytes = serde_json::to_vec(envelope)?;
            let compacted = CompactedEnvelopeV1 {
                ordinal: ordinal.saturating_add(1),
                digest: sha256(&bytes),
                envelope: (retain_compacted_envelope(envelope)
                    && (matches!(
                        envelope,
                        CaptureEnvelopeV1::ActionStart(_) | CaptureEnvelopeV1::ActionFinish(_)
                    ) || (bytes.len() as u64).saturating_add(256)
                        <= self.limits.max_total_bytes / 2))
                    .then(|| envelope.clone()),
            };
            if let Some(existing) = state.entries.get(key)
                && (existing.digest != compacted.digest || existing.envelope != compacted.envelope)
            {
                return Err(CaptureError::Conflict(
                    "compacted envelope identity conflicts with retained bytes".into(),
                ));
            }
            if !state.entries.contains_key(key) {
                ordinal = compacted.ordinal;
                state.entries.insert(key.clone(), compacted);
            }
            removed_bytes = removed_bytes
                .saturating_add(bytes.len() as u64)
                .saturating_add(64);
            let observed_operation_id = match envelope {
                CaptureEnvelopeV1::ActionFinish(finish) => Some(finish.operation_id.as_str()),
                CaptureEnvelopeV1::EventBatch(batch)
                    if claimed_event_operation(&batch.operation_id) =>
                {
                    Some(batch.operation_id.as_str())
                }
                _ => None,
            };
            if let Some(operation_id) = observed_operation_id {
                let observation_key = sha256(operation_id.as_bytes());
                let observation_path = self.root.join("observations").join(&observation_key);
                match read_bounded(&observation_path, 64) {
                    Ok(fingerprint) => {
                        let fingerprint = String::from_utf8(fingerprint).map_err(|_| {
                            CaptureError::Invalid(
                                "native observation fingerprint is not UTF-8".into(),
                            )
                        })?;
                        if !valid_digest(&fingerprint) {
                            return Err(CaptureError::Invalid(
                                "native observation fingerprint is invalid".into(),
                            ));
                        }
                        match state
                            .observations
                            .insert(observation_key.clone(), fingerprint.clone())
                        {
                            Some(existing) if existing != fingerprint => {
                                return Err(CaptureError::Conflict(
                                    "compacted native observation conflicts with retained history"
                                        .into(),
                                ));
                            }
                            Some(_) => {}
                            None => state.observation_order.push_back(observation_key.clone()),
                        }
                        protected_observations.insert(observation_key);
                        if removed_observations.insert(observation_path) {
                            removed_bytes = removed_bytes.saturating_add(64);
                        }
                    }
                    Err(CaptureError::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            } else if let CaptureEnvelopeV1::EventBatch(batch) = envelope
                && (visible_history_operation_prefix(&batch.operation_id).is_some()
                    || associated_hook_operation(&batch.operation_id))
            {
                for obs_key in envelope_observation_keys(envelope) {
                    if unselected_observation_keys.contains(&obs_key) {
                        continue;
                    }
                    let observation_path = self.root.join("observations").join(&obs_key);
                    match fs::symlink_metadata(&observation_path) {
                        Ok(metadata)
                            if metadata.file_type().is_file()
                                && !metadata.file_type().is_symlink() =>
                        {
                            if removed_ephemeral_observations.insert(observation_path) {
                                removed_bytes = removed_bytes.saturating_add(metadata.len());
                            }
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        let state_bytes = match state.bounded_bytes(
            max_entries,
            self.limits.max_total_bytes / 2,
            &selected,
            &protected_observations,
        ) {
            Ok(bytes) => bytes,
            Err(CaptureError::Limit(_)) if limit > 2 => {
                // A smaller page lets today’s receipts fit beside any protected starts.
                return self.compact_acknowledged_locked((limit / 2).max(2));
            }
            Err(CaptureError::Limit(_)) => {
                // If a minimal page still exceeds the receipt budget, keep non-action digests.
                // The acknowledged payload is already on the Hub.
                for key in &selected {
                    if let Some(entry) = state.entries.get_mut(key)
                        && matches!(
                            entry.envelope,
                            Some(CaptureEnvelopeV1::EventBatch(_) | CaptureEnvelopeV1::Usage(_))
                        )
                    {
                        entry.envelope = None;
                    }
                }
                state.bounded_bytes(
                    max_entries,
                    self.limits.max_total_bytes / 2,
                    &selected,
                    &protected_observations,
                )?
            }
            Err(error) => return Err(error),
        };
        let (current_records, current_bytes) = usage(&self.root, self.limits.max_records)?;
        let cursor_path = self.root.join("delivery-cursor-v1.json");
        let cursor_compacted = load_delivery_cursor(&self.root)?
            .is_some_and(|cursor| state.entries.contains_key(&cursor));
        let cursor_bytes = if cursor_compacted {
            fs::metadata(&cursor_path).map_or(0, |metadata| metadata.len())
        } else {
            0
        };
        let removed_records = selected
            .len()
            .saturating_mul(2)
            .saturating_add(removed_observations.len())
            .saturating_add(removed_ephemeral_observations.len())
            .saturating_add(usize::from(cursor_compacted));
        let post_records = current_records.saturating_sub(removed_records);
        let post_bytes = current_bytes
            .saturating_sub(old_state_bytes)
            .saturating_sub(removed_bytes)
            .saturating_sub(cursor_bytes)
            .saturating_add(state_bytes.len() as u64);
        let records_exceed =
            post_records > self.limits.max_records && post_records >= current_records;
        let bytes_exceed = post_bytes > self.limits.max_total_bytes && post_bytes >= current_bytes;
        if records_exceed || bytes_exceed {
            return Err(CaptureError::Limit(
                "compaction selection would still exceed the configured spool limit".into(),
            ));
        }
        atomic_replace(&state_path, &state_bytes)?;
        recover_compacted_remainders(self)?;
        if !removed_ephemeral_observations.is_empty() {
            for path in &removed_ephemeral_observations {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            File::open(self.root.join("observations"))?.sync_all()?;
        }
        Ok(CompactionReport {
            envelopes: selected.len(),
            bytes_reclaimed: removed_bytes
                .saturating_sub((state_bytes.len() as u64).saturating_sub(old_state_bytes)),
        })
    }

    /// Allocates one durable, replay-stable stream sequence. Replaying the same event id returns
    /// its original sequence; a different event consumes the next value.
    pub fn sequence_for(&self, session_id: &str, event_id: &str) -> Result<u64> {
        validate_session_key(session_id, event_id)?;
        let path = self.session_state_path(session_id);
        let log_path = self.session_log_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        if let Some(sequence) = state.events.get(event_id) {
            return Ok(*sequence);
        }
        let log = self.sequence_log(&log_path, state.next)?;
        let digest = sha256(event_id.as_bytes());
        if let Some((_, sequence)) = log.iter().find(|(logged, _)| *logged == digest) {
            return Ok(*sequence);
        }
        let mut sequence = next_sequence(&state, &log)?;
        let trimmed = state.events.len().saturating_add(log.len()) >= MAX_SEQUENCE_EVENTS;
        self.trim_sequence_log_at_ceiling(session_id, &state, &log)?;
        drop(log);
        if trimmed {
            state = load_sequence_state(&path)?;
        }
        let state_write = if state.event_log {
            0
        } else {
            state.event_log = true;
            let size = serde_json::to_vec(&state)?.len() as u64;
            state.event_log = false;
            size
        };
        let reserve = || {
            self.reserve(
                SEQUENCE_LOG_RECORD as u64 + state_write,
                usize::from(!log_path.exists()) + usize::from(state_write > 0),
            )
        };
        if self.admit_with_reclamation(reserve, None, BTreeSet::new)? {
            state = load_sequence_state(&path)?;
            let log = self.sequence_log(&log_path, state.next)?;
            sequence = next_sequence(&state, &log)?;
        }
        if !state.event_log {
            state.event_log = true;
            save_sequence_state(&path, &state, self)?;
        }
        self.append_sequence_record(&log_path, state.next, digest, sequence, false)?;
        Ok(sequence)
    }

    fn trim_sequence_log_at_ceiling(
        &self,
        session: &str,
        state: &SequenceState,
        log: &[(String, u64)],
    ) -> Result<()> {
        if state.events.len().saturating_add(log.len()) < MAX_SEQUENCE_EVENTS {
            return Ok(());
        }
        if log.len() > MAX_SEQUENCE_EVENTS / 2 {
            rewrite_sequence_log(&self.session_log_path(session), &log[log.len() / 2..])?;
        } else {
            // The old JSON map precedes every log entry. Its monotonic next value stays intact.
            let mut state = state.clone();
            let mut events: Vec<_> = state.events.into_iter().collect();
            events.sort_unstable_by_key(|(_, sequence)| *sequence);
            state.events = events.drain(events.len() / 2..).collect();
            atomic_replace(
                &self.session_state_path(session),
                &serde_json::to_vec(&state)?,
            )?;
        }
        Ok(())
    }

    fn trim_sequence_logs(&self, reserve: &impl Fn() -> Result<()>) -> Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension() != Some(OsStr::new("events"))
                || !entry.file_name().to_str().is_some_and(appended_root_record)
            {
                continue;
            }
            let log = self.sequence_log(&path, 1)?;
            if log.len() > 1 {
                // Keep the high water and the newest replay identities under byte pressure.
                rewrite_sequence_log(&path, &log[log.len() - (log.len() / 2).min(128)..])?;
                if !needs_capacity(reserve())? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The parsed `.events` log, reused while the installed file keeps the stamp it was parsed at.
    fn sequence_log(&self, path: &Path, floor: u64) -> Result<Arc<Vec<(String, u64)>>> {
        let stamp = match fs::symlink_metadata(path) {
            Ok(metadata) => FileStamp::of(&metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Arc::default());
            }
            Err(error) => return Err(error.into()),
        };
        if let Ok(cached) = self.sequence_log_cache.lock()
            && let Some((cached_path, cached_floor, cached_stamp, log)) = cached.as_ref()
            && cached_path == path
            && *cached_floor == floor
            && *cached_stamp == stamp
        {
            return Ok(Arc::clone(log));
        }
        let log = Arc::new(load_sequence_log(path, floor)?);
        if let Ok(mut cached) = self.sequence_log_cache.lock() {
            *cached = Some((path.to_owned(), floor, stamp, Arc::clone(&log)));
        }
        Ok(log)
    }

    /// Appends one durable allocation. Only the 86-byte record is written, so a session's
    /// per-event cost does not grow with the number of sequences it already holds.
    fn append_sequence_record(
        &self,
        path: &Path,
        floor: u64,
        digest: String,
        sequence: u64,
        check_capacity: bool,
    ) -> Result<()> {
        let record = format!("{digest} {sequence:020}\n");
        debug_assert_eq!(record.len(), SEQUENCE_LOG_RECORD);
        let created = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => false,
            Ok(_) => {
                return Err(CaptureError::Invalid(
                    "session sequence log is not a regular file".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        if check_capacity {
            self.reserve(record.len() as u64, usize::from(created))?;
        }
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // A torn final record from a crashed append was never returned to a caller.
        let before = FileStamp::of(&file.metadata()?);
        let length = before.len;
        let aligned = length - length % SEQUENCE_LOG_RECORD as u64;
        if aligned != length {
            file.set_len(aligned)?;
        }
        file.write_all(record.as_bytes())?;
        file.sync_all()?;
        if created {
            File::open(&self.root)?.sync_all()?;
        }
        // A parse of the pre-append file ignored any torn tail, so it plus this record equals a
        // fresh parse; past the read bound the next load must fail as it always did.
        let stamp = FileStamp::of(&file.metadata()?);
        if let Ok(mut cached) = self.sequence_log_cache.lock() {
            match cached.as_mut() {
                Some((cached_path, cached_floor, cached_stamp, log))
                    if cached_path == path
                        && *cached_floor == floor
                        && *cached_stamp == before
                        && stamp.len <= MAX_SEQUENCE_BYTES =>
                {
                    Arc::make_mut(log).push((digest, sequence));
                    *cached_stamp = stamp;
                }
                _ => *cached = None,
            }
        }
        Ok(())
    }

    /// Allocates a fresh durable identity when the provider supplies no replay-stable event
    /// identity. Every invocation gets a new occurrence; the adapter pairs it with an explicit
    /// identity-uncertainty gap because a provider retry cannot be distinguished from a new event.
    pub fn uncertain_event_id(&self, session_id: &str, fingerprint: &str) -> Result<String> {
        validate_session_key(session_id, fingerprint)?;
        let path = self.session_state_path(session_id);
        let log_path = self.session_log_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        let log = self.sequence_log(&log_path, state.next)?;
        self.trim_sequence_log_at_ceiling(session_id, &state, &log)?;
        let sequence = next_sequence(&state, &log)?;
        drop(log);
        state = load_sequence_state(&path)?;
        state.uncertain_occurrences = state
            .uncertain_occurrences
            .checked_add(1)
            .ok_or_else(|| CaptureError::Limit("uncertain occurrence overflow".into()))?;
        let event_id = format!(
            "evt:{}",
            sha256(
                format!(
                    "{session_id}\0uncertain\0{}\0{fingerprint}",
                    state.uncertain_occurrences
                )
                .as_bytes()
            )
        );
        // The counter is durable before the record, so a crash never reissues this identity.
        state.event_log = true;
        save_sequence_state(&path, &state, self)?;
        self.append_sequence_record(
            &log_path,
            state.next,
            sha256(event_id.as_bytes()),
            sequence,
            true,
        )?;
        Ok(event_id)
    }

    pub fn session_origin_observed(&self, session_id: &str) -> Result<bool> {
        validate_session_key(session_id, "start")?;
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        Ok(load_sequence_state(&path)?.start_observed)
    }

    pub fn mark_session_origin_observed(&self, session_id: &str) -> Result<()> {
        validate_session_key(session_id, "start")?;
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        if state.start_observed {
            return Ok(());
        }
        state.start_observed = true;
        save_sequence_state(&path, &state, self)
    }

    /// Remembers that a session's tool call named secret files, so its result is withheld even
    /// when it arrives without the call's input. At most `MAX_WITHHELD_TOOLS` calls are kept and
    /// the earliest remembered gives way. Entries are kept after a lookup, so a result processed
    /// again (a retried import) is withheld again.
    pub fn remember_withheld_tool(
        &self,
        session_id: &str,
        tool_id: &str,
        paths: &[String],
    ) -> Result<()> {
        validate_session_key(session_id, "withheld-tool")?;
        if tool_id.is_empty() || tool_id.len() > 255 || paths.is_empty() {
            return Ok(());
        }
        let paths: Vec<String> = paths
            .iter()
            .take(MAX_WITHHELD_PATHS)
            .map(|path| {
                let mut end = path.len().min(MAX_WITHHELD_PATH_BYTES);
                while !path.is_char_boundary(end) {
                    end -= 1;
                }
                path[..end].to_owned()
            })
            .collect();
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        let tools = &mut state.withheld_tools;
        if let Some(index) = tools.iter().position(|(id, _)| id == tool_id) {
            if tools[index].1 == paths {
                return Ok(());
            }
            tools.remove(index);
        }
        if tools.len() >= MAX_WITHHELD_TOOLS {
            tools.drain(..=tools.len() - MAX_WITHHELD_TOOLS);
        }
        tools.push((tool_id.to_owned(), paths));
        save_sequence_state(&path, &state, self)
    }

    /// The secret files a session's tool call named, if it was remembered.
    pub fn withheld_tool(&self, session_id: &str, tool_id: &str) -> Result<Option<Vec<String>>> {
        validate_session_key(session_id, "withheld-tool")?;
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        Ok(load_sequence_state(&path)?
            .withheld_tools
            .into_iter()
            .find_map(|(id, paths)| (id == tool_id).then_some(paths)))
    }

    pub fn provider_history_cursor(
        &self,
        session_id: &str,
    ) -> Result<Option<ProviderHistoryCursorV1>> {
        validate_session_key(session_id, "provider-history")?;
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        Ok(load_sequence_state(&path)?.provider_history)
    }

    pub(crate) fn history_start_cursor(
        &self,
        session_id: &str,
        key: &str,
    ) -> Result<Option<HistoryStartCursorV1>> {
        validate_session_key(session_id, "history-start")?;
        let _lock = self.lock()?;
        Ok(load_sequence_state(&self.session_state_path(session_id))?
            .history_starts
            .get(key)
            .cloned())
    }

    pub(crate) fn advance_history_start_cursor(
        &self,
        session_id: &str,
        key: &str,
        expected: Option<&HistoryStartCursorV1>,
        next: HistoryStartCursorV1,
    ) -> Result<()> {
        validate_session_key(session_id, "history-start")?;
        if !valid_digest(key)
            || !valid_provider_history_cursor(&next.file)
            || next.file.canonical_session_id != session_id
            || !valid_digest(&next.header_digest)
            || next.pending_calls.len() > 256
            || next
                .pending_calls
                .iter()
                .any(|id| !bounded_identifier(id, 255))
        {
            return Err(CaptureError::Invalid(
                "native start proof cursor is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        let path = self.session_state_path(session_id);
        let mut state = load_sequence_state(&path)?;
        if state.history_starts.get(key) != expected {
            return Err(CaptureError::Conflict(
                "native start proof changed concurrently".into(),
            ));
        }
        if !state.history_starts.contains_key(key) && state.history_starts.len() >= 256 {
            return Err(CaptureError::Limit(
                "native start proof association limit reached".into(),
            ));
        }
        state.history_starts.insert(key.to_owned(), next);
        save_sequence_state(&path, &state, self)
    }

    pub(crate) fn visible_history_cursor(
        &self,
        session_id: &str,
        work_id: &str,
        generation: i64,
    ) -> Result<Option<VisibleHistoryCursorV1>> {
        validate_session_key(session_id, "visible-history")?;
        let _lock = self.lock()?;
        let state = load_sequence_state(&self.session_state_path(session_id))?;
        Ok(state
            .visible_history
            .get(&visible_history_key(work_id, generation))
            .cloned())
    }

    /// Advances only after every selected complete record has been durably queued. A concurrent
    /// reader may already have advanced farther through the same file and association.
    pub(crate) fn advance_visible_history_cursor(
        &self,
        session_id: &str,
        expected: Option<&VisibleHistoryCursorV1>,
        next: VisibleHistoryCursorV1,
    ) -> Result<()> {
        validate_session_key(session_id, "visible-history")?;
        if !valid_provider_history_cursor(&next.file)
            || next.file.canonical_session_id != session_id
            || !valid_digest(&next.header_digest)
            || next
                .model
                .as_ref()
                .is_some_and(|model| !bounded_identifier(model, 255))
            || next.questions.offset != next.file.offset
            || next.questions.pending.len() > 256
        {
            return Err(CaptureError::Invalid(
                "visible history cursor is invalid".into(),
            ));
        }
        let path = self.session_state_path(session_id);
        let key = visible_history_key(&next.file.work_id, next.file.generation);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        let same_file = |previous: &VisibleHistoryCursorV1| {
            previous.harness == next.harness
                && previous.file.path_digest == next.file.path_digest
                && previous.file.file_inode == next.file.file_inode
                && previous.file.canonical_session_id == next.file.canonical_session_id
                && previous.file.work_id == next.file.work_id
                && previous.file.generation == next.file.generation
                && previous.header_digest == next.header_digest
        };
        if let Some(previous) = expected
            && (!same_file(previous)
                || previous.file.offset > next.file.offset
                || previous.line_number > next.line_number)
        {
            return Err(CaptureError::Conflict(
                "visible history was replaced or truncated".into(),
            ));
        }
        let current = state.visible_history.get(&key);
        if current != expected {
            if current.is_some_and(|current| {
                same_file(current)
                    && current.file.offset >= next.file.offset
                    && current.line_number >= next.line_number
            }) {
                return Ok(());
            }
            return Err(CaptureError::Conflict(
                "visible history cursor changed concurrently".into(),
            ));
        }
        if current.is_none() && state.visible_history.len() >= 256 {
            return Err(CaptureError::Limit(
                "visible history association limit reached".into(),
            ));
        }
        state.visible_history.insert(key, next);
        save_sequence_state(&path, &state, self)
    }

    /// Advances one exact provider-history file only after its complete records were durably
    /// queued. Replacement and truncation remain conflicts rather than being reattributed.
    pub fn advance_provider_history_cursor(
        &self,
        session_id: &str,
        expected: Option<&ProviderHistoryCursorV1>,
        next: ProviderHistoryCursorV1,
    ) -> Result<()> {
        validate_session_key(session_id, "provider-history")?;
        if !valid_provider_history_cursor(&next) {
            return Err(CaptureError::Invalid(
                "provider history cursor is invalid".into(),
            ));
        }
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        if state.provider_history.as_ref() != expected {
            if state.provider_history.as_ref() == Some(&next) {
                return Ok(());
            }
            return Err(CaptureError::Conflict(
                "provider history cursor changed concurrently".into(),
            ));
        }
        if let Some(previous) = expected
            && (previous.path_digest != next.path_digest
                || previous.file_inode != next.file_inode
                || previous.work_id != next.work_id
                || previous.generation != next.generation
                || previous.canonical_session_id != next.canonical_session_id
                || next.offset < previous.offset)
        {
            return Err(CaptureError::Conflict(
                "provider history was replaced or truncated".into(),
            ));
        }
        state.provider_history = Some(next);
        save_sequence_state(&path, &state, self)
    }

    /// Rebinds one unchanged provider-history file to a new Work generation at a snapshot
    /// boundary. The caller records the skipped association boundary before this CAS.
    pub(crate) fn rebind_provider_history_cursor(
        &self,
        session_id: &str,
        expected: &ProviderHistoryCursorV1,
        next: ProviderHistoryCursorV1,
    ) -> Result<()> {
        validate_session_key(session_id, "provider-history")?;
        if !valid_provider_history_cursor(&next)
            || expected.canonical_session_id != session_id
            || next.canonical_session_id != session_id
        {
            return Err(CaptureError::Invalid(
                "provider history rebind cursor is invalid".into(),
            ));
        }
        if expected.path_digest != next.path_digest
            || expected.file_inode != next.file_inode
            || next.offset < expected.offset
            || (expected.work_id == next.work_id && expected.generation == next.generation)
        {
            return Err(CaptureError::Conflict(
                "provider history rebind changed file identity, moved backward, or kept the same association"
                    .into(),
            ));
        }
        let path = self.session_state_path(session_id);
        let _lock = self.lock()?;
        let mut state = load_sequence_state(&path)?;
        if state.provider_history.as_ref() != Some(expected) {
            if state.provider_history.as_ref() == Some(&next) {
                return Ok(());
            }
            return Err(CaptureError::Conflict(
                "provider history cursor changed concurrently".into(),
            ));
        }
        state.provider_history = Some(next);
        save_sequence_state(&path, &state, self)
    }

    /// Allocates one spool-local durable order for a stable observed operation. The value records
    /// local causal observation only; it does not compare clocks or authority across spools.
    pub fn observed_order_for(&self, operation_id: &str) -> Result<u64> {
        if !bounded_identifier(operation_id, 255) {
            return Err(CaptureError::Invalid(
                "observed operation id is invalid".into(),
            ));
        }
        let path = self.root.join("order-v1.json");
        let _lock = self.lock()?;
        let mut state = load_observed_order_state(&path, self.limits.max_total_bytes)?;
        if let Some(order) = state.orders.get(operation_id) {
            return Ok(*order);
        }
        let compacted = self.compaction_state()?;
        if let Some(order) = compacted_observed_order(&compacted, operation_id)? {
            return Ok(order);
        }
        if state.orders.len() >= 65_536 || state.next == 0 {
            return Err(CaptureError::Limit(
                "observed action order reached its retention bound".into(),
            ));
        }
        let order = state.next;
        state.next = state
            .next
            .checked_add(1)
            .ok_or_else(|| CaptureError::Limit("observed action order overflow".into()))?;
        state.orders.insert(operation_id.to_owned(), order);
        let bytes = serde_json::to_vec(&state)?;
        if bytes.len() as u64 > self.limits.max_total_bytes / 4 {
            return Err(CaptureError::Limit(
                "observed action order exceeds its byte bound".into(),
            ));
        }
        self.reserve_replace(&path, bytes.len() as u64)?;
        atomic_replace(&path, &bytes)?;
        Ok(order)
    }

    /// Removes an order allocated for an operation that definitively never obtained a durable
    /// action start. Monotonic order values are never reused.
    pub(crate) fn release_observed_order(
        &self,
        operation_id: &str,
        expected_order: u64,
    ) -> Result<()> {
        if !bounded_identifier(operation_id, 255) || expected_order == 0 {
            return Err(CaptureError::Invalid(
                "released observed action order is invalid".into(),
            ));
        }
        let _lock = self.lock()?;
        let start_key = envelope_key_parts("start", operation_id);
        if self
            .root
            .join("outbox")
            .join(format!("{start_key}.json"))
            .exists()
            || self.compaction_state()?.entries.contains_key(&start_key)
        {
            return Err(CaptureError::Conflict(
                "cannot release an order with a retained action start".into(),
            ));
        }
        let path = self.root.join("order-v1.json");
        let mut state = load_observed_order_state(&path, self.limits.max_total_bytes)?;
        match state.orders.get(operation_id) {
            None => return Ok(()),
            Some(order) if *order == expected_order => {}
            Some(_) => {
                return Err(CaptureError::Conflict(
                    "released observed action order differs from retained order".into(),
                ));
            }
        }
        state.orders.remove(operation_id);
        let bytes = serde_json::to_vec(&state)?;
        self.reserve_replace(&path, bytes.len() as u64)?;
        atomic_replace(&path, &bytes)
    }

    fn session_state_path(&self, session_id: &str) -> PathBuf {
        self.root
            .join("sessions")
            .join(format!("{}.json", sha256(session_id.as_bytes())))
    }

    /// Append-only allocations, kept at the root so `sessions/` still holds exactly one JSON
    /// state per session for existing readers.
    fn session_log_path(&self, session_id: &str) -> PathBuf {
        self.root
            .join(format!("session-{}.events", sha256(session_id.as_bytes())))
    }

    fn lock(&self) -> Result<SpoolLock> {
        let lock =
            SpoolLock(self.acquire_bound_lock("spool.lock", self.identity.spool_lock, false)?);
        self.recover_retention_eviction()?;
        Ok(lock)
    }

    fn acquire_bound_lock(
        &self,
        name: &str,
        expected: FileIdentityV1,
        nonblocking: bool,
    ) -> Result<File> {
        let file = {
            let claim = DirectoryClaim::lock(open_private_directory(&self.root)?)?;
            self.validate_identity_claim(&claim.0)?;
            let file = openat_existing_private_file(&claim.0, OsStr::new(name))?;
            if file_identity(&file)? != expected {
                return Err(CaptureError::Conflict(format!(
                    "spool_v4_identity_mismatch: {name} identity changed"
                )));
            }
            drop(claim);
            file
        };
        let operation = if nonblocking {
            libc::LOCK_EX | libc::LOCK_NB
        } else {
            libc::LOCK_EX
        };
        // SAFETY: `file` is owned and remains live on success.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        {
            let claim = DirectoryClaim::lock(open_private_directory(&self.root)?)?;
            self.validate_identity_claim(&claim.0)?;
            let current = openat_existing_private_file(&claim.0, OsStr::new(name))?;
            if file_identity(&file)? != expected || file_identity(&current)? != expected {
                return Err(CaptureError::Conflict(format!(
                    "spool_v4_identity_mismatch: {name} was replaced during acquisition"
                )));
            }
        }
        Ok(file)
    }

    fn validate_identity_claim(&self, directory: &File) -> Result<()> {
        if file_identity(directory)? != self.identity.root
            || path_identity(&self.root)? != self.identity.root
        {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool root identity changed".into(),
            ));
        }
        let bytes = read_bounded_at(
            directory,
            OsStr::new("capture-spool-v4.json"),
            MAX_DEFERRED_BYTES,
        )
        .map_err(|_| {
            CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool identity commit is unavailable".into(),
            )
        })?;
        let current: SpoolIdentityV1 = serde_json::from_slice(&bytes).map_err(|_| {
            CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool identity commit is invalid".into(),
            )
        })?;
        if current != self.identity {
            return Err(CaptureError::Conflict(
                "spool_v4_identity_mismatch: capture spool identity commit changed".into(),
            ));
        }
        // Opening the spool checks every retained file; each lock re-checks the root and its
        // directories only. Rescanning every file per lock made one hook O(locks x files).
        validate_private_authority_layout(directory, false)?;
        Ok(())
    }

    fn envelope(&self, kind: &str, operation_id: &str) -> Result<Option<CaptureEnvelopeV1>> {
        let _lock = self.lock()?;
        retained_envelope(self, kind, operation_id)
    }

    /// Slow path for top-level capture admissions. The caller already holds the spool lock.
    fn admit_with_reclamation(
        &self,
        reserve: impl Fn() -> Result<()>,
        incoming: Option<&CaptureEnvelopeV1>,
        protect: impl FnOnce() -> BTreeSet<String>,
    ) -> Result<bool> {
        if !needs_capacity(reserve())? {
            return Ok(false);
        }
        let mut protected = protect();
        if let Some(envelope) = incoming {
            self.protect_envelope_artifacts(&mut protected, envelope);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs() as i64);
        self.recover_retention_eviction()?;
        self.prune_deferred_locked(now)?;
        self.expire_claims_locked(now)?;
        if !needs_capacity(reserve())? {
            return Ok(true);
        }
        let acknowledged = self.root.join("acknowledged");
        while fs::read_dir(&acknowledged)?.next().is_some() {
            let report = self.compact_acknowledged_locked(MAX_COMPACTION_PAGE)?;
            if !needs_capacity(reserve())? {
                return Ok(true);
            }
            if report.envelopes == 0 {
                break;
            }
        }
        self.prune_observations_locked(now)?;
        while self.free_uploaded_bodies_locked(now, &protected)? != 0 {
            if !needs_capacity(reserve())? {
                return Ok(true);
            }
        }
        if !needs_capacity(reserve())? {
            return Ok(true);
        }
        // This index is disposable and can make delivery progress expensive when left at the cap.
        remove_if_present(&self.root.join(DELIVERY_INDEX))?;
        if !needs_capacity(reserve())? {
            return Ok(true);
        }

        let (claims, observations) = self.retention_claims(&mut protected)?;
        let mut outbox: BTreeMap<_, _> = retained_envelopes(&self.root, self.limits)?
            .into_iter()
            .collect();
        // Bodies the outbox still names, counted so an eviction frees exactly the bodies only it
        // referenced.
        let mut references = BTreeMap::<String, usize>::new();
        for record in outbox.values() {
            for digest in self.envelope_artifacts(record) {
                *references.entry(digest).or_default() += 1;
            }
        }
        let (_, mut ledger) = self.load_body_ledger()?;
        // Removing a body nothing names loses no record, so those go first, oldest first.
        let artifacts = self.root.join("artifacts");
        let mut bodies = Vec::new();
        for name in regular_file_names(&artifacts, MAX_PHYSICAL_RECORDS)? {
            if valid_digest(&name) && !protected.contains(&name) && !references.contains_key(&name)
            {
                let info = fs::metadata(artifacts.join(&name))?;
                bodies.push((info.modified()?, name));
            }
        }
        bodies.sort_unstable();
        for (_, digest) in bodies {
            self.remove_bodies_locked(&mut ledger, &BTreeSet::from([digest]))?;
            if !needs_capacity(reserve())? {
                return Ok(true);
            }
        }
        let bytes_full =
            || matches!(reserve(), Err(CaptureError::Limit(reason)) if reason == STORE_BYTES_FULL);
        if bytes_full() {
            self.trim_compaction_for_admission(&reserve)?;
            if !needs_capacity(reserve())? {
                return Ok(true);
            }
        }

        let mut starts = BTreeMap::<_, usize>::new();
        for envelope in outbox.values() {
            if let CaptureEnvelopeV1::ActionStart(start) = envelope {
                *starts.entry(action_key_start(start)).or_default() += 1;
            }
        }
        let mut finishes = BTreeMap::<_, Vec<_>>::new();
        let mut eligible = Vec::new();
        for (key, envelope) in &outbox {
            let bytes = serde_json::to_vec(envelope)?;
            if exact_acknowledgement(&self.root, key, &bytes)? || claims.contains(key) {
                continue;
            }
            match envelope {
                CaptureEnvelopeV1::ActionFinish(finish) => {
                    finishes
                        .entry(action_key_finish(finish))
                        .or_default()
                        .push(key.clone());
                    continue;
                }
                CaptureEnvelopeV1::EventBatch(batch)
                    if batch.operation_id.starts_with(RETENTION_GAP_PREFIX) =>
                {
                    continue;
                }
                _ => {}
            }
            let modified =
                fs::metadata(self.root.join("outbox").join(format!("{key}.json")))?.modified()?;
            eligible.push((modified, key.clone()));
        }
        eligible.sort_unstable();
        for (_, key) in eligible {
            let Some(envelope) = outbox.get(&key) else {
                continue;
            };
            let mut keys = vec![key.clone()];
            let mut previous_gap = None;
            let mut gap = None;
            let mut start_operation = None;
            match envelope {
                CaptureEnvelopeV1::ActionStart(start) => {
                    // Ambiguous duplicates and half-pairs stay in the outbox.
                    let identity = action_key_start(start);
                    if starts.get(&identity) != Some(&1) {
                        continue;
                    }
                    let Some([finish]) = finishes.get(&identity).map(Vec::as_slice) else {
                        continue;
                    };
                    if incoming.is_some_and(|record| {
                        matches!(record, CaptureEnvelopeV1::ActionFinish(next)
                            if action_key_finish(next) == identity)
                    }) {
                        continue;
                    }
                    keys.push(finish.clone());
                    start_operation = Some(start.operation_id.clone());
                }
                CaptureEnvelopeV1::EventBatch(batch) => {
                    let (replacement, old) = self.retention_gap(batch, &outbox, incoming, now)?;
                    gap = Some(replacement);
                    previous_gap = old;
                }
                _ => {}
            }
            let mut remove_observations = BTreeSet::new();
            let mut evicted = Vec::new();
            for key in &keys {
                if let Some(record) = outbox.remove(key) {
                    remove_observations.extend(envelope_observation_keys(&record));
                    evicted.push(record);
                }
            }
            if let Some(key) = &previous_gap {
                outbox.remove(key);
            }
            let mut freed = BTreeSet::new();
            for record in &evicted {
                for digest in self.envelope_artifacts(record) {
                    let Some(count) = references.get_mut(&digest) else {
                        continue;
                    };
                    *count -= 1;
                    if *count == 0 {
                        references.remove(&digest);
                        if !protected.contains(&digest) {
                            freed.insert(digest);
                        }
                    }
                }
            }
            if !remove_observations.is_empty() {
                remove_observations.retain(|key| !observations.contains(key));
                for record in outbox.values().chain(incoming) {
                    for key in envelope_observation_keys(record) {
                        remove_observations.remove(&key);
                    }
                }
            }
            let eviction = RetentionEviction {
                keys,
                previous_gap,
                gap,
                start_operation,
                observations: remove_observations.into_iter().collect(),
                at: now,
            };
            atomic_write(
                &self.root.join(RETENTION_EVICTION),
                &serde_json::to_vec(&eviction)?,
            )?;
            self.finish_retention_eviction(&eviction)?;
            // After the tombstone, so a crash here leaves only orphans the next admission sweeps.
            if !freed.is_empty() {
                self.remove_bodies_locked(&mut ledger, &freed)?;
            }
            if let Some(gap) = eviction.gap {
                let record = CaptureEnvelopeV1::EventBatch(gap);
                outbox.insert(envelope_key(&record), record);
            }
            if !needs_capacity(reserve())? {
                return Ok(true);
            }
        }
        if bytes_full() {
            self.trim_sequence_logs(&reserve)?;
        }
        reserve()?;
        Ok(true)
    }

    fn envelope_artifacts(&self, envelope: &CaptureEnvelopeV1) -> BTreeSet<String> {
        let mut digests = BTreeSet::new();
        self.protect_envelope_artifacts(&mut digests, envelope);
        digests
    }

    fn remove_bodies_locked(
        &self,
        ledger: &mut BodyLedger,
        removed: &BTreeSet<String>,
    ) -> Result<()> {
        self.remove_artifacts_locked(ledger, removed)?;
        ledger.shared.retain(|key| !removed.contains(key));
        ledger.local.retain(|key| !removed.contains(key));
        ledger.declared.retain(|(key, _)| !removed.contains(key));
        ledger.uploaded.retain(|(key, _)| !removed.contains(key));
        Ok(())
    }

    fn trim_compaction_for_admission(&self, reserve: &impl Fn() -> Result<()>) -> Result<()> {
        let path = self.root.join("compaction-v1.json");
        let mut state = load_compaction_state(&self.root, self.limits.max_total_bytes)?;
        state.restore_fifo_order();
        let empty = BTreeSet::new();
        while needs_capacity(reserve())? {
            let count = (state.receipt_count() / 8).max(1);
            if state.trim_receipts(count, &empty, &empty) == 0 {
                break;
            }
            atomic_replace(&path, &serde_json::to_vec(&state)?)?;
        }
        Ok(())
    }

    fn protect_source_artifact(&self, protected: &mut BTreeSet<String>, source: &SourceBindingV1) {
        if let SourceBindingV1::Git {
            captured_snapshot: Some(snapshot),
            ..
        } = source
        {
            protected.insert(snapshot.digest.clone());
            if let Ok(bytes) = self.read_artifact(snapshot) {
                protect_snapshot_blobs(protected, &bytes);
            }
        }
    }

    fn protect_envelope_artifacts(
        &self,
        protected: &mut BTreeSet<String>,
        envelope: &CaptureEnvelopeV1,
    ) {
        match envelope {
            CaptureEnvelopeV1::EventBatch(batch) => {
                for event in &batch.events {
                    protected.extend(
                        event
                            .artifact
                            .iter()
                            .map(|artifact| artifact.digest.clone()),
                    );
                    protected.extend(
                        event
                            .setup
                            .iter()
                            .map(|setup| setup.artifact.digest.clone()),
                    );
                }
            }
            CaptureEnvelopeV1::ActionStart(start) => {
                self.protect_source_artifact(protected, &start.source)
            }
            CaptureEnvelopeV1::ActionFinish(finish) => {
                protected.extend(
                    finish
                        .output_artifacts
                        .iter()
                        .map(|artifact| artifact.digest.clone()),
                );
            }
            CaptureEnvelopeV1::Usage(_) => {}
        }
    }

    fn retention_claims(
        &self,
        artifacts: &mut BTreeSet<String>,
    ) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
        let mut markers = recipe_attempt_markers(&self.root, self.limits.max_records)?;
        let directory = self.root.join("managed-invocations");
        for name in regular_file_names(&directory, self.limits.max_records)? {
            let marker: ManagedInvocationV1 =
                serde_json::from_slice(&read_bounded(&directory.join(name), MAX_DEFERRED_BYTES)?)?;
            validate_managed_invocation(&marker)?;
            markers.insert(marker.marker_id);
            if let Some(source) = &marker.source {
                self.protect_source_artifact(artifacts, source);
            }
        }
        let mut claims = BTreeSet::new();
        let mut observations = BTreeSet::new();
        for marker in markers {
            insert_marker_observation_keys(&mut observations, &marker);
            for (kind, operation) in [
                ("start", format!("native:start:{marker}")),
                ("finish", format!("native:finish:{marker}")),
                ("start", format!("recipe:start:{marker}")),
                ("finish", format!("recipe:finish:{marker}")),
                ("event", format!("managed:event:{marker}:pre")),
                ("event", format!("managed:event:{marker}:post")),
                ("event", format!("native:event:{marker}:pre")),
                ("event", format!("native:event:{marker}:post")),
            ] {
                claims.insert(envelope_key_parts(kind, &operation));
            }
        }
        Ok((claims, observations))
    }

    fn retention_gap(
        &self,
        evicted: &CaptureBatchV1,
        outbox: &BTreeMap<String, CaptureEnvelopeV1>,
        incoming: Option<&CaptureEnvelopeV1>,
        now: i64,
    ) -> Result<(CaptureBatchV1, Option<String>)> {
        let mut first = u64::MAX;
        let mut last = 0;
        for event in &evicted.events {
            first = first.min(event.sequence);
            last = last.max(event.sequence);
            if let Some(gap) = &event.gap {
                first = first.min(gap.first_missing);
                last = last.max(gap.last_missing);
            }
        }
        let mut previous_gap = None;
        let mut high_water = last;
        for (key, envelope) in outbox
            .iter()
            .map(|(key, envelope)| (Some(key), envelope))
            .chain(incoming.map(|envelope| (None, envelope)))
        {
            let CaptureEnvelopeV1::EventBatch(batch) = envelope else {
                continue;
            };
            if batch.session.session_id != evicted.session.session_id {
                continue;
            }
            high_water = high_water.max(batch.events.last().map_or(0, |event| event.sequence));
            if let Some(key) = key
                && batch.work_id == evicted.work_id
                && batch.generation == evicted.generation
                && batch.operation_id.starts_with(RETENTION_GAP_PREFIX)
                && let [event] = batch.events.as_slice()
                && let Some(gap) = &event.gap
                && !exact_acknowledgement(&self.root, key, &serde_json::to_vec(envelope)?)?
            {
                first = first.min(gap.first_missing);
                last = last.max(gap.last_missing);
                previous_gap = Some(key.clone());
            }
        }
        let session = &evicted.session.session_id;
        let log_path = self.session_log_path(session);
        let state = load_sequence_state(&self.session_state_path(session))?;
        let log = self.sequence_log(&log_path, state.next)?;
        let unused = next_sequence(&state, &log)?;
        let sequence = unused.max(high_water.saturating_add(1));
        if sequence >= i64::MAX as u64 {
            return Err(CaptureError::Limit("session sequence overflow".into()));
        }
        let id = sha256(
            format!(
                "{}\0{}\0{session}\0{sequence}",
                evicted.work_id, evicted.generation
            )
            .as_bytes(),
        );
        let event_id = format!("evt:{id}");
        let gap = CaptureBatchV1 {
            schema_version: evicted.schema_version,
            operation_id: format!("{RETENTION_GAP_PREFIX}{id}"),
            work_id: evicted.work_id.clone(),
            generation: evicted.generation,
            session: evicted.session.clone(),
            events: vec![CapturedEventV1 {
                event_id: event_id.clone(),
                sequence,
                observed_at: now,
                kind: CapturedEventKindV1::Gap,
                tool: None,
                artifact: None,
                setup: None,
                gap: Some(GapFactV1 {
                    first_missing: first,
                    last_missing: last,
                    reason: GapReasonV1::LocalRetentionExpired,
                }),
                boundary: None,
                subagent: None,
            }],
        };
        gap.validate()
            .map_err(|error| CaptureError::Invalid(error.to_string()))?;
        // The sequence is durable before the new operation can become visible to delivery.
        self.trim_sequence_log_at_ceiling(session, &state, &log)?;
        self.append_sequence_record(
            &log_path,
            state.next,
            sha256(event_id.as_bytes()),
            sequence,
            false,
        )?;
        Ok((gap, previous_gap))
    }

    fn recover_retention_eviction(&self) -> Result<()> {
        let bytes = match read_bounded(&self.root.join(RETENTION_EVICTION), MAX_DEFERRED_BYTES) {
            Ok(bytes) => bytes,
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let eviction: RetentionEviction = serde_json::from_slice(&bytes)?;
        if !eviction.valid() {
            return Err(CaptureError::Invalid(
                "invalid local capture eviction record".into(),
            ));
        }
        self.finish_retention_eviction(&eviction)
    }

    fn finish_retention_eviction(&self, eviction: &RetentionEviction) -> Result<()> {
        let outbox = self.root.join("outbox");
        let acknowledged = self.root.join("acknowledged");
        let observations = self.root.join("observations");
        self.tombstone_locked(
            &eviction.keys,
            eviction.previous_gap.as_ref(),
            None,
            CAPACITY_EVICTION_REASON,
            eviction.at,
        )?;
        for key in eviction.keys.iter().chain(&eviction.previous_gap) {
            remove_if_present(&outbox.join(format!("{key}.json")))?;
            remove_if_present(&acknowledged.join(key))?;
        }
        if let Some(gap) = &eviction.gap {
            let envelope = CaptureEnvelopeV1::EventBatch(gap.clone());
            let key = envelope_key(&envelope);
            let path = outbox.join(format!("{key}.json"));
            let bytes = serde_json::to_vec(&envelope)?;
            if !path.exists() {
                atomic_write(&path, &bytes)?;
            } else if read_bounded(&path, self.limits.max_total_bytes)? != bytes {
                return Err(CaptureError::Conflict(
                    "local retention gap conflicts with retained bytes".into(),
                ));
            }
        }
        if let Some(start) = &eviction.start_operation {
            let path = self.root.join("order-v1.json");
            let mut state = load_observed_order_state(&path, self.limits.max_total_bytes)?;
            if state.orders.remove(start).is_some() {
                atomic_replace(&path, &serde_json::to_vec(&state)?)?;
            }
        }
        for key in &eviction.observations {
            remove_if_present(&observations.join(key))?;
        }
        let cursor = load_delivery_cursor(&self.root)?;
        if cursor.as_ref().is_some_and(|key| {
            eviction.keys.contains(key) || eviction.previous_gap.as_ref() == Some(key)
        }) {
            remove_if_present(&self.root.join("delivery-cursor-v1.json"))?;
        }
        remove_if_present(&self.root.join(DELIVERY_INDEX))?;
        for directory in [&outbox, &acknowledged, &observations, &self.root] {
            File::open(directory)?.sync_all()?;
        }
        remove_if_present(&self.root.join(RETENTION_EVICTION))?;
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    fn reserve(&self, additional_bytes: u64, additional_records: usize) -> Result<()> {
        let outstanding = || outstanding_actions(&self.root, self.limits.max_records);
        self.reserve_with_action_capacity(additional_bytes, additional_records, outstanding, 0, 0)
    }

    fn reserve_replace(&self, path: &Path, replacement_bytes: u64) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_type().is_file() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(CaptureError::Invalid(
                    "capture replacement target is not a regular file".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // The old target and the complete sibling temp coexist until rename. Admission therefore
        // reserves the physical peak rather than only the eventual size delta.
        self.reserve(replacement_bytes, 1)
    }

    fn reserve_artifact(&self, additional_bytes: u64, additional_records: usize) -> Result<()> {
        let outstanding = || outstanding_actions(&self.root, self.limits.max_records);
        self.reserve_with_action_capacity(
            additional_bytes,
            additional_records,
            outstanding,
            BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4),
            BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4),
        )
    }

    fn reserve_envelope(
        &self,
        envelope: &CaptureEnvelopeV1,
        bytes: u64,
        priority: bool,
    ) -> Result<()> {
        let outstanding = || {
            let mut outstanding = outstanding_action_keys(&self.root, self.limits.max_records)?;
            match envelope {
                CaptureEnvelopeV1::ActionStart(start) => {
                    outstanding.insert(action_key_start(start));
                }
                CaptureEnvelopeV1::ActionFinish(finish) => {
                    outstanding.remove(&action_key_finish(finish));
                }
                CaptureEnvelopeV1::EventBatch(_) | CaptureEnvelopeV1::Usage(_) => {}
            };
            Ok(outstanding.len())
        };
        let reserve_health = !priority && !matches!(envelope, CaptureEnvelopeV1::ActionFinish(_));
        let (base_reserved_bytes, base_reserved_records) = if reserve_health {
            (
                BASE_METADATA_RESERVE_BYTES.min(self.limits.max_total_bytes / 4),
                BASE_METADATA_RESERVE_RECORDS.min(self.limits.max_records / 4),
            )
        } else {
            (0, 0)
        };
        self.reserve_with_action_capacity(
            bytes,
            1,
            outstanding,
            base_reserved_bytes,
            base_reserved_records,
        )
    }

    fn reserve_with_action_capacity(
        &self,
        additional_bytes: u64,
        additional_records: usize,
        outstanding_actions: impl FnOnce() -> Result<usize>,
        base_reserved_bytes: u64,
        base_reserved_records: usize,
    ) -> Result<()> {
        if additional_bytes > self.limits.max_total_bytes {
            return Err(CaptureError::Limit(
                "capture write exceeds the total spool byte limit".into(),
            ));
        }
        if additional_records > self.limits.max_records {
            return Err(CaptureError::Limit(
                "capture write exceeds the total spool record limit".into(),
            ));
        }
        let (records, bytes, outbox) = usage_with_outbox(&self.root)?;
        let fits = |outstanding_actions: usize| -> Result<()> {
            let reserved_records = outstanding_actions.saturating_add(base_reserved_records);
            if records
                .saturating_add(additional_records)
                .saturating_add(reserved_records)
                > self.limits.max_records
            {
                return Err(CaptureError::Limit(STORE_RECORDS_FULL.into()));
            }
            let reserved_bytes = u64::try_from(outstanding_actions)
                .unwrap_or(u64::MAX)
                .saturating_mul(ACTION_FINISH_RESERVE_BYTES)
                .saturating_add(base_reserved_bytes);
            if bytes
                .saturating_add(additional_bytes)
                .saturating_add(reserved_bytes)
                > self.limits.max_total_bytes
            {
                return Err(CaptureError::Limit(STORE_BYTES_FULL.into()));
            }
            Ok(())
        };
        // Every outstanding action keeps its start in the outbox, so the outbox file count plus the
        // start being admitted bounds the exact count. Both checks are monotone in that count, so
        // passing with the bound proves the exact check passes without parsing any envelope.
        if fits(outbox.saturating_add(1)).is_ok() {
            return Ok(());
        }
        fits(outstanding_actions()?)
    }
}

#[derive(Clone)]
struct InspectedFile {
    relative: PathBuf,
    size: Option<u64>,
    regular: bool,
    digest: SpoolDigestV1,
}

struct InspectionSnapshot {
    directory: File,
    root_identity: FileIdentityV1,
    files: Vec<InspectedFile>,
    bytes: u64,
    issues: Vec<String>,
    issues_omitted: usize,
}

/// Inspects a spool without initializing, recovering, chmodding, or taking an exclusive lock.
/// The report is deliberately non-authoritative: copied directories cannot observe holders of
/// the original lock inodes and retained attempts never prove that a child stopped.
pub fn inspect_spool(root: impl AsRef<Path>) -> Result<SpoolInspectionV1> {
    let root = root.as_ref();
    if !root.is_absolute() {
        return Err(CaptureError::Invalid(
            "capture spool inspection path must be absolute".into(),
        ));
    }
    let snapshot = inspection_snapshot(root)?;
    let mut by_name = BTreeMap::new();
    for file in &snapshot.files {
        by_name.insert(relative_path_bytes(&file.relative), file);
    }
    let format =
        read_snapshot_json::<SpoolIdentityV1>(&snapshot, Path::new("capture-spool-v4.json"));
    let committed_identity = format.as_ref().ok().cloned();
    let classification = if let Some(identity) = committed_identity {
        if validate_format_v4(&identity).is_ok()
            && identity.root == snapshot.root_identity
            && snapshot_identity(&snapshot, Path::new("spool.lock")) == Some(identity.spool_lock)
            && snapshot_identity(&snapshot, Path::new("managed-capture.lock"))
                == Some(identity.managed_lock)
        {
            SpoolClassificationV1::V4IdentityMatch
        } else {
            SpoolClassificationV1::V4IdentityMismatch
        }
    } else if by_name.contains_key(b"managed-occurrence-v3.json".as_slice()) {
        SpoolClassificationV1::V3
    } else if by_name.contains_key(b"managed-occurrence-v2.json".as_slice()) {
        SpoolClassificationV1::V2
    } else if snapshot.files.is_empty() || pristine_partial_v4(&snapshot.files) {
        SpoolClassificationV1::PristinePartialV4
    } else if snapshot
        .files
        .iter()
        .any(|file| evidence_relative_path(&file.relative))
    {
        SpoolClassificationV1::EvidencePartial
    } else {
        SpoolClassificationV1::UnknownNonempty
    };

    let namespace =
        read_snapshot_json::<SpoolNamespaceV1>(&snapshot, Path::new("namespace-v1.json")).ok();
    let mut delivery = None;
    let mut delivery_unreadable = false;
    if by_name.contains_key(DELIVERY_STATUS_FILE.as_bytes()) {
        match read_snapshot_json::<SpoolDeliveryStatusV1>(
            &snapshot,
            Path::new(DELIVERY_STATUS_FILE),
        ) {
            Ok(status) if valid_delivery_status(&status) => delivery = Some(status),
            _ => delivery_unreadable = true,
        }
    }
    let mut pending = Vec::new();
    let mut deferred = Vec::new();
    let mut quarantine = Vec::new();
    let mut attempts = Vec::new();
    let mut acknowledged = 0usize;
    let mut live_claims = 0usize;
    let mut temps = 0usize;
    let mut pending_present = 0usize;
    let mut deferred_present = 0usize;
    let mut quarantine_present = 0usize;
    let mut attempt_present = 0usize;
    let mut issues = snapshot.issues.clone();
    let mut issues_omitted = snapshot.issues_omitted;
    for file in &snapshot.files {
        let components: Vec<_> = file.relative.components().collect();
        let first = components.first().and_then(|part| match part {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        });
        let name = file.relative.file_name().and_then(OsStr::to_str);
        if name.is_some_and(|name| name.starts_with(".capture-") && name.ends_with(".tmp")) {
            temps = temps.saturating_add(1);
        }
        if !file.regular {
            continue;
        }
        match first {
            Some("outbox") => {
                let acknowledgement = name
                    .and_then(|name| name.strip_suffix(".json"))
                    .map(|key| Path::new("acknowledged").join(key));
                if let Some(acknowledgement) = acknowledgement
                    && by_name.contains_key(relative_path_bytes(&acknowledgement).as_slice())
                {
                    let exact =
                        read_snapshot_bytes(&snapshot, &file.relative, MAX_INSPECTION_FILE_BYTES)
                            .and_then(|bytes| {
                                read_snapshot_bytes(&snapshot, &acknowledgement, 64)
                                    .map(|marker| marker == sha256(&bytes).as_bytes())
                            })
                            .unwrap_or(false);
                    if exact {
                        continue;
                    }
                    push_issue(
                        &mut issues,
                        &mut issues_omitted,
                        "invalid acknowledgement marker",
                    );
                }
                pending_present = pending_present.saturating_add(1);
                if pending.len() < MAX_INSPECTION_RETURNED {
                    match read_snapshot_json::<CaptureEnvelopeV1>(&snapshot, &file.relative) {
                        Ok(envelope) if envelope.validate().is_ok() => pending.push(envelope),
                        _ => push_issue(
                            &mut issues,
                            &mut issues_omitted,
                            "unreadable pending envelope",
                        ),
                    }
                }
            }
            Some("deferred") => {
                deferred_present = deferred_present.saturating_add(1);
                if deferred.len() < MAX_INSPECTION_RETURNED {
                    match read_snapshot_bytes(&snapshot, &file.relative, MAX_DEFERRED_BYTES)
                        .and_then(|bytes| decode_deferred_record(&bytes))
                    {
                        Ok(record) => deferred.push(record.hook),
                        Err(_) => push_issue(
                            &mut issues,
                            &mut issues_omitted,
                            "unreadable deferred record",
                        ),
                    }
                }
            }
            Some("quarantine") => {
                quarantine_present = quarantine_present.saturating_add(1);
                if quarantine.len() < MAX_INSPECTION_RETURNED {
                    quarantine.push(QuarantineEntryV1 {
                        name: name
                            .map(str::to_owned)
                            .unwrap_or_else(|| relative_path_hex(&file.relative)),
                        size_bytes: file.size.unwrap_or(0),
                    });
                }
            }
            Some("recipe-attempts") => {
                attempt_present = attempt_present.saturating_add(1);
                if attempts.len() < MAX_INSPECTION_RETURNED {
                    match read_snapshot_json::<RecipeAttemptV1>(&snapshot, &file.relative) {
                        Ok(attempt) if validate_recipe_attempt(&attempt).is_ok() => {
                            let phase = match attempt.phase {
                                RecipeAttemptPhaseV1::Reserved => "reserved".to_owned(),
                                RecipeAttemptPhaseV1::Spawned { pid, pgid } => {
                                    format!("spawned:{pid}:{pgid}")
                                }
                            };
                            let (pid, pgid) = match attempt.phase {
                                RecipeAttemptPhaseV1::Reserved => (None, None),
                                RecipeAttemptPhaseV1::Spawned { pid, pgid } => {
                                    (Some(pid), Some(pgid))
                                }
                            };
                            attempts.push(SpoolAttemptInspectionV1 {
                                fence_id: attempt.fence_id,
                                action_id: attempt.action_id,
                                work_id: attempt.work_id,
                                generation: attempt.generation,
                                recipe_id: attempt.recipe_id,
                                root_device: attempt.root_device,
                                root_inode: attempt.root_inode,
                                host_id: attempt.host_id,
                                boot_id: attempt.boot_id,
                                phase,
                                pid,
                                pgid,
                                start_present: None,
                                finish_present: None,
                                resolution: "unknown".into(),
                            });
                        }
                        _ => push_issue(
                            &mut issues,
                            &mut issues_omitted,
                            "unreadable recipe attempt",
                        ),
                    }
                }
            }
            Some("acknowledged") => acknowledged = acknowledged.saturating_add(1),
            Some("managed-invocations") => live_claims = live_claims.saturating_add(1),
            _ => {}
        }
    }
    if delivery_unreadable {
        push_issue(
            &mut issues,
            &mut issues_omitted,
            "unreadable delivery status",
        );
    }
    if let Some(status) = &delivery {
        let evicted = status.evicted_records();
        let refused = status.rejected_records.len().saturating_sub(evicted);
        for (count, reason) in [
            (evicted, "were evicted locally at the spool limit"),
            (refused, "were dropped after the Hub refused them"),
            (
                status.rejected_records_omitted,
                "have older eviction or refusal details omitted",
            ),
        ] {
            if count > 0 {
                push_issue(
                    &mut issues,
                    &mut issues_omitted,
                    &format!("{count} capture records {reason}; see delivery.rejected_records"),
                );
            }
        }
    }
    match SpoolDeliveryStatusV1::classify(delivery.as_ref(), pending_present) {
        "never_attempted" => push_issue(
            &mut issues,
            &mut issues_omitted,
            "pending outbox records have no recorded delivery attempt",
        ),
        "failing" | "blocked" => {
            if let Some(status) = &delivery {
                if !status.failed_records.is_empty() || status.failed_records_omitted > 0 {
                    push_issue(
                        &mut issues,
                        &mut issues_omitted,
                        "pending outbox contains records rejected or blocked during delivery",
                    );
                }
                if let Some(error) = &status.last_error {
                    push_issue(
                        &mut issues,
                        &mut issues_omitted,
                        &format!("last delivery attempt failed: {error}"),
                    );
                }
            }
        }
        _ => {}
    }
    let probe = probe_snapshot(&snapshot, committed_identity.as_ref());
    let identity_matches = classification == SpoolClassificationV1::V4IdentityMatch;
    Ok(SpoolInspectionV1 {
        version: 1,
        mode: "inspect_only".into(),
        classification,
        observed_root: snapshot.root_identity,
        committed_identity,
        namespace,
        physical_records: snapshot.files.len(),
        physical_bytes: snapshot.bytes,
        entries: snapshot.files.iter().take(MAX_INSPECTION_RETURNED).map(public_entry).collect(),
        entry_count: bounded_count(snapshot.files.len(), MAX_INSPECTION_RETURNED),
        pending,
        pending_count: bounded_count(pending_present, MAX_INSPECTION_RETURNED),
        deferred,
        deferred_count: bounded_count(deferred_present, MAX_INSPECTION_RETURNED),
        quarantine,
        quarantine_count: bounded_count(quarantine_present, MAX_INSPECTION_RETURNED),
        attempts,
        attempt_count: bounded_count(attempt_present, MAX_INSPECTION_RETURNED),
        acknowledged_count: bounded_count(acknowledged, 0),
        live_claim_count: bounded_count(live_claims, 0),
        temp_count: bounded_count(temps, 0),
        probe,
        cannot_observe_original_holders: !identity_matches,
        resumable: false,
        authority: "none".into(),
        completeness: "unknown".into(),
        issues,
        issues_omitted,
        recovery: vec![
            "inspection and export do not authorize replay or prove child termination".into(),
            "M1 does not support switching an existing checkout binding to a different spool identity"
                .into(),
        ],
        delivery,
    })
}

/// Copies a bounded, descriptor-relative byte snapshot to a new private archive directory.
/// The archive is evidence-only and is never resumable execution authority.
pub fn export_spool_archive(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
) -> Result<SpoolExportManifestV1> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    if !destination.is_absolute() || destination.exists() {
        return Err(CaptureError::Invalid(
            "capture export destination must be an absent absolute path".into(),
        ));
    }
    let source_directory = open_private_directory(source)?;
    let source_identity = file_identity(&source_directory)?;
    let destination_parent = destination
        .parent()
        .ok_or_else(|| CaptureError::Invalid("capture export destination has no parent".into()))?
        .canonicalize()?;
    let destination_name = destination
        .file_name()
        .ok_or_else(|| CaptureError::Invalid("capture export destination has no name".into()))?
        .to_owned();
    let destination_parent_directory = open_private_directory(&destination_parent)?;
    let destination_parent_identity = file_identity(&destination_parent_directory)?;
    let mut ancestor = Some(destination_parent.as_path());
    while let Some(path) = ancestor {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_dir()
            && (FileIdentityV1 {
                device: metadata.dev(),
                inode: metadata.ino(),
            }) == source_identity
        {
            return Err(CaptureError::Invalid(
                "capture export destination must not be nested inside the source spool".into(),
            ));
        }
        ancestor = path.parent();
    }
    let before = inspect_spool(source)?;
    let snapshot = inspection_snapshot(source)?;
    if snapshot.bytes > MAX_INSPECTION_TOTAL_BYTES || snapshot.files.len() > MAX_PHYSICAL_RECORDS {
        return Err(CaptureError::Limit(
            "capture export exceeds its bounded archive limit".into(),
        ));
    }
    if snapshot
        .files
        .iter()
        .any(|file| !file.regular || file.size.is_none())
    {
        return Err(CaptureError::Conflict(
            "capture export contains an unreadable or non-regular entry".into(),
        ));
    }
    if snapshot
        .files
        .iter()
        .any(|file| matches!(file.digest, SpoolDigestV1::OversizedUnhashed))
    {
        return Err(CaptureError::Limit(
            "capture export contains an entry above the exact-copy digest bound".into(),
        ));
    }
    if snapshot
        .files
        .iter()
        .any(|file| !matches!(file.digest, SpoolDigestV1::Available(_)))
    {
        return Err(CaptureError::Conflict(
            "capture export contains an entry whose exact bytes could not be hashed".into(),
        ));
    }
    #[cfg(test)]
    if let Some((_, barrier)) = EXPORT_BEFORE_INSTALL_BARRIER
        .lock()
        .unwrap()
        .clone()
        .filter(|(target, _)| target == destination)
    {
        barrier.wait();
        barrier.wait();
    }
    let installation = install_export_destination(
        &destination_parent_directory,
        &destination_name,
        destination,
    )?;
    let destination_directory = &installation.directory;
    #[cfg(test)]
    if let Some((_, barrier)) = EXPORT_AFTER_INSTALL_BARRIER
        .lock()
        .unwrap()
        .clone()
        .filter(|(target, _)| target == destination)
    {
        barrier.wait();
        barrier.wait();
    }
    let export_result = (|| -> Result<SpoolExportManifestV1> {
        let mut exported = Vec::with_capacity(snapshot.files.len());
        let mut directory_identities = BTreeMap::new();
        for file in &snapshot.files {
            let parent = file.relative.parent().unwrap_or_else(|| Path::new(""));
            let output_parent = open_or_create_export_parent(
                destination_directory,
                parent,
                &mut directory_identities,
            )?;
            let target_name = file.relative.file_name().ok_or_else(|| {
                CaptureError::Invalid("capture export entry has no filename".into())
            })?;
            let mut input = open_relative_file(&snapshot.directory, &file.relative)?;
            let mut output = openat_file(
                &output_parent,
                target_name,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )?;
            let mut hasher = Sha256::new();
            let mut copied = 0u64;
            let mut buffer = [0u8; 16 * 1024];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                copied = copied.saturating_add(count as u64);
                if copied > MAX_INSPECTION_TOTAL_BYTES {
                    return Err(CaptureError::Limit(
                        "capture export changed beyond its bounded archive limit".into(),
                    ));
                }
                hasher.update(&buffer[..count]);
                output.write_all(&buffer[..count])?;
            }
            if Some(copied) != file.size {
                return Err(CaptureError::Conflict(
                    "capture export source changed while it was copied".into(),
                ));
            }
            output.sync_all()?;
            output_parent.sync_all()?;
            let copied_digest = crate::store::hex_encode(&hasher.finalize());
            if matches!(
                &file.digest,
                SpoolDigestV1::Available(expected) if expected != &copied_digest
            ) {
                return Err(CaptureError::Conflict(
                    "capture export source bytes changed while they were copied".into(),
                ));
            }
            exported.push(SpoolEntryInspectionV1 {
                relative_path: file.relative.to_str().map(str::to_owned),
                relative_path_hex: relative_path_hex(&file.relative),
                size_bytes: Some(copied),
                digest: SpoolDigestV1::Available(copied_digest),
                regular_file: true,
            });
        }
        destination_directory.sync_all()?;
        let after = inspect_spool(source)?;
        let source_in_use = before.probe == SpoolProbeStateV1::Busy
            || after.probe == SpoolProbeStateV1::Busy
            || before.entry_count.present != after.entry_count.present
            || before.physical_bytes != after.physical_bytes;
        let manifest = SpoolExportManifestV1 {
            version: 1,
            source_path: source.to_string_lossy().into_owned(),
            observed_root: snapshot.root_identity,
            classification: before.classification,
            entries: exported,
            entry_count: bounded_count(snapshot.files.len(), snapshot.files.len()),
            attempts: before.attempts.clone(),
            attempt_count: before.attempt_count,
            probe_start: before.probe,
            probe_end: after.probe,
            source_in_use,
            resumable: false,
            authority: "none".into(),
            completeness: "unknown".into(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let mut manifest_file = openat_file(
            destination_directory,
            OsStr::new("capture-export-manifest-v1.json"),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )?;
        manifest_file.write_all(&manifest_bytes)?;
        manifest_file.sync_all()?;
        destination_directory.sync_all()?;
        Ok(manifest)
    })();
    match export_result {
        Ok(manifest) => {
            if !matches!(
                path_identity(&destination_parent),
                Ok(identity) if identity == destination_parent_identity
            ) {
                return Err(export_failure(
                    &destination_parent_directory,
                    installed_retention_state(&installation),
                    "capture export destination parent identity changed after copying",
                    "completed output location is uncertain",
                ));
            }
            let current = match openat_file(
                &destination_parent_directory,
                &destination_name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            ) {
                Ok(file) => file,
                Err(_) => {
                    return Err(export_failure(
                        &destination_parent_directory,
                        installed_retention_state(&installation),
                        "capture export destination reopen failed after copying",
                        "completed output location is uncertain",
                    ));
                }
            };
            let current_identity = file_identity(&current).map_err(|error| {
                export_failure(
                    &destination_parent_directory,
                    installed_retention_state(&installation),
                    "capture export destination identity read failed after copying",
                    error,
                )
            })?;
            if current_identity != installation.destination.identity {
                return Err(export_failure(
                    &destination_parent_directory,
                    installed_retention_state(&installation),
                    "capture export destination identity changed after copying",
                    format!(
                        "observed {}:{}, expected {}:{}",
                        current_identity.device,
                        current_identity.inode,
                        installation.destination.identity.device,
                        installation.destination.identity.inode
                    ),
                ));
            }
            Ok(manifest)
        }
        Err(error) => Err(export_failure(
            &destination_parent_directory,
            installed_retention_state(&installation),
            "capture export copy or manifest creation failed",
            error,
        )),
    }
}

fn inspection_snapshot(root: &Path) -> Result<InspectionSnapshot> {
    let directory = open_private_directory(root)?;
    let root_identity = file_identity(&directory)?;
    let mut snapshot = InspectionSnapshot {
        directory,
        root_identity,
        files: Vec::new(),
        bytes: 0,
        issues: Vec::new(),
        issues_omitted: 0,
    };
    let mut relative = PathBuf::new();
    scan_inspection_directory(
        &snapshot.directory.try_clone()?,
        &mut relative,
        0,
        &mut snapshot,
    )?;
    snapshot.files.sort_by(|left, right| {
        relative_path_bytes(&left.relative).cmp(&relative_path_bytes(&right.relative))
    });
    Ok(snapshot)
}

fn scan_inspection_directory(
    directory: &File,
    relative: &mut PathBuf,
    depth: usize,
    snapshot: &mut InspectionSnapshot,
) -> Result<()> {
    if depth > MAX_INSPECTION_DEPTH {
        return Err(CaptureError::Limit(
            "capture inspection directory depth limit reached".into(),
        ));
    }
    for name in directory_entry_names(directory)? {
        relative.push(&name);
        let subdirectory = openat_file(
            directory,
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        );
        if let Ok(subdirectory) = subdirectory {
            scan_inspection_directory(&subdirectory, relative, depth + 1, snapshot)?;
            relative.pop();
            continue;
        }
        let opened = openat_file(
            directory,
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        );
        match opened {
            Ok(file) if file.metadata()?.file_type().is_file() => {
                let size = file.metadata()?.len();
                snapshot.bytes = snapshot.bytes.saturating_add(size);
                let digest = if size <= MAX_INSPECTION_FILE_BYTES {
                    match read_bounded_from_file(&file, MAX_INSPECTION_FILE_BYTES) {
                        Ok(bytes) => SpoolDigestV1::Available(sha256(&bytes)),
                        Err(_) => SpoolDigestV1::Unreadable,
                    }
                } else {
                    SpoolDigestV1::OversizedUnhashed
                };
                snapshot.files.push(InspectedFile {
                    relative: relative.clone(),
                    size: Some(size),
                    regular: true,
                    digest,
                });
            }
            _ => {
                snapshot.files.push(InspectedFile {
                    relative: relative.clone(),
                    size: None,
                    regular: false,
                    digest: SpoolDigestV1::Unreadable,
                });
                push_issue(
                    &mut snapshot.issues,
                    &mut snapshot.issues_omitted,
                    "unreadable or non-regular capture entry",
                );
            }
        }
        if snapshot.files.len() > MAX_PHYSICAL_RECORDS
            || snapshot.bytes > MAX_INSPECTION_TOTAL_BYTES
        {
            return Err(CaptureError::Limit(
                "capture inspection exceeds its physical bound".into(),
            ));
        }
        relative.pop();
    }
    Ok(())
}

fn public_entry(file: &InspectedFile) -> SpoolEntryInspectionV1 {
    SpoolEntryInspectionV1 {
        relative_path: file.relative.to_str().map(str::to_owned),
        relative_path_hex: relative_path_hex(&file.relative),
        size_bytes: file.size,
        digest: file.digest.clone(),
        regular_file: file.regular,
    }
}

fn read_snapshot_bytes(
    snapshot: &InspectionSnapshot,
    relative: &Path,
    max: u64,
) -> Result<Vec<u8>> {
    let file = open_relative_file(&snapshot.directory, relative)?;
    read_bounded_from_file(&file, max)
}

fn read_snapshot_json<T: for<'de> Deserialize<'de>>(
    snapshot: &InspectionSnapshot,
    relative: &Path,
) -> Result<T> {
    serde_json::from_slice(&read_snapshot_bytes(
        snapshot,
        relative,
        MAX_INSPECTION_FILE_BYTES,
    )?)
    .map_err(Into::into)
}

fn open_relative_file(root: &File, relative: &Path) -> Result<File> {
    let mut directory = root.try_clone()?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(CaptureError::Invalid(
                "capture relative path is invalid".into(),
            ));
        };
        if components.peek().is_some() {
            directory = openat_file(
                &directory,
                name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            )?;
        } else {
            return openat_file(
                &directory,
                name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            );
        }
    }
    Err(CaptureError::Invalid(
        "capture relative path is empty".into(),
    ))
}

fn snapshot_identity(snapshot: &InspectionSnapshot, relative: &Path) -> Option<FileIdentityV1> {
    open_relative_file(&snapshot.directory, relative)
        .and_then(|file| file_identity(&file))
        .ok()
}

fn probe_snapshot(
    snapshot: &InspectionSnapshot,
    committed: Option<&SpoolIdentityV1>,
) -> SpoolProbeStateV1 {
    let Some(committed) = committed else {
        return SpoolProbeStateV1::Unavailable;
    };
    if committed.root != snapshot.root_identity
        || snapshot_identity(snapshot, Path::new("spool.lock")) != Some(committed.spool_lock)
        || snapshot_identity(snapshot, Path::new("managed-capture.lock"))
            != Some(committed.managed_lock)
    {
        return SpoolProbeStateV1::Unavailable;
    }
    for name in ["spool.lock", "managed-capture.lock"] {
        let Ok(file) = open_relative_file(&snapshot.directory, Path::new(name)) else {
            return SpoolProbeStateV1::Unavailable;
        };
        // SAFETY: this is a nonblocking shared directory-local probe. It never mutates source.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == -1 {
            let error = std::io::Error::last_os_error();
            return if error.kind() == std::io::ErrorKind::WouldBlock {
                SpoolProbeStateV1::Busy
            } else {
                SpoolProbeStateV1::Unavailable
            };
        }
    }
    SpoolProbeStateV1::ClearDirectoryLocal
}

fn pristine_partial_v4(files: &[InspectedFile]) -> bool {
    files.iter().all(|file| {
        let path = file.relative.to_string_lossy();
        matches!(
            path.as_ref(),
            "spool.lock"
                | "managed-capture.lock"
                | "compaction-v1.json"
                | "order-v1.json"
                | "observation-scope-v1.json"
        )
    })
}

fn evidence_relative_path(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(std::path::Component::Normal(name))
            if matches!(name.to_str(), Some("outbox" | "acknowledged" | "sessions" | "associations" | "deferred" | "observations" | "managed-invocations" | "recipe-attempts" | "quarantine"))
    ) || path == Path::new("namespace-v1.json")
}

fn relative_path_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for name in path.components().filter_map(|component| match component {
        std::path::Component::Normal(name) => Some(name),
        _ => None,
    }) {
        if !bytes.is_empty() {
            bytes.push(b'/');
        }
        bytes.extend_from_slice(name.as_bytes());
    }
    bytes
}

fn relative_path_hex(path: &Path) -> String {
    relative_path_bytes(path)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn bounded_count(present: usize, returned_limit: usize) -> BoundedCountV1 {
    let returned = present.min(returned_limit);
    BoundedCountV1 {
        present,
        returned,
        omitted: present.saturating_sub(returned),
        truncated: returned < present,
    }
}

fn push_issue(issues: &mut Vec<String>, omitted: &mut usize, issue: &str) {
    if issues.len() < MAX_INSPECTION_RETURNED {
        issues.push(issue.to_owned());
    } else {
        *omitted = omitted.saturating_add(1);
    }
}

fn envelope_key(envelope: &CaptureEnvelopeV1) -> String {
    let (kind, operation) = match envelope {
        CaptureEnvelopeV1::EventBatch(value) => ("event", value.operation_id.as_str()),
        CaptureEnvelopeV1::ActionStart(value) => ("start", value.operation_id.as_str()),
        CaptureEnvelopeV1::ActionFinish(value) => ("finish", value.operation_id.as_str()),
        CaptureEnvelopeV1::Usage(value) => ("usage", value.observation_id.as_str()),
    };
    envelope_key_parts(kind, operation)
}

fn check_priority_envelope(envelope: &CaptureEnvelopeV1) -> Result<()> {
    if matches!(envelope, CaptureEnvelopeV1::EventBatch(batch) if batch.events.iter().all(|event| event.kind == CapturedEventKindV1::Gap))
    {
        Ok(())
    } else {
        Err(CaptureError::Invalid(
            "priority capture append accepts gap events only".into(),
        ))
    }
}

/// Canonical bytes of an event envelope with every observation time zeroed.
fn without_observation_time(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut envelope: CaptureEnvelopeV1 = serde_json::from_slice(bytes)?;
    if let CaptureEnvelopeV1::EventBatch(batch) = &mut envelope {
        for event in &mut batch.events {
            event.observed_at = 0;
        }
    }
    Ok(serde_json::to_vec(&envelope)?)
}

fn envelope_key_parts(kind: &str, operation: &str) -> String {
    sha256(format!("{kind}\0{operation}").as_bytes())
}

fn exact_acknowledgement(root: &Path, key: &str, envelope: &[u8]) -> Result<bool> {
    let marker = match read_bounded(&root.join("acknowledged").join(key), 64) {
        Ok(marker) => marker,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if marker != sha256(envelope).as_bytes() {
        return Err(CaptureError::Conflict(
            "acknowledgement differs from the retained envelope".into(),
        ));
    }
    Ok(true)
}

fn claimed_event_operation(operation_id: &str) -> bool {
    let mut parts = operation_id.split(':');
    matches!(parts.next(), Some("managed" | "native"))
        && matches!(parts.next(), Some("event"))
        && parts.next().is_some_and(valid_digest)
        && matches!(parts.next(), Some("pre" | "post"))
        && parts.next().is_none()
}

fn provider_history_gap_operation(operation_id: &str) -> bool {
    let mut parts = operation_id.split(':');
    matches!(parts.next(), Some("provider"))
        && matches!(parts.next(), Some("history"))
        && parts.next().is_some_and(valid_digest)
        && matches!(parts.next(), Some("gap"))
        && parts.next().is_none()
}

fn visible_history_operation_prefix(operation_id: &str) -> Option<&str> {
    let (prefix, index) = operation_id.rsplit_once(':')?;
    if index.parse::<usize>().is_err() {
        return None;
    }
    let mut parts = prefix.split(':');
    let ok = parts.next() == Some("visible")
        && parts.next() == Some("history")
        && parts.next().is_some_and(valid_digest)
        && matches!(parts.next(), Some("pre" | "post" | "record"))
        && parts.next().is_none();
    ok.then_some(prefix)
}

fn associated_hook_operation(operation_id: &str) -> bool {
    let mut parts = operation_id.split(':');
    parts.next() == Some("associated")
        && parts.next() == Some("hook")
        && parts.next().is_some_and(valid_digest)
        && parts.next().is_none()
}

fn envelope_observation_keys(envelope: &CaptureEnvelopeV1) -> Vec<String> {
    match envelope {
        CaptureEnvelopeV1::ActionFinish(finish) => vec![sha256(finish.operation_id.as_bytes())],
        CaptureEnvelopeV1::EventBatch(batch) => {
            let mut keys = vec![sha256(batch.operation_id.as_bytes())];
            if let Some(prefix) = visible_history_operation_prefix(&batch.operation_id) {
                keys.push(sha256(prefix.as_bytes()));
            }
            keys
        }
        CaptureEnvelopeV1::ActionStart(_) | CaptureEnvelopeV1::Usage(_) => Vec::new(),
    }
}

fn insert_marker_observation_keys(keys: &mut BTreeSet<String>, marker_id: &str) {
    for operation in [
        format!("managed:event:{marker_id}:pre"),
        format!("managed:event:{marker_id}:post"),
        format!("native:event:{marker_id}:pre"),
        format!("native:event:{marker_id}:post"),
        format!("native:finish:{marker_id}"),
        format!("recipe:finish:{marker_id}"),
    ] {
        keys.insert(sha256(operation.as_bytes()));
    }
}

fn replayable_event_operation(operation_id: &str) -> bool {
    claimed_event_operation(operation_id)
        || provider_history_gap_operation(operation_id)
        || visible_history_operation_prefix(operation_id).is_some()
}

/// The claim ids that retained recipe attempts name. The caller holds the spool lock.
fn recipe_attempt_markers(root: &Path, max_records: usize) -> Result<BTreeSet<String>> {
    let mut markers = BTreeSet::new();
    for name in regular_file_names(&root.join("recipe-attempts"), max_records)? {
        let bytes = read_bounded(&root.join("recipe-attempts").join(name), MAX_DEFERRED_BYTES)?;
        let attempt: RecipeAttemptV1 = serde_json::from_slice(&bytes)?;
        validate_recipe_attempt(&attempt)?;
        markers.insert(attempt.marker_id);
    }
    Ok(markers)
}

fn retain_compacted_envelope(envelope: &CaptureEnvelopeV1) -> bool {
    !matches!(envelope, CaptureEnvelopeV1::EventBatch(_))
        || matches!(envelope, CaptureEnvelopeV1::EventBatch(batch) if replayable_event_operation(&batch.operation_id))
}

/// Loads one retained envelope while the caller holds the spool lock.
fn retained_envelope(
    spool: &LocalSpool,
    kind: &str,
    operation_id: &str,
) -> Result<Option<CaptureEnvelopeV1>> {
    let key = envelope_key_parts(kind, operation_id);
    let path = spool.root.join("outbox").join(format!("{key}.json"));
    let bytes = match read_bounded(&path, spool.limits.max_total_bytes) {
        Ok(bytes) => bytes,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            let state = spool.compaction_state()?;
            return Ok(state
                .entries
                .get(&key)
                .and_then(|compacted| compacted.envelope.clone()));
        }
        Err(error) => return Err(error),
    };
    let envelope: CaptureEnvelopeV1 = serde_json::from_slice(&bytes)?;
    envelope
        .validate()
        .map_err(|error| CaptureError::Invalid(error.to_string()))?;
    Ok(Some(envelope))
}

fn validate_session_key(session_id: &str, value: &str) -> Result<()> {
    if session_id.is_empty() || session_id.len() > 255 || value.is_empty() || value.len() > 255 {
        return Err(CaptureError::Invalid(
            "session and event ids must be 1..255 bytes".into(),
        ));
    }
    Ok(())
}

fn validate_namespace(namespace: &SpoolNamespaceV1) -> Result<()> {
    if namespace.version != 1
        || !bounded_text(&namespace.hub, 2_048)
        || !bounded_text(&namespace.repository, 1_024)
        || !bounded_identifier(&namespace.worktree_id, 255)
    {
        return Err(CaptureError::Invalid(
            "capture spool namespace is invalid".into(),
        ));
    }
    Ok(())
}

fn validate_managed_invocation(marker: &ManagedInvocationV1) -> Result<()> {
    if !matches!(marker.version, 1..=4)
        || !valid_digest(&marker.marker_id)
        || marker
            .operation_prefix
            .as_deref()
            .is_some_and(|value| !bounded_identifier(value, 255))
        || !bounded_identifier(&marker.observed_session_id, 255)
        || !bounded_identifier(&marker.canonical_session_id, 255)
        || !bounded_identifier(&marker.work_id, 255)
        || marker.generation <= 0
        || !bounded_identifier(&marker.tool_use_id, 255)
        || !valid_digest(&marker.command_digest)
        || !bounded_text(&marker.repository, 1_024)
        || !bounded_identifier(&marker.worktree_id, 255)
        || marker
            .base_ref
            .as_deref()
            .is_some_and(|value| !bounded_text(value, 1_024))
        || marker
            .root_path
            .as_deref()
            .is_some_and(|value| !bounded_text(value, 4_096))
        || marker.root_inode == 0
        || marker
            .setup_digest
            .as_deref()
            .is_some_and(|value| !valid_digest(value))
        || marker
            .recipe_digest
            .as_deref()
            .is_some_and(|value| !valid_digest(value))
        || marker
            .parent_session_id
            .as_deref()
            .is_some_and(|id| !bounded_identifier(id, 255))
        || marker.observed_at < 0
        || marker
            .pre_fingerprint
            .as_deref()
            .is_some_and(|value| !valid_digest(value))
        || marker
            .post_fingerprint
            .as_deref()
            .is_some_and(|value| !valid_digest(value))
        || marker.version < 3
            && (marker.pre_fingerprint.is_some() || marker.post_fingerprint.is_some())
        || marker.version == 4 && marker.route.is_none()
        || marker.version < 4 && marker.route.is_some()
        || marker.version == 4
            && (marker.operation_prefix.is_none()
                || marker.root_path.is_none()
                || marker.base_ref.is_none()
                || marker.setup_digest.is_none()
                || marker.recipe_digest.is_none()
                || marker.capture_mode.is_none())
        || matches!(
            marker.route,
            Some(NativeOccurrenceRouteV1::OrdinaryAction { ref result_source, .. })
                if !matches!(result_source.as_str(), "process_exit_code" | "unverified")
        )
    {
        return Err(CaptureError::Invalid(
            "managed invocation marker is invalid".into(),
        ));
    }
    let expected = if marker.version == 1 {
        sha256(
            format!(
                "{}\0{}\0{}\0{}",
                marker.observed_session_id,
                marker.canonical_session_id,
                marker.tool_use_id,
                marker.command_digest
            )
            .as_bytes(),
        )
    } else if marker.version == 2 {
        sha256(
            format!(
                "{}\0{}\0{}",
                marker.observed_session_id, marker.tool_use_id, marker.command_digest
            )
            .as_bytes(),
        )
    } else {
        sha256(format!("{}\0{}", marker.observed_session_id, marker.tool_use_id).as_bytes())
    };
    if marker.marker_id != expected {
        return Err(CaptureError::Invalid(
            "managed invocation marker identity is invalid".into(),
        ));
    }
    Ok(())
}

fn validate_occurrence_receipt(receipt: &NativeOccurrenceReceiptV1) -> bool {
    receipt.version == 1
        && valid_digest(&receipt.marker_id)
        && bounded_identifier(&receipt.observed_session_id, 255)
        && bounded_identifier(&receipt.canonical_session_id, 255)
        && bounded_identifier(&receipt.work_id, 255)
        && receipt.generation > 0
        && bounded_identifier(&receipt.tool_use_id, 255)
        && receipt.pre_fingerprint.as_deref().is_none_or(valid_digest)
        && receipt.post_fingerprint.as_deref().is_none_or(valid_digest)
        && receipt.marker_id
            == sha256(
                format!("{}\0{}", receipt.observed_session_id, receipt.tool_use_id).as_bytes(),
            )
}

fn occurrence_receipt_from_marker(
    marker: &ManagedInvocationV1,
) -> Result<NativeOccurrenceReceiptV1> {
    validate_managed_invocation(marker)?;
    if marker.version != 4 {
        return Err(CaptureError::Conflict(
            "legacy native occurrence claim is not compactable".into(),
        ));
    }
    let receipt = NativeOccurrenceReceiptV1 {
        version: 1,
        marker_id: marker.marker_id.clone(),
        observed_session_id: marker.observed_session_id.clone(),
        canonical_session_id: marker.canonical_session_id.clone(),
        work_id: marker.work_id.clone(),
        generation: marker.generation,
        tool_use_id: marker.tool_use_id.clone(),
        route: marker.route.clone().ok_or_else(|| {
            CaptureError::Conflict("v4 native occurrence has no retained route".into())
        })?,
        pre_fingerprint: marker.pre_fingerprint.clone(),
        post_fingerprint: marker.post_fingerprint.clone(),
    };
    if !validate_occurrence_receipt(&receipt) {
        return Err(CaptureError::Conflict(
            "native occurrence compact receipt is invalid".into(),
        ));
    }
    Ok(receipt)
}

fn cleanup_compacted_occurrence_marker(
    root: &Path,
    receipt: &NativeOccurrenceReceiptV1,
) -> Result<bool> {
    if !validate_occurrence_receipt(receipt) {
        return Err(CaptureError::Conflict(
            "native occurrence compact receipt is invalid".into(),
        ));
    }
    let directory = root.join("managed-invocations");
    let path = directory.join(format!("{}.json", receipt.marker_id));
    let bytes = match read_bounded(&path, MAX_DEFERRED_BYTES) {
        Ok(bytes) => bytes,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let marker: ManagedInvocationV1 = serde_json::from_slice(&bytes)?;
    let retained = occurrence_receipt_from_marker(&marker)?;
    if retained != *receipt {
        return Err(CaptureError::Conflict(
            "compacted native occurrence differs from its live claim remnant".into(),
        ));
    }
    fs::remove_file(path)?;
    File::open(directory)?.sync_all()?;
    Ok(true)
}

fn validate_recipe_fence_binding(binding: &RecipeFenceBindingV1) -> Result<()> {
    if !matches!(binding.version, 1 | 2)
        || !valid_digest(&binding.fence_id)
        || !bounded_text(&binding.repository, 1_024)
        || !bounded_identifier(&binding.worktree_id, 255)
        || !bounded_text(&binding.root_path, 4_096)
        || binding.lock_inode == 0
        || binding
            .work_id
            .as_deref()
            .is_some_and(|value| !bounded_identifier(value, 255))
        || binding.root_inode.is_some_and(|value| value == 0)
        || binding
            .recipe_id
            .as_deref()
            .is_some_and(|value| !bounded_identifier(value, 128))
    {
        return Err(CaptureError::Invalid(
            "configured recipe fence binding is invalid".into(),
        ));
    }
    let expected = if binding.version == 1 {
        let work_id = binding.work_id.as_deref().ok_or_else(|| {
            CaptureError::Invalid("legacy recipe fence is missing its Work identity".into())
        })?;
        binding.root_device.ok_or_else(|| {
            CaptureError::Invalid("legacy recipe fence is missing its root device".into())
        })?;
        binding
            .root_inode
            .filter(|inode| *inode > 0)
            .ok_or_else(|| {
                CaptureError::Invalid("legacy recipe fence is missing its root inode".into())
            })?;
        let recipe_id = binding.recipe_id.as_deref().ok_or_else(|| {
            CaptureError::Invalid("legacy recipe fence is missing its recipe identity".into())
        })?;
        sha256(
            format!(
                "{}\0{}\0{}\0{}\0{}",
                work_id, binding.root_path, binding.repository, binding.worktree_id, recipe_id
            )
            .as_bytes(),
        )
    } else {
        if binding.work_id.is_some()
            || binding.root_device.is_some()
            || binding.root_inode.is_some()
            || binding.recipe_id.is_some()
        {
            return Err(CaptureError::Invalid(
                "checkout recipe fence contains attempt-specific facts".into(),
            ));
        }
        recipe_lock_scope_id(
            &binding.root_path,
            &binding.repository,
            &binding.worktree_id,
        )
    };
    if binding.fence_id != expected {
        return Err(CaptureError::Invalid(
            "configured recipe fence identity is invalid".into(),
        ));
    }
    Ok(())
}

fn recipe_lock_scope_id(root_path: &str, repository: &str, worktree_id: &str) -> String {
    sha256(format!("{root_path}\0{repository}\0{worktree_id}").as_bytes())
}

fn validate_recipe_attempt_reservation(reservation: &RecipeAttemptReservationV1) -> Result<()> {
    if !valid_digest(&reservation.fence_id)
        || !bounded_identifier(&reservation.work_id, 255)
        || reservation.generation <= 0
        || !bounded_identifier(&reservation.observed_session_id, 255)
        || !bounded_identifier(&reservation.canonical_session_id, 255)
        || !bounded_text(&reservation.repository, 1_024)
        || !bounded_identifier(&reservation.worktree_id, 255)
        || !bounded_text(&reservation.root_path, 4_096)
        || reservation.root_inode == 0
        || !bounded_text(&reservation.base_ref, 1_024)
        || !bounded_identifier(&reservation.recipe_id, 128)
        || !valid_digest(&reservation.recipe_digest)
        || !valid_digest(&reservation.setup_digest)
        || !valid_digest(&reservation.command_digest)
        || reservation
            .host_id
            .as_deref()
            .is_some_and(|id| !valid_digest(id))
        || reservation
            .boot_id
            .as_deref()
            .is_some_and(|id| !valid_digest(id))
    {
        return Err(CaptureError::Invalid(
            "configured recipe attempt reservation is invalid".into(),
        ));
    }
    let expected = sha256(
        format!(
            "{}\0{}\0{}\0{}\0{}",
            reservation.work_id,
            reservation.root_path,
            reservation.repository,
            reservation.worktree_id,
            reservation.recipe_id
        )
        .as_bytes(),
    );
    if reservation.fence_id != expected {
        return Err(CaptureError::Invalid(
            "configured recipe fence identity is invalid".into(),
        ));
    }
    Ok(())
}

fn validate_recipe_attempt(attempt: &RecipeAttemptV1) -> Result<()> {
    if attempt.version != 1
        || !valid_digest(&attempt.fence_id)
        || !valid_digest(&attempt.marker_id)
        || !bounded_identifier(&attempt.work_id, 255)
        || attempt.generation <= 0
        || !bounded_identifier(&attempt.observed_session_id, 255)
        || !bounded_identifier(&attempt.canonical_session_id, 255)
        || !bounded_text(&attempt.repository, 1_024)
        || !bounded_identifier(&attempt.worktree_id, 255)
        || !bounded_text(&attempt.root_path, 4_096)
        || attempt.root_inode == 0
        || !bounded_text(&attempt.base_ref, 1_024)
        || !bounded_identifier(&attempt.recipe_id, 128)
        || !valid_digest(&attempt.recipe_digest)
        || !valid_digest(&attempt.setup_digest)
        || attempt
            .host_id
            .as_deref()
            .is_some_and(|id| !valid_digest(id))
        || attempt
            .boot_id
            .as_deref()
            .is_some_and(|id| !valid_digest(id))
        || !bounded_identifier(&attempt.start_operation_id, 255)
        || !bounded_identifier(&attempt.finish_operation_id, 255)
        || !bounded_identifier(&attempt.action_id, 255)
    {
        return Err(CaptureError::Invalid(
            "configured recipe attempt is invalid".into(),
        ));
    }
    if attempt.start_operation_id != format!("recipe:start:{}", attempt.marker_id)
        || attempt.finish_operation_id != format!("recipe:finish:{}", attempt.marker_id)
        || attempt.action_id != format!("act:{}", attempt.marker_id)
        || attempt.fence_id
            != sha256(
                format!(
                    "{}\0{}\0{}\0{}\0{}",
                    attempt.work_id,
                    attempt.root_path,
                    attempt.repository,
                    attempt.worktree_id,
                    attempt.recipe_id
                )
                .as_bytes(),
            )
    {
        return Err(CaptureError::Invalid(
            "configured recipe attempt operation identity is invalid".into(),
        ));
    }
    match attempt.phase {
        RecipeAttemptPhaseV1::Reserved => {}
        RecipeAttemptPhaseV1::Spawned { pid, pgid } if pid != 0 && pgid != 0 => {}
        RecipeAttemptPhaseV1::Spawned { .. } => {
            return Err(CaptureError::Invalid(
                "configured recipe spawned process identity is invalid".into(),
            ));
        }
    }
    Ok(())
}

fn validate_recipe_attempt_binding(
    attempt: &RecipeAttemptV1,
    reservation: &RecipeAttemptReservationV1,
) -> Result<()> {
    if attempt.fence_id != reservation.fence_id
        || attempt.work_id != reservation.work_id
        || attempt.generation != reservation.generation
        || attempt.observed_session_id != reservation.observed_session_id
        || attempt.canonical_session_id != reservation.canonical_session_id
        || attempt.repository != reservation.repository
        || attempt.worktree_id != reservation.worktree_id
        || attempt.root_path != reservation.root_path
        || attempt.root_device != reservation.root_device
        || attempt.root_inode != reservation.root_inode
        || attempt.base_ref != reservation.base_ref
        || attempt.recipe_id != reservation.recipe_id
        || attempt.recipe_digest != reservation.recipe_digest
        || attempt.setup_digest != reservation.setup_digest
        || attempt.coverage != reservation.coverage
        || attempt.host_id != reservation.host_id
    {
        return Err(CaptureError::Conflict(
            "configured recipe binding changed while an attempt is unresolved".into(),
        ));
    }
    Ok(())
}

fn validate_deferred(deferred: &DeferredHookV1) -> Result<()> {
    if !bounded_identifier(&deferred.occurrence_id, 255)
        || deferred
            .reserved_sequence
            .is_some_and(|sequence| sequence == 0)
        || !bounded_identifier(&deferred.session_id, 255)
        || !bounded_identifier(&deferred.hook_event_name, 128)
        || deferred.observed_at < 0
        || !valid_digest(&deferred.input_digest)
        || deferred
            .recipe_digest
            .as_deref()
            .is_some_and(|digest| !valid_digest(digest))
    {
        return Err(CaptureError::Invalid(
            "deferred capture facts are invalid".into(),
        ));
    }
    if (deferred.source.is_some()
        || deferred.recipe_digest.is_some()
        || deferred.action_kind.is_some())
        && deferred.hook_event_name != "PreToolUse"
    {
        return Err(CaptureError::Invalid(
            "deferred action facts must belong to PreToolUse".into(),
        ));
    }
    let is_tool_event = matches!(
        deferred.event_kind,
        Some(
            CapturedEventKindV1::ToolStarted
                | CapturedEventKindV1::ToolFinished
                | CapturedEventKindV1::CheckStarted
                | CapturedEventKindV1::CheckFinished
        )
    );
    if is_tool_event != deferred.tool_kind.is_some() {
        return Err(CaptureError::Invalid(
            "deferred tool event facts are incomplete".into(),
        ));
    }
    Ok(())
}

impl SessionAssociationV1 {
    fn first_capture_mode(&self) -> CaptureModeV1 {
        self.original_capture_mode.unwrap_or(self.capture_mode)
    }
}

/// A session that began unshared never starts sharing: `live` is lowered to `first` otherwise.
fn clamp_shared(first: CaptureModeV1, live: CaptureModeV1) -> CaptureModeV1 {
    if live == CaptureModeV1::SharedConversation && first != CaptureModeV1::SharedConversation {
        first
    } else {
        live
    }
}

fn validate_association(association: &SessionAssociationV1) -> Result<()> {
    if !bounded_identifier(&association.observed_session_id, 255)
        || !bounded_identifier(&association.canonical_session_id, 255)
        || !bounded_identifier(&association.work_id, 255)
        || association.generation < 0
        || association
            .parent_session_id
            .as_deref()
            .is_some_and(|value| !bounded_identifier(value, 255))
    {
        return Err(CaptureError::Invalid(
            "capture session association is invalid".into(),
        ));
    }
    Ok(())
}

fn association_path(root: &Path, observed_session_id: &str) -> PathBuf {
    root.join("associations")
        .join(format!("{}.json", sha256(observed_session_id.as_bytes())))
}

fn load_association(
    root: &Path,
    observed_session_id: &str,
) -> Result<Option<SessionAssociationV1>> {
    let path = association_path(root, observed_session_id);
    let bytes = match read_bounded(&path, MAX_DEFERRED_BYTES) {
        Ok(bytes) => bytes,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let association: SessionAssociationV1 = serde_json::from_slice(&bytes)?;
    validate_association(&association)?;
    if association.observed_session_id != observed_session_id {
        return Err(CaptureError::Conflict(
            "capture association filename does not match its observed session".into(),
        ));
    }
    Ok(Some(association))
}

fn deferred_records(root: &Path, max: usize) -> Result<Vec<DeferredRecordV1>> {
    let mut values = Vec::new();
    let mut orders = BTreeSet::new();
    for name in regular_file_names(&root.join("deferred"), max)? {
        if !name.ends_with(".json") {
            return Err(CaptureError::Invalid(
                "invalid deferred capture filename".into(),
            ));
        }
        let bytes = read_bounded(&root.join("deferred").join(name), MAX_DEFERRED_BYTES)?;
        let value = decode_deferred_record(&bytes)?;
        if value.receipt_order == 0 || !orders.insert(value.receipt_order) {
            return Err(CaptureError::Conflict(
                "deferred receipt order is invalid or duplicated".into(),
            ));
        }
        validate_deferred(&value.hook)?;
        values.push(value);
    }
    Ok(values)
}

fn decode_deferred_record(bytes: &[u8]) -> Result<DeferredRecordV1> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let object = value
        .as_object()
        .ok_or_else(|| CaptureError::Invalid("deferred record must be an object".into()))?;
    let hook = object
        .get("hook")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| CaptureError::Invalid("deferred record hook must be an object".into()))?;
    let has_target = object.contains_key("target");
    let has_reserved_sequence = hook.contains_key("reserved_sequence");
    if has_target != has_reserved_sequence {
        return Err(CaptureError::Invalid(
            "deferred record mixes legacy and current identity fields".into(),
        ));
    }
    let record: DeferredRecordV1 = serde_json::from_value(value)?;
    if has_reserved_sequence {
        if record.hook.reserved_sequence.is_none() {
            return Err(CaptureError::Invalid(
                "current deferred record has no reserved sequence".into(),
            ));
        }
    } else if record.hook.reserved_sequence.is_some() || record.target.is_some() {
        return Err(CaptureError::Invalid(
            "legacy deferred record acquired an association".into(),
        ));
    }
    Ok(record)
}

fn bounded_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn bounded_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'@')
        })
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Reads one session's complete append-only allocations as (event-id digest, sequence). Records
/// strictly increase from the frozen whole-map high-water `floor`; a torn final record from a
/// crashed append was never returned to a caller and is ignored.
fn load_sequence_log(path: &Path, floor: u64) -> Result<Vec<(String, u64)>> {
    #[cfg(test)]
    SEQUENCE_LOG_PARSES.with(|count| count.set(count.get() + 1));
    let bytes = match read_bounded(path, MAX_SEQUENCE_BYTES) {
        Ok(bytes) => bytes,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut records = Vec::with_capacity(bytes.len() / SEQUENCE_LOG_RECORD);
    let mut previous = floor.saturating_sub(1);
    for record in bytes.chunks_exact(SEQUENCE_LOG_RECORD) {
        let parsed = std::str::from_utf8(record)
            .ok()
            .and_then(|record| record.strip_suffix('\n'))
            .and_then(|record| record.split_once(' '))
            .filter(|(digest, sequence)| {
                valid_digest(digest)
                    && sequence.len() == 20
                    && sequence.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|(digest, sequence)| Some((digest.to_owned(), sequence.parse().ok()?)));
        match parsed {
            Some((digest, sequence)) if sequence > previous => {
                previous = sequence;
                records.push((digest, sequence));
            }
            _ => {
                return Err(CaptureError::Invalid(
                    "session sequence log is invalid".into(),
                ));
            }
        }
    }
    Ok(records)
}

fn rewrite_sequence_log(path: &Path, log: &[(String, u64)]) -> Result<()> {
    let mut bytes = Vec::with_capacity(log.len() * SEQUENCE_LOG_RECORD);
    for (digest, sequence) in log {
        writeln!(bytes, "{digest} {sequence:020}")?;
    }
    atomic_replace(path, &bytes)
}

/// The next unused sequence across a session’s frozen whole map and its append-only log.
fn next_sequence(state: &SequenceState, log: &[(String, u64)]) -> Result<u64> {
    let sequence = match log.last() {
        Some((_, last)) => last.checked_add(1),
        None => Some(state.next),
    };
    sequence
        .filter(|sequence| sequence.checked_add(1).is_some())
        .ok_or_else(|| CaptureError::Limit("session sequence overflow".into()))
}

fn load_sequence_state(path: &Path) -> Result<SequenceState> {
    if path.exists() {
        serde_json::from_slice(&read_bounded(path, MAX_SEQUENCE_BYTES)?).map_err(Into::into)
    } else {
        Ok(SequenceState {
            next: 1,
            ..SequenceState::default()
        })
    }
}

fn valid_provider_history_cursor(cursor: &ProviderHistoryCursorV1) -> bool {
    valid_digest(&cursor.path_digest)
        && cursor.file_device > 0
        && cursor.file_inode > 0
        && bounded_identifier(&cursor.work_id, 64)
        && cursor.work_id.starts_with("wrk_")
        && cursor.generation > 0
        && bounded_identifier(&cursor.canonical_session_id, 255)
}

fn visible_history_key(work_id: &str, generation: i64) -> String {
    sha256(format!("{work_id}\0{generation}").as_bytes())
}

fn load_observed_order_state(path: &Path, max_bytes: u64) -> Result<ObservedOrderStateV1> {
    let state: ObservedOrderStateV1 = serde_json::from_slice(&read_bounded(path, max_bytes / 4)?)?;
    if !valid_observed_order_state(&state) {
        return Err(CaptureError::Invalid(
            "observed action order state is invalid".into(),
        ));
    }
    Ok(state)
}

fn valid_observed_order_state(state: &ObservedOrderStateV1) -> bool {
    state.version == 1
        && state.next > 0
        && state.orders.len() <= 65_536
        && state
            .orders
            .iter()
            .all(|(key, order)| bounded_identifier(key, 255) && *order > 0 && *order < state.next)
}

fn save_sequence_state(path: &Path, state: &SequenceState, spool: &LocalSpool) -> Result<()> {
    let bytes = serde_json::to_vec(state)?;
    if bytes.len() as u64 > MAX_SEQUENCE_BYTES {
        return Err(CaptureError::Limit(
            "session sequence map exceeds its byte bound".into(),
        ));
    }
    spool.reserve_replace(path, bytes.len() as u64)?;
    atomic_replace(path, &bytes)
}

fn delivery_key(envelope: &CaptureEnvelopeV1) -> (u8, &str, i64, &str, u64, &str) {
    match envelope {
        CaptureEnvelopeV1::ActionStart(value) => (
            0,
            value.work_id.as_str(),
            value.generation,
            value.action_id.as_str(),
            0,
            value.operation_id.as_str(),
        ),
        CaptureEnvelopeV1::EventBatch(value) => (
            1,
            value.work_id.as_str(),
            value.generation,
            value.session.session_id.as_str(),
            value.events.first().map_or(0, |event| event.sequence),
            value.operation_id.as_str(),
        ),
        CaptureEnvelopeV1::ActionFinish(value) => (
            2,
            value.work_id.as_str(),
            value.generation,
            value.action_id.as_str(),
            0,
            value.operation_id.as_str(),
        ),
        CaptureEnvelopeV1::Usage(value) => (
            3,
            value.work_id.as_str(),
            value.generation,
            value.session.as_str(),
            0,
            value.observation_id.as_str(),
        ),
    }
}

fn needs_capacity(result: Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(false),
        Err(CaptureError::Limit(message))
            if message == STORE_BYTES_FULL || message == STORE_RECORDS_FULL =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn past_file_grace(path: &Path, now: i64, grace: i64) -> Result<bool> {
    let modified = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata.modified()?,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let modified = modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| i64::try_from(age.as_secs()).unwrap_or(i64::MAX));
    Ok(now.saturating_sub(modified) >= grace)
}

fn protect_snapshot_blobs(protected: &mut BTreeSet<String>, bytes: &[u8]) {
    #[derive(Deserialize)]
    struct Snapshot {
        head: String,
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        artifact: Option<ArtifactRefV1>,
    }
    if let Ok(snapshot) = serde_json::from_slice::<Snapshot>(bytes)
        && matches!(snapshot.head.len(), 40 | 64)
    {
        protected.extend(
            snapshot
                .entries
                .into_iter()
                .filter_map(|entry| entry.artifact)
                .map(|artifact| artifact.digest)
                .filter(|digest| valid_digest(digest)),
        );
    }
}

fn key_was_evicted(root: &Path, key: &str) -> bool {
    load_delivery_status_for_write(root)
        .rejected_records
        .iter()
        .any(|record| record.envelope_key == key && record.status.is_none())
}

/// Reads and validates all retained outbox envelopes under the spool lock.
fn retained_envelopes(
    root: &Path,
    limits: SpoolLimits,
) -> Result<Vec<(String, CaptureEnvelopeV1)>> {
    let mut values = Vec::new();
    for name in regular_file_names(&root.join("outbox"), limits.max_records)? {
        let key = name
            .strip_suffix(".json")
            .ok_or_else(|| CaptureError::Invalid("invalid outbox filename".into()))?;
        values.push((key.to_owned(), read_outbox_envelope(root, limits, key)?));
    }
    Ok(values)
}

/// Reads, validates and identity-checks one retained outbox envelope.
fn read_outbox_envelope(root: &Path, limits: SpoolLimits, key: &str) -> Result<CaptureEnvelopeV1> {
    #[cfg(test)]
    OUTBOX_ENVELOPE_READS.with(|count| count.set(count.get() + 1));
    let path = root.join("outbox").join(format!("{key}.json"));
    let envelope: CaptureEnvelopeV1 =
        serde_json::from_slice(&read_bounded(&path, limits.max_total_bytes)?)?;
    envelope
        .validate()
        .map_err(|error| CaptureError::Invalid(error.to_string()))?;
    if envelope_key(&envelope) != key {
        return Err(CaptureError::Conflict(
            "retained envelope filename does not match its identity".into(),
        ));
    }
    Ok(envelope)
}

/// Derived record of one retained outbox envelope: its identity, the digest of its canonical
/// bytes (the value an exact acknowledgement holds) and its causal delivery order.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DeliveryIndexEntryV1 {
    key: String,
    digest: String,
    order: (u8, String, i64, String, u64, String),
}

impl DeliveryIndexEntryV1 {
    fn new(key: String, envelope: &CaptureEnvelopeV1) -> Result<Self> {
        let (kind, work, generation, stream, sequence, operation) = delivery_key(envelope);
        Ok(Self {
            key,
            digest: sha256(&serde_json::to_vec(envelope)?),
            order: (
                kind,
                work.to_owned(),
                generation,
                stream.to_owned(),
                sequence,
                operation.to_owned(),
            ),
        })
    }
}

/// Complete delivery-index records, or `None` when the index is absent, unreadable, torn or
/// malformed and must be rebuilt.
fn read_delivery_index(path: &Path, max_bytes: u64) -> Option<Vec<DeliveryIndexEntryV1>> {
    let bytes = read_bounded(path, max_bytes).ok()?;
    if bytes.last().is_some_and(|last| *last != b'\n') {
        return None;
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice::<DeliveryIndexEntryV1>(line)
                .ok()
                .filter(|entry| valid_digest(&entry.key) && valid_digest(&entry.digest))
        })
        .collect()
}

fn acknowledgement_marker(root: &Path, key: &str) -> Result<Option<Vec<u8>>> {
    match read_bounded(&root.join("acknowledged").join(key), 64) {
        Ok(marker) => Ok(Some(marker)),
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn load_delivery_cursor(root: &Path) -> Result<Option<String>> {
    let path = root.join("delivery-cursor-v1.json");
    let bytes = match read_bounded(&path, MAX_DEFERRED_BYTES) {
        Ok(bytes) => bytes,
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let cursor: DeliveryCursorV1 = serde_json::from_slice(&bytes)?;
    if cursor.version != 1 || !valid_digest(&cursor.envelope_key) {
        return Err(CaptureError::Invalid("delivery cursor is invalid".into()));
    }
    Ok(Some(cursor.envelope_key))
}

fn sanitize_delivery_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "delivery failed".into();
    }
    let mut end = trimmed.len().min(MAX_DELIVERY_REASON_BYTES);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn valid_delivery_status(status: &SpoolDeliveryStatusV1) -> bool {
    status.version == 1
        && status.failed_records.len() <= MAX_DELIVERY_FAILURE_ENTRIES
        && status.rejected_records.len() <= MAX_DELIVERY_FAILURE_ENTRIES
        && status
            .last_error
            .as_ref()
            .is_none_or(|reason| !reason.is_empty() && reason.len() <= MAX_DELIVERY_REASON_BYTES)
        && status
            .failed_records
            .iter()
            .chain(&status.rejected_records)
            .all(|entry| {
                valid_digest(&entry.envelope_key)
                    && !entry.reason.is_empty()
                    && entry.reason.len() <= MAX_DELIVERY_REASON_BYTES
            })
}

fn load_delivery_status_for_write(root: &Path) -> SpoolDeliveryStatusV1 {
    let path = root.join(DELIVERY_STATUS_FILE);
    read_bounded(&path, MAX_DEFERRED_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SpoolDeliveryStatusV1>(&bytes).ok())
        .filter(valid_delivery_status)
        .unwrap_or(SpoolDeliveryStatusV1 {
            version: 1,
            ..SpoolDeliveryStatusV1::default()
        })
}

fn prune_missing_delivery_failures(root: &Path, status: &mut SpoolDeliveryStatusV1) {
    let outbox = root.join("outbox");
    let acknowledged = root.join("acknowledged");
    status.failed_records.retain(|entry| {
        outbox.join(format!("{}.json", entry.envelope_key)).exists()
            && !acknowledged.join(&entry.envelope_key).exists()
    });
    if status.failed_records.is_empty() {
        status.failed_records_omitted = 0;
    }
}

/// Unreadable, oversized or invalid refusal state reads as empty: records then start counting
/// again rather than wedging delivery.
fn load_delivery_refusals(root: &Path, limits: SpoolLimits) -> DeliveryRefusals {
    read_bounded(
        &root.join(DELIVERY_REFUSALS_FILE),
        (limits.max_records as u64).saturating_mul(MAX_REFUSAL_BYTES_PER_RECORD),
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<DeliveryRefusals>(&bytes).ok())
    .filter(|refusals| {
        refusals.len() <= limits.max_records && refusals.keys().all(|key| valid_digest(key))
    })
    .unwrap_or_default()
}

fn prune_missing_delivery_refusals(root: &Path, refusals: &mut DeliveryRefusals) {
    let outbox = root.join("outbox");
    let acknowledged = root.join("acknowledged");
    refusals.retain(|key, _| {
        outbox.join(format!("{key}.json")).exists() && !acknowledged.join(key).exists()
    });
}

fn persist_delivery_refusals(root: &Path, refusals: &DeliveryRefusals) -> Result<()> {
    atomic_replace(
        &root.join(DELIVERY_REFUSALS_FILE),
        &serde_json::to_vec(refusals)?,
    )
}

fn persist_delivery_status(root: &Path, status: &SpoolDeliveryStatusV1) -> Result<()> {
    let bytes = serde_json::to_vec(status)?;
    atomic_replace(&root.join(DELIVERY_STATUS_FILE), &bytes)
}

fn load_observation_scope(root: &Path) -> Result<ObservationScopeV1> {
    let bytes = read_bounded(&root.join("observation-scope-v1.json"), MAX_DEFERRED_BYTES)?;
    let scope: ObservationScopeV1 = serde_json::from_slice(&bytes)?;
    if scope.version != 1 || !valid_observation_scope_id(&scope.id) {
        return Err(CaptureError::Invalid(
            "capture observation scope is invalid".into(),
        ));
    }
    Ok(scope)
}

fn valid_observation_scope_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn load_compaction_state(root: &Path, max_bytes: u64) -> Result<CompactionStateV1> {
    Ok(Arc::unwrap_or_clone(load_compaction_state_cached(
        root, max_bytes, None,
    )?))
}

/// Parses and fully verifies the compaction index only when the installed file differs from the
/// one this spool handle last verified, so repeated lookups cost one `fstat`.
fn load_compaction_state_cached(
    root: &Path,
    max_bytes: u64,
    cache: Option<&CompactionCache>,
) -> Result<Arc<CompactionStateV1>> {
    let path = root.join("compaction-v1.json");
    let file = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?,
        Ok(_) => {
            return Err(CaptureError::Invalid(format!(
                "{} is not a regular retained file",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Arc::new(CompactionStateV1 {
                version: 1,
                ..CompactionStateV1::default()
            }));
        }
        Err(error) => return Err(error.into()),
    };
    let stamp = FileStamp::of(&file.metadata()?);
    if let Some(Ok(cached)) = cache.map(Mutex::lock)
        && let Some((verified, state)) = cached.as_ref()
        && *verified == stamp
    {
        return Ok(Arc::clone(state));
    }
    let state: CompactionStateV1 =
        serde_json::from_slice(&read_bounded_from_file(&file, max_bytes / 2)?)?;
    #[cfg(test)]
    COMPACTION_VERIFICATIONS.with(|count| count.set(count.get() + 1));
    if !valid_compaction_state(&state) {
        return Err(CaptureError::Invalid(
            "capture compaction index is invalid".into(),
        ));
    }
    let state = Arc::new(state);
    if let Some(Ok(mut cached)) = cache.map(Mutex::lock) {
        *cached = Some((stamp, Arc::clone(&state)));
    }
    Ok(state)
}

fn compacted_observed_order(state: &CompactionStateV1, operation_id: &str) -> Result<Option<u64>> {
    let key = envelope_key_parts("start", operation_id);
    let Some(compacted) = state.entries.get(&key) else {
        return Ok(None);
    };
    let Some(CaptureEnvelopeV1::ActionStart(start)) = compacted.envelope.as_ref() else {
        return Err(CaptureError::Conflict(
            "compacted action-start identity has no retained receipt".into(),
        ));
    };
    if start.operation_id != operation_id || start.observed_order == 0 {
        return Err(CaptureError::Conflict(
            "compacted action-start observation order is invalid".into(),
        ));
    }
    Ok(Some(start.observed_order))
}

fn zero_ordinal(ordinal: &u64) -> bool {
    *ordinal == 0
}

fn valid_fifo<T>(order: &VecDeque<String>, items: &BTreeMap<String, T>) -> bool {
    order.iter().collect::<BTreeSet<_>>().len() == order.len()
        && order.iter().all(|key| items.contains_key(key))
}

fn valid_compaction_state(state: &CompactionStateV1) -> bool {
    state.version == 1
        && valid_fifo(&state.observation_order, &state.observations)
        && valid_fifo(&state.occurrence_order, &state.native_occurrences)
        && state.entries.len() <= 65_536
        && state.observations.len() <= 65_536
        && state.native_occurrences.len() <= MAX_SEQUENCE_EVENTS
        && state
            .observations
            .iter()
            .all(|(key, value)| valid_digest(key) && valid_digest(value))
        && state
            .native_occurrences
            .iter()
            .all(|(key, value)| key == &value.marker_id && validate_occurrence_receipt(value))
        && state.entries.iter().all(|(key, value)| {
            valid_digest(key)
                && valid_digest(&value.digest)
                && value.envelope.as_ref().is_none_or(|envelope| {
                    envelope.validate().is_ok()
                        && envelope_key(envelope) == key.as_str()
                        && serde_json::to_vec(envelope)
                            .ok()
                            .is_some_and(|bytes| sha256(&bytes) == value.digest)
                })
        })
}

fn private_directory(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(CaptureError::Invalid(format!(
            "{} is not a private directory",
            path.display()
        )));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_private_directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_dir() {
        return Err(CaptureError::Invalid(format!(
            "{} is not a private directory",
            path.display()
        )));
    }
    Ok(file)
}

fn file_identity(file: &File) -> Result<FileIdentityV1> {
    let metadata = file.metadata()?;
    Ok(FileIdentityV1 {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn path_identity(path: &Path) -> Result<FileIdentityV1> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(CaptureError::Conflict(
            "spool_v4_identity_mismatch: capture spool root is no longer a directory".into(),
        ));
    }
    Ok(FileIdentityV1 {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn openat_file(directory: &File, name: &OsStr, flags: i32, mode: libc::mode_t) -> Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| CaptureError::Invalid("capture entry name contains NUL".into()))?;
    // SAFETY: both descriptors/strings are valid for this call; success returns a new owned fd.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            mode as libc::c_uint,
        )
    };
    if fd == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: `openat` returned a new descriptor owned by this function.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn openat_private_regular_read_only(directory: &File, name: &OsStr) -> Result<File> {
    let file = openat_file(
        directory,
        name,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(CaptureError::Conflict(format!(
            "spool_private_permissions: {} is not a regular private file",
            name.to_string_lossy()
        )));
    }
    validate_private_metadata(
        &metadata,
        &format!("retained metadata {}", name.to_string_lossy()),
    )?;
    Ok(file)
}

fn read_private_bounded_at(directory: &File, name: &OsStr, max: u64) -> Result<Vec<u8>> {
    let file = openat_private_regular_read_only(directory, name)?;
    let initial_len = file.metadata()?.len();
    if initial_len > max {
        return Err(CaptureError::Limit(
            "capture entry exceeds its read bound".into(),
        ));
    }
    let read_limit = max
        .checked_add(1)
        .ok_or_else(|| CaptureError::Limit("capture read bound overflowed".into()))?;
    let mut bytes = Vec::with_capacity(initial_len as usize);
    (&file).take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(CaptureError::Limit(
            "capture entry exceeds its read bound".into(),
        ));
    }
    Ok(bytes)
}

fn mkdirat_private(directory: &File, name: &OsStr) -> Result<()> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| CaptureError::Invalid("capture directory name contains NUL".into()))?;
    // SAFETY: the directory descriptor and NUL-terminated name are valid for this call.
    if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn renameat_noreplace(
    source_directory: &File,
    from: &OsStr,
    destination_directory: &File,
    to: &OsStr,
) -> Result<()> {
    let from = CString::new(from.as_bytes())
        .map_err(|_| CaptureError::Invalid("capture export staging name contains NUL".into()))?;
    let to = CString::new(to.as_bytes()).map_err(|_| {
        CaptureError::Invalid("capture export destination name contains NUL".into())
    })?;
    // SAFETY: both names are relative to the retained directory descriptor and remain valid for
    // the duration of the call. RENAME_EXCL refuses an existing destination atomically.
    let result = unsafe {
        libc::renameatx_np(
            source_directory.as_raw_fd(),
            from.as_ptr(),
            destination_directory.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn renameat_noreplace(
    source_directory: &File,
    from: &OsStr,
    destination_directory: &File,
    to: &OsStr,
) -> Result<()> {
    let from = CString::new(from.as_bytes())
        .map_err(|_| CaptureError::Invalid("capture export staging name contains NUL".into()))?;
    let to = CString::new(to.as_bytes()).map_err(|_| {
        CaptureError::Invalid("capture export destination name contains NUL".into())
    })?;
    // SAFETY: both names are relative to the retained directory descriptor and remain valid for
    // the duration of the call. RENAME_NOREPLACE refuses an existing destination atomically.
    // The raw syscall, because the musl that static release builds link has no renameat2 wrapper.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            source_directory.as_raw_fd(),
            from.as_ptr(),
            destination_directory.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
)))]
fn renameat_noreplace(
    _source_directory: &File,
    _from: &OsStr,
    _destination_directory: &File,
    _to: &OsStr,
) -> Result<()> {
    Err(CaptureError::Invalid(
        "capture export requires atomic no-replace directory installation on this platform".into(),
    ))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_set_fd_np(fd: libc::c_int, acl: *mut libc::c_void, acl_type: libc::c_int)
    -> libc::c_int;
    fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        entry_id: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn verify_export_acl_empty(directory: &File) -> Result<()> {
    // SAFETY: the descriptor is open, the ACL type is defined by Darwin, and a successful call
    // returns independently allocated storage released below with acl_free.
    let observed = unsafe { acl_get_fd_np(directory.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if observed.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(CaptureError::Io(error));
    }
    let mut entry = std::ptr::null_mut();
    // SAFETY: observed is a live ACL allocation and entry points to writable pointer storage.
    let entry_result = unsafe { acl_get_entry(observed, 0, &mut entry) };
    let entry_error = std::io::Error::last_os_error();
    // SAFETY: observed was returned by acl_get_fd_np and has not yet been released.
    let free_result = unsafe { acl_free(observed) };
    if free_result == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    if entry_result == 0 {
        return Err(CaptureError::Conflict(
            "capture export anchor retained an extended ACL entry after clearing".into(),
        ));
    }
    Err(CaptureError::Io(entry_error))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn clear_and_verify_export_acl(directory: &File) -> Result<()> {
    #[cfg(test)]
    if FAIL_EXPORT_ACL_CLEAR.with(std::cell::Cell::get) {
        return Err(CaptureError::Io(std::io::Error::other(
            "injected export ACL clear failure",
        )));
    }
    // SAFETY: acl_init allocates an empty ACL owned by this function on success.
    let empty = unsafe { acl_init(0) };
    if empty.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: the descriptor and ACL allocation are live and ACL_TYPE_EXTENDED is a Darwin type.
    let set_result = unsafe { acl_set_fd_np(directory.as_raw_fd(), empty, ACL_TYPE_EXTENDED) };
    let set_error = std::io::Error::last_os_error();
    // SAFETY: empty was returned by acl_init and has not yet been released.
    let free_result = unsafe { acl_free(empty) };
    if set_result == -1 {
        return Err(CaptureError::Io(set_error));
    }
    if free_result == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    verify_export_acl_empty(directory)
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn clear_and_verify_export_acl(_directory: &File) -> Result<()> {
    Ok(())
}

#[derive(Clone, Debug)]
struct ExportNamedIdentity {
    name: OsString,
    identity: FileIdentityV1,
}

struct InstalledExportDestination {
    directory: File,
    anchor: ExportNamedIdentity,
    destination: ExportNamedIdentity,
}

enum ExportRetentionState<'a> {
    AnchorCreated {
        name: &'a OsStr,
    },
    AnchorOpenedUnverified {
        anchor: &'a ExportNamedIdentity,
    },
    AnchorAclClearedUnscanned {
        anchor: &'a ExportNamedIdentity,
    },
    AnchorVerifiedEmpty {
        anchor: &'a ExportNamedIdentity,
    },
    ChildCreated {
        anchor: &'a ExportNamedIdentity,
        child_identity: Option<FileIdentityV1>,
    },
    Installed {
        anchor: &'a ExportNamedIdentity,
        destination: &'a ExportNamedIdentity,
    },
}

fn installed_retention_state(
    installation: &InstalledExportDestination,
) -> ExportRetentionState<'_> {
    ExportRetentionState::Installed {
        anchor: &installation.anchor,
        destination: &installation.destination,
    }
}

fn retained_named_identity(parent: &File, label: &str, retained: &ExportNamedIdentity) -> String {
    let still_named = openat_file(
        parent,
        &retained.name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
    .and_then(|current| file_identity(&current))
    .is_ok_and(|identity| identity == retained.identity);
    if still_named {
        format!(
            "{label} name {} currently resolves to identity {}:{}",
            retained.name.to_string_lossy(),
            retained.identity.device,
            retained.identity.inode
        )
    } else {
        format!(
            "{label} identity {}:{} is not currently observed at expected name {}; its current location and existence are unknown and it may have been moved or removed; the current {} entry was not modified",
            retained.identity.device,
            retained.identity.inode,
            retained.name.to_string_lossy(),
            retained.name.to_string_lossy()
        )
    }
}

fn export_retention_description(parent: &File, state: ExportRetentionState<'_>) -> String {
    match state {
        ExportRetentionState::AnchorCreated { name } => format!(
            "an export anchor was created under generated name {}; parent durability, current identity/location, privacy, and contents are uncertain; no pathname cleanup was attempted",
            name.to_string_lossy()
        ),
        ExportRetentionState::AnchorOpenedUnverified { anchor } => format!(
            "{}; privacy and contents are unverified",
            retained_named_identity(parent, "opened export anchor", anchor)
        ),
        ExportRetentionState::AnchorAclClearedUnscanned { anchor } => format!(
            "{}; its extended ACL was cleared but its contents are unverified",
            retained_named_identity(parent, "export anchor", anchor)
        ),
        ExportRetentionState::AnchorVerifiedEmpty { anchor } => format!(
            "{}; it was verified private and empty before child creation",
            retained_named_identity(parent, "export anchor", anchor)
        ),
        ExportRetentionState::ChildCreated {
            anchor,
            child_identity,
        } => {
            let child = child_identity.map_or_else(
                || "owned child tree owned-output has unknown identity".to_owned(),
                |identity| {
                    format!(
                        "owned child tree owned-output has identity {}:{}",
                        identity.device, identity.inode
                    )
                },
            );
            format!(
                "{}; {child} and may contain partial archive entries",
                retained_named_identity(parent, "export anchor", anchor)
            )
        }
        ExportRetentionState::Installed {
            anchor,
            destination,
        } => format!(
            "{}; {}; either tree may contain partial archive entries",
            retained_named_identity(parent, "owned export destination", destination),
            retained_named_identity(parent, "export anchor", anchor)
        ),
    }
}

fn export_failure(
    parent: &File,
    state: ExportRetentionState<'_>,
    context: &str,
    error: impl std::fmt::Display,
) -> CaptureError {
    CaptureError::Conflict(format!(
        "{context} ({error}); {}",
        export_retention_description(parent, state)
    ))
}

fn install_export_destination(
    parent: &File,
    destination_name: &OsStr,
    destination: &Path,
) -> Result<InstalledExportDestination> {
    let mut anchor_name = None;
    for _ in 0..MAX_EXPORT_ANCHOR_ATTEMPTS {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|_| {
            CaptureError::Invalid("capture export anchor randomness unavailable".into())
        })?;
        let candidate = OsString::from(format!(
            ".agentscm-export-anchor-{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ));
        match mkdirat_private(parent, &candidate) {
            Ok(()) => {
                anchor_name = Some(candidate);
                break;
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let anchor_name = anchor_name.ok_or_else(|| {
        CaptureError::Conflict(
            "capture export could not reserve a private random anchor within its bounded retry limit"
                .into(),
        )
    })?;
    #[cfg(test)]
    if let Some((_, barrier)) = EXPORT_AFTER_ANCHOR_CREATE_BARRIER
        .lock()
        .unwrap()
        .clone()
        .filter(|(target, _)| target == destination)
    {
        barrier.wait();
        barrier.wait();
    }
    sync_export_directory(
        parent,
        destination,
        "destination parent after anchor creation",
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorCreated { name: &anchor_name },
            "capture export anchor parent sync failed",
            error,
        )
    })?;
    let anchor_directory = openat_file(
        parent,
        &anchor_name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorCreated { name: &anchor_name },
            "capture export anchor open failed",
            error,
        )
    })?;
    let anchor_identity = file_identity(&anchor_directory).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorCreated { name: &anchor_name },
            "capture export anchor identity read failed",
            error,
        )
    })?;
    let anchor = ExportNamedIdentity {
        name: anchor_name,
        identity: anchor_identity,
    };
    let anchor_metadata = anchor_directory
        .metadata()
        .map_err(CaptureError::from)
        .map_err(|error| {
            export_failure(
                parent,
                ExportRetentionState::AnchorOpenedUnverified { anchor: &anchor },
                "capture export anchor metadata read failed",
                error,
            )
        })?;
    validate_private_metadata(&anchor_metadata, "capture export anchor").map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorOpenedUnverified { anchor: &anchor },
            "capture export anchor private-mode validation failed",
            error,
        )
    })?;
    clear_and_verify_export_acl(&anchor_directory).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorOpenedUnverified { anchor: &anchor },
            "capture export anchor ACL clear or verification failed",
            error,
        )
    })?;
    let unexpected_entries = directory_entry_names(&anchor_directory).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorAclClearedUnscanned { anchor: &anchor },
            "capture export anchor emptiness scan failed",
            error,
        )
    })?;
    if !unexpected_entries.is_empty() {
        return Err(export_failure(
            parent,
            ExportRetentionState::AnchorAclClearedUnscanned { anchor: &anchor },
            "capture export anchor admission failed",
            format!(
                "{} unexpected entr{} retained untouched",
                unexpected_entries.len(),
                if unexpected_entries.len() == 1 {
                    "y"
                } else {
                    "ies"
                }
            ),
        ));
    }

    let child_name = OsStr::new("owned-output");
    mkdirat_private(&anchor_directory, child_name).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::AnchorVerifiedEmpty { anchor: &anchor },
            "capture export child creation failed",
            error,
        )
    })?;
    let child_directory = openat_file(
        &anchor_directory,
        child_name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::ChildCreated {
                anchor: &anchor,
                child_identity: None,
            },
            "capture export child open failed",
            error,
        )
    })?;
    let child_identity = file_identity(&child_directory).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::ChildCreated {
                anchor: &anchor,
                child_identity: None,
            },
            "capture export child identity read failed",
            error,
        )
    })?;
    let child_metadata = child_directory
        .metadata()
        .map_err(CaptureError::from)
        .map_err(|error| {
            export_failure(
                parent,
                ExportRetentionState::ChildCreated {
                    anchor: &anchor,
                    child_identity: Some(child_identity),
                },
                "capture export child metadata read failed",
                error,
            )
        })?;
    validate_private_metadata(&child_metadata, "capture export output").map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::ChildCreated {
                anchor: &anchor,
                child_identity: Some(child_identity),
            },
            "capture export child private-mode validation failed",
            error,
        )
    })?;
    #[cfg(test)]
    if let Some((_, barrier)) = EXPORT_AFTER_CHILD_OPEN_BARRIER
        .lock()
        .unwrap()
        .clone()
        .filter(|(target, _)| target == destination)
    {
        barrier.wait();
        barrier.wait();
    }
    sync_export_directory(
        &anchor_directory,
        destination,
        "export anchor after output creation",
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::ChildCreated {
                anchor: &anchor,
                child_identity: Some(child_identity),
            },
            "capture export anchor sync after child creation failed",
            error,
        )
    })?;
    if let Err(error) = renameat_noreplace(&anchor_directory, child_name, parent, destination_name)
    {
        return Err(export_failure(
            parent,
            ExportRetentionState::ChildCreated {
                anchor: &anchor,
                child_identity: Some(child_identity),
            },
            "capture export destination installation failed",
            error,
        ));
    }
    let destination_path = destination;
    let destination = ExportNamedIdentity {
        name: destination_name.to_owned(),
        identity: child_identity,
    };
    sync_export_directory(
        &anchor_directory,
        destination_path,
        "export anchor after destination installation",
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::Installed {
                anchor: &anchor,
                destination: &destination,
            },
            "capture export source-name removal is crash-uncertain",
            error,
        )
    })?;
    sync_export_directory(
        parent,
        destination_path,
        "destination parent after destination installation",
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::Installed {
                anchor: &anchor,
                destination: &destination,
            },
            "capture export destination name is crash-uncertain",
            error,
        )
    })?;
    #[cfg(test)]
    if let Some((_, barrier)) = EXPORT_BEFORE_DESTINATION_REOPEN_BARRIER
        .lock()
        .unwrap()
        .clone()
        .filter(|(target, _)| target == destination_path)
    {
        barrier.wait();
        barrier.wait();
    }
    let current = openat_file(
        parent,
        destination_name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
    .map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::Installed {
                anchor: &anchor,
                destination: &destination,
            },
            "capture export destination reopen failed",
            error,
        )
    })?;
    let current_identity = file_identity(&current).map_err(|error| {
        export_failure(
            parent,
            ExportRetentionState::Installed {
                anchor: &anchor,
                destination: &destination,
            },
            "capture export destination identity read failed",
            error,
        )
    })?;
    if current_identity != destination.identity {
        return Err(export_failure(
            parent,
            ExportRetentionState::Installed {
                anchor: &anchor,
                destination: &destination,
            },
            "capture export destination identity changed during exclusive installation",
            format!(
                "observed {}:{}, expected {}:{}",
                current_identity.device,
                current_identity.inode,
                destination.identity.device,
                destination.identity.inode
            ),
        ));
    }
    Ok(InstalledExportDestination {
        directory: child_directory,
        anchor,
        destination,
    })
}

fn sync_export_directory(
    directory: &File,
    _destination: &Path,
    _stage: &'static str,
) -> Result<()> {
    #[cfg(test)]
    if FAIL_EXPORT_SYNC_FOR
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|(target, stage)| target == _destination && *stage == _stage)
    {
        return Err(CaptureError::Io(std::io::Error::other(format!(
            "injected export sync failure at {_stage}"
        ))));
    }
    directory.sync_all().map_err(Into::into)
}

fn open_or_create_export_parent(
    root: &File,
    relative: &Path,
    identities: &mut BTreeMap<PathBuf, FileIdentityV1>,
) -> Result<File> {
    let mut current = root.try_clone()?;
    let mut accumulated = PathBuf::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(CaptureError::Invalid(
                "capture export entry has an unsafe relative parent".into(),
            ));
        };
        accumulated.push(name);
        if !identities.contains_key(&accumulated) {
            mkdirat_private(&current, name).map_err(|error| {
                CaptureError::Conflict(format!(
                    "capture export could not exclusively create {} ({error}); partial output retained",
                    accumulated.display()
                ))
            })?;
            current.sync_all()?;
        }
        let next = openat_file(
            &current,
            name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        let identity = file_identity(&next)?;
        match identities.get(&accumulated) {
            Some(expected) if *expected != identity => {
                return Err(CaptureError::Conflict(format!(
                    "capture export directory {} was replaced; partial output retained",
                    accumulated.display()
                )));
            }
            Some(_) => {}
            None => {
                identities.insert(accumulated.clone(), identity);
            }
        }
        current = next;
    }
    Ok(current)
}

fn openat_existing_private_file(directory: &File, name: &OsStr) -> Result<File> {
    let file = openat_file(
        directory,
        name,
        libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(CaptureError::Conflict(format!(
            "spool_private_permissions: {} is not a regular private file",
            name.to_string_lossy()
        )));
    }
    validate_private_metadata(
        &metadata,
        &format!("retained metadata {}", name.to_string_lossy()),
    )?;
    Ok(file)
}

fn read_bounded_from_file(mut file: &File, max: u64) -> Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(CaptureError::Invalid(
            "capture entry is not a regular file".into(),
        ));
    }
    if metadata.len() > max {
        return Err(CaptureError::Limit(
            "capture entry exceeds its read bound".into(),
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_bounded_at(directory: &File, name: &OsStr, max: u64) -> Result<Vec<u8>> {
    let file = openat_file(
        directory,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    read_bounded_from_file(&file, max)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn directory_errno_location() -> *mut libc::c_int {
    // SAFETY: Darwin exposes the calling thread's errno slot through `__error`.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn directory_errno_location() -> *mut libc::c_int {
    // SAFETY: Linux exposes the calling thread's errno slot through `__errno_location`.
    unsafe { libc::__errno_location() }
}

fn directory_entry_names(directory: &File) -> Result<Vec<OsString>> {
    #[cfg(test)]
    let directory_identity = file_identity(directory)?;
    // `dup` would share the directory-stream offset with the retained descriptor. Reopen `.`
    // relative to that descriptor so every bounded scan starts from an independent open-file
    // description without returning to the mutable pathname.
    let reopened = openat_file(
        directory,
        OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    let reopened = reopened.into_raw_fd();
    // SAFETY: `reopened` is an owned directory descriptor.
    let stream = unsafe { libc::fdopendir(reopened) };
    if stream.is_null() {
        let error = std::io::Error::last_os_error();
        // SAFETY: fdopendir did not take ownership on failure.
        unsafe { libc::close(reopened) };
        return Err(error.into());
    }
    let mut names = Vec::new();
    let mut read_error = None;
    loop {
        // POSIX uses a null result for both end-of-directory and an error. Clear the calling
        // thread's errno slot before every call so only zero means EOF.
        // SAFETY: the platform helper returns this thread's live errno slot.
        unsafe { *directory_errno_location() = 0 };
        #[cfg(test)]
        let inject_read_error = FAIL_EXPORT_READDIR_FOR
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(identity, after_entries)| {
                *identity == directory_identity && *after_entries == names.len()
            });
        #[cfg(test)]
        if inject_read_error {
            // SAFETY: set the calling thread's errno exactly as a failing readdir would.
            unsafe { *directory_errno_location() = libc::EIO };
        }
        // SAFETY: `stream` remains live until the final closedir.
        #[cfg(test)]
        let entry = if inject_read_error {
            std::ptr::null_mut()
        } else {
            unsafe { libc::readdir(stream) }
        };
        #[cfg(not(test))]
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // Preserve the read error before `closedir` can change errno.
            // SAFETY: the platform helper returns this thread's live errno slot.
            let errno = unsafe { *directory_errno_location() };
            if errno != 0 {
                read_error = Some(std::io::Error::from_raw_os_error(errno));
            }
            break;
        }
        // SAFETY: d_name is NUL terminated for a valid dirent.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from_vec(bytes.to_vec()));
        if names.len() > MAX_PHYSICAL_RECORDS {
            // SAFETY: `stream` remains live.
            unsafe { libc::closedir(stream) };
            return Err(CaptureError::Limit(
                "capture directory contains too many entries".into(),
            ));
        }
    }
    // SAFETY: `stream` is live and closed exactly once.
    let close_failed = unsafe { libc::closedir(stream) } == -1;
    if let Some(error) = read_error {
        return Err(error.into());
    }
    if close_failed {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(names)
}

fn read_only_directory_entry_names(
    directory: &File,
    max_entries: usize,
    deadline: Instant,
) -> Result<Vec<OsString>> {
    let reopened = openat_file(
        directory,
        OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    let reopened = reopened.into_raw_fd();
    // SAFETY: `reopened` is an owned directory descriptor.
    let stream = unsafe { libc::fdopendir(reopened) };
    if stream.is_null() {
        let error = std::io::Error::last_os_error();
        // SAFETY: fdopendir did not take ownership on failure.
        unsafe { libc::close(reopened) };
        return Err(error.into());
    }
    let mut names = Vec::new();
    let result = loop {
        if Instant::now() >= deadline {
            break Err(CaptureError::Limit(
                "capture evidence projection exceeded its time bound".into(),
            ));
        }
        // SAFETY: the platform helper returns this thread's live errno slot.
        unsafe { *directory_errno_location() = 0 };
        // SAFETY: `stream` remains live until the final `closedir`.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: the platform helper returns this thread's live errno slot.
            let errno = unsafe { *directory_errno_location() };
            if errno == 0 {
                break Ok(());
            }
            break Err(CaptureError::Io(std::io::Error::from_raw_os_error(errno)));
        }
        // SAFETY: d_name is NUL terminated for a valid dirent.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(OsString::from_vec(bytes.to_vec()));
        if names.len() > max_entries {
            break Err(CaptureError::Limit(
                "capture evidence projection contains too many retained records".into(),
            ));
        }
    };
    // SAFETY: `stream` is live and closed exactly once.
    let close_failed = unsafe { libc::closedir(stream) } == -1;
    result?;
    if close_failed {
        return Err(std::io::Error::last_os_error().into());
    }
    names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    Ok(names)
}

fn check_read_only_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(CaptureError::Limit(
            "capture evidence projection exceeded its time bound".into(),
        ));
    }
    Ok(())
}

fn validate_format_v4(format: &SpoolIdentityV1) -> Result<()> {
    if format.version != 4
        || format.root.inode == 0
        || format.spool_lock.inode == 0
        || format.managed_lock.inode == 0
    {
        return Err(CaptureError::Conflict(
            "spool_legacy_format: capture spool v4 identity commit is invalid".into(),
        ));
    }
    Ok(())
}

fn validate_pristine_v4_layout(directory: &File) -> Result<()> {
    let expected: BTreeSet<Vec<u8>> = SPOOL_DIRECTORIES
        .iter()
        .map(|name| name.as_bytes().to_vec())
        .chain(
            [
                "spool.lock",
                "managed-capture.lock",
                "compaction-v1.json",
                "order-v1.json",
                "observation-scope-v1.json",
            ]
            .into_iter()
            .map(|name| name.as_bytes().to_vec()),
        )
        .collect();
    let actual: BTreeSet<Vec<u8>> = directory_entry_names(directory)?
        .into_iter()
        .map(|name| name.as_bytes().to_vec())
        .collect();
    if actual != expected {
        return Err(CaptureError::Conflict(
            "spool_legacy_format: capture spool changed during v4 initialization".into(),
        ));
    }
    for name in SPOOL_DIRECTORIES {
        let subdirectory = openat_file(
            directory,
            OsStr::new(name),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )?;
        if !directory_entry_names(&subdirectory)?.is_empty() {
            return Err(CaptureError::Conflict(
                "spool_legacy_format: capture evidence appeared during v4 initialization".into(),
            ));
        }
    }
    Ok(())
}

fn validate_private_metadata(metadata: &fs::Metadata, label: &str) -> Result<()> {
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    let effective_uid = unsafe { libc::geteuid() };
    if metadata.uid() != effective_uid || metadata.mode() & 0o077 != 0 {
        return Err(CaptureError::Conflict(format!(
            "spool_private_permissions: {label} must be owned by the effective user and inaccessible to group/other"
        )));
    }
    Ok(())
}

/// Validates authority-bearing ownership and modes through the retained root descriptor. Protected
/// operations use the full bounded scan so unsafe retained evidence is never interpreted, mutated,
/// recovered, or delivered.
fn validate_private_authority_layout(directory: &File, scan_files: bool) -> Result<()> {
    validate_private_metadata(&directory.metadata()?, "capture spool root")?;
    let mut scanned = 0usize;
    for name in SPOOL_DIRECTORIES {
        let child = openat_file(
            directory,
            OsStr::new(name),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
        .map_err(|_| {
            CaptureError::Conflict(format!(
                "spool_private_permissions: capture directory {name} is unavailable"
            ))
        })?;
        validate_private_metadata(&child.metadata()?, &format!("capture directory {name}"))?;
        if !scan_files {
            continue;
        }
        for entry_name in directory_entry_names(&child)? {
            scanned = scanned.saturating_add(1);
            if scanned > MAX_PHYSICAL_RECORDS {
                return Err(CaptureError::Limit(
                    "capture spool privacy validation contains too many physical records".into(),
                ));
            }
            let file = match openat_file(
                &child,
                &entry_name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            ) {
                Ok(file) => file,
                // A concurrent writer renamed or removed it after the listing; nothing is exposed.
                Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(_) => {
                    return Err(CaptureError::Conflict(format!(
                        "spool_private_permissions: retained entry {} is unavailable",
                        entry_name.to_string_lossy()
                    )));
                }
            };
            let metadata = file.metadata()?;
            if !metadata.file_type().is_file() {
                return Err(CaptureError::Conflict(format!(
                    "spool_private_permissions: retained entry {} is not a regular file",
                    entry_name.to_string_lossy()
                )));
            }
            validate_private_metadata(
                &metadata,
                &format!("retained entry {}", entry_name.to_string_lossy()),
            )?;
        }
    }
    if scan_files {
        for entry_name in directory_entry_names(directory)? {
            if SPOOL_DIRECTORIES
                .iter()
                .any(|name| entry_name == OsStr::new(name))
            {
                continue;
            }
            scanned = scanned.saturating_add(1);
            if scanned > MAX_PHYSICAL_RECORDS {
                return Err(CaptureError::Limit(
                    "capture spool privacy validation contains too many physical records".into(),
                ));
            }
            let file = match openat_file(
                directory,
                &entry_name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            ) {
                Ok(file) => file,
                // A concurrent writer renamed or removed it after the listing; nothing is exposed.
                Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(_) => {
                    return Err(CaptureError::Conflict(format!(
                        "spool_private_permissions: retained metadata {} is unavailable",
                        entry_name.to_string_lossy()
                    )));
                }
            };
            let metadata = file.metadata()?;
            if !metadata.file_type().is_file() {
                return Err(CaptureError::Conflict(format!(
                    "spool_private_permissions: retained metadata {} is not a regular file",
                    entry_name.to_string_lossy()
                )));
            }
            validate_private_metadata(
                &metadata,
                &format!("retained metadata {}", entry_name.to_string_lossy()),
            )?;
        }
    }
    Ok(())
}

fn validate_bound_layout(root: &Path, directory: &File, format: &SpoolIdentityV1) -> Result<()> {
    if file_identity(directory)? != format.root || path_identity(root)? != format.root {
        return Err(CaptureError::Conflict(
            "spool_v4_identity_mismatch: capture spool root identity changed".into(),
        ));
    }
    for (name, expected) in [
        (OsStr::new("spool.lock"), format.spool_lock),
        (OsStr::new("managed-capture.lock"), format.managed_lock),
    ] {
        let file = openat_existing_private_file(directory, name)?;
        if file_identity(&file)? != expected {
            return Err(CaptureError::Conflict(format!(
                "spool_v4_identity_mismatch: {} identity changed",
                name.to_string_lossy()
            )));
        }
    }
    validate_private_authority_layout(directory, true)?;
    validate_initialized_spool(root, format)
}

fn create_private_lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(CaptureError::Invalid(format!(
            "{} is not a regular private lock file",
            path.display()
        )));
    }
    Ok(file)
}

fn open_existing_private_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(CaptureError::Conflict(format!(
            "spool_private_permissions: {} is not a regular private file",
            path.display()
        )));
    }
    validate_private_metadata(&metadata, &format!("retained file {}", path.display()))?;
    Ok(file)
}

fn validate_initialized_spool(root: &Path, format: &SpoolIdentityV1) -> Result<()> {
    if root.join("managed-occurrence-v2.json").exists() {
        return Err(CaptureError::Conflict(
            "capture spool contains an older managed occurrence format and is inspect/export only"
                .into(),
        ));
    }
    for name in SPOOL_DIRECTORIES {
        let metadata = fs::symlink_metadata(root.join(name))?;
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Conflict(
                "capture spool initialized layout is incomplete".into(),
            ));
        }
    }
    for name in [
        "spool.lock",
        "managed-capture.lock",
        "compaction-v1.json",
        "order-v1.json",
        "observation-scope-v1.json",
        "capture-spool-v4.json",
    ] {
        open_existing_private_file(&root.join(name)).map_err(|_| {
            CaptureError::Conflict("capture spool initialized layout is incomplete".into())
        })?;
    }
    let spool_lock = open_existing_private_file(&root.join("spool.lock"))?;
    let managed_lock = open_existing_private_file(&root.join("managed-capture.lock"))?;
    if file_identity(&spool_lock)? != format.spool_lock
        || file_identity(&managed_lock)? != format.managed_lock
    {
        return Err(CaptureError::Conflict(
            "spool_v4_identity_mismatch: capture spool fixed lock identity changed".into(),
        ));
    }
    Ok(())
}

fn open_private_lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(CaptureError::Conflict(format!(
            "spool_private_permissions: {} is not a regular private lock file",
            path.display()
        )));
    }
    validate_private_metadata(&metadata, &format!("retained lock {}", path.display()))?;
    Ok(file)
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(CaptureError::Invalid(format!(
            "{} is not a regular retained file",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(CaptureError::Limit(format!(
            "{} exceeds {max} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        return Err(CaptureError::Conflict(format!(
            "{} already exists",
            path.display()
        )));
    }
    atomic_replace_inner(path, bytes, true)
}

fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_replace_inner(path, bytes, false)
}

fn atomic_replace_inner(path: &Path, bytes: &[u8], new_only: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| CaptureError::Invalid("retained path has no parent".into()))?;
    let target = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CaptureError::Invalid("retained filename is not UTF-8".into()))?;
    let temp = parent.join(format!(
        ".capture-{target}-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    if let Err(error) = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        if new_only && path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "retained path already exists",
            ));
        }
        fs::rename(&temp, path)?;
        #[cfg(test)]
        FAIL_DIRECTORY_SYNC_FOR.with(|target| {
            let should_fail = target.borrow().as_deref() == Some(path);
            if should_fail {
                target.borrow_mut().take();
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        })?;
        File::open(parent)?.sync_all()
    })() {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn recover_spool_temps(root: &Path, limits: SpoolLimits) -> Result<()> {
    let directories = [
        None,
        Some("artifacts"),
        Some("outbox"),
        Some("acknowledged"),
        Some("sessions"),
        Some("associations"),
        Some("deferred"),
        Some("observations"),
        Some("managed-invocations"),
        Some("recipe-attempts"),
        Some("recipe-fences"),
    ];
    let mut scanned = 0usize;
    for directory_name in directories {
        let directory = directory_name.map_or_else(|| root.to_owned(), |name| root.join(name));
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            scanned = scanned.saturating_add(1);
            if scanned > MAX_PHYSICAL_RECORDS {
                return Err(CaptureError::Limit(
                    "capture spool recovery contains too many physical records".into(),
                ));
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| CaptureError::Invalid("capture filename is not UTF-8".into()))?;
            if !name.starts_with(".capture-") {
                continue;
            }
            let file_type = entry.file_type()?;
            if !file_type.is_file() || file_type.is_symlink() {
                quarantine_entry(root, &entry.path(), &name)?;
                continue;
            }
            let Some(target_name) = owned_temp_target(&name) else {
                quarantine_entry(root, &entry.path(), &name)?;
                continue;
            };
            let bytes = match read_bounded(&entry.path(), limits.max_total_bytes) {
                Ok(bytes) => bytes,
                Err(_) => {
                    quarantine_entry(root, &entry.path(), &name)?;
                    continue;
                }
            };
            if !valid_recovered_temp(directory_name, &target_name, &bytes, limits) {
                quarantine_entry(root, &entry.path(), &name)?;
                continue;
            }
            let target = directory.join(&target_name);
            if target.exists() {
                if read_bounded(&target, limits.max_total_bytes)? == bytes {
                    fs::remove_file(entry.path())?;
                    File::open(&directory)?.sync_all()?;
                } else {
                    quarantine_entry(root, &entry.path(), &name)?;
                }
            } else {
                fs::rename(entry.path(), target)?;
                File::open(&directory)?.sync_all()?;
            }
        }
    }
    Ok(())
}

fn owned_temp_target(name: &str) -> Option<String> {
    let rest = name.strip_prefix(".capture-")?;
    let body = rest.strip_suffix(".tmp")?;
    let (target_and_pid, counter) = body.rsplit_once('-')?;
    let (target, pid) = target_and_pid.rsplit_once('-')?;
    if target.is_empty()
        || target.len() > 255
        || target == "."
        || target == ".."
        || target.contains('/')
        || pid.is_empty()
        || counter.is_empty()
        || !pid.bytes().all(|byte| byte.is_ascii_digit())
        || !counter.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(target.to_owned())
}

fn valid_recovered_temp(
    directory: Option<&str>,
    target: &str,
    bytes: &[u8],
    limits: SpoolLimits,
) -> bool {
    match directory {
        Some("artifacts") => {
            bytes.len() as u64 <= limits.max_artifact_bytes && sha256(bytes) == target
        }
        Some("outbox") => serde_json::from_slice::<CaptureEnvelopeV1>(bytes)
            .ok()
            .filter(|envelope| envelope.validate().is_ok())
            .is_some_and(|envelope| format!("{}.json", envelope_key(&envelope)) == target),
        Some("acknowledged") => {
            valid_digest(target) && std::str::from_utf8(bytes).is_ok_and(valid_digest)
        }
        Some("sessions") => {
            valid_hash_json_name(target)
                && serde_json::from_slice::<SequenceState>(bytes)
                    .ok()
                    .is_some_and(|state| valid_sequence_state(&state))
        }
        Some("associations") => serde_json::from_slice::<SessionAssociationV1>(bytes)
            .ok()
            .filter(|association| validate_association(association).is_ok())
            .is_some_and(|association| {
                format!(
                    "{}.json",
                    sha256(association.observed_session_id.as_bytes())
                ) == target
            }),
        Some("deferred") => decode_deferred_record(bytes)
            .ok()
            .filter(|record| {
                record.receipt_order > 0
                    && validate_deferred(&record.hook).is_ok()
                    && record
                        .target
                        .as_ref()
                        .is_none_or(|association| validate_association(association).is_ok())
            })
            .is_some_and(|record| {
                format!("{}.json", sha256(record.hook.occurrence_id.as_bytes())) == target
            }),
        Some("observations") => {
            valid_digest(target) && std::str::from_utf8(bytes).is_ok_and(valid_digest)
        }
        Some("managed-invocations") => serde_json::from_slice::<ManagedInvocationV1>(bytes)
            .ok()
            .filter(|marker| validate_managed_invocation(marker).is_ok())
            .is_some_and(|marker| format!("{}.json", marker.marker_id) == target),
        Some("recipe-attempts") => serde_json::from_slice::<RecipeAttemptV1>(bytes)
            .ok()
            .filter(|attempt| validate_recipe_attempt(attempt).is_ok())
            .is_some_and(|attempt| format!("{}.json", attempt.fence_id) == target),
        Some("recipe-fences") => serde_json::from_slice::<RecipeFenceBindingV1>(bytes)
            .ok()
            .filter(|binding| validate_recipe_fence_binding(binding).is_ok())
            .is_some_and(|binding| format!("{}.json", binding.fence_id) == target),
        None if target == "namespace-v1.json" => serde_json::from_slice::<SpoolNamespaceV1>(bytes)
            .ok()
            .is_some_and(|namespace| validate_namespace(&namespace).is_ok()),
        None if target == "delivery-cursor-v1.json" => {
            serde_json::from_slice::<DeliveryCursorV1>(bytes)
                .ok()
                .is_some_and(|cursor| cursor.version == 1 && valid_digest(&cursor.envelope_key))
        }
        None if target == RETENTION_EVICTION => serde_json::from_slice::<RetentionEviction>(bytes)
            .is_ok_and(|eviction| eviction.valid()),
        None if target == DELIVERY_STATUS_FILE => {
            serde_json::from_slice::<SpoolDeliveryStatusV1>(bytes)
                .ok()
                .is_some_and(|status| valid_delivery_status(&status))
        }
        None if target == DELIVERY_REFUSALS_FILE => {
            serde_json::from_slice::<DeliveryRefusals>(bytes)
                .ok()
                .is_some_and(|refusals| refusals.keys().all(|key| valid_digest(key)))
        }
        None if target == "compaction-v1.json" => {
            serde_json::from_slice::<CompactionStateV1>(bytes)
                .ok()
                .is_some_and(|state| valid_compaction_state(&state))
        }
        None if target == "order-v1.json" => serde_json::from_slice::<ObservedOrderStateV1>(bytes)
            .ok()
            .is_some_and(|state| valid_observed_order_state(&state)),
        None if target == "observation-scope-v1.json" => {
            serde_json::from_slice::<ObservationScopeV1>(bytes)
                .ok()
                .is_some_and(|scope| scope.version == 1 && valid_observation_scope_id(&scope.id))
        }
        _ => false,
    }
}

fn valid_hash_json_name(name: &str) -> bool {
    name.len() == 69 && name.ends_with(".json") && valid_digest(&name[..64])
}

fn valid_sequence_state(state: &SequenceState) -> bool {
    state.pinned_identities.len() <= 256
        && state
            .pinned_identities
            .iter()
            .all(|(key, identity)| valid_digest(key) && validate_association(identity).is_ok())
        && state.next > 0
        && state.events.len() <= MAX_SEQUENCE_EVENTS
        && state
            .events
            .values()
            .all(|sequence| *sequence > 0 && *sequence < state.next)
}

fn valid_quarantine_name(name: &str) -> bool {
    let Some((digest, counter)) = name.split_once('.') else {
        return false;
    };
    valid_digest(digest) && !counter.is_empty() && counter.bytes().all(|byte| byte.is_ascii_digit())
}

fn quarantine_entries(root: &Path, limit: usize) -> Result<Vec<QuarantineEntryV1>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join("quarantine"))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| CaptureError::Invalid("quarantine filename is not UTF-8".into()))?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if !valid_quarantine_name(&name)
            || !metadata.file_type().is_file()
            || metadata.file_type().is_symlink()
        {
            return Err(CaptureError::Invalid(
                "quarantine contains an invalid retained entry".into(),
            ));
        }
        entries.push(QuarantineEntryV1 {
            name,
            size_bytes: metadata.len(),
        });
        if entries.len() == limit {
            break;
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

fn quarantine_entry(root: &Path, source: &Path, name: &str) -> Result<()> {
    let quarantine = root.join("quarantine");
    let digest = sha256(name.as_bytes());
    let destination = loop {
        let candidate = quarantine.join(format!(
            "{digest}.{}",
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if !candidate.exists() {
            break candidate;
        }
    };
    fs::rename(source, destination)?;
    File::open(
        source.parent().ok_or_else(|| {
            CaptureError::Invalid("capture quarantine source has no parent".into())
        })?,
    )?
    .sync_all()?;
    File::open(&quarantine)?.sync_all()?;
    Ok(())
}

fn regular_file_names(directory: &Path, max: usize) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = entry.file_type()?;
        if !metadata.is_file() || metadata.is_symlink() {
            return Err(CaptureError::Invalid(format!(
                "{} contains a non-regular entry",
                directory.display()
            )));
        }
        names.push(
            entry
                .file_name()
                .into_string()
                .map_err(|_| CaptureError::Invalid("capture filename is not UTF-8".into()))?,
        );
        if names.len() > max {
            return Err(CaptureError::Limit(
                "capture spool contains too many records".into(),
            ));
        }
    }
    Ok(names)
}

type ActionIdentity = (String, i64, String);

fn action_key_start(start: &ActionStartV1) -> ActionIdentity {
    (
        start.work_id.clone(),
        start.generation,
        start.action_id.clone(),
    )
}

fn action_key_finish(finish: &ActionFinishV1) -> ActionIdentity {
    (
        finish.work_id.clone(),
        finish.generation,
        finish.action_id.clone(),
    )
}

fn outstanding_action_keys(root: &Path, max: usize) -> Result<BTreeSet<ActionIdentity>> {
    let mut starts = BTreeSet::new();
    let mut finishes = BTreeSet::new();
    for name in regular_file_names(&root.join("outbox"), max)? {
        if name.starts_with(".capture-") {
            continue;
        }
        let bytes = read_bounded(&root.join("outbox").join(name), MAX_SEQUENCE_BYTES)?;
        match serde_json::from_slice::<CaptureEnvelopeV1>(&bytes)? {
            CaptureEnvelopeV1::ActionStart(start) => {
                starts.insert(action_key_start(&start));
            }
            CaptureEnvelopeV1::ActionFinish(finish) => {
                finishes.insert(action_key_finish(&finish));
            }
            CaptureEnvelopeV1::EventBatch(_) | CaptureEnvelopeV1::Usage(_) => {}
        }
    }
    Ok(starts.difference(&finishes).cloned().collect())
}

fn outstanding_actions(root: &Path, max: usize) -> Result<usize> {
    Ok(outstanding_action_keys(root, max)?.len())
}

/// Completes the deletion half of a compaction transaction whose index was already made durable.
/// The caller holds the global spool lock, so no live writer can own these exact remnants.
fn recover_compacted_remainders(spool: &LocalSpool) -> Result<()> {
    let (root, limits) = (spool.root.as_path(), spool.limits);
    let state = spool.compaction_state()?;
    let mut changed_occurrences = false;
    for receipt in state.native_occurrences.values() {
        changed_occurrences |= cleanup_compacted_occurrence_marker(root, receipt)?;
    }
    let mut changed_outbox = false;
    let mut changed_acknowledged = false;
    for key in regular_file_names(&root.join("acknowledged"), limits.max_records)? {
        let Some(compacted) = state.entries.get(&key) else {
            continue;
        };
        let marker = root.join("acknowledged").join(&key);
        if read_bounded(&marker, 64)? != compacted.digest.as_bytes() {
            return Err(CaptureError::Conflict(
                "compaction acknowledgement differs from indexed history".into(),
            ));
        }
        let retained = root.join("outbox").join(format!("{key}.json"));
        match read_bounded(&retained, limits.max_total_bytes) {
            Ok(bytes) => {
                if sha256(&bytes) != compacted.digest {
                    return Err(CaptureError::Conflict(
                        "compaction remnant differs from indexed history".into(),
                    ));
                }
                let envelope: CaptureEnvelopeV1 = serde_json::from_slice(&bytes)?;
                envelope
                    .validate()
                    .map_err(|error| CaptureError::Invalid(error.to_string()))?;
                if envelope_key(&envelope) != key
                    || compacted
                        .envelope
                        .as_ref()
                        .is_some_and(|expected| expected != &envelope)
                {
                    return Err(CaptureError::Conflict(
                        "compaction remnant identity differs from indexed history".into(),
                    ));
                }
                fs::remove_file(retained)?;
                changed_outbox = true;
            }
            Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::remove_file(marker)?;
        changed_acknowledged = true;
    }
    let mut changed_observations = false;
    for key in regular_file_names(&root.join("observations"), limits.max_records)? {
        let Some(fingerprint) = state.observations.get(&key) else {
            continue;
        };
        let path = root.join("observations").join(&key);
        if read_bounded(&path, 64)? != fingerprint.as_bytes() {
            return Err(CaptureError::Conflict(
                "compaction observation differs from indexed history".into(),
            ));
        }
        fs::remove_file(path)?;
        changed_observations = true;
    }
    if changed_outbox {
        File::open(root.join("outbox"))?.sync_all()?;
    }
    if changed_acknowledged {
        File::open(root.join("acknowledged"))?.sync_all()?;
    }
    if changed_observations {
        File::open(root.join("observations"))?.sync_all()?;
    }
    let cursor_path = root.join("delivery-cursor-v1.json");
    let changed_cursor = match load_delivery_cursor(root)? {
        Some(cursor) if state.entries.contains_key(&cursor) => {
            fs::remove_file(&cursor_path)?;
            true
        }
        _ => false,
    };
    let status_path = root.join(DELIVERY_STATUS_FILE);
    if status_path.exists()
        && let Ok(bytes) = read_bounded(&status_path, MAX_DEFERRED_BYTES)
        && let Ok(mut delivery_status) = serde_json::from_slice::<SpoolDeliveryStatusV1>(&bytes)
        && valid_delivery_status(&delivery_status)
    {
        let before = delivery_status.failed_records.len();
        delivery_status
            .failed_records
            .retain(|entry| !state.entries.contains_key(&entry.envelope_key));
        if delivery_status.failed_records.len() != before {
            if delivery_status.failed_records.is_empty() {
                delivery_status.failed_records_omitted = 0;
            }
            let _ = persist_delivery_status(root, &delivery_status);
        }
    }
    let mut refusals = load_delivery_refusals(root, limits);
    let before = refusals.len();
    refusals.retain(|key, _| !state.entries.contains_key(key));
    if refusals.len() != before {
        let _ = persist_delivery_refusals(root, &refusals);
    }
    let order_path = root.join("order-v1.json");
    let mut order_state = load_observed_order_state(&order_path, limits.max_total_bytes)?;
    let mut reclaimed_orders = Vec::new();
    for (operation_id, order) in &order_state.orders {
        if let Some(compacted) = compacted_observed_order(&state, operation_id)? {
            if compacted != *order {
                return Err(CaptureError::Conflict(
                    "compacted action-start order differs from active observation order".into(),
                ));
            }
            reclaimed_orders.push(operation_id.clone());
        }
    }
    let changed_orders = !reclaimed_orders.is_empty();
    if changed_orders {
        for operation_id in reclaimed_orders {
            order_state.orders.remove(&operation_id);
        }
        atomic_replace(&order_path, &serde_json::to_vec(&order_state)?)?;
    }
    if changed_outbox
        || changed_acknowledged
        || changed_observations
        || changed_cursor
        || changed_orders
        || changed_occurrences
    {
        File::open(root)?.sync_all()?;
    }
    Ok(())
}

fn usage(root: &Path, _configured_max: usize) -> Result<(usize, u64)> {
    usage_with_outbox(root).map(|(records, bytes, _)| (records, bytes))
}

// Counts quota scans, so a test can check how often a batch scans the spool.
#[cfg(test)]
thread_local! {
    static USAGE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Physical usage plus the outbox entry count, an upper bound on outstanding action starts.
fn usage_with_outbox(root: &Path) -> Result<(usize, u64, usize)> {
    #[cfg(test)]
    USAGE_SCANS.with(|scans| scans.set(scans.get() + 1));
    let mut records = 0usize;
    let mut bytes = 0u64;
    let mut outbox = 0usize;
    for name in [
        "artifacts",
        "outbox",
        "acknowledged",
        "sessions",
        "associations",
        "deferred",
        "observations",
        "managed-invocations",
        "recipe-attempts",
        "recipe-fences",
        "quarantine",
    ] {
        for entry in fs::read_dir(root.join(name))? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                return Err(CaptureError::Invalid(
                    "capture spool contains a non-regular retained entry".into(),
                ));
            }
            records = records.saturating_add(1);
            bytes = bytes.saturating_add(metadata.len());
            if name == "outbox" {
                outbox = outbox.saturating_add(1);
            }
            if records > MAX_PHYSICAL_RECORDS {
                return Err(CaptureError::Limit(
                    "capture spool contains too many physical records".into(),
                ));
            }
        }
    }
    let namespace = root.join("namespace-v1.json");
    if namespace.exists() {
        let metadata = fs::symlink_metadata(namespace)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool namespace is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let compaction = root.join("compaction-v1.json");
    if compaction.exists() {
        let metadata = fs::symlink_metadata(compaction)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool compaction index is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let order = root.join("order-v1.json");
    if order.exists() {
        let metadata = fs::symlink_metadata(order)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool observed-order state is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let cursor = root.join("delivery-cursor-v1.json");
    if cursor.exists() {
        let metadata = fs::symlink_metadata(cursor)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool delivery cursor is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let delivery_status = root.join(DELIVERY_STATUS_FILE);
    if delivery_status.exists() {
        let metadata = fs::symlink_metadata(delivery_status)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool delivery status is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let delivery_refusals = root.join(DELIVERY_REFUSALS_FILE);
    if delivery_refusals.exists() {
        let metadata = fs::symlink_metadata(delivery_refusals)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool delivery refusals is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let observation_scope = root.join("observation-scope-v1.json");
    if observation_scope.exists() {
        let metadata = fs::symlink_metadata(observation_scope)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool observation scope is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    for name in [
        "spool.lock",
        "managed-capture.lock",
        "capture-spool-v4.json",
    ] {
        let path = root.join(name);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(format!(
                "capture spool fixed metadata {name} is not a regular file"
            )));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(appended_root_record) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(CaptureError::Invalid(
                "capture spool appended record is not a regular file".into(),
            ));
        }
        records = records.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    if records > MAX_PHYSICAL_RECORDS {
        return Err(CaptureError::Limit(
            "capture spool contains too many physical records".into(),
        ));
    }
    Ok((records, bytes, outbox))
}

/// The body ledger's facts, one line each: `s DIGEST` a shared-conversation retain created the
/// body file; `l DIGEST` the same bytes were retained as local content too, so the file is never
/// freed; `d DIGEST WORK` an event batch of the Work whose id hashes to WORK named the body;
/// `r DIGEST WORK` the Hub answered 204 to its upload for that Work.
#[derive(Default)]
struct BodyLedger {
    shared: BTreeSet<String>,
    local: BTreeSet<String>,
    declared: BTreeSet<(String, String)>,
    uploaded: BTreeSet<(String, String)>,
}

impl BodyLedger {
    /// A torn last line, from a writer that stopped mid-append, is not a fact and is ignored.
    fn parse(bytes: &[u8]) -> Result<Self> {
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(&bytes[..0], |end| &bytes[..end]);
        let mut ledger = Self::default();
        for line in complete.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let line = std::str::from_utf8(line)
                .map_err(|_| CaptureError::Invalid("capture body ledger is not UTF-8".into()))?;
            let parts: Vec<&str> = line.split(' ').collect();
            match parts.as_slice() {
                ["s", digest] if valid_digest(digest) => {
                    ledger.shared.insert((*digest).to_owned());
                }
                ["l", digest] if valid_digest(digest) => {
                    ledger.local.insert((*digest).to_owned());
                }
                [tag @ ("d" | "r"), digest, work] if valid_digest(digest) && valid_digest(work) => {
                    let facts = if *tag == "d" {
                        &mut ledger.declared
                    } else {
                        &mut ledger.uploaded
                    };
                    facts.insert(((*digest).to_owned(), (*work).to_owned()));
                }
                _ => {
                    return Err(CaptureError::Invalid(
                        "capture body ledger contains an invalid record".into(),
                    ));
                }
            }
        }
        Ok(ledger)
    }

    /// Created by a shared retain and never retained as local content.
    fn freeable(&self, digest: &str) -> bool {
        self.shared.contains(digest) && !self.local.contains(digest)
    }
}

fn read_body_ledger(path: &Path, max: u64) -> Result<Vec<u8>> {
    match read_bounded(path, max) {
        Ok(bytes) => Ok(bytes),
        Err(CaptureError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

/// Appends whole ledger lines under the spool lock. `existing` is the ledger as just read; a torn
/// last line is cut off first so the new lines start on a line of their own.
fn append_body_records(root: &Path, path: &Path, existing: &[u8], records: &str) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let created = !path.exists();
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !existing.ends_with(b"\n") {
        let complete = existing
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        file.set_len(complete as u64)?;
    }
    file.write_all(records.as_bytes())?;
    file.sync_all()?;
    if created {
        File::open(root)?.sync_all()?;
    }
    Ok(())
}

/// Root-level append-only records, counted under the same limits as every other record.
fn appended_root_record(name: &str) -> bool {
    name == DELIVERY_INDEX
        || name == RETENTION_EVICTION
        || name == BODY_LEDGER
        || name
            .strip_prefix("session-")
            .and_then(|rest| rest.strip_suffix(".events"))
            .is_some_and(valid_digest)
}

#[cfg(test)]
mod tests {
    use super::spool_test::ordered_start;
    use super::*;

    #[test]
    fn a_volume_renumbered_at_boot_still_opens_its_spool_and_a_replaced_one_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("spool");
        let identity = LocalSpool::open(&root).unwrap().identity();
        // What a restart that renumbers the volume leaves behind: the same inodes, recorded
        // under another device number.
        let mut renumbered = identity;
        for file in [
            &mut renumbered.root,
            &mut renumbered.spool_lock,
            &mut renumbered.managed_lock,
        ] {
            file.device ^= 1;
        }
        fs::write(
            root.join("capture-spool-v4.json"),
            serde_json::to_vec(&renumbered).unwrap(),
        )
        .unwrap();
        assert_eq!(
            inspect_spool(&root).unwrap().classification,
            SpoolClassificationV1::V4IdentityMatch
        );
        LocalSpool::open_with_limits_expected(&root, SpoolLimits::default(), identity).unwrap();
        let mut replaced = identity;
        replaced.root.inode ^= 1;
        assert!(matches!(
            LocalSpool::open_with_limits_expected(&root, SpoolLimits::default(), replaced),
            Err(CaptureError::Conflict(_))
        ));
    }

    #[test]
    fn a_snapshot_of_new_files_checks_the_quota_once_and_retained_files_not_at_all() {
        // A quota check stats every retained file, so checking once per new file made one hook's
        // source snapshot cost new files x spool files.
        let temp = tempfile::tempdir().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let scans = || USAGE_SCANS.with(std::cell::Cell::get);
        let items: Vec<Vec<u8>> = (0..500).map(|n| format!("file {n}").into_bytes()).collect();
        let items: Vec<&[u8]> = items.iter().map(Vec::as_slice).collect();
        let before = scans();
        let retained = spool
            .retain_artifacts(&items, ArtifactMediaV1::Binary, RetentionClassV1::WorkLocal)
            .unwrap();
        assert_eq!(scans() - before, 1);
        assert_eq!(retained.len(), 500);
        assert_eq!(spool.read_artifact(&retained[7]).unwrap(), b"file 7");
        // Already retained, and repeated within one batch: no quota check, one file each.
        let before = scans();
        spool
            .retain_artifacts(
                &[items[3], items[3]],
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        assert_eq!(scans(), before);
        let again = spool
            .retain_artifacts(
                &[b"new", b"new"],
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        assert_eq!(again[0], again[1]);
        assert_eq!(spool.read_artifact(&again[0]).unwrap(), b"new");
    }
    use crate::change_record::GapReasonV1;

    fn export_anchors(parent: &Path) -> Vec<PathBuf> {
        let mut anchors = fs::read_dir(parent)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".agentscm-export-anchor-")
                    .then(|| entry.path())
            })
            .collect::<Vec<_>>();
        anchors.sort();
        anchors
    }

    #[test]
    fn a_claim_that_saw_both_phases_goes_at_once_and_a_waiting_one_after_a_day() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let now = 1_782_284_400;
        let ordinary = |tool_use_id: &str, post: bool| ManagedInvocationV1 {
            observed_at: now - 60,
            post_fingerprint: post.then(|| "7".repeat(64)),
            route: Some(NativeOccurrenceRouteV1::OrdinaryEvent),
            ..completed_occurrence_marker(tool_use_id)
        };
        let done = ordinary("both-phases", true);
        let waiting = ordinary("pre-only", false);
        // A managed claim is completed by its recipe run, never by upkeep alone.
        let managed = ManagedInvocationV1 {
            observed_at: now - 60,
            ..completed_occurrence_marker("managed")
        };
        for marker in [&done, &waiting, &managed] {
            spool.retain_managed_invocation(marker).unwrap();
        }
        let kept = |marker: &ManagedInvocationV1| {
            spool
                .root
                .join("managed-invocations")
                .join(format!("{}.json", marker.marker_id))
                .exists()
        };

        assert_eq!(spool.expire_claims(now).unwrap(), 1);
        assert!(!kept(&done) && kept(&waiting) && kept(&managed));
        assert_eq!(spool.expire_claims(now + CLAIM_KEEP_SECONDS).unwrap(), 2);
        assert!(!kept(&waiting) && !kept(&managed));
    }

    fn completed_occurrence_marker(tool_use_id: &str) -> ManagedInvocationV1 {
        let observed_session_id = "observed_occurrence".to_owned();
        ManagedInvocationV1 {
            version: 4,
            marker_id: sha256(format!("{observed_session_id}\0{tool_use_id}").as_bytes()),
            operation_prefix: Some("capture:occurrence".into()),
            observed_session_id,
            canonical_session_id: "canonical_occurrence".into(),
            work_id: "wrk_occurrence".into(),
            generation: 1,
            tool_use_id: tool_use_id.into(),
            command_digest: "1".repeat(64),
            repository: "example/repository".into(),
            worktree_id: "worktree_occurrence".into(),
            base_ref: Some("main".into()),
            root_path: Some("/synthetic/repository".into()),
            root_device: 1,
            root_inode: 1,
            source: Some(SourceBindingV1::Native {
                repository: "example/repository".into(),
                revision: "2".repeat(64),
                change_id: "change_occurrence".into(),
                context_digest: "3".repeat(64),
                source_generation: 1,
            }),
            setup_digest: Some("4".repeat(64)),
            recipe_digest: Some("5".repeat(64)),
            parent_session_id: None,
            capture_mode: Some(CaptureModeV1::MetadataOnly),
            observed_at: 1,
            pre_fingerprint: Some("6".repeat(64)),
            post_fingerprint: Some("7".repeat(64)),
            route: Some(NativeOccurrenceRouteV1::Managed),
        }
    }

    fn recipe_reservation(
        work_id: &str,
        recipe_id: &str,
        root_inode: u64,
    ) -> RecipeAttemptReservationV1 {
        let root_path = "/synthetic/repository".to_owned();
        let repository = "example/repository".to_owned();
        let worktree_id = "worktree_fixture".to_owned();
        RecipeAttemptReservationV1 {
            fence_id: sha256(
                format!("{work_id}\0{root_path}\0{repository}\0{worktree_id}\0{recipe_id}")
                    .as_bytes(),
            ),
            work_id: work_id.into(),
            generation: 1,
            observed_session_id: "observed_fixture".into(),
            canonical_session_id: "canonical_fixture".into(),
            repository,
            worktree_id,
            root_path,
            root_device: 1,
            root_inode,
            base_ref: "main".into(),
            recipe_id: recipe_id.into(),
            recipe_digest: "5".repeat(64),
            setup_digest: "6".repeat(64),
            coverage: CoverageV1::Complete,
            command_digest: "7".repeat(64),
            host_id: None,
            boot_id: None,
        }
    }

    #[test]
    fn replacement_admission_counts_old_and_new_physical_bytes() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        spool.observed_order_for("operation:first").unwrap();
        let target = spool.root.join("order-v1.json");
        let replacement_bytes = fs::metadata(&target).unwrap().len().saturating_add(128);
        let (records, bytes) = usage(&spool.root, spool.limits.max_records).unwrap();
        let constrained = LocalSpool {
            root: spool.root.clone(),
            limits: SpoolLimits {
                max_records: records.saturating_add(4),
                max_total_bytes: bytes.saturating_add(replacement_bytes).saturating_sub(1),
                max_artifact_bytes: spool.limits.max_artifact_bytes,
            },
            identity: spool.identity,
            compaction_cache: Arc::default(),
            sequence_log_cache: Arc::default(),
        };

        assert!(matches!(
            constrained.reserve_replace(&target, replacement_bytes),
            Err(CaptureError::Limit(_))
        ));
    }

    #[test]
    fn released_prestart_order_is_removed_but_never_reused() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool_path = temp.path().join("spool");
        let spool = LocalSpool::open(&spool_path).unwrap();
        let released = spool.observed_order_for("operation:prestart").unwrap();
        drop(spool);
        let recovered = LocalSpool::open(&spool_path).unwrap();
        recovered
            .release_observed_order("operation:prestart", released)
            .unwrap();
        assert_eq!(
            recovered
                .retained_observed_order("operation:prestart")
                .unwrap(),
            None
        );
        assert!(recovered.observed_order_for("operation:next").unwrap() > released);
    }

    #[test]
    fn rejected_ordered_starts_never_grow_the_order_ledger() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let order_path = spool.root.join("order-v1.json");
        let original = fs::read(&order_path).unwrap();
        let (records, bytes) = usage(&spool.root, spool.limits.max_records).unwrap();
        let constrained = LocalSpool {
            root: spool.root.clone(),
            limits: SpoolLimits {
                max_records: records.saturating_add(4),
                max_total_bytes: bytes.saturating_add(128),
                max_artifact_bytes: 1,
            },
            identity: spool.identity,
            compaction_cache: Arc::default(),
            sequence_log_cache: Arc::default(),
        };

        for index in 0..8 {
            assert!(matches!(
                constrained
                    .append_action_start_ordered(ordered_start(&format!("quota:start:{index}"))),
                Err(CaptureError::Limit(_))
            ));
            assert_eq!(fs::read(&order_path).unwrap(), original);
            assert!(
                constrained
                    .action_start(&format!("quota:start:{index}"))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn visible_start_after_directory_sync_error_keeps_unique_replayable_order() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool_path = temp.path().join("spool");
        let spool = LocalSpool::open(&spool_path).unwrap();
        let first = ordered_start("sync-uncertain:first");
        let first_path = spool.root.join("outbox").join(format!(
            "{}.json",
            envelope_key_parts("start", &first.operation_id)
        ));
        FAIL_DIRECTORY_SYNC_FOR.with(|target| *target.borrow_mut() = Some(first_path));

        assert!(matches!(
            spool.append_action_start_ordered(first.clone()),
            Err(CaptureError::Io(_))
        ));
        let retained_first = spool
            .action_start(&first.operation_id)
            .unwrap()
            .expect("renamed start must remain visible");
        assert_eq!(
            spool.retained_observed_order(&first.operation_id).unwrap(),
            Some(retained_first.observed_order)
        );

        let (_, second) = spool
            .append_action_start_ordered(ordered_start("sync-uncertain:second"))
            .unwrap();
        assert!(second.observed_order > retained_first.observed_order);

        let reopened = LocalSpool::open(&spool_path).unwrap();
        let (outcome, replayed) = reopened.append_action_start_ordered(first).unwrap();
        assert_eq!(outcome, AppendOutcome::Duplicate);
        assert_eq!(replayed.observed_order, retained_first.observed_order);
        assert_eq!(
            reopened
                .retained_observed_order("sync-uncertain:second")
                .unwrap(),
            Some(second.observed_order)
        );
    }

    #[test]
    fn permanent_recipe_lock_is_bounded_per_checkout_not_work_or_inode() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let first = recipe_reservation("wrk_first", "recipe_first", 10);
        let second = recipe_reservation("wrk_second", "recipe_second", 20);
        let guard = spool.try_recipe_fence(&first).unwrap().unwrap();
        assert!(spool.try_recipe_fence(&second).unwrap().is_none());
        drop(guard);
        drop(spool.try_recipe_fence(&second).unwrap().unwrap());
        assert_eq!(
            fs::read_dir(spool.root.join("recipe-fences"))
                .unwrap()
                .count(),
            2
        );
    }

    #[test]
    fn compacted_occurrence_sync_crash_recovers_only_an_exact_claim_remnant() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool_path = temp.path().join("spool");
        let spool = LocalSpool::open(&spool_path).unwrap();
        let marker = completed_occurrence_marker("sync-crash-exact");
        let marker_path = spool
            .root
            .join("managed-invocations")
            .join(format!("{}.json", marker.marker_id));
        spool.retain_managed_invocation(&marker).unwrap();
        FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT.with(|fail| fail.set(true));
        assert!(matches!(
            spool.remove_managed_invocation(&marker.marker_id),
            Err(CaptureError::Io(_))
        ));
        FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT.with(|fail| fail.set(false));
        assert!(marker_path.is_file());
        drop(spool);

        let reopened = LocalSpool::open(&spool_path).unwrap();
        assert!(!marker_path.exists());
        assert_eq!(
            reopened
                .occurrence_receipt(&marker.observed_session_id, &marker.tool_use_id)
                .unwrap(),
            Some(occurrence_receipt_from_marker(&marker).unwrap())
        );
    }

    #[test]
    fn compacted_occurrence_sync_crash_refuses_a_mismatched_claim_remnant() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool_path = temp.path().join("spool");
        let spool = LocalSpool::open(&spool_path).unwrap();
        let marker = completed_occurrence_marker("sync-crash-mismatch");
        let marker_path = spool
            .root
            .join("managed-invocations")
            .join(format!("{}.json", marker.marker_id));
        spool.retain_managed_invocation(&marker).unwrap();
        FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT.with(|fail| fail.set(true));
        assert!(spool.remove_managed_invocation(&marker.marker_id).is_err());
        FAIL_OCCURRENCE_UNLINK_AFTER_RECEIPT.with(|fail| fail.set(false));
        let mut changed = marker.clone();
        changed.work_id = "wrk_changed".into();
        atomic_replace(&marker_path, &serde_json::to_vec(&changed).unwrap()).unwrap();
        drop(spool);

        assert!(matches!(
            LocalSpool::open(&spool_path),
            Err(CaptureError::Conflict(message))
                if message.contains("differs from its live claim remnant")
        ));
        assert!(marker_path.is_file());
    }

    #[test]
    fn export_refuses_a_destination_created_after_preflight_without_touching_it() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"owned export source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_BEFORE_INSTALL_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));
        barrier.wait();
        fs::create_dir(&destination).unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(destination.join("foreign.txt"), b"foreign bytes").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_BEFORE_INSTALL_BARRIER.lock().unwrap() = None;

        assert!(result.is_err());
        assert_eq!(
            fs::read(destination.join("foreign.txt")).unwrap(),
            b"foreign bytes"
        );
        assert_eq!(fs::metadata(&destination).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"owned export source"
        );
    }

    #[test]
    fn export_uses_its_retained_destination_after_parent_replacement() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"descriptor-bound export source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let moved = temp.path().join("owned-archive-moved");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));
        barrier.wait();
        fs::rename(&destination, &moved).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(destination.join("foreign.txt"), b"replacement bytes").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("destination identity changed")
        ));
        assert_eq!(
            fs::read(destination.join("foreign.txt")).unwrap(),
            b"replacement bytes"
        );
        assert_eq!(fs::metadata(&destination).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        assert!(moved.join("capture-export-manifest-v1.json").is_file());
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"descriptor-bound export source"
        );
    }

    #[test]
    fn export_rejects_a_replaced_anchor_before_open_without_adopting_it() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"anchor acquisition source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        let anchor = anchors[0].clone();
        let moved_anchor = temp.path().join("original-anchor-moved");
        fs::rename(&anchor, &moved_anchor).unwrap();
        fs::create_dir(&anchor).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(anchor.join("foreign.txt"), b"foreign anchor bytes").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("private-mode validation failed")
                    && message.contains("privacy and contents are unverified")
        ));
        assert!(!destination.exists());
        assert_eq!(
            fs::read(anchor.join("foreign.txt")).unwrap(),
            b"foreign anchor bytes"
        );
        assert_eq!(fs::metadata(&anchor).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&anchor).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&moved_anchor).unwrap().count(), 0);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"anchor acquisition source"
        );
    }

    #[test]
    fn export_rejects_unexpected_anchor_content_after_acl_clear() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"unexpected anchor content source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        let unexpected = anchors[0].join("foreign-entry");
        fs::write(&unexpected, b"untrusted retained bytes").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("unexpected entry retained untouched")
                    && message.contains("contents are unverified")
        ));
        assert!(!destination.exists());
        assert_eq!(fs::read(unexpected).unwrap(), b"untrusted retained bytes");
        assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 1);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"unexpected anchor content source"
        );
    }

    #[test]
    fn export_readdir_errors_never_admit_an_unscanned_anchor() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        for fail_after_entries in [0, 1] {
            let temp = tempfile::TempDir::new().unwrap();
            let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
            let artifact = spool
                .retain_artifact(
                    b"directory scan failure source",
                    ArtifactMediaV1::Binary,
                    RetentionClassV1::WorkLocal,
                )
                .unwrap();
            let destination = temp.path().join("archive");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() =
                Some((destination.clone(), barrier.clone()));
            let source = spool.root.clone();
            let export_destination = destination.clone();
            let exporter =
                std::thread::spawn(move || export_spool_archive(source, export_destination));

            barrier.wait();
            let anchors = export_anchors(temp.path());
            assert_eq!(anchors.len(), 1);
            let first = anchors[0].join("foreign-first");
            let second = anchors[0].join("foreign-second");
            fs::write(&first, b"first foreign bytes").unwrap();
            fs::write(&second, b"second foreign bytes").unwrap();
            let opened_anchor = open_private_directory(&anchors[0]).unwrap();
            *FAIL_EXPORT_READDIR_FOR.lock().unwrap() =
                Some((file_identity(&opened_anchor).unwrap(), fail_after_entries));
            barrier.wait();
            let result = exporter.join().unwrap();
            *FAIL_EXPORT_READDIR_FOR.lock().unwrap() = None;
            *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() = None;

            assert!(matches!(
                result,
                Err(CaptureError::Conflict(message))
                    if message.contains("anchor emptiness scan failed")
                        && message.contains("contents are unverified")
            ));
            assert!(!destination.exists());
            assert!(!anchors[0].join("owned-output").exists());
            assert_eq!(fs::read(&first).unwrap(), b"first foreign bytes");
            assert_eq!(fs::read(&second).unwrap(), b"second foreign bytes");
            assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 2);
            assert_eq!(
                spool.read_artifact(&artifact).unwrap(),
                b"directory scan failure source"
            );
        }
    }

    #[test]
    fn export_install_source_stays_bound_when_the_anchor_name_is_replaced() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"retained anchor descriptor source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_CHILD_OPEN_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        let anchor = anchors[0].clone();
        let moved_anchor = temp.path().join("opened-anchor-moved");
        fs::rename(&anchor, &moved_anchor).unwrap();
        fs::create_dir(&anchor).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(anchor.join("owned-output")).unwrap();
        fs::write(
            anchor.join("owned-output").join("foreign.txt"),
            b"foreign source-name bytes",
        )
        .unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_CHILD_OPEN_BARRIER.lock().unwrap() = None;

        assert!(result.is_ok());
        assert!(
            destination
                .join("capture-export-manifest-v1.json")
                .is_file()
        );
        assert_eq!(
            fs::read(anchor.join("owned-output").join("foreign.txt")).unwrap(),
            b"foreign source-name bytes"
        );
        assert_eq!(fs::metadata(&anchor).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&moved_anchor).unwrap().count(), 0);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"retained anchor descriptor source"
        );
    }

    #[test]
    fn export_rename_failure_reports_the_retained_owned_child_tree() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"rename failure source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_CHILD_OPEN_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        fs::create_dir(&destination).unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(destination.join("foreign.txt"), b"foreign destination").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_CHILD_OPEN_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("destination installation failed")
                    && message.contains("owned child tree owned-output")
                    && message.contains("export anchor")
        ));
        assert_eq!(
            fs::read(destination.join("foreign.txt")).unwrap(),
            b"foreign destination"
        );
        assert_eq!(fs::metadata(&destination).unwrap().mode() & 0o777, 0o755);
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        assert!(anchors[0].join("owned-output").is_dir());
        assert_eq!(
            fs::read_dir(anchors[0].join("owned-output"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"rename failure source"
        );
    }

    #[test]
    fn export_copy_failure_reports_destination_and_anchor_provenance() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"copy failure original",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let retained = spool.root.join("artifacts").join(&artifact.digest);
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        fs::write(&retained, b"copy failure changed!").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("copy or manifest creation failed")
                    && message.contains("owned export destination")
                    && message.contains("export anchor")
        ));
        assert!(destination.is_dir());
        assert!(!destination.join("capture-export-manifest-v1.json").exists());
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 0);
        assert_eq!(fs::read(retained).unwrap(), b"copy failure changed!");
    }

    #[test]
    fn export_copy_failure_reports_removed_anchor_as_location_unknown() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"removed anchor original",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let retained = spool.root.join("artifacts").join(&artifact.digest);
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        fs::remove_dir(&anchors[0]).unwrap();
        fs::write(&retained, b"removed anchor changed!").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_INSTALL_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("copy or manifest creation failed")
                    && message.contains("export anchor")
                    && message.contains("not currently observed at expected name")
                    && message.contains("current location and existence are unknown")
                    && message.contains("may have been moved or removed")
        ));
        assert!(!anchors[0].exists());
        assert!(destination.is_dir());
        assert!(!destination.join("capture-export-manifest-v1.json").exists());
        assert_eq!(fs::read(retained).unwrap(), b"removed anchor changed!");
    }

    #[test]
    fn export_destination_removed_before_reopen_is_reported_as_location_unknown() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"destination reopen source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_BEFORE_DESTINATION_REOPEN_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
        fs::remove_dir(&destination).unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_BEFORE_DESTINATION_REOPEN_BARRIER.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("destination reopen failed")
                    && message.contains("owned export destination")
                    && message.contains("not currently observed at expected name")
                    && message.contains("current location and existence are unknown")
                    && message.contains("may have been moved or removed")
        ));
        assert!(!destination.exists());
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 0);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"destination reopen source"
        );
    }

    #[test]
    fn export_sync_failures_report_the_exact_retained_phase() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        for stage in [
            "destination parent after anchor creation",
            "export anchor after output creation",
            "export anchor after destination installation",
            "destination parent after destination installation",
        ] {
            let temp = tempfile::TempDir::new().unwrap();
            let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
            let artifact = spool
                .retain_artifact(
                    b"sync failure source",
                    ArtifactMediaV1::Binary,
                    RetentionClassV1::WorkLocal,
                )
                .unwrap();
            let destination = temp.path().join("archive");
            *FAIL_EXPORT_SYNC_FOR.lock().unwrap() = Some((destination.clone(), stage));
            let result = export_spool_archive(&spool.root, &destination);
            *FAIL_EXPORT_SYNC_FOR.lock().unwrap() = None;

            let message = match result {
                Err(CaptureError::Conflict(message)) => message,
                other => panic!("expected retained-output conflict, got {other:?}"),
            };
            let anchors = export_anchors(temp.path());
            assert_eq!(anchors.len(), 1);
            match stage {
                "destination parent after anchor creation" => {
                    assert!(
                        message.contains("identity/location, privacy, and contents are uncertain")
                    );
                    assert!(!destination.exists());
                    assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 0);
                }
                "export anchor after output creation" => {
                    assert!(message.contains("owned child tree owned-output"));
                    assert!(!destination.exists());
                    let child = anchors[0].join("owned-output");
                    assert!(child.is_dir());
                    assert_eq!(fs::read_dir(child).unwrap().count(), 0);
                }
                "export anchor after destination installation"
                | "destination parent after destination installation" => {
                    assert!(message.contains("owned export destination"));
                    assert!(message.contains("export anchor"));
                    assert!(destination.is_dir());
                    assert!(!destination.join("capture-export-manifest-v1.json").exists());
                    assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
                    assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 0);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                spool.read_artifact(&artifact).unwrap(),
                b"sync failure source"
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    #[test]
    fn export_clears_an_inherited_macos_acl_before_creating_archive_content() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"acl inheritance source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination_parent = temp.path().join("export-parent");
        fs::create_dir(&destination_parent).unwrap();
        fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .arg("+a")
            .arg(
                "everyone allow read,write,execute,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit",
            )
            .arg(&destination_parent)
            .status()
            .unwrap();
        assert!(status.success());
        let parent = open_private_directory(&destination_parent).unwrap();
        assert!(verify_export_acl_empty(&parent).is_err());

        let destination = destination_parent.join("archive");
        export_spool_archive(&spool.root, &destination).unwrap();
        let anchors = export_anchors(&destination_parent);
        assert_eq!(anchors.len(), 1);
        let artifacts = destination.join("artifacts");
        let exported_artifact = fs::read_dir(&artifacts)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        for directory in [&anchors[0], &destination, &artifacts] {
            assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o700);
            let opened = open_private_directory(directory).unwrap();
            verify_export_acl_empty(&opened).unwrap();
        }
        assert_eq!(
            fs::metadata(&exported_artifact).unwrap().mode() & 0o777,
            0o600
        );
        let opened_artifact = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&exported_artifact)
            .unwrap();
        verify_export_acl_empty(&opened_artifact).unwrap();
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"acl inheritance source"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn export_first_parent_sync_failure_reports_raced_acl_anchor_as_uncertain() {
        let _serial = EXPORT_TEST_SERIAL.lock().unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"first sync ACL source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination_parent = temp.path().join("export-parent");
        fs::create_dir(&destination_parent).unwrap();
        fs::set_permissions(&destination_parent, fs::Permissions::from_mode(0o700)).unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .arg("+a")
            .arg(
                "everyone allow read,write,execute,add_file,add_subdirectory,delete_child,file_inherit,directory_inherit",
            )
            .arg(&destination_parent)
            .status()
            .unwrap();
        assert!(status.success());
        let destination = destination_parent.join("archive");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() =
            Some((destination.clone(), barrier.clone()));
        *FAIL_EXPORT_SYNC_FOR.lock().unwrap() = Some((
            destination.clone(),
            "destination parent after anchor creation",
        ));
        let source = spool.root.clone();
        let export_destination = destination.clone();
        let exporter = std::thread::spawn(move || export_spool_archive(source, export_destination));

        barrier.wait();
        let anchors = export_anchors(&destination_parent);
        assert_eq!(anchors.len(), 1);
        let anchor = anchors[0].clone();
        let moved_anchor = destination_parent.join("original-anchor-moved");
        fs::rename(&anchor, &moved_anchor).unwrap();
        fs::create_dir(&anchor).unwrap();
        fs::set_permissions(&anchor, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(anchor.join("foreign.txt"), b"foreign ACL race bytes").unwrap();
        barrier.wait();
        let result = exporter.join().unwrap();
        *EXPORT_AFTER_ANCHOR_CREATE_BARRIER.lock().unwrap() = None;
        *FAIL_EXPORT_SYNC_FOR.lock().unwrap() = None;

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("anchor parent sync failed")
                    && message.contains("current identity/location, privacy, and contents are uncertain")
        ));
        assert!(!destination.exists());
        assert_eq!(
            fs::read(anchor.join("foreign.txt")).unwrap(),
            b"foreign ACL race bytes"
        );
        assert_eq!(fs::metadata(&anchor).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&moved_anchor).unwrap().count(), 0);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"first sync ACL source"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    #[test]
    fn export_acl_failure_stops_before_child_and_reports_unverified_anchor() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let artifact = spool
            .retain_artifact(
                b"acl failure source",
                ArtifactMediaV1::Binary,
                RetentionClassV1::WorkLocal,
            )
            .unwrap();
        let destination = temp.path().join("archive");
        FAIL_EXPORT_ACL_CLEAR.with(|failure| failure.set(true));
        let result = export_spool_archive(&spool.root, &destination);
        FAIL_EXPORT_ACL_CLEAR.with(|failure| failure.set(false));

        assert!(matches!(
            result,
            Err(CaptureError::Conflict(message))
                if message.contains("ACL clear failure")
                    && message.contains("opened export anchor")
                    && message.contains("privacy and contents are unverified")
        ));
        assert!(!destination.exists());
        let anchors = export_anchors(temp.path());
        assert_eq!(anchors.len(), 1);
        assert_eq!(fs::read_dir(&anchors[0]).unwrap().count(), 0);
        assert_eq!(
            spool.read_artifact(&artifact).unwrap(),
            b"acl failure source"
        );
    }

    #[test]
    fn legacy_evidence_arriving_before_first_mutation_prevents_v4_commit() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("spool");
        private_directory(&root).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        *INIT_BEFORE_MUTATION_BARRIER.lock().unwrap() = Some((root.clone(), barrier.clone()));
        // The fault seam belongs only to this root. Other concurrently executing spool tests and
        // real openers must never become accidental barrier participants.
        LocalSpool::open(temp.path().join("unrelated-spool")).unwrap();
        let open_root = root.clone();
        let opener = std::thread::spawn(move || LocalSpool::open(open_root));
        barrier.wait();
        let legacy = root.join("legacy-observation.json");
        fs::write(&legacy, b"retained legacy bytes").unwrap();
        barrier.wait();
        let result = opener.join().unwrap();
        *INIT_BEFORE_MUTATION_BARRIER.lock().unwrap() = None;
        assert!(matches!(result, Err(CaptureError::Conflict(_))));
        assert_eq!(fs::read(legacy).unwrap(), b"retained legacy bytes");
        assert!(!root.join("capture-spool-v4.json").exists());
        assert!(!root.join("spool.lock").exists());
        assert!(!root.join("managed-capture.lock").exists());
    }

    fn gap_envelope(
        operation_id: &str,
        observed_at: i64,
        reason: GapReasonV1,
    ) -> CaptureEnvelopeV1 {
        use crate::change_record::{
            AgentHarnessV1, CaptureBatchV1, CapturedEventKindV1, CapturedEventV1, GapFactV1,
            SessionIdentityV1,
        };
        CaptureEnvelopeV1::EventBatch(CaptureBatchV1 {
            schema_version: crate::change_record::SCHEMA_VERSION_V1,
            operation_id: operation_id.into(),
            work_id: "wrk_receipt".into(),
            generation: 1,
            session: SessionIdentityV1 {
                harness: AgentHarnessV1::ClaudeCode,
                adapter_version: "test".into(),
                session_id: "session_receipt".into(),
                parent_session_id: None,
                capture_mode: CaptureModeV1::MetadataOnly,
            },
            events: vec![CapturedEventV1 {
                event_id: "gap:receipt".into(),
                sequence: 1,
                observed_at,
                kind: CapturedEventKindV1::Gap,
                tool: None,
                artifact: None,
                setup: None,
                gap: Some(GapFactV1 {
                    first_missing: 1,
                    last_missing: 1,
                    reason,
                }),
                boundary: None,
                subagent: None,
            }],
        })
    }

    #[test]
    fn receipt_timed_priority_redelivery_in_outbox_ignores_only_observation_time() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let operation = format!("cap:{}", "a".repeat(64));
        let original = gap_envelope(&operation, 100, GapReasonV1::AdapterStartedLate);
        assert_eq!(
            spool.append_priority_at_receipt(&original).unwrap(),
            AppendOutcome::Stored
        );
        let later = gap_envelope(&operation, 200, GapReasonV1::AdapterStartedLate);
        assert_eq!(
            spool.append_priority_at_receipt(&later).unwrap(),
            AppendOutcome::Duplicate
        );
        let different = gap_envelope(&operation, 200, GapReasonV1::CaptureInterrupted);
        assert!(matches!(
            spool.append_priority_at_receipt(&different),
            Err(CaptureError::Conflict(_))
        ));
    }

    #[test]
    fn receipt_timed_redelivery_after_compaction_compares_retained_envelopes() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let digest_only = format!("cap:{}", "b".repeat(64));
        let replayable = format!("provider:history:{}:gap", "c".repeat(64));
        for operation in [&digest_only, &replayable] {
            let original = gap_envelope(operation, 100, GapReasonV1::AdapterStartedLate);
            spool.append_priority_at_receipt(&original).unwrap();
            spool.acknowledge(&original).unwrap();
        }
        spool.compact_acknowledged(10).unwrap();

        // Digest-only history keeps no bytes, so the operation id alone decides.
        let later = gap_envelope(&digest_only, 200, GapReasonV1::CaptureInterrupted);
        assert_eq!(
            spool.append_priority_at_receipt(&later).unwrap(),
            AppendOutcome::Duplicate
        );
        // Replayable history keeps the envelope, so only the observation time may differ.
        let later = gap_envelope(&replayable, 200, GapReasonV1::AdapterStartedLate);
        assert_eq!(
            spool.append_priority_at_receipt(&later).unwrap(),
            AppendOutcome::Duplicate
        );
        let different = gap_envelope(&replayable, 200, GapReasonV1::CaptureInterrupted);
        assert!(matches!(
            spool.append_priority_at_receipt(&different),
            Err(CaptureError::Conflict(_))
        ));
        // An untimed append still requires exact bytes.
        let retimed = gap_envelope(&replayable, 200, GapReasonV1::AdapterStartedLate);
        assert!(matches!(
            spool.append_priority(&retimed),
            Err(CaptureError::Conflict(_))
        ));
    }

    #[test]
    fn delivery_index_keeps_causal_order_reads_only_page_envelopes_and_rebuilds() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let gap = |index: u8| {
            let operation = format!("cap:{index:064}");
            gap_envelope(&operation, 100, GapReasonV1::AdapterStartedLate)
        };
        for index in [3, 1, 2] {
            spool.append(&gap(index)).unwrap();
        }
        let (_, start) = spool
            .append_action_start_ordered(ordered_start("operation:late"))
            .unwrap();
        // Action starts precede event batches even when admitted later.
        let causal = vec![
            CaptureEnvelopeV1::ActionStart(start),
            gap(1),
            gap(2),
            gap(3),
        ];
        assert_eq!(spool.delivery_page(10, 0).unwrap(), causal);
        let index = spool.root.join(DELIVERY_INDEX);
        let lines = || {
            let mut lines: Vec<Vec<u8>> = fs::read(&index)
                .unwrap()
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(<[u8]>::to_vec)
                .collect();
            lines.sort();
            lines
        };
        let complete = lines();
        assert_eq!(complete.len(), 4);

        // Acknowledged envelopes are skipped by their exact marker; only page envelopes are read.
        for envelope in &causal[..3] {
            spool.acknowledge(envelope).unwrap();
        }
        let reads = || OUTBOX_ENVELOPE_READS.with(std::cell::Cell::get);
        let before = reads();
        assert_eq!(spool.delivery_page(10, 0).unwrap(), vec![gap(3)]);
        assert_eq!(reads() - before, 1);

        // Missing, torn and disagreeing indexes are rebuilt from the outbox.
        let installed = fs::read(&index).unwrap();
        let first_digest = serde_json::from_slice::<DeliveryIndexEntryV1>(&complete[0])
            .unwrap()
            .digest;
        let wrong_digests = String::from_utf8(installed.clone())
            .unwrap()
            .replace(&first_digest, &"0".repeat(64));
        for damaged in [
            None,
            Some(installed[..installed.len() - 5].to_vec()),
            Some(wrong_digests.into_bytes()),
        ] {
            match damaged {
                None => fs::remove_file(&index).unwrap(),
                Some(bytes) => fs::write(&index, bytes).unwrap(),
            }
            assert_eq!(spool.delivery_page(10, 0).unwrap(), vec![gap(3)]);
            assert_eq!(lines(), complete);
        }

        // A newly admitted envelope is indexed once; compacted ones leave the index.
        spool.append(&gap(4)).unwrap();
        assert_eq!(spool.delivery_page(10, 0).unwrap(), vec![gap(3), gap(4)]);
        assert_eq!(lines().len(), 5);
        assert_eq!(spool.compact_acknowledged(10).unwrap().envelopes, 2);
        assert_eq!(spool.delivery_page(10, 0).unwrap(), vec![gap(3), gap(4)]);
        assert_eq!(lines().len(), 3);

        // A marker that differs from the retained envelope still stops delivery after a rebuild.
        let marker = spool
            .root
            .join("acknowledged")
            .join(envelope_key(&causal[0]));
        fs::write(&marker, "0".repeat(64)).unwrap();
        assert!(matches!(
            spool.delivery_page(10, 0),
            Err(CaptureError::Conflict(_))
        ));
    }

    #[test]
    fn session_sequences_append_without_rewriting_and_keep_reading_whole_maps() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let session = "session_legacy";
        // Whole-map state exactly as earlier releases wrote it.
        let header = spool.session_state_path(session);
        fs::write(
            &header,
            br#"{"next":3,"events":{"evt:a":1,"evt:b":2},"uncertain_occurrences":0,"start_observed":true,"provider_history":null}"#,
        )
        .unwrap();
        fs::set_permissions(&header, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(spool.sequence_for(session, "evt:b").unwrap(), 2);
        assert_eq!(spool.sequence_for(session, "evt:c").unwrap(), 3);
        let fenced = fs::read(&header).unwrap();
        let fenced_text = String::from_utf8_lossy(&fenced);
        assert!(fenced_text.contains("\"event_log\":true"));
        assert!(fenced_text.contains("\"evt:a\":1") && fenced_text.contains("\"next\":3"));
        for index in 0..20 {
            let event = format!("evt:n{index}");
            assert_eq!(spool.sequence_for(session, &event).unwrap(), 4 + index);
        }
        assert_eq!(
            fs::read(&header).unwrap(),
            fenced,
            "allocation rewrote state"
        );
        let log = spool.session_log_path(session);
        assert_eq!(fs::metadata(&log).unwrap().len(), 21 * 86);
        assert_eq!(spool.sequence_for(session, "evt:a").unwrap(), 1);
        assert_eq!(spool.sequence_for(session, "evt:c").unwrap(), 3);

        // A torn record from a crashed append is dropped; logged allocations stay replay-stable.
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"0123")
            .unwrap();
        let reopened = LocalSpool::open(temp.path().join("spool")).unwrap();
        assert_eq!(reopened.sequence_for(session, "evt:n19").unwrap(), 23);
        let uncertain = reopened
            .uncertain_event_id(session, &"f".repeat(64))
            .unwrap();
        assert_eq!(reopened.sequence_for(session, &uncertain).unwrap(), 24);
        assert_eq!(fs::metadata(&log).unwrap().len(), 22 * 86);

        let (records, bytes) = usage(&spool.root, 0).unwrap();
        let moved = temp.path().join("moved-log");
        fs::rename(&log, &moved).unwrap();
        let (without_records, without_bytes) = usage(&spool.root, 0).unwrap();
        assert_eq!(
            (records - without_records, bytes - without_bytes),
            (1, 22 * 86)
        );
    }

    #[test]
    fn session_sequence_log_parse_is_reused_until_another_writer_changes_the_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let first = LocalSpool::open(temp.path().join("spool")).unwrap();
        let second = LocalSpool::open(temp.path().join("spool")).unwrap();
        let session = "session_cached";
        let parses = || SEQUENCE_LOG_PARSES.with(std::cell::Cell::get);
        assert_eq!(first.sequence_for(session, "evt:a").unwrap(), 1);
        let before = parses();
        for index in 0..5 {
            let event = format!("evt:n{index}");
            assert_eq!(first.sequence_for(session, &event).unwrap(), 2 + index);
            if index == 0 {
                // The first allocation after creating the log parses it once.
                assert_eq!(parses(), before + 1);
            }
        }
        assert_eq!(first.sequence_for(session, "evt:a").unwrap(), 1);
        assert_eq!(parses(), before + 1, "own appends reuse the parsed log");

        // Another handle's append changes the stamp, so the first handle reparses and never
        // reissues a sequence.
        assert_eq!(second.sequence_for(session, "evt:other").unwrap(), 7);
        assert_eq!(first.sequence_for(session, "evt:next").unwrap(), 8);
        assert_eq!(first.sequence_for(session, "evt:other").unwrap(), 7);

        // A torn tail written behind a warm cache is still dropped before the next append.
        let log = first.session_log_path(session);
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"0123")
            .unwrap();
        assert_eq!(first.sequence_for(session, "evt:after-torn").unwrap(), 9);
        assert_eq!(fs::metadata(&log).unwrap().len(), 9 * 86);

        // A complete invalid record is refused exactly as an uncached load refuses it.
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(&[b'x'; 86])
            .unwrap();
        assert!(matches!(
            first.sequence_for(session, "evt:refused"),
            Err(CaptureError::Invalid(_))
        ));
    }

    #[test]
    fn compaction_index_is_verified_once_per_installed_file_and_again_after_any_edit() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let replayable = format!("provider:history:{}:gap", "c".repeat(64));
        let original = gap_envelope(&replayable, 100, GapReasonV1::AdapterStartedLate);
        spool.append_priority_at_receipt(&original).unwrap();
        spool.acknowledge(&original).unwrap();
        assert_eq!(spool.compact_acknowledged(10).unwrap().envelopes, 1);
        let fresh = |index: u8| {
            let operation = format!("cap:{index:064}");
            gap_envelope(&operation, 100, GapReasonV1::AdapterStartedLate)
        };
        let verifications = || COMPACTION_VERIFICATIONS.with(std::cell::Cell::get);

        assert_eq!(
            spool.append_priority(&fresh(1)).unwrap(),
            AppendOutcome::Stored
        );
        let verified = verifications();
        for index in 2..5 {
            assert_eq!(
                spool.append_priority(&fresh(index)).unwrap(),
                AppendOutcome::Stored
            );
        }
        assert_eq!(verifications(), verified, "unchanged index was re-verified");

        // A same-length in-place edit keeps the inode and digest but changes the retained receipt.
        let path = spool.root.join("compaction-v1.json");
        let installed = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        let tampered = installed.replace("\"observed_at\":100", "\"observed_at\":101");
        assert_ne!(tampered, installed);
        fs::write(&path, tampered).unwrap();
        assert!(matches!(
            spool.append_priority(&fresh(5)),
            Err(CaptureError::Invalid(_))
        ));
        assert_eq!(verifications(), verified + 1);
    }

    #[test]
    fn replaced_fixed_lock_inodes_never_split_live_callers() {
        let temp = tempfile::TempDir::new().unwrap();
        let spool = LocalSpool::open(temp.path().join("spool")).unwrap();
        let spool_guard = spool.lock().unwrap();
        fs::rename(
            spool.root.join("spool.lock"),
            spool.root.join("displaced-spool.lock"),
        )
        .unwrap();
        create_private_lock_file(&spool.root.join("spool.lock")).unwrap();
        assert!(matches!(spool.lock(), Err(CaptureError::Conflict(_))));
        drop(spool_guard);

        let managed_root = temp.path().join("managed-spool");
        let managed = LocalSpool::open(&managed_root).unwrap();
        let managed_guard = managed.lock_managed_capture().unwrap();
        fs::rename(
            managed.root.join("managed-capture.lock"),
            managed.root.join("displaced-managed.lock"),
        )
        .unwrap();
        create_private_lock_file(&managed.root.join("managed-capture.lock")).unwrap();
        assert!(matches!(
            managed.lock_managed_capture(),
            Err(CaptureError::Conflict(_))
        ));
        drop(managed_guard);
    }
}

#[cfg(test)]
#[path = "spool_test.rs"]
mod spool_test;
