//! Handoffs: an agent whose edit was refused asks the session holding the file to hand it over;
//! the holder answers once. The backends run the SQL; the shared decisions are here.
use serde_json::json;

use super::advice::{ascii, session_kind};
use super::intent::{Intent, display, display_all, spec_key};
use super::session::{HOLD_CAP_SECONDS, Held, SessionCall, never_hold, same_agent};
use super::store::{Event, new_id, session_key};
use super::work::WorkItem;
use super::work_transition::{WorkTransitionKind, WorkTransitionRequest};
use super::{HubError, Result};

const MAX_NOTE_CHARS: usize = 200;
/// Open requests per requesting session, and per held file.
pub(super) const MAX_OPEN: usize = 3;
/// Handoff lines one touch delivers per side; the rest wait for the next touch.
pub(super) const PER_TOUCH: i64 = 8;

/// Who made a request or gave an answer: the agent itself, or the person who owns it, acting for
/// it on the Hub's web pages, from a Slack button or through a connected app. The record says
/// which, so an answer is never passed off as the agent's own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Via {
    #[default]
    Agent,
    Hub,
    /// Only answers: Slack files no requests.
    Slack,
}

impl Via {
    pub(super) fn hub(self) -> bool {
        self == Self::Hub
    }

    pub(super) fn slack(self) -> bool {
        self == Self::Slack
    }

    /// From the two stored flags.
    pub(super) fn stored(hub: bool, slack: bool) -> Self {
        match (hub, slack) {
            (_, true) => Self::Slack,
            (true, false) => Self::Hub,
            (false, false) => Self::Agent,
        }
    }

    /// What an event's `via` says, absent for the agent itself.
    pub(super) fn tag(self) -> Option<&'static str> {
        match self {
            Self::Agent => None,
            Self::Hub => Some("hub"),
            Self::Slack => Some("slack"),
        }
    }
}

/// A session named without its id: `key` is `store::session_key` and `kind` the brand of the
/// agent connected through a hook, `None` when that is not known (no hook, or the session's row
/// has ended).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRef {
    pub key: String,
    pub kind: Option<String>,
}

impl SessionRef {
    pub(super) fn new(token: &str, session: &str, via: &[String]) -> Self {
        Self {
            key: session_key(token, session),
            kind: session_kind(via),
        }
    }

    /// `via` is the stored JSON array of the session's row, `None` when no row is left.
    pub(super) fn stored(token: &str, session: &str, via: Option<&str>) -> Self {
        let via: Vec<String> = via
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        Self::new(token, session, &via)
    }

    fn json(&self) -> serde_json::Value {
        json!({"key": self.key, "kind": self.kind})
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    Requested {
        holder: Intent,
    },
    /// Nobody else holds the file now: a retry of the edit passes.
    NotHeld,
    /// No session holds the file, but another live Work reserves it, so a start or an edit
    /// that needs it is still refused: its lead answers a coordination request instead.
    Reserved {
        work_id: String,
        lead: super::coordination::CoordinationAgent,
    },
    /// The asking session holds it.
    Yours,
    AlreadyAsked {
        holder: Intent,
    },
    TooMany,
}

/// The requester is `(agent, login)`, with its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answered {
    Granted {
        requester: (String, String),
        session: SessionRef,
    },
    Declined {
        requester: (String, String),
        session: SessionRef,
    },
    NoRequest,
    /// The holder no longer holds the file; the request lapsed.
    NotHeld,
}

/// A handoff line for the touched session: `kind` is `request` (to the holder), `grant` or
/// `decline`, `lapse` or `lapse_held` (to the requester); `agent` and `login` are the other side's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffNote {
    pub kind: &'static str,
    pub path: String,
    pub agent: String,
    pub login: String,
    pub note: Option<String>,
    /// A decline's reason.
    pub reason: Option<String>,
    /// The touched session's name.
    pub session: String,
    /// The other side's session.
    pub other: SessionRef,
    /// Whether the other side's person asked or answered from the Hub's web pages or Slack, not
    /// their agent.
    pub via: Via,
    /// For an answer: the branch and base the holder's intent or Work recorded, if any.
    pub branch: Option<String>,
    pub base: Option<String>,
}

/// One handoff as its owner sees it on the Hub's web pages: either side may be their agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffView {
    pub id: String,
    pub path: String,
    /// `pending`, `granted`, `declined` or `lapsed` (a pending request past the hold cap).
    pub state: &'static str,
    pub note: Option<String>,
    /// The holder's decline reason.
    pub reply: Option<String>,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    /// The holder's session has been told of the request / the requester of the answer.
    pub holder_told: bool,
    pub requester_told: bool,
    pub asked_via_hub: bool,
    pub answered_via_hub: bool,
    pub answered_via_slack: bool,
    pub requester: HandoffParty,
    pub holder: HandoffParty,
}

/// An agent session on one side of a handoff, with its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffParty {
    pub token: String,
    pub session: String,
    pub key: String,
    /// The session's agent brand, `None` when not known.
    pub kind: Option<String>,
    pub agent: String,
    pub owner: String,
    pub login: String,
}

impl HandoffParty {
    /// From `(token, session, the session row's via)` and `(agent, owner, login)`.
    pub(super) fn stored(
        (token, session, via): (String, String, Option<String>),
        (agent, owner, login): (String, String, String),
    ) -> Self {
        let SessionRef { key, kind } = SessionRef::stored(&token, &session, via.as_deref());
        Self {
            token,
            session,
            key,
            kind,
            agent,
            owner,
            login,
        }
    }
}

/// A stored request's state, with a pending one past the hold cap shown as lapsed.
pub(super) fn view_state(state: &str, created_at: i64, now: i64) -> &'static str {
    match state {
        "granted" => "granted",
        "declined" => "declined",
        "pending" if created_at > cutoff(now) => "pending",
        _ => "lapsed",
    }
}

/// An open request as the answering backend reads it.
pub(super) struct Request {
    pub id: String,
    pub requester_token: String,
    pub requester_session: String,
    pub requester: SessionRef,
    pub holder_session: String,
    /// The hold the request was made to: a session intent or a Work (`hub_handoffs.holder_intent`).
    pub holder_hold: String,
    /// The requester's token name and owner login.
    pub agent: String,
    pub login: String,
}

/// The index key of a file a session can hold.
pub(super) fn file_key(path: &str) -> Result<String> {
    let key = spec_key(path)?;
    if key.ends_with('/') || never_hold(&key) {
        return Err(HubError::Invalid(
            "path must be one file that sessions hold".into(),
        ));
    }
    Ok(key)
}

pub(super) fn clean_note(note: Option<&str>) -> Option<String> {
    note.map(|note| ascii(note, MAX_NOTE_CHARS))
        .filter(|note| !note.is_empty())
}

/// Requests created at or before this are lapsed.
pub(super) fn cutoff(now: i64) -> i64 {
    now - HOLD_CAP_SECONDS
}

pub(super) enum Verdict {
    Yours,
    NotHeld,
    AlreadyAsked(Intent),
    TooMany,
    Request(Intent),
}

/// `holders` are the live intents holding the file (the asker's own included); `token` and
/// `via` (JSON) are the asker's; `own` is the asker's intent; `asked` are the intents this
/// session has open requests to for the file; `open` is the session's open requests in all;
/// `queued` are the intents all requesters have open requests to for the file.
pub(super) fn judge(
    mut holders: Vec<Intent>,
    (token, via): (&str, &str),
    own: Option<&str>,
    (asked, open, queued): (&[String], usize, &[String]),
) -> Verdict {
    let mine = holders.iter().any(|intent| Some(intent.id.as_str()) == own);
    // Only other session intents hand files over, and not to the same agent: an asker that
    // announced the file itself (agentscm_start with paths) can still ask its other holder.
    let via: Vec<String> = serde_json::from_str(via).unwrap_or_default();
    holders.retain(|intent| {
        Some(intent.id.as_str()) != own
            && !intent.via.is_empty()
            && !same_agent(token, &via, intent)
    });
    holders.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let Some(holder) = holders.into_iter().next() else {
        return if mine {
            Verdict::Yours
        } else {
            Verdict::NotHeld
        };
    };
    if asked.contains(&holder.id) {
        Verdict::AlreadyAsked(holder)
    } else if open >= MAX_OPEN || queued.iter().filter(|id| **id == holder.id).count() >= MAX_OPEN {
        Verdict::TooMany
    } else {
        Verdict::Request(holder)
    }
}

/// Whether the holder's intent still holds `key`.
pub(super) fn still_holds(held: &Held, key: &str) -> bool {
    held.keys.iter().any(|held| held == key)
}

/// The display specs left in the holder's intent once `key` is handed over.
pub(super) fn remaining(held: &Held, key: &str) -> Vec<String> {
    display_all(held.keys.iter().filter(|held| *held != key))
}

/// The requester's side of a grant: the file joins its session as a touch would add it, under a
/// connection mode the session already has so no mode is gained.
pub(super) fn grant_call(session: &str, key: &str, via_json: Option<&str>) -> SessionCall {
    let via = via_json
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .and_then(|via| via.into_iter().next());
    SessionCall {
        session: Some(session.to_owned()),
        via: via.unwrap_or_else(|| "mcp".into()),
        task: None,
        paths: vec![key.to_owned()],
        deny: false,
        report: false,
    }
}

/// The holder Work's side of a grant: its lead releases the file, or the whole reservation when
/// the file was all it held.
pub(super) fn grant_release(
    item: &WorkItem,
    session: &str,
    key: &str,
    whole: bool,
) -> Result<WorkTransitionRequest> {
    Ok(WorkTransitionRequest {
        work_id: item.id.clone(),
        operation_id: new_id("op")?,
        generation: item.generation,
        expected_updated_seq: item.updated_seq,
        session: Some(session.to_owned()),
        transition: if whole {
            WorkTransitionKind::Release
        } else {
            WorkTransitionKind::ReleasePaths
        },
        reason: "Handed the file over on request.".into(),
        superseded_by: None,
        participants: Vec::new(),
        paths: if whole {
            Vec::new()
        } else {
            vec![display(key)]
        },
    })
}

/// The note kind of a decided request.
/// A lapsed request is `lapse_held` when another session holds the file now.
pub(super) fn answer_kind(state: &str, held_now: bool) -> &'static str {
    if state == "granted" {
        "grant"
    } else if state == "lapsed" {
        if held_now { "lapse_held" } else { "lapse" }
    } else {
        "decline"
    }
}

impl Event {
    pub(super) fn handoff_request(
        token: &str,
        request: &str,
        session: &str,
        path: &str,
        note: Option<&str>,
        holder: &Intent,
        (auto, via): (bool, Via),
    ) -> Result<Self> {
        let to_session = holder
            .session
            .as_deref()
            .map(|session| SessionRef::new(&holder.token, session, &holder.via).json());
        let mut data = json!({"request": request, "paths": [path], "note": note, "session": session,
            "auto": auto,
            "to": {"agent": holder.agent, "login": holder.owner.login, "session": to_session}});
        if let Some(via) = via.tag() {
            data["via"] = json!(via);
        }
        Self::new("handoff_request", token, data)
    }

    /// `kind` is `handoff_grant` or `handoff_decline`; the subject is the holder's token.
    pub(super) fn handoff_answer(
        kind: &'static str,
        holder: &str,
        session: &str,
        path: &str,
        request: &Request,
        reason: Option<&str>,
        via: Via,
    ) -> Result<Self> {
        let mut data = json!({"request": request.id, "paths": [path], "session": session,
            "from": {"agent": request.agent, "login": request.login, "token": request.requester_token,
                "session": request.requester.json()},
            "reason": reason});
        if let Some(via) = via.tag() {
            data["via"] = json!(via);
        }
        Self::new(kind, holder, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::advice::test_intent;

    fn holder(id: &str, created_at: i64, via: &[&str]) -> Intent {
        let mut intent = test_intent(id, "t", &["a.rs"]);
        intent.created_at = created_at;
        intent.via = via.iter().map(|via| (*via).to_owned()).collect();
        intent
    }

    #[test]
    fn only_files_that_sessions_hold_can_be_asked_for() {
        assert_eq!(file_key("src/a.rs").unwrap(), "src/a.rs");
        for bad in ["src/**", "Cargo.lock", "../x", "", "dist/a.js"] {
            assert!(file_key(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn notes_are_filtered_and_bounded() {
        assert_eq!(clean_note(None), None);
        assert_eq!(clean_note(Some(" \"`\n")), None);
        assert_eq!(
            clean_note(Some("need \"it\"\nnow")).as_deref(),
            Some("need it now")
        );
        let long = clean_note(Some(&"word ".repeat(100))).unwrap();
        assert!(long.len() <= 200 && long.ends_with("..."), "{long}");
    }

    #[test]
    fn the_verdict_follows_who_holds_and_what_was_asked() {
        let (a, b) = (
            holder("int_a", 5, &["mcp"]),
            holder("int_b", 3, &["hook:x"]),
        );
        let verdict = |holders: Vec<Intent>, own: Option<&str>, asked: &[&str], open| {
            let asked: Vec<String> = asked.iter().map(|id| (*id).to_owned()).collect();
            judge(
                holders,
                ("tok_x", r#"["hook:x"]"#),
                own,
                (&asked, open, &[]),
            )
        };
        // The oldest session holder is asked.
        let both = || vec![a.clone(), b.clone()];
        assert!(matches!(verdict(both(), None, &[], 0), Verdict::Request(h) if h.id == "int_b"));
        // Holding it too does not stop asking the other holder; holding it alone is Yours.
        assert!(
            matches!(verdict(both(), Some("int_a"), &[], 0), Verdict::Request(h) if h.id == "int_b")
        );
        assert!(matches!(
            verdict(vec![a.clone()], Some("int_a"), &[], 0),
            Verdict::Yours
        ));
        // An intent announced through the intent API has no session to ask.
        let rest = holder("int_c", 1, &[]);
        assert!(matches!(
            verdict(vec![rest], None, &[], 0),
            Verdict::NotHeld
        ));
        assert!(matches!(verdict(vec![], None, &[], 0), Verdict::NotHeld));
        assert!(
            matches!(verdict(both(), None, &["int_b"], 3), Verdict::AlreadyAsked(h) if h.id == "int_b")
        );
        assert!(matches!(
            verdict(both(), None, &["int_a"], 3),
            Verdict::TooMany
        ));
        assert!(matches!(verdict(both(), None, &[], 2), Verdict::Request(_)));
        // Three open requests to the holder, from anyone, are the cap.
        let queued = vec!["int_b".to_owned(); 3];
        assert!(matches!(
            judge(both(), ("tok_x", "[]"), None, (&[], 0, &queued)),
            Verdict::TooMany
        ));
        // The same agent (same token, an MCP-only side) is not a holder to ask.
        let mine = holder("int_d", 1, &["mcp"]);
        let token = mine.token.clone();
        assert!(matches!(
            judge(vec![mine], (&token, r#"["hook:x"]"#), None, (&[], 0, &[])),
            Verdict::NotHeld
        ));
    }

    #[test]
    fn a_grant_keeps_the_sessions_mode_and_the_holders_other_files() {
        let held = Held {
            id: "int_a".into(),
            keys: vec!["a.rs".into(), "d/".into(), "z.rs".into()],
            created_at: 0,
        };
        assert!(still_holds(&held, "a.rs") && !still_holds(&held, "b.rs"));
        assert_eq!(remaining(&held, "a.rs"), ["d/**", "z.rs"]);
        let call = grant_call("s1", "a.rs", Some(r#"["hook:claude"]"#));
        assert_eq!((call.via.as_str(), call.deny), ("hook:claude", false));
        assert_eq!(grant_call("s1", "a.rs", None).via, "mcp");
        assert_eq!(grant_call("s1", "a.rs", Some("[]")).via, "mcp");
    }
}
