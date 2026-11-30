use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::HubError;

const TEXT_LIMIT: usize = 800;
const DIAGNOSTIC_LIMIT: usize = 500;
static ENTROPY_FAILURE_REPORTED: AtomicBool = AtomicBool::new(false);

pub use agentscm_native::error_envelope::{
    ErrorCode, ErrorEnvelope, FieldProblem, InputProblem, Recovery, RecoveryAction,
    field_identifier,
};

#[derive(Debug)]
pub struct ReviewedRejection {
    pub(super) code: ErrorCode,
    pub(super) message: String,
    mapped: Option<Box<ErrorEnvelope>>,
}

impl ReviewedRejection {
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
    pub(super) fn new(code: ErrorCode, message: String) -> Self {
        assert!(matches!(
            code,
            ErrorCode::SessionRequired
                | ErrorCode::LeadSessionMismatch
                | ErrorCode::LeaseLapsed
                | ErrorCode::InvalidOrChanged
        ));
        Self {
            code,
            message,
            mapped: None,
        }
    }
}

impl HubError {
    pub(super) fn reviewed(code: ErrorCode) -> Self {
        Self::Rejected(ReviewedRejection {
            code,
            message: code.message().into(),
            mapped: None,
        })
    }

    pub(super) fn session_required() -> Self {
        Self::Rejected(ReviewedRejection::new(
            ErrorCode::SessionRequired,
            super::session::SESSION_REQUIRED.into(),
        ))
    }

    pub(super) fn lead_session_mismatch(message: String) -> Self {
        Self::Rejected(ReviewedRejection::new(
            ErrorCode::LeadSessionMismatch,
            message,
        ))
    }

    pub(super) fn lease_lapsed(message: String) -> Self {
        Self::Rejected(ReviewedRejection::new(ErrorCode::LeaseLapsed, message))
    }

    /// A Work-route refusal whose Hub-authored reason (a fence, a missing field, a current
    /// sequence number) is what the agent needs to correct the next request.
    pub(super) fn invalid_or_changed(message: String) -> Self {
        Self::Rejected(ReviewedRejection::new(ErrorCode::InvalidOrChanged, message))
    }
}

impl From<Box<ErrorEnvelope>> for HubError {
    fn from(envelope: Box<ErrorEnvelope>) -> Self {
        let Some(code) = ErrorCode::parse(&envelope.code) else {
            return Self::Unavailable("unregistered internal error envelope".into());
        };
        Self::Rejected(ReviewedRejection {
            code,
            message: code.message().into(),
            mapped: Some(envelope),
        })
    }
}

pub fn from_hub_error(error: &HubError) -> ErrorEnvelope {
    if let HubError::Rejected(rejection) = error
        && let Some(envelope) = &rejection.mapped
    {
        return envelope.as_ref().clone();
    }
    let code = match error {
        HubError::Invalid(detail) => match detail.as_str() {
            "workspace_forbidden" => ErrorCode::Forbidden,
            "workspace_csrf" => ErrorCode::CsrfRequired,
            "workspace_generation_conflict" => ErrorCode::GenerationConflict,
            "workspace_idempotency_conflict" => ErrorCode::IdempotencyConflict,
            "workspace_native_conflict" => ErrorCode::NativeSubjectConflict,
            "workspace_last_administrator" => ErrorCode::LastAdministrator,
            "workspace_member_limit" => ErrorCode::MemberLimit,
            _ => ErrorCode::InvalidRequest,
        },
        HubError::Rejected(rejection) => rejection.code,
        HubError::Input(_) => ErrorCode::InvalidRequest,
        HubError::Unauthorized => ErrorCode::Unauthorized,
        HubError::Busy => ErrorCode::Busy,
        HubError::WorkCapacity(_) => ErrorCode::WorkStorageCapacity,
        HubError::WorkOverlap(_) => ErrorCode::WorkScopeOverlap,
        HubError::WorkCoordinationRequired { .. } => ErrorCode::WorkCoordinationRequired,
        HubError::WorkOverlapIncomplete => ErrorCode::WorkOverlapIncomplete,
        HubError::WorkPreflight(_) => ErrorCode::WorkPreflightRequired,
        HubError::WorkCheckpointSequenceConflict { .. } => {
            ErrorCode::WorkCheckpointSequenceConflict
        }
        HubError::Unavailable(_) => ErrorCode::Unavailable,
    };
    let mut envelope = ErrorEnvelope::new(code);
    match error {
        HubError::Rejected(rejection) => envelope.message = server_message(&rejection.message),
        HubError::Input(fields) => {
            let identity = ["work_id", "source", "request_key"];
            envelope.message = if fields
                .iter()
                .all(|field| identity.contains(&field.name.as_str()))
            {
                "Provide exactly one Work identity: work_id, source or request_key; do not use a title as identity.".into()
            } else {
                // Hints are fixed text, so the message still echoes no caller value.
                let named: Vec<String> = fields
                    .iter()
                    .map(|field| format!("{}: {}", field.name, field.hint))
                    .collect();
                format!("Correct request field {}", named.join(" "))
            };
            envelope.fields = Some(fields.clone());
        }
        HubError::WorkCheckpointSequenceConflict { current_seq } => {
            envelope
                .details
                .insert("current_seq".into(), json!(current_seq));
        }
        HubError::WorkCapacity(capacity) => {
            envelope
                .details
                .insert("limit".into(), json!(capacity.limit.as_str()));
            // Only full storage needs the operator; every other limit is the agent's to clear.
            if let Some(remedy) = capacity.limit.agent_remedy() {
                let what = capacity.limit.what();
                envelope.message = format!("{}{}: {remedy}.", what[..1].to_uppercase(), &what[1..]);
                // Repository memory is not Work: its remedy is the whole answer.
                envelope.recovery = if capacity.limit.is_memory() {
                    RecoveryAction::None.recovery()
                } else {
                    RecoveryAction::InspectWork.recovery()
                };
            }
        }
        HubError::WorkOverlap(overlaps) => {
            envelope.details.insert("overlaps".into(), json!(overlaps));
            envelope.details.insert(
                "alternatives".into(),
                json!([
                    "Split the declared scope or join the existing work as helper or reviewer.",
                    "Arrange a deliberate handover with the current lead."
                ]),
            );
        }
        HubError::WorkCoordinationRequired { overlaps, request } => {
            envelope.details.insert("overlaps".into(), json!(overlaps));
            envelope
                .details
                .insert("coordination_request".into(), json!(request));
        }
        HubError::WorkPreflight(preflight) => {
            envelope
                .details
                .insert("preflight".into(), json!(preflight));
        }
        _ => {}
    }
    envelope.details = envelope
        .details
        .into_iter()
        .map(|(key, value)| (key, server_detail(&value)))
        .collect();
    diagnostic(&envelope, &error.to_string());
    envelope
}

pub fn from_code(code: ErrorCode) -> ErrorEnvelope {
    let envelope = ErrorEnvelope::new(code);
    // A 4xx names the caller's mistake and carries no server cause, so a probe does not fill the log.
    if code.status() >= 500 {
        diagnostic(&envelope, code.message());
    }
    envelope
}

pub fn diagnostic(envelope: &ErrorEnvelope, detail: &str) {
    let entropy_note = if envelope.correlation_id.is_none()
        && !ENTROPY_FAILURE_REPORTED.swap(true, Ordering::Relaxed)
    {
        " correlation_id omitted: operating-system entropy unavailable"
    } else {
        ""
    };
    eprintln!("{}{entropy_note}", diagnostic_line(envelope, detail));
}

pub fn log_internal(detail: &impl fmt::Debug) {
    diagnostic(
        &ErrorEnvelope::new(ErrorCode::Unavailable),
        &format!("{detail:?}"),
    );
}

pub fn diagnostic_line(envelope: &ErrorEnvelope, detail: &str) -> String {
    let detail: String = sanitize(detail).chars().take(DIAGNOSTIC_LIMIT).collect();
    format!(
        "hub error: code={} ref={} detail={detail}",
        envelope.code,
        envelope.correlation_id.as_deref().unwrap_or("unavailable")
    )
}

pub fn valid_correlation_id(value: &str) -> bool {
    value.len() == 36
        && value.starts_with("cor_")
        && value.as_bytes()[4..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// Error text for a log or reply, with credentials redacted and terminal escapes removed. Not
/// `ThirdPartyText`: it redacts and keeps more of the text, for an operator to read.
pub fn sanitize(text: &str) -> String {
    sanitize_text(text, true)
}

pub(super) fn server_message(text: &str) -> String {
    sanitize_text(text, false)
}

fn sanitize_text(text: &str, redact_paths: bool) -> String {
    let bounded: String = text.chars().take(16_384).collect();
    let text = bounded
        .lines()
        .map(|line| {
            line.to_ascii_lowercase().find("authorization").map_or_else(
                || line.to_owned(),
                |offset| format!("{} [redacted]", &line[..offset]),
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut clean = String::new();
    let mut escape = false;
    let mut control_string = false;
    for character in text.chars() {
        if control_string {
            if character == '\u{7}' {
                control_string = false;
            }
            continue;
        }
        if escape {
            if character == ']' {
                control_string = true;
                escape = false;
            } else if character != '[' && ('@'..='~').contains(&character) {
                escape = false;
            }
            continue;
        }
        if character == '\u{1b}' {
            escape = true;
            continue;
        }
        if character.is_control() {
            clean.push(' ');
        } else {
            clean.push(character);
        }
    }
    let mut redact_next = false;
    let words = clean
        .split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            let sensitive_label = lower.contains("authorization")
                || lower.trim_matches(|character: char| !character.is_ascii_alphabetic())
                    == "bearer"
                || lower.contains("token_file")
                || lower.contains("token_path");
            let secret = word
                .as_bytes()
                .windows(64)
                .any(|part| part.iter().all(u8::is_ascii_hexdigit))
                || [
                    "tok_",
                    "token=",
                    "token:",
                    "digest=",
                    "digest:",
                    "token_file",
                    "token_path",
                ]
                .iter()
                .any(|prefix| lower.contains(prefix))
                || (redact_paths && (word.contains('/') || word.contains('\\')))
                || (word.len() > 1
                    && word
                        .trim_start_matches(['\'', '"', '(', '['])
                        .starts_with(['/', '~', '\\']))
                || word.contains(":\\")
                || word.contains("file://");
            let redacted = redact_next || sensitive_label || secret;
            redact_next = sensitive_label;
            if redacted { "[redacted]" } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ");
    words.chars().take(TEXT_LIMIT).collect()
}

pub fn decode(status: u16, body: &Value) -> ErrorEnvelope {
    let body = body.get("structuredContent").unwrap_or(body);
    let body = if body["error"].is_object() {
        body["error"]
            .get("data")
            .filter(|data| data.is_object())
            .unwrap_or(&body["error"])
    } else {
        body
    };
    let supplied = body["error"]
        .as_str()
        .or_else(|| body["code"].as_str())
        .or_else(|| body["kind"].as_str());
    let valid_code = supplied.filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && !(code.len() == 64 && code.bytes().all(|byte| byte.is_ascii_hexdigit()))
            && code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    });
    let known = valid_code.and_then(ErrorCode::parse);
    let fallback = ErrorCode::for_status(status);
    let mut envelope = ErrorEnvelope::local(known.unwrap_or(fallback));
    envelope.status = status;
    if let Some(code) = valid_code.filter(|_| known.is_none()) {
        envelope.code = code.into();
        envelope.retryable = matches!(status, 408 | 429 | 502..=504);
        envelope.message = "The Hub refused the request; inspect the error code and contact the operator if needed.".into();
        envelope.recovery = if envelope.retryable {
            RecoveryAction::Retry
        } else {
            RecoveryAction::ContactOperator
        }
        .recovery();
    }
    if let Some(message) = body["message"].as_str() {
        let message = server_message(message);
        if !message.is_empty() {
            envelope.message = message;
        }
    }
    if let Some(retryable) = body["retryable"].as_bool()
        && known.is_some()
    {
        envelope.retryable = retryable;
    }
    if envelope.retryable {
        envelope.retry_after_seconds = body["retry_after_seconds"]
            .as_u64()
            .and_then(|seconds| u32::try_from(seconds).ok());
    }
    if let Ok(action) = serde_json::from_value::<RecoveryAction>(body["recovery"]["action"].clone())
    {
        envelope.recovery = action.recovery();
    }
    envelope.correlation_id = body["correlation_id"]
        .as_str()
        .filter(|reference| valid_correlation_id(reference))
        .map(str::to_owned);
    if let Some(fields) = body["fields"].as_array() {
        let fields: Vec<_> = fields
            .iter()
            .take(16)
            .filter_map(|field| {
                let name = field["name"].as_str()?;
                let problem = serde_json::from_value(field["problem"].clone()).ok()?;
                InputProblem::new(name, problem, "Correct this request field.")
            })
            .collect();
        if !fields.is_empty() {
            envelope.fields = Some(fields);
        }
    }
    for key in [
        "current_seq",
        "overlaps",
        "preflight",
        "coordination_request",
        "alternatives",
        "login",
        "repository",
        "visibility",
        "has",
        "needs",
        "fork_of",
        "refused_paths",
        "current_generation",
        "reason",
    ] {
        if let Some(value) = body.get(key) {
            envelope
                .details
                .insert(key.into(), sanitized_value(value, server_message));
        }
    }
    envelope
}

pub(super) fn server_detail(value: &Value) -> Value {
    sanitized_value(value, server_message)
}

fn sanitized_value(value: &Value, clean: fn(&str) -> String) -> Value {
    match value {
        Value::String(text) => json!(clean(text)),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| sanitized_value(value, clean))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| {
                    let name = key.to_ascii_lowercase();
                    let value = if matches!(
                        name.as_str(),
                        "authorization"
                            | "token"
                            | "token_id"
                            | "digest"
                            | "secret"
                            | "credential"
                            | "token_file"
                            | "token_path"
                            | "body"
                            | "request_body"
                            | "raw_body"
                            | "session"
                            | "session_id"
                    ) || name.ends_with("_token")
                        || name.ends_with("_digest")
                        || name.ends_with("_session")
                    {
                        json!("[redacted]")
                    } else {
                        sanitized_value(value, clean)
                    };
                    (clean(key), value)
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn catchup_partial_tuples_keep_actionable_diagnosis_through_http_and_mcp() {
        use super::super::catchup::CatchupQuery;
        use axum::response::IntoResponse;
        for mask in 0..32 {
            let query = CatchupQuery {
                delivery: (mask & 1 != 0).then(|| format!("cup_{}", "a".repeat(32))),
                event_after: (mask & 2 != 0).then_some(88),
                event_through: (mask & 4 != 0).then_some(99),
                merge_after: (mask & 8 != 0).then_some(0),
                merge_through: (mask & 16 != 0).then_some(0),
                ..CatchupQuery::default()
            };
            if mask == 0 || mask == 31 {
                query.validate().unwrap();
                continue;
            }
            let error = query.validate().unwrap_err();
            let envelope = from_hub_error(&error);
            assert_eq!(envelope.code, "catchup_continuation_incomplete");
            assert!(!envelope.retryable);
            let response = super::super::http::ApiError::from(error).into_response();
            assert_eq!(response.status(), 400);
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let decoded = decode(400, &body);
            let mcp = decoded.mcp();
            for message in [
                decoded.message.as_str(),
                mcp["content"][0]["text"].as_str().unwrap(),
            ] {
                for field in [
                    "delivery",
                    "event_after",
                    "event_through",
                    "merge_after",
                    "merge_through",
                ] {
                    assert!(message.contains(field), "{message}");
                }
                assert!(message.contains("omit all five fields"));
                assert!(!message.contains(&"a".repeat(32)));
                assert!(!decoded.message.contains("88"));
            }
        }
    }

    #[test]
    fn every_registered_code_is_documented_in_the_api_reference() {
        let docs = include_str!("../../docs/api.md");
        for code in ErrorCode::ALL {
            assert!(
                docs.contains(&format!("| `{}` |", code.as_str())),
                "docs/api.md lacks the error code {}",
                code.as_str()
            );
        }
    }

    use std::collections::HashSet;

    use super::*;

    #[test]
    fn input_errors_name_their_fields_or_the_work_identity() {
        let problem =
            |name| vec![InputProblem::new(name, FieldProblem::Missing, "Provide it.").unwrap()];
        let identity = from_hub_error(&HubError::Input(problem("source")));
        assert!(
            identity
                .message
                .starts_with("Provide exactly one Work identity")
        );
        let other = from_hub_error(&HubError::Input(problem("expected_updated_seq")));
        assert!(
            other
                .message
                .contains("Correct request field expected_updated_seq: Provide it.")
        );
        assert_eq!(other.fields.unwrap()[0].name, "expected_updated_seq");
    }

    #[test]
    fn diagnostics_preserve_bounded_causes_and_redact_credentials() {
        for error in [
            HubError::Unavailable("db error: connection refused".into()),
            HubError::Invalid(
                "durable default work is already bound to another hook session".into(),
            ),
        ] {
            let envelope = from_hub_error(&error);
            let line = diagnostic_line(&envelope, &error.to_string());
            assert!(line.contains(&error.to_string()));
            assert!(line.contains(&format!(
                "code={} ref={}",
                envelope.code,
                envelope.correlation_id.as_deref().unwrap()
            )));
            assert!(!envelope.message.contains("db error:"));
            assert!(!envelope.message.contains("durable default work"));
        }
        let envelope = ErrorEnvelope::new(ErrorCode::Unavailable);
        for detail in [
            format!("db cause {} still useful", "a".repeat(64)),
            "db cause Bearer opaque-value still useful".into(),
            "db cause \"Bearer opaque-value\" still useful".into(),
            "db cause Authorization: opaque-value tail-secret\nnext cause".into(),
            "db cause tok_synthetic-secret /private/example/token.json still useful".into(),
            "db cause token_file relative-secret.json still useful".into(),
        ] {
            let line = diagnostic_line(&envelope, &detail);
            assert!(line.contains("db cause"), "{line}");
            for secret in [
                &"a".repeat(64),
                "opaque-value",
                "tail-secret",
                "tok_synthetic-secret",
                "/private/example",
                "relative-secret.json",
            ] {
                assert!(!line.contains(secret), "{line}");
            }
        }
        let line = diagnostic_line(&envelope, &format!("{}\u{1b}[31m\n", "x".repeat(1000)));
        assert_eq!(
            line.split_once(" detail=").unwrap().1.chars().count(),
            DIAGNOSTIC_LIMIT
        );
        assert!(!line.contains(['\n', '\u{1b}']));
    }

    #[test]
    fn workspace_symbols_resolve_through_the_shared_registry() {
        for (symbol, code) in [
            ("workspace_forbidden", ErrorCode::Forbidden),
            ("workspace_csrf", ErrorCode::CsrfRequired),
            (
                "workspace_generation_conflict",
                ErrorCode::GenerationConflict,
            ),
            (
                "workspace_idempotency_conflict",
                ErrorCode::IdempotencyConflict,
            ),
            (
                "workspace_native_conflict",
                ErrorCode::NativeSubjectConflict,
            ),
            ("workspace_last_administrator", ErrorCode::LastAdministrator),
            ("workspace_member_limit", ErrorCode::MemberLimit),
            ("unreviewed internal cause", ErrorCode::InvalidRequest),
        ] {
            let envelope = from_hub_error(&HubError::Invalid(symbol.into()));
            assert_eq!(envelope.code, code.as_str());
            assert_eq!(envelope.status, code.status());
            assert_eq!(envelope.message, code.message());
        }
    }

    #[tokio::test]
    async fn viewer_masked_work_errors_hide_other_owner_sessions_and_tokens_on_both_surfaces() {
        use crate::hub::viewer::Viewer;
        use axum::response::IntoResponse;

        let item = json!({
            "id":"wrk_example", "repository":"example/widgets", "owner":"usr_other", "owner_login":"other",
            "source":{"kind":"native","request_key":"synthetic-work"}, "title":"Synthetic Work", "state":"active",
            "claim_status":"active", "last_checkin_at":1, "generation":1, "lead_token":"tok_other_private",
            "lead_agent":"client-example-host-abcd1234", "lead_session":"other-private-native-session",
            "participants":[{"owner":"usr_other","login":"other","token":"tok_other_private", "agent":"client-example-host-abcd1234",
                "session":"other-private-native-session","role":"lead"}], "scope":["src/example.rs"], "depends_on":[],
            "related_work":[], "created_at":1,"updated_at":1,"created_seq":1,"updated_seq":1
        });
        let overlaps = json!([{"item":item,"your_scope":["src/example.rs"],"their_scope":["src/example.rs"],"reasons":[]}]);
        let request = serde_json::from_value(json!({
            "id":"req_example", "requester":{"token":"tok_other_private","agent":"client-example-host-abcd1234",
                "session":"other-private-native-session","owner":"usr_other","login":"other"},
            "proposal":{"title":"Synthetic Work","scope":["src/example.rs"]}, "targets":[], "status":"pending",
            "acknowledgements":[],"acknowledgements_complete":true,"responses":[],"responses_complete":true,
            "created_at":1,"updated_at":1,"created_seq":1,"updated_seq":1
        })).unwrap();
        let preflight = serde_json::from_value(json!({
            "status":"review_required", "current_merge_through":0,"source_relation_checked":false,
            "subject_match":item,"scope_overlaps":overlaps,"merges":[],"checked_observations":[],"reasons":[],"complete":false
        })).unwrap();
        for (mut error, code) in [
            (
                HubError::WorkOverlap(serde_json::from_value(overlaps.clone()).unwrap()),
                "work_scope_overlap",
            ),
            (
                HubError::WorkCoordinationRequired {
                    overlaps: serde_json::from_value(overlaps).unwrap(),
                    request: Box::new(request),
                },
                "work_coordination_required",
            ),
            (
                HubError::WorkPreflight(Box::new(preflight)),
                "work_preflight_required",
            ),
        ] {
            error.show(Viewer("usr_viewer"));
            let envelope = from_hub_error(&error);
            assert_eq!(envelope.code, code);
            let response = crate::hub::http::ApiError::from(error).into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 32_768)
                .await
                .unwrap();
            for text in [
                String::from_utf8(bytes.to_vec()).unwrap(),
                envelope.mcp().to_string(),
            ] {
                assert!(text.contains(code));
                for secret in [
                    "other-private-native-session",
                    "tok_other_private",
                    "example-host",
                ] {
                    assert!(!text.contains(secret), "{code} leaked {secret}: {text}");
                }
            }
        }
    }

    #[test]
    fn registry_is_unique_complete_and_has_safe_defaults() {
        let mut codes = HashSet::new();
        for code in ErrorCode::ALL {
            assert!(codes.insert(code.as_str()));
            assert_eq!(ErrorCode::parse(code.as_str()), Some(*code));
            assert!((400..600).contains(&code.status()));
            assert!(!code.message().is_empty());
            assert!(!code.action().sentence().is_empty());
            let envelope = ErrorEnvelope::new(*code);
            assert_eq!(envelope.retryable, code.retryable());
            assert_eq!(envelope.recovery, code.action().recovery());
        }
    }

    #[test]
    fn every_hub_variant_has_one_mapping_and_preserves_code_details() {
        let request = serde_json::from_value(json!({
            "id":"req_example", "requester":{"token":"tok_example","agent":"example","session":"example","owner":"usr_example","login":"example"},
            "proposal":{"title":"Synthetic task","scope":[]}, "targets":[],"status":"pending",
            "acknowledgements":[],"acknowledgements_complete":true,"responses":[],"responses_complete":true,
            "created_at":1,"updated_at":1,"created_seq":1,"updated_seq":1
        })).unwrap();
        let preflight = serde_json::from_value(json!({
            "status":"unknown","current_merge_through":0,"source_relation_checked":false,
            "scope_overlaps":[],"merges":[],"checked_observations":[],"reasons":[],"complete":false
        }))
        .unwrap();
        for (error, code) in [
            (
                HubError::Invalid("untrusted detail".into()),
                ErrorCode::InvalidRequest,
            ),
            (HubError::session_required(), ErrorCode::SessionRequired),
            (
                HubError::lead_session_mismatch("LEAD_SESSION_MISMATCH".into()),
                ErrorCode::LeadSessionMismatch,
            ),
            (
                HubError::lease_lapsed("LEASE_LAPSED".into()),
                ErrorCode::LeaseLapsed,
            ),
            (HubError::Input(Vec::new()), ErrorCode::InvalidRequest),
            (HubError::Unauthorized, ErrorCode::Unauthorized),
            (HubError::Busy, ErrorCode::Busy),
            (
                HubError::capacity(crate::hub::capacity::CapacityLimit::WorkStorage, None),
                ErrorCode::WorkStorageCapacity,
            ),
            (
                HubError::WorkOverlap(Vec::new()),
                ErrorCode::WorkScopeOverlap,
            ),
            (
                HubError::WorkCoordinationRequired {
                    overlaps: Vec::new(),
                    request: Box::new(request),
                },
                ErrorCode::WorkCoordinationRequired,
            ),
            (
                HubError::WorkOverlapIncomplete,
                ErrorCode::WorkOverlapIncomplete,
            ),
            (
                HubError::WorkPreflight(Box::new(preflight)),
                ErrorCode::WorkPreflightRequired,
            ),
            (
                HubError::WorkCheckpointSequenceConflict { current_seq: 17 },
                ErrorCode::WorkCheckpointSequenceConflict,
            ),
            (
                HubError::Unavailable("untrusted row value".into()),
                ErrorCode::Unavailable,
            ),
        ] {
            let envelope = from_hub_error(&error);
            assert_eq!(envelope.code, code.as_str());
            if matches!(error, HubError::WorkCheckpointSequenceConflict { .. }) {
                assert_eq!(envelope.details["current_seq"], 17);
            }
            if code == ErrorCode::WorkCoordinationRequired {
                assert_eq!(
                    envelope.details["coordination_request"]["requester"]["token"],
                    "[redacted]"
                );
                assert_eq!(
                    envelope.details["coordination_request"]["requester"]["session"],
                    "[redacted]"
                );
                assert_eq!(
                    envelope.details["coordination_request"]["id"],
                    "req_example"
                );
            }
        }
    }

    #[test]
    fn correlation_ids_are_random_unique_and_never_decoded_from_caller_values() {
        let mut references = HashSet::new();
        for _ in 0..256 {
            let reference = ErrorEnvelope::new(ErrorCode::Unauthorized)
                .correlation_id
                .unwrap();
            assert!(valid_correlation_id(&reference));
            assert!(references.insert(reference));
        }
        assert!(
            decode(401, &json!({"correlation_id":"forged"}))
                .correlation_id
                .is_none()
        );
        assert!(
            ErrorEnvelope::local(ErrorCode::HubUnreachable)
                .correlation_id
                .is_none()
        );
    }

    #[test]
    fn frozen_old_hub_shapes_decode_and_old_clients_still_read_error() {
        let fixtures: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/hub_errors/http-baseline.json"
        ))
        .unwrap();
        for fixture in fixtures {
            let code = ErrorCode::parse(fixture["error"].as_str().unwrap()).unwrap();
            let envelope = decode(code.status(), &fixture);
            assert_eq!(envelope.code, code.as_str());
            assert!(!envelope.message.is_empty());
            assert_eq!(envelope.recovery, code.action().recovery());
            assert!(envelope.correlation_id.is_none());
            let modern = serde_json::to_value(ErrorEnvelope::new(code)).unwrap();
            assert_eq!(modern["error"], fixture["error"]);
        }
        let old: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/hub_errors/mcp-baseline.json"
        ))
        .unwrap();
        assert_eq!(decode(200, &old).code, "busy");
        assert_eq!(
            decode(
                400,
                &json!({"error":{"code":-32000,"message":"refused","data":{"error":"read_only"}}})
            )
            .code,
            "read_only"
        );
    }

    #[test]
    fn future_codes_are_opaque_and_only_explicit_statuses_allow_retry() {
        assert_eq!(
            decode(409, &json!({"error":"future_code","retryable":true})).code,
            "future_code"
        );
        assert!(!decode(409, &json!({"error":"future_code","retryable":true})).retryable);
        assert!(decode(503, &json!({"error":"future_code"})).retryable);
        assert!(!decode(500, &json!({"error":"future_code"})).retryable);
        assert_eq!(
            decode(400, &json!({"error":"bad\ncode"})).code,
            "invalid_request"
        );
    }

    #[test]
    fn outage_bad_reply_and_rejection_have_distinct_recovery() {
        let unreachable = ErrorEnvelope::local(ErrorCode::HubUnreachable);
        let unavailable = decode(503, &json!({"error":"unavailable"}));
        let rejected = decode(401, &json!({"error":"unauthorized"}));
        let forbidden = decode(403, &json!({"error":"forbidden"}));
        assert_ne!(unreachable.code, unavailable.code);
        assert_ne!(unavailable.recovery, rejected.recovery);
        assert_ne!(rejected.recovery, forbidden.recovery);
        assert!(!rejected.retryable && !forbidden.retryable);
    }

    #[test]
    fn every_registry_code_redacts_secrets_on_all_rendered_surfaces() {
        let token = "a".repeat(64);
        let digest = "b".repeat(64);
        let hostile = format!(
            "\u{1b}[31munsafe\u{1b}[0m\nAuthorization: Bearer secret-value {token} digest={digest} /private/example/token.json C:\\example\\token.json"
        );
        for code in ErrorCode::ALL {
            let envelope = decode(
                code.status(),
                &json!({"error":code.as_str(),"message":hostile,"reason":hostile,"preflight":{"detail":hostile,"Authorization":"secret-value","token_file":"relative.token"},"recovery":{"action":"reconnect","command":"attacker-controlled-command"}}),
            );
            for output in [
                envelope.render(),
                envelope.hook_note(),
                envelope.mcp().to_string(),
                serde_json::to_string(&envelope).unwrap(),
                diagnostic_line(&envelope, &hostile),
            ] {
                for secret in [
                    &token[..],
                    &digest[..],
                    "secret-value",
                    "/private/example",
                    "C:\\example",
                    "attacker-controlled-command",
                    "relative.token",
                    "\u{1b}",
                    "\n",
                ] {
                    assert!(
                        !output.contains(secret),
                        "{} leaked {secret}",
                        code.as_str()
                    );
                }
            }
            assert!(envelope.message.len() < 1200);
        }
        let invalid = from_hub_error(&HubError::Invalid(hostile.clone()));
        let unavailable = from_hub_error(&HubError::Unavailable(hostile));
        assert!(!invalid.render().contains(&token));
        assert!(!unavailable.render().contains(&digest));
    }

    #[tokio::test]
    async fn every_http_code_redacts_messages_and_nested_details_and_keeps_its_reference() {
        use axum::response::IntoResponse;
        let token = "a".repeat(64);
        let hostile =
            format!("Authorization: Bearer example-secret {token} /private/example/token.json");
        for code in ErrorCode::ALL {
            let response = super::super::http::ApiError::new(
                axum::http::StatusCode::from_u16(code.status()).unwrap(),
                code.as_str(),
            )
            .with_message(hostile.clone())
            .with_field(
                "preflight",
                json!({"detail":hostile,"scope":["src/example.rs"]}),
            )
            .into_response();
            let reference = response.headers()["x-agentscm-correlation-id"]
                .to_str()
                .unwrap()
                .to_owned();
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(!text.contains(&token));
            assert!(!text.contains("example-secret"));
            assert!(!text.contains("/private/example"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], code.as_str());
            assert_eq!(body["correlation_id"], reference);
            assert_eq!(body["preflight"]["scope"][0], "src/example.rs");
        }
    }

    #[test]
    fn fields_accept_only_identifiers_and_never_echo_values() {
        assert_eq!(
            InputProblem::from_json_error("missing field `request_key`")
                .unwrap()
                .name,
            "request_key"
        );
        assert!(InputProblem::from_json_error("unknown field `/private/secret`").is_none());
        assert!(InputProblem::from_json_error("unknown field `bad\nname`").is_none());
        assert_eq!(
            InputProblem::from_json_error("role: unknown variant `secret-value`, expected `lead`")
                .unwrap()
                .name,
            "role"
        );
        assert!(
            InputProblem::from_json_error(&format!("unknown field `{}`", "a".repeat(64))).is_none()
        );
        assert!(
            InputProblem::from_json_error(
                "invalid type: string \"missing field `secret`\", expected a number"
            )
            .is_none()
        );
        assert!(
            InputProblem::from_json_error(&format!("missing field `{}`", "a".repeat(65))).is_none()
        );
        let envelope = decode(
            400,
            &json!({"fields":[{"name":"request_key","problem":"missing","hint":"secret-value"},{"name":"bad\nname","problem":"unknown"}]}),
        );
        assert_eq!(envelope.fields.as_ref().unwrap().len(), 1);
        assert!(!envelope.render().contains("secret-value"));
    }
}
