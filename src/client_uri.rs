//! Strict `agentscm://connect?hub=<origin>` URI parsing, origin trust classification,
//! and macOS MDM `HubURL` managed-preference reading for the Sentinel deep-link flow.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::net::IpAddr;
use std::path::Path;

use agentscm::{Error, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};

const MAX_URI_BYTES: usize = 2048;
const MAX_ORIGIN_BYTES: usize = 512;
const MAX_CONFIG_FILE_BYTES: u64 = 64 * 1024;
const MAX_PLIST_BYTES: u64 = 64 * 1024;

/// Primary macOS MDM managed preference plist path.
pub const MACOS_MANAGED_PLIST: &str = "/Library/Managed Preferences/dev.agentscm.sentinel.plist";

/// Fallback macOS system preference plist path.
pub const MACOS_PREFERENCES_PLIST: &str = "/Library/Preferences/dev.agentscm.sentinel.plist";

fn invalid(message: &str) -> Error {
    Error::Invalid(message.to_owned())
}

/// Trust classification for a validated Hub origin from an `agentscm://connect` URI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginTrust {
    TrustedFirstParty,
    TrustedMdm,
    TrustedKnownSession,
    RequiresConfirmation,
}

impl OriginTrust {
    /// Returns `true` when the origin may proceed without an explicit confirmation prompt.
    pub fn is_auto_trusted(self) -> bool {
        matches!(
            self,
            Self::TrustedFirstParty | Self::TrustedMdm | Self::TrustedKnownSession
        )
    }
}

/// Outcome status for evaluating an `agentscm://connect?hub=<origin>` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectUriStatus {
    Ready,
    ConfirmationRequired,
}

/// Sanitized result of parsing and evaluating an `agentscm://connect?hub=<origin>` URI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectUriOutcome {
    pub origin: String,
    pub trust: OriginTrust,
    pub status: ConnectUriStatus,
    pub message: String,
}

/// Parses an `agentscm://connect?hub=<origin>` deep link and returns the canonical Hub origin.
///
/// Rejects:
/// - Any scheme other than `agentscm` or host other than `connect`
/// - Any path segments, port, userinfo, or fragment on the deep-link URI
/// - Missing, empty, or duplicate `hub` query parameters, or any extra query parameters
///   (so raw secrets/tokens/codes cannot be smuggled in query params)
/// - Control characters, whitespace, or oversized URIs
/// - Invalid, non-HTTPS (except loopback IP literals `http://127.0.0.1` / `http://[::1]`),
///   or path/query/fragment/userinfo-bearing Hub origins
///
/// Error messages never echo the input URI or query values.
pub fn parse_connect_uri(raw: &str) -> Result<String> {
    if raw.len() > MAX_URI_BYTES {
        return Err(invalid("connect URI exceeds maximum length"));
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid("connect URI contains invalid characters"));
    }
    let parsed = Url::parse(raw).map_err(|_| invalid("invalid connect URI"))?;
    if parsed.scheme() != "agentscm" {
        return Err(invalid("connect URI must use the agentscm:// scheme"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid("connect URI must not contain credentials"));
    }
    if parsed.port().is_some() {
        return Err(invalid("connect URI must not specify a port"));
    }
    if !parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("connect"))
    {
        return Err(invalid("connect URI must target agentscm://connect"));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(invalid("connect URI must not contain a path"));
    }
    if parsed.fragment().is_some() {
        return Err(invalid("connect URI must not contain a fragment"));
    }
    if parsed.query().is_none() {
        return Err(invalid("connect URI is missing the hub query parameter"));
    }

    let mut hub_value: Option<String> = None;
    for (key, value) in parsed.query_pairs() {
        if key != "hub" {
            return Err(invalid("connect URI only allows the hub query parameter"));
        }
        if hub_value.is_some() {
            return Err(invalid("connect URI must specify hub exactly once"));
        }
        if value.is_empty() {
            return Err(invalid("connect URI hub parameter must not be empty"));
        }
        hub_value = Some(value.into_owned());
    }

    let hub = hub_value.ok_or_else(|| invalid("connect URI is missing the hub query parameter"))?;
    parse_hub_origin(&hub)
}

/// Validates and canonicalizes a Hub origin (`https://host[:port]`, or `http://` only for
/// a loopback IP literal such as `127.0.0.1` or `[::1]`, matching `forge_http::check_base_url`).
///
/// Rejects credentials/userinfo, paths (other than empty or a single trailing `/`),
/// query strings, fragments, backslashes, control characters, and whitespace.
pub fn parse_hub_origin(raw: &str) -> Result<String> {
    let bad = || {
        invalid(
            "hub origin must be https://host (or http:// only for a loopback IP) \
             without credentials, path, query, or fragment",
        )
    };
    if raw.is_empty()
        || raw.len() > MAX_ORIGIN_BYTES
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(bad());
    }

    // Reject path segments before URL normalization collapses `/foo/..` to `/`.
    let (_, after_scheme) = raw.split_once("://").ok_or_else(bad)?;
    if let Some((_, after_slash)) = after_scheme.split_once('/')
        && !after_slash.is_empty()
    {
        return Err(bad());
    }

    let parsed = Url::parse(raw).map_err(|_| bad())?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(bad());
    }

    let host = parsed.host_str().ok_or_else(bad)?;
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return Err(bad());
    }

    let host_ok = match parsed.scheme() {
        "https" => true,
        "http" => host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        _ => false,
    };
    if !host_ok {
        return Err(bad());
    }

    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Returns `true` for first-party AgentSCM origins (`https://app.agentscm.ai` and
/// `https://*.agentscm.dev` on the default HTTPS port).
fn is_first_party_origin(canonical_origin: &str) -> bool {
    let Ok(parsed) = Url::parse(canonical_origin) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.port().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host == "app.agentscm.ai" {
        return true;
    }
    let Some(sub) = host.strip_suffix(".agentscm.dev") else {
        return false;
    };
    !sub.is_empty()
        && !sub.starts_with('.')
        && !sub.ends_with('.')
        && !sub.contains("..")
        && sub
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// Classifies a Hub origin against first-party rules, an optional MDM `HubURL`, and known origins.
pub fn classify_origin(
    origin: &str,
    mdm_hub_url: Option<&str>,
    known_origins: &[String],
) -> OriginTrust {
    let Ok(canonical) = parse_hub_origin(origin) else {
        return OriginTrust::RequiresConfirmation;
    };
    if is_first_party_origin(&canonical) {
        return OriginTrust::TrustedFirstParty;
    }
    if let Some(mdm) = mdm_hub_url
        && parse_hub_origin(mdm).ok().as_deref() == Some(canonical.as_str())
    {
        return OriginTrust::TrustedMdm;
    }
    if known_origins
        .iter()
        .any(|known| parse_hub_origin(known).ok().as_deref() == Some(canonical.as_str()))
    {
        return OriginTrust::TrustedKnownSession;
    }
    OriginTrust::RequiresConfirmation
}

/// Classifies a Hub origin using the live MDM preference and saved sessions/connections in `config_dir`.
pub fn classify_origin_for_config(origin: &str, config_dir: &Path) -> OriginTrust {
    let mdm = read_mdm_hub_url();
    let known = known_origins_in(config_dir);
    classify_origin(origin, mdm.as_deref(), &known)
}

/// Parses and evaluates a deep-link URI against an explicit MDM URL and known-origins list.
pub fn evaluate_connect_uri_with(
    uri: &str,
    mdm_hub_url: Option<&str>,
    known_origins: &[String],
    confirmed: bool,
) -> Result<ConnectUriOutcome> {
    let origin = parse_connect_uri(uri)?;
    let trust = classify_origin(&origin, mdm_hub_url, known_origins);
    let (status, message) = if trust.is_auto_trusted() {
        (
            ConnectUriStatus::Ready,
            format!(
                "trusted Hub origin ({}) ready for sign-in",
                trust_label(trust)
            ),
        )
    } else if confirmed {
        (
            ConnectUriStatus::Ready,
            "explicitly confirmed Hub origin ready for sign-in".to_owned(),
        )
    } else {
        (
            ConnectUriStatus::ConfirmationRequired,
            format!("unknown Hub origin {origin} requires explicit confirmation before connecting"),
        )
    };
    Ok(ConnectUriOutcome {
        origin,
        trust,
        status,
        message,
    })
}

/// Parses and evaluates a deep-link URI using the live MDM preference and saved config in `config_dir`.
pub fn evaluate_connect_uri(
    uri: &str,
    config_dir: &Path,
    confirmed: bool,
) -> Result<ConnectUriOutcome> {
    let mdm = read_mdm_hub_url();
    let known = known_origins_in(config_dir);
    evaluate_connect_uri_with(uri, mdm.as_deref(), &known, confirmed)
}

fn trust_label(trust: OriginTrust) -> &'static str {
    match trust {
        OriginTrust::TrustedFirstParty => "first-party",
        OriginTrust::TrustedMdm => "MDM-managed",
        OriginTrust::TrustedKnownSession => "known session",
        OriginTrust::RequiresConfirmation => "untrusted",
    }
}

/// Reads the MDM-configured `HubURL` from macOS managed preferences (with system preferences fallback).
pub fn read_mdm_hub_url() -> Option<String> {
    if std::env::consts::OS != "macos" {
        return None;
    }
    read_mdm_hub_url_from_paths(&[
        Path::new(MACOS_MANAGED_PLIST),
        Path::new(MACOS_PREFERENCES_PLIST),
    ])
}

enum ReadFileOutcome {
    NotFound,
    Invalid,
    Ok(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
enum PlistLookup {
    Found(String),
    Missing,
    Invalid,
}

/// Reads `HubURL` from an ordered list of plist paths, returning the first valid origin.
///
/// Fails closed (`None`) if a higher-priority plist exists on disk yet is a symlink,
/// unreadable, oversized, malformed, fails binary conversion, or defines `HubURL` with a
/// non-string or invalid origin value.
pub fn read_mdm_hub_url_from_paths(paths: &[&Path]) -> Option<String> {
    for path in paths {
        let bytes = match read_bounded_file(path, MAX_PLIST_BYTES) {
            ReadFileOutcome::NotFound => continue,
            ReadFileOutcome::Invalid => return None,
            ReadFileOutcome::Ok(bytes) => bytes,
        };
        match extract_plist_hub_url(&bytes) {
            PlistLookup::Found(raw_url) => return parse_hub_origin(raw_url.trim()).ok(),
            PlistLookup::Missing => continue,
            PlistLookup::Invalid => return None,
        }
    }
    None
}

fn read_bounded_file(path: &Path, limit: u64) -> ReadFileOutcome {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return ReadFileOutcome::Invalid;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return ReadFileOutcome::NotFound,
            Err(_) => return ReadFileOutcome::Invalid,
        }
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ReadFileOutcome::NotFound,
        Err(_) => return ReadFileOutcome::Invalid,
    };
    let Ok(meta) = file.metadata() else {
        return ReadFileOutcome::Invalid;
    };
    if !meta.is_file() || meta.len() > limit {
        return ReadFileOutcome::Invalid;
    }
    let mut buf = Vec::new();
    if file.take(limit + 1).read_to_end(&mut buf).is_err() || buf.len() as u64 > limit {
        return ReadFileOutcome::Invalid;
    }
    ReadFileOutcome::Ok(buf)
}

fn extract_plist_hub_url(bytes: &[u8]) -> PlistLookup {
    if bytes.starts_with(b"bplist00") {
        return read_binary_plist_hub_url(bytes);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return PlistLookup::Invalid;
    };
    lookup_xml_plist_string_key(text, "HubURL")
}

fn read_binary_plist_hub_url(bytes: &[u8]) -> PlistLookup {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if std::env::consts::OS != "macos" {
        return PlistLookup::Invalid;
    }

    let Ok(mut child) = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return PlistLookup::Invalid;
    };

    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return PlistLookup::Invalid;
        }
    };
    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return PlistLookup::Invalid;
        }
    };

    let mut xml_bytes = Vec::new();
    let (write_ok, read_ok) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let res = stdin.write_all(bytes);
            drop(stdin);
            res.is_ok()
        });
        let read_res = stdout
            .by_ref()
            .take(MAX_PLIST_BYTES + 1)
            .read_to_end(&mut xml_bytes)
            .is_ok();
        let write_res = writer.join().unwrap_or(false);
        (write_res, read_res)
    });

    if xml_bytes.len() as u64 > MAX_PLIST_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        return PlistLookup::Invalid;
    }
    let Ok(status) = child.wait() else {
        return PlistLookup::Invalid;
    };
    if !write_ok || !read_ok || !status.success() {
        return PlistLookup::Invalid;
    }
    let Ok(xml) = std::str::from_utf8(&xml_bytes) else {
        return PlistLookup::Invalid;
    };
    lookup_xml_plist_string_key(xml, "HubURL")
}

/// Pure-Rust XML plist extractor for a top-level `<dict>` `<key>...</key><string>...</string>` pair.
///
/// Tracks nested `<dict>` and `<array>` depth so nested keys cannot shadow top-level keys.
pub fn parse_xml_plist_string_key(xml: &str, target_key: &str) -> Option<String> {
    match lookup_xml_plist_string_key(xml, target_key) {
        PlistLookup::Found(value) => Some(value),
        PlistLookup::Missing | PlistLookup::Invalid => None,
    }
}

fn lookup_xml_plist_string_key(xml: &str, target_key: &str) -> PlistLookup {
    let bytes = xml.as_bytes();
    let mut pos = 0;
    let mut in_plist = false;
    let mut saw_plist_close = false;
    let mut saw_root_dict = false;
    let mut dict_depth: usize = 0;
    let mut array_depth: usize = 0;
    let mut matched_key = false;

    while pos < bytes.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            break;
        };
        let lt = pos + rel_lt;
        let rest = &xml[lt..];

        if rest.starts_with("<!--") {
            let Some(end) = rest.find("-->") else {
                return PlistLookup::Invalid;
            };
            pos = lt + end + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let Some(end) = rest.find("]]>") else {
                return PlistLookup::Invalid;
            };
            pos = lt + end + 3;
            continue;
        }
        if rest.starts_with("<?") {
            let Some(end) = rest.find("?>") else {
                return PlistLookup::Invalid;
            };
            pos = lt + end + 2;
            continue;
        }
        if rest.starts_with("<!") {
            let Some(end) = rest.find('>') else {
                return PlistLookup::Invalid;
            };
            pos = lt + end + 1;
            continue;
        }

        let Some(rel_gt) = rest.find('>') else {
            return PlistLookup::Invalid;
        };
        let tag_body = rest[1..rel_gt].trim();
        let after_tag = lt + rel_gt + 1;
        let self_closing = tag_body.ends_with('/');
        let closing = tag_body.starts_with('/');
        let name = tag_body
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");

        if !in_plist {
            if !closing && name == "plist" {
                in_plist = true;
            }
            pos = after_tag;
            continue;
        }

        if closing && name == "plist" {
            saw_plist_close = true;
            break;
        }

        if !closing && !self_closing {
            match name {
                "dict" => {
                    if matched_key {
                        // Target key mapped to a nested dict rather than a string.
                        return PlistLookup::Invalid;
                    }
                    if dict_depth == 0 && array_depth == 0 {
                        saw_root_dict = true;
                    }
                    dict_depth += 1;
                    pos = after_tag;
                    continue;
                }
                "array" => {
                    if matched_key {
                        return PlistLookup::Invalid;
                    }
                    array_depth += 1;
                    pos = after_tag;
                    continue;
                }
                "key" if dict_depth == 1 && array_depth == 0 => {
                    let Some(close) = xml[after_tag..].find("</key>") else {
                        return PlistLookup::Invalid;
                    };
                    let Some(key_text) = extract_xml_text(&xml[after_tag..after_tag + close])
                    else {
                        return PlistLookup::Invalid;
                    };
                    matched_key = key_text.trim() == target_key;
                    pos = after_tag + close + "</key>".len();
                    continue;
                }
                "string" if dict_depth == 1 && array_depth == 0 && matched_key => {
                    let Some(close) = xml[after_tag..].find("</string>") else {
                        return PlistLookup::Invalid;
                    };
                    let Some(val) = extract_xml_text(&xml[after_tag..after_tag + close]) else {
                        return PlistLookup::Invalid;
                    };
                    return PlistLookup::Found(val);
                }
                _ => {
                    if matched_key && dict_depth == 1 && array_depth == 0 {
                        // Target key mapped to a non-string value.
                        return PlistLookup::Invalid;
                    }
                    pos = after_tag;
                    continue;
                }
            }
        } else if self_closing {
            if name == "dict" && dict_depth == 0 && array_depth == 0 {
                saw_root_dict = true;
            }
            if matched_key && dict_depth == 1 && array_depth == 0 {
                if name == "string" {
                    return PlistLookup::Found(String::new());
                }
                return PlistLookup::Invalid;
            }
            pos = after_tag;
        } else {
            match name {
                "dict" => {
                    if dict_depth == 0 {
                        return PlistLookup::Invalid;
                    }
                    dict_depth -= 1;
                    matched_key = false;
                }
                "array" => {
                    if array_depth == 0 {
                        return PlistLookup::Invalid;
                    }
                    array_depth -= 1;
                    matched_key = false;
                }
                _ => {}
            }
            pos = after_tag;
        }
    }

    if in_plist && saw_plist_close && saw_root_dict && dict_depth == 0 && array_depth == 0 {
        PlistLookup::Missing
    } else {
        PlistLookup::Invalid
    }
}

fn extract_xml_text(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(cdata_start) = rest.find("<![CDATA[") {
        out.push_str(&unescape_xml(&rest[..cdata_start])?);
        let after_open = &rest[cdata_start + "<![CDATA[".len()..];
        let cdata_end = after_open.find("]]>")?;
        out.push_str(&after_open[..cdata_end]);
        rest = &after_open[cdata_end + "]]>".len()..];
    }
    out.push_str(&unescape_xml(rest)?);
    Some(out)
}

fn unescape_xml(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';')?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            num if num.starts_with('#') => {
                let code = num[1..].parse::<u32>().ok()?;
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Some(out)
}

#[derive(Deserialize)]
struct SessionsFile {
    #[serde(default)]
    sessions: Vec<HubField>,
}

#[derive(Deserialize)]
struct ConnectionsFile {
    #[serde(default)]
    connections: Vec<HubField>,
}

#[derive(Deserialize)]
struct HubField {
    hub: String,
}

/// Collects canonical Hub origins from saved sessions and client connections under `config_dir`
/// without reading or retaining any secrets.
pub fn known_origins_in(config_dir: &Path) -> Vec<String> {
    let agentscm_dir = config_dir.join("agentscm");
    let mut origins = BTreeSet::new();

    for name in ["hub-sessions.json", "sessions.json"] {
        if let ReadFileOutcome::Ok(bytes) =
            read_bounded_file(&agentscm_dir.join(name), MAX_CONFIG_FILE_BYTES)
            && let Ok(file) = serde_json::from_slice::<SessionsFile>(&bytes)
        {
            for entry in file.sessions {
                if let Ok(canonical) = parse_hub_origin(&entry.hub) {
                    origins.insert(canonical);
                }
            }
        }
    }

    if let ReadFileOutcome::Ok(bytes) = read_bounded_file(
        &agentscm_dir.join("hub-session.json"),
        MAX_CONFIG_FILE_BYTES,
    ) && let Ok(entry) = serde_json::from_slice::<HubField>(&bytes)
        && let Ok(canonical) = parse_hub_origin(&entry.hub)
    {
        origins.insert(canonical);
    }

    if let ReadFileOutcome::Ok(bytes) = read_bounded_file(
        &agentscm_dir.join("connections.json"),
        MAX_CONFIG_FILE_BYTES,
    ) && let Ok(file) = serde_json::from_slice::<ConnectionsFile>(&bytes)
    {
        for entry in file.connections {
            if let Ok(canonical) = parse_hub_origin(&entry.hub) {
                origins.insert(canonical);
            }
        }
    }

    origins.into_iter().collect()
}

#[cfg(test)]
#[path = "client_uri_test.rs"]
mod tests;
