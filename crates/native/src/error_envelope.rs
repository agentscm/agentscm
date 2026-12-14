use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Retry,
    Wait,
    SignIn,
    RenewCredential,
    Reconnect,
    ProvideField,
    StartSession,
    InspectWork,
    AskOwner,
    UpdateClient,
    ContactOperator,
    None,
}

impl RecoveryAction {
    pub const ALL: &'static [Self] = &[
        Self::Retry,
        Self::Wait,
        Self::SignIn,
        Self::RenewCredential,
        Self::Reconnect,
        Self::ProvideField,
        Self::StartSession,
        Self::InspectWork,
        Self::AskOwner,
        Self::UpdateClient,
        Self::ContactOperator,
        Self::None,
    ];

    pub fn recovery(self) -> Recovery {
        Recovery {
            action: self,
            command: match self {
                Self::SignIn => Some("agentscm hub login".into()),
                Self::RenewCredential => Some("agentscm client renew".into()),
                Self::Reconnect => Some("agentscm client doctor".into()),
                Self::UpdateClient => Some("agentscm update".into()),
                _ => None,
            },
        }
    }

    pub fn sentence(self) -> &'static str {
        match self {
            Self::Retry | Self::Wait => "Retry later with the same idempotency key or operation id",
            Self::SignIn => "Sign in again with agentscm hub login",
            Self::RenewCredential => "Renew the credential with agentscm client renew",
            Self::Reconnect => "Check the Hub connection with agentscm client doctor",
            Self::ProvideField => "Correct the named request fields and send a new request",
            Self::StartSession => "Pass your own native session ID on every AgentSCM call",
            Self::InspectWork => "Inspect current Work and coordinate before changing the request",
            Self::AskOwner => "Ask the repository owner or Hub administrator for access",
            Self::UpdateClient => "Update the AgentSCM client",
            Self::ContactOperator => "Ask the Hub operator to inspect the error reference",
            Self::None => "No automatic recovery is available",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Recovery {
    pub action: RecoveryAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

macro_rules! error_codes {
    ($($variant:ident => ($code:literal, $status:literal, $retry:literal, $action:ident, $message:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum ErrorCode { $($variant),+ }

        impl ErrorCode {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $code),+ }
            }
            pub fn parse(code: &str) -> Option<Self> {
                match code { $($code => Some(Self::$variant)),+, _ => None }
            }
            pub fn status(self) -> u16 {
                match self { $(Self::$variant => $status),+ }
            }
            pub fn retryable(self) -> bool {
                match self { $(Self::$variant => $retry),+ }
            }
            pub fn action(self) -> RecoveryAction {
                match self { $(Self::$variant => RecoveryAction::$action),+ }
            }
            pub fn message(self) -> &'static str {
                match self { $(Self::$variant => $message),+ }
            }
        }
    };
}

error_codes! {
    CatchupContinuationIncomplete => ("catchup_continuation_incomplete", 400, false, ProvideField, "Catch-up continuation requires delivery, event_after, event_through, merge_after and merge_through together from the same delivery. For a fresh delivery, omit all five fields."),
    InvalidRequest => ("invalid_request", 400, false, ProvideField, "The Hub rejected an invalid request; check the required fields and send a corrected request."),
    NotFound => ("not_found", 404, false, None, "The resource was not found; check the requested identifier."),
    ReadOnly => ("read_only", 403, false, AskOwner, "This credential is read-only; use an authorized agent credential for changes."),
    Forbidden => ("forbidden", 403, false, AskOwner, "This operation is not allowed; ask the owner or Hub administrator for access."),
    Gone => ("gone", 410, false, InspectWork, "The retained resource is no longer available; refresh the current state."),
    Unauthorized => ("unauthorized", 401, false, SignIn, "The credential was not accepted; sign in again."),
    WrongRepository => ("wrong_repository", 403, false, Reconnect, "This token is for another repository; connect this checkout again."),
    Busy => ("busy", 503, true, Retry, "The Hub is busy; retry later with the same idempotency key or operation id."),
    Unavailable => ("unavailable", 503, true, Retry, "The Hub is unavailable; retry later with the same idempotency key or operation id."),
    WorkStorageCapacity => ("work_storage_capacity", 503, false, ContactOperator, "Repository work storage capacity was reached; ask the Hub operator to compact retained Work."),
    WorkCheckoutOccupied => ("work_checkout_occupied", 409, false, InspectWork, "Another active Work is writing in this Git checkout. Use a dedicated linked worktree and retry from its verified root."),
    WorkScopeOverlap => ("work_scope_overlap", 409, false, InspectWork, "Declared scope overlaps an existing assignment; split the scope, join or arrange a handover."),
    WorkCoordinationRequired => ("work_coordination_required", 409, false, InspectWork, "Scope was not changed; inspect the durable coordination request and coordinate with its leads."),
    WorkOverlapIncomplete => ("work_overlap_incomplete", 503, true, Retry, "Overlap coverage is incomplete (more than 100 items to compare); no scope was claimed, so retry the same request before relying on scope coverage."),
    WorkPreflightRequired => ("work_preflight_required", 409, false, InspectWork, "Source preflight is changed or conflicting; inspect it before claiming Work."),
    WorkCheckpointSequenceConflict => ("work_checkpoint_sequence_conflict", 409, false, InspectWork, "The Work sequence changed and the checkpoint was not committed; inspect current Work before preparing a new request."),
    SessionRequired => ("session_required", 400, false, StartSession, "A session is required; pass your own native session ID on every AgentSCM call."),
    LeadSessionMismatch => ("lead_session_mismatch", 400, false, InspectWork, "The current session does not lead this Work; inspect Work before joining or taking over."),
    NotYourAgent => ("not_your_agent", 403, false, AskOwner, "That agent is not yours, or it is no longer connected"),
    NotYourWork => ("not_your_work", 403, false, AskOwner, "Only the Work's owner or a Hub administrator can change it"),
    LoginFailed => ("login_failed", 400, false, SignIn, "Sign-in did not finish; start signing in again."),
    DeviceFlowUnavailable => ("device_flow_unavailable", 409, false, SignIn, "Device sign-in is unavailable; use browser sign-in instead."),
    Csrf => ("csrf", 403, false, SignIn, "The sign-in request could not be verified; start signing in again."),
    InsufficientRole => ("insufficient_role", 403, false, AskOwner, "Your repository role is insufficient; ask a repository owner for more access."),
    LoginDenied => ("login_denied", 403, false, SignIn, "Sign-in was denied; start signing in again."),
    NotAllowed => ("not_allowed", 403, false, AskOwner, "This Hub only lets in people its admins have allowed; ask a Hub admin to add you"),
    NotConnected => ("not_connected", 403, false, AskOwner, "The repository is not connected to this Hub; ask a Hub admin to connect it."),
    UserDisabled => ("user_disabled", 403, false, AskOwner, "Your account is turned off on this Hub; ask a Hub admin to turn it back on"),
    TooManyLogins => ("too_many_logins", 429, true, Wait, "Too many sign-in requests were made; wait before trying again."),
    DeviceRevoked => ("device_revoked", 403, false, SignIn, "This computer is no longer signed in; sign in again."),
    AppNotAllowed => ("app_not_allowed", 403, false, None, "A connected app only reads, mints read-only tokens and answers requests for its person."),
    AppReadOnly => ("app_read_only", 403, false, ProvideField, "A connected app mints read-only tokens only; send read_only: true."),
    AppCannotAnswer => ("app_cannot_answer", 403, false, None, "This connected app only reads; it can't answer for its person or change anything."),
    CloudNotAllowed => ("cloud_not_allowed", 403, false, None, "A cloud credential can only mint repository tokens and coordinate allowed repositories."),
    RepositoryNotAllowed => ("repository_not_allowed", 403, false, None, "This cloud credential is not scoped to the requested repository."),
    // The OAuth token and dynamic registration endpoints' own codes (RFC 6749 section 5.2, RFC 7591 section 3.2.2).
    InvalidClient => ("invalid_client", 400, false, ContactOperator, "The app's client ID or secret was not accepted; check what the Hub operator registered for it."),
    InvalidGrant => ("invalid_grant", 400, false, SignIn, "The authorization code is invalid, expired or already used; connect the app again."),
    InvalidTarget => ("invalid_target", 400, false, ProvideField, "The requested OAuth resource does not match this Hub."),
    InvalidRedirectUri => ("invalid_redirect_uri", 400, false, ProvideField, "The OAuth client redirect URI is invalid; use an exact https URL or loopback http URL without query or fragment."),
    InvalidClientMetadata => ("invalid_client_metadata", 400, false, ProvideField, "The OAuth client registration metadata is invalid or unsupported."),
    PromiseConflict => ("promise_conflict", 409, false, InspectWork, "The promise changed; read its current version before sending a new request."),
    TooManyPublications => ("too_many_publications", 429, false, ContactOperator, "The publication limit was reached; ask the Hub operator to inspect retained publications."),
    AlreadyConnected => ("already_connected", 409, false, None, "This repository is already connected; use the existing connection."),
    WaiterPresent => ("waiter_present", 409, true, Wait, "Another waiter already waits for this session; ask again later."),
    NotConfigured => ("not_configured", 404, false, ContactOperator, "The requested integration is not configured; ask the Hub operator to configure it."),
    WorkNotFound => ("work_not_found", 404, false, InspectWork, "Work was not found; refresh the current Work list."),
    GenerationConflict => ("generation_conflict", 409, false, InspectWork, "The generation changed; read current state before sending a new request."),
    IdempotencyConflict => ("idempotency_conflict", 409, false, InspectWork, "This operation id already identifies a different request; inspect its receipt."),
    LastAdministrator => ("last_administrator", 409, false, AskOwner, "The last administrator cannot be removed; appoint another administrator first."),
    MemberLimit => ("member_limit", 409, false, ContactOperator, "The member limit was reached; ask the Hub operator to inspect membership."),
    NativeSubjectConflict => ("native_subject_conflict", 409, false, InspectWork, "The native subject changed; inspect its current identity before continuing."),
    CsrfRequired => ("csrf_required", 403, false, SignIn, "This request needs a current browser grant; sign in again."),
    ExecutionNotConfigured => ("execution_not_configured", 503, false, ContactOperator, "Execution is not configured; ask the Hub operator to configure it."),
    ExpectedJson => ("expected_json", 415, false, ProvideField, "The request must contain JSON; correct its content type and body."),
    ExpectedSourceBundle => ("expected_source_bundle", 415, false, ProvideField, "The request must contain a source bundle; correct its content type and body."),
    SourceBodyTooLarge => ("source_body_too_large", 413, false, ProvideField, "The source body exceeds the limit; send a smaller bundle."),
    SourceBodyInvalid => ("source_body_invalid", 413, false, ProvideField, "The source body is invalid; send a valid bounded bundle."),
    SourceBodyTimeout => ("source_body_timeout", 408, true, Retry, "The source upload timed out; retry with the same idempotency key."),
    SourceResponseInvalid => ("source_response_invalid", 500, false, ContactOperator, "The source response could not be produced; ask the Hub operator to inspect the reference."),
    IntegrityFailure => ("integrity_failure", 424, false, ContactOperator, "Stored content failed integrity verification; ask the Hub operator to inspect the reference."),
    RetryUpload => ("retry_upload", 503, true, Retry, "The upload is not ready; retry with the same idempotency key."),
    NoRepositoryRole => ("no_repository_role", 403, false, AskOwner, "Your repository role is insufficient; ask a repository owner for more access."),
    AccessCheckUnavailable => ("access_check_unavailable", 503, true, Wait, "The Hub cannot check repository access; ask a Hub admin to check the connection."),
    PermissionUnavailable => ("permission_unavailable", 503, true, Wait, "The forge did not answer the access check; nothing changed, so try again in a minute."),
    HubUnreachable => ("hub_unreachable", 503, true, Reconnect, "The Hub is unreachable; check the connection before relying on coordination."),
    InvalidResponse => ("invalid_response", 502, false, UpdateClient, "The Hub reply could not be read; check client and Hub compatibility."),
    SignInRequired => ("sign_in_required", 401, false, SignIn, "This computer isn't signed in to this Hub any more; run agentscm hub login"),
    InvalidOrChanged => ("invalid_or_changed", 400, false, InspectWork, "The request is invalid or changed; refresh current Work before sending a new request."),
    NotAdopted => ("not_adopted", 409, false, AskOwner, "The skill is not adopted; ask the repository owner to review its adoption."),
    RunFull => ("run_full", 409, false, ContactOperator, "The run evidence limit was reached; ask the operator to inspect retained evidence."),
    UnknownGate => ("unknown_gate", 409, false, ProvideField, "The gate does not accept this evidence; check the adopted skill definition."),
    StaleHead => ("stale_head", 409, false, InspectWork, "The run head changed; read current evidence before recording another result."),
    NotIndependent => ("not_independent", 409, false, AskOwner, "This agent token and session recorded author evidence; use an independent reviewer."),
    ForgeAuthoritative => ("forge_authoritative", 409, false, AskOwner, "Adoption comes from the forge default branch; commit and merge the skill lock there."),
    MethodNotAllowed => ("method_not_allowed", 405, false, ProvideField, "This route does not accept that HTTP method; use its documented method."),
    RequestTooLarge => ("request_too_large", 413, false, ProvideField, "The request exceeds the body limit; send a smaller request."),
    RequestTimeout => ("request_timeout", 408, true, Retry, "The request timed out; retry with the same idempotency key or operation id."),
    RateLimited => ("rate_limited", 429, true, Wait, "The request rate limit was reached; wait and retry with the same idempotency key or operation id."),
    ContextTooLarge => ("context_too_large", 503, false, ContactOperator, "The retained context exceeds the response limit; ask the operator to inspect its coverage."),
    InvalidParams => ("invalid_params", 400, false, ProvideField, "The parameters are invalid; correct the required request fields."),
    EncodingFailed => ("encoding_failed", 500, false, ContactOperator, "The response could not be encoded; ask the operator to inspect the reference."),
    UnsupportedProvider => ("unsupported_provider", 409, false, UpdateClient, "This forge provider is unsupported; use a supported publication target."),
    OutboundDisabled => ("outbound_disabled", 409, false, AskOwner, "Outbound publication is disabled; ask the repository owner to review its policy."),
    CandidateEndpointMismatch => ("candidate_endpoint_mismatch", 409, false, ProvideField, "The candidate endpoint does not match; correct the publication target."),
    AmbiguousRepositoryName => ("ambiguous_repository_name", 409, false, ProvideField, "The repository name is ambiguous; use its canonical forge identity."),
    CandidateDefaultUnavailable => ("candidate_default_unavailable", 409, true, Retry, "The default branch could not be checked; retry with the same idempotency key."),
    UnsupportedCandidateDefault => ("unsupported_candidate_default", 409, false, ProvideField, "The candidate default branch is unsupported; select a supported target."),
    CandidateOutputIsDefaultOrAlias => ("candidate_output_is_default_or_alias", 409, false, ProvideField, "The output targets the default branch or its alias; select a separate candidate branch."),
    PublicationConflict => ("publication_conflict", 409, false, InspectWork, "The publication conflicts with retained state; inspect it before sending a new request."),
    WorkspacePublicationRequired => ("workspace_publication_required", 409, false, UpdateClient, "This publication requires the workspace workflow; use its publication command."),
    BlobsMissing => ("blobs_missing", 409, false, ProvideField, "Required content blobs are missing; upload them before publishing."),
    CandidateRequired => ("candidate_required", 409, false, ProvideField, "A publication candidate is required; provide one before publishing."),
    InvalidRequestId => ("invalid_request_id", 400, false, ProvideField, "The request id is invalid; provide a valid id for the corrected request."),
    UnknownRepository => ("unknown_repository", 404, false, None, "The repository was not found; check its identifier."),
    InvalidExpiry => ("invalid_expiry", 400, false, ProvideField, "The expiry is invalid; provide a supported future expiry."),
    EnrollmentInvalid => ("enrollment_invalid", 400, false, ProvideField, "The enrollment statement or signature is invalid; correct it before enrolling."),
    UnknownDevice => ("unknown_device", 404, false, None, "The device was not found; check its identifier."),
    DeviceExists => ("device_exists", 409, false, InspectWork, "This device is already enrolled; inspect its current enrollment."),
    StaleGeneration => ("stale_generation", 409, false, InspectWork, "The device generation changed; read it again before sending a new request."),
    SharingOff => ("sharing_off", 403, false, AskOwner, "Conversation sharing is off for this repository or person; nothing was stored."),
    RequestConflict => ("request_conflict", 409, false, InspectWork, "The request id already identifies a different request; inspect the retained result."),
    DuplicateKey => ("duplicate_key", 409, false, ProvideField, "This key was already enrolled; use a new device key."),
    OwnerRoleMissing => ("owner_role_missing", 409, false, AskOwner, "The owner lacks the required repository role; ask an authorized owner to enroll."),
    RoleCheckUnavailable => ("role_check_unavailable", 503, true, Retry, "The owner role could not be checked; retry later with the same request id."),
    UnknownOwner => ("unknown_owner", 404, false, AskOwner, "The owner was not found; ask a Hub administrator to check enrollment."),
    OwnerDisabled => ("owner_disabled", 409, false, AskOwner, "The owner is disabled; ask a Hub administrator to review access."),
    OwnerWrongForge => ("owner_wrong_forge", 409, false, ProvideField, "The owner belongs to another forge; select an owner on this repository's forge."),
    RepositoryRenamed => ("repository_renamed", 409, false, InspectWork, "The repository identity changed; refresh it before enrolling."),
    ForgePermissionMissing => ("forge_permission_missing", 403, false, AskOwner, "The Hub's forge app may not do this on the repository; ask a forge owner to grant the permission the message names. Nothing was recorded."),
    ClientUpgradeRequired => ("client_upgrade_required", 426, false, UpdateClient, "This AgentSCM client is older than this Hub allows; run `agentscm update` and restart your agent session."),
}

impl ErrorCode {
    pub fn for_status(status: u16) -> Self {
        match status {
            401 => Self::Unauthorized,
            403 => Self::Forbidden,
            404 => Self::NotFound,
            405 => Self::MethodNotAllowed,
            408 => Self::RequestTimeout,
            410 => Self::Gone,
            413 => Self::RequestTooLarge,
            415 => Self::ExpectedJson,
            426 => Self::ClientUpgradeRequired,
            429 => Self::RateLimited,
            500..=599 => Self::Unavailable,
            _ => Self::InvalidRequest,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldProblem {
    Missing,
    Unknown,
    WrongType,
    Invalid,
    TooLong,
    Conflict,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct InputProblem {
    pub name: String,
    pub problem: FieldProblem,
    pub hint: String,
}

pub fn field_identifier(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !(name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

impl InputProblem {
    pub fn new(name: &str, problem: FieldProblem, hint: &'static str) -> Option<Self> {
        field_identifier(name).then(|| Self {
            name: name.into(),
            problem,
            hint: hint.into(),
        })
    }

    pub fn from_json_error(detail: &str) -> Option<Self> {
        let detail = detail
            .strip_prefix("Failed to deserialize the JSON body into the target type: ")
            .unwrap_or(detail);
        for (prefix, problem, hint) in [
            (
                "missing field `",
                FieldProblem::Missing,
                "Provide this required request field.",
            ),
            (
                "unknown field `",
                FieldProblem::Unknown,
                "Remove this unknown request field.",
            ),
        ] {
            if let Some(rest) = detail.strip_prefix(prefix) {
                return Self::new(rest.split_once('`')?.0, problem, hint);
            }
        }
        for (marker, problem) in [
            (": invalid type:", FieldProblem::WrongType),
            (": invalid value:", FieldProblem::Invalid),
            (": unknown variant ", FieldProblem::Invalid),
            (": invalid length ", FieldProblem::Invalid),
        ] {
            if let Some((name, _)) = detail.split_once(marker) {
                return Self::new(
                    name,
                    problem,
                    "Use the documented type and values for this field.",
                );
            }
        }
        None
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ErrorEnvelope {
    #[serde(rename = "error")]
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u32>,
    pub recovery: Recovery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<InputProblem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(flatten)]
    pub details: Map<String, Value>,
    #[serde(skip)]
    pub status: u16,
}

impl ErrorEnvelope {
    pub fn local(code: ErrorCode) -> Self {
        Self {
            code: code.as_str().into(),
            message: code.message().into(),
            retryable: code.retryable(),
            retry_after_seconds: None,
            recovery: code.action().recovery(),
            fields: None,
            correlation_id: None,
            details: Map::new(),
            status: code.status(),
        }
    }

    pub fn new(code: ErrorCode) -> Self {
        Self::with_entropy(code, |random| getrandom::fill(random).is_ok())
    }

    fn with_entropy(code: ErrorCode, fill: impl FnOnce(&mut [u8; 16]) -> bool) -> Self {
        let mut envelope = Self::local(code);
        let mut random = [0_u8; 16];
        if fill(&mut random) {
            envelope.correlation_id = Some(format!("cor_{}", lower_hex(&random)));
        }
        envelope
    }

    pub fn render(&self) -> String {
        let mut text = format!(
            "{}; {}",
            self.message.trim_end_matches('.'),
            self.recovery.action.sentence()
        );
        if let Some(command) = &self.recovery.command
            && !text.contains(command)
        {
            text.push_str(&format!("; run {command}"));
        }
        if let Some(reference) = &self.correlation_id {
            text.push_str(&format!("; ref {reference}"));
        }
        text
    }

    pub fn hook_note(&self) -> String {
        format!(
            "AgentSCM: coordination unknown ({}). Other agents' work on these files is not visible.",
            self.render()
        )
    }

    pub fn mcp(&self) -> Value {
        let mut error = serde_json::to_value(self).expect("error envelope is JSON");
        let object = error.as_object_mut().expect("error envelope is an object");
        object.remove("error");
        object.insert("kind".into(), json!(self.code));
        object.insert("code".into(), json!(self.code));
        object
            .entry("alternatives")
            .or_insert_with(|| json!([self.recovery.action.sentence()]));
        json!({"content":[{"type":"text","text":self.render()}],"structuredContent":{"error":error},"isError":true})
    }
}

impl fmt::Display for ErrorEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.render())
    }
}

pub fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entropy_failure_omits_the_reference_without_panicking() {
        let envelope = ErrorEnvelope::with_entropy(ErrorCode::Busy, |_| false);
        assert!(envelope.correlation_id.is_none());
        assert!(!envelope.render().contains("ref cor_"));
        assert_eq!(envelope.code, "busy");
        let deterministic = ErrorEnvelope::with_entropy(ErrorCode::Busy, |random| {
            random.fill(0xab);
            true
        });
        assert_eq!(
            deterministic.correlation_id.as_deref(),
            Some("cor_abababababababababababababababab")
        );
    }
}
