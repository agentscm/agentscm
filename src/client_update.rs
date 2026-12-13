//! Ed25519-verified resident self-update from signed GitHub Releases, plus ledger-only pruning.

use std::path::{Path, PathBuf};

use agentscm::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::quickstart::manifest::acquire_lease_in;
#[cfg(unix)]
use crate::quickstart::manifest::{Manifest, acquire_lease_in_with_timeout_blocking};

/// Compiled-in 32-byte Ed25519 public key (lowercase hex) corresponding to `RELEASE_SIGNING_KEY`.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) const RELEASE_PUBLIC_KEY_HEX: &str =
    "d4ce8533ca88d963cd0c74096c7a95ba1dbb14b1d06723f75af4b66f58b1f4e7";
const SCHEMA: u8 = 1;
const STATE_LIMIT_BYTES: u64 = 32 * 1024;
const LAST_ERROR_CHARS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ManualAttention {
    pub(crate) agent: String,
    pub(crate) kind: String,
    pub(crate) summary: String,
    pub(crate) action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recorded_at: Option<i64>,
}

/// The client-service `auto-update.json` state; unknown fields (such as a retired
/// `last_attempt_at`) are ignored so older files still load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) schema: u8,
    pub(crate) enabled: bool,
    pub(crate) last_checked_at: Option<i64>,
    pub(crate) last_result: Option<String>,
    pub(crate) last_error: Option<String>,
    pub(crate) latest_seen_version: Option<String>,
    pub(crate) managed_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) managed_sha256: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) refreshed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_hooks_sha256: Option<String>,
    #[serde(default)]
    pub(crate) manual_attention: Vec<ManualAttention>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            enabled: true,
            last_checked_at: None,
            last_result: None,
            last_error: None,
            latest_seen_version: None,
            managed_versions: Vec::new(),
            managed_sha256: std::collections::BTreeMap::new(),
            refreshed_version: None,
            codex_hooks_sha256: None,
            manual_attention: Vec::new(),
        }
    }
}

/// Canonical `MAJOR.MINOR.PATCH` stable version with no pre-release or build metadata.
/// Dev and commit builds (`+…`, `-dev`) are not, so they never auto-update.
pub(crate) fn parse_plain_stable_semver(version: &str) -> Option<semver::Version> {
    let parsed = semver::Version::parse(version).ok()?;
    (parsed.pre.is_empty() && parsed.build.is_empty() && parsed.to_string() == version)
        .then_some(parsed)
}

fn sanitize_error(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LAST_ERROR_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

pub(crate) fn state_path(config: &Path) -> PathBuf {
    config.join("agentscm/client-service/auto-update.json")
}

pub(crate) fn load_state(config: &Path) -> Result<State> {
    let state: State = crate::client_service::read(&state_path(config))?.unwrap_or_default();
    if state.schema != SCHEMA {
        return Err(invalid("auto-update state schema is unknown"));
    }
    Ok(state)
}

fn save_state(config: &Path, state: &State) -> Result<()> {
    let contents = format!("{}\n", serde_json::to_string_pretty(state)?);
    if contents.len() as u64 > STATE_LIMIT_BYTES {
        return Err(invalid("auto-update state exceeds its limit"));
    }
    crate::hub_cli::write_private(&state_path(config), &contents)
}

/// Loads, changes and saves the state under the quickstart lease.
fn update_state<T>(config: &Path, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    let _lease = acquire_lease_in(config)?;
    let mut state = load_state(config)?;
    let value = change(&mut state)?;
    save_state(config, &state)?;
    Ok(value)
}

pub(crate) fn set_enabled(config: &Path, enabled: bool) -> Result<State> {
    update_state(config, |state| {
        state.enabled = enabled;
        if !enabled {
            state.last_result = Some("disabled".into());
            state.last_error = None;
        } else if state.last_result.as_deref() == Some("disabled") {
            state.last_result = None;
        }
        Ok(state.clone())
    })
}

pub(crate) fn record_result_locked(config: &Path, result: &str, error: Option<&str>) {
    let Ok(mut state) = load_state(config) else {
        return;
    };
    state.last_result = Some(result.to_owned());
    state.last_error = error.map(sanitize_error);
    let _ = save_state(config, &state);
}

pub(crate) fn clear_managed_versions_locked(config: &Path) -> Result<()> {
    if !state_path(config).try_exists()? {
        return Ok(());
    }
    let mut state = load_state(config)?;
    if !state.managed_versions.is_empty()
        || !state.managed_sha256.is_empty()
        || state.refreshed_version.is_some()
        || state.codex_hooks_sha256.is_some()
        || !state.manual_attention.is_empty()
    {
        state.managed_versions.clear();
        state.managed_sha256.clear();
        state.refreshed_version = None;
        state.codex_hooks_sha256 = None;
        state.manual_attention.clear();
        save_state(config, &state)?;
    }
    Ok(())
}

fn active_codex_hooks_sha256(config: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        crate::client_plugin::active_codex_hooks_sha256_in(config)
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        None
    }
}

fn apply_clear_agent_attention(state: &mut State, config: &Path, agent: &str) -> bool {
    let before_len = state.manual_attention.len();
    state.manual_attention.retain(|item| item.agent != agent);
    let mut changed = state.manual_attention.len() != before_len;
    if agent == "codex"
        && let Some(hooks_sha) = active_codex_hooks_sha256(config)
        && state.codex_hooks_sha256.as_deref() != Some(hooks_sha.as_str())
    {
        state.codex_hooks_sha256 = Some(hooks_sha);
        changed = true;
    }
    changed
}

pub(crate) fn clear_agent_attention_locked(config: &Path, agent: &str) {
    if !state_path(config).try_exists().unwrap_or(false) {
        return;
    }
    let Ok(mut state) = load_state(config) else {
        return;
    };
    if apply_clear_agent_attention(&mut state, config, agent) {
        let _ = save_state(config, &state);
    }
}

pub(crate) fn clear_agent_attention(config: &Path, agent: &str) {
    if !state_path(config).try_exists().unwrap_or(false) {
        return;
    }
    let Ok(_lease) = acquire_lease_in(config) else {
        return;
    };
    clear_agent_attention_locked(config, agent);
}

pub(crate) fn clear_codex_hooks_changed_if_verified(config: &Path, observed_at: i64) {
    let matches = |item: &ManualAttention| {
        item.agent == "codex"
            && item.kind == "codex_hooks_changed"
            && item.recorded_at.is_none_or(|at| observed_at >= at)
    };
    let Ok(initial) = load_state(config) else {
        return;
    };
    if !initial.manual_attention.iter().any(matches) {
        return;
    }
    let Ok(_lease) = acquire_lease_in(config) else {
        return;
    };
    let Ok(mut state) = load_state(config) else {
        return;
    };
    let before_len = state.manual_attention.len();
    state.manual_attention.retain(|item| !matches(item));
    if state.manual_attention.len() != before_len {
        let _ = save_state(config, &state);
    }
}

#[cfg(unix)]
fn read_manifest_if_present(config: &Path) -> Result<Option<Manifest>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const MANIFEST_LIMIT: u64 = 256 * 1024;
    let path = config.join("agentscm/quickstart.json");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MANIFEST_LIMIT {
        return Err(invalid(
            "quickstart manifest is not a bounded regular file; skipping prune",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MANIFEST_LIMIT {
        return Err(invalid(
            "quickstart manifest exceeds size limit; skipping prune",
        ));
    }
    let manifest = serde_json::from_slice::<Manifest>(&bytes)
        .map_err(|_| invalid("quickstart manifest is corrupt; skipping prune"))?;
    Ok(Some(manifest))
}

#[cfg(unix)]
pub(crate) fn refresh_integrations_with(
    home: &Path,
    config: &Path,
    program: &Path,
    current_version: &str,
    mut installer: impl FnMut(crate::client_setup::Agent, &Path) -> Result<()>,
) -> Result<bool> {
    use crate::client_setup::Agent;
    use clap::ValueEnum;

    if load_state(config)?.refreshed_version.as_deref() == Some(current_version) {
        return Ok(false);
    }
    let _lease =
        acquire_lease_in_with_timeout_blocking(config, std::time::Duration::from_secs(10))?;
    let mut state = load_state(config)?;
    if state.refreshed_version.as_deref() == Some(current_version) {
        return Ok(false);
    }
    let manifest = read_manifest_if_present(config)?;
    let agents: Vec<Agent> = <Agent as ValueEnum>::value_variants()
        .iter()
        .copied()
        .filter(|agent| {
            manifest
                .as_ref()
                .is_some_and(|m| m.agents.iter().any(|name| name == agent.name()))
                || crate::client_setup::user_scope_installed(*agent, home)
                || (*agent == Agent::Claude
                    && crate::client_plugin::claude_plugin_registered_in_file(home))
        })
        .collect();
    let has_codex = agents.contains(&Agent::Codex);
    state
        .manual_attention
        .retain(|item| has_codex && item.agent == "codex" && item.kind == "codex_hooks_changed");
    let now = agentscm::hub::store::unix_now();
    for agent in agents {
        let before_hooks = if agent == Agent::Codex {
            let before = state
                .codex_hooks_sha256
                .clone()
                .or_else(|| crate::client_plugin::active_codex_hooks_sha256_in(config));
            if state.codex_hooks_sha256.is_none() {
                state.codex_hooks_sha256 = before.clone();
            }
            before
        } else {
            None
        };
        match installer(agent, program) {
            Ok(()) => {
                if agent == Agent::Codex {
                    let after_hooks = crate::client_plugin::active_codex_hooks_sha256_in(config);
                    if let Some(after) = &after_hooks {
                        state.codex_hooks_sha256 = Some(after.clone());
                    }
                    if let (Some(before), Some(after)) =
                        (before_hooks.as_deref(), after_hooks.as_deref())
                        && before != after
                        && !state
                            .manual_attention
                            .iter()
                            .any(|item| item.agent == "codex" && item.kind == "codex_hooks_changed")
                    {
                        state.manual_attention.push(ManualAttention {
                            agent: "codex".into(),
                            kind: "codex_hooks_changed".into(),
                            summary: "Codex plugin hooks changed during automatic refresh."
                                .into(),
                            action: "In Codex, run `/hooks` once to review and trust the updated AgentSCM hooks, then restart Codex sessions.".into(),
                            recorded_at: Some(now),
                        });
                    }
                }
            }
            Err(err) => {
                state.manual_attention.push(ManualAttention {
                    agent: agent.name().to_owned(),
                    kind: "refresh_failed".into(),
                    summary: sanitize_error(&err.to_string()),
                    action: format!(
                        "Run `agentscm client setup --agent {}` in a terminal, then restart {}.",
                        agent.name(),
                        agent.label()
                    ),
                    recorded_at: Some(now),
                });
            }
        }
    }
    state.refreshed_version = Some(current_version.to_owned());
    save_state(config, &state)?;
    Ok(true)
}

#[cfg(unix)]
pub(crate) fn refresh_integrations() -> Result<bool> {
    if parse_plain_stable_semver(env!("AGENTSCM_INSTALL_VERSION")).is_none() {
        return Ok(false);
    }
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        return Ok(false);
    };
    let config = crate::hub_cli::config_dir()?;
    let link = crate::quickstart::binary::bin_dir(&home).join(crate::quickstart::binary::LINK);
    let (Some(canon_link), Some(canon_exe)) = (
        link.canonicalize().ok(),
        std::env::current_exe()
            .ok()
            .and_then(|path| path.canonicalize().ok()),
    ) else {
        return Ok(false);
    };
    if canon_link != canon_exe {
        return Ok(false);
    }
    refresh_integrations_with(
        &home,
        &config,
        &link,
        env!("AGENTSCM_INSTALL_VERSION"),
        crate::client_setup::install_user,
    )
}

#[cfg(not(unix))]
pub(crate) fn refresh_integrations() -> Result<bool> {
    Ok(false)
}

pub(crate) fn refresh_integrations_settled() -> bool {
    refresh_integrations().is_ok()
}

#[cfg(any(target_os = "macos", all(test, unix)))]
mod engine {
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use agentscm::{Error, Result};
    use ed25519_dalek::{Signature, VerifyingKey};
    use sha2::{Digest, Sha256};

    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use super::*;
    use crate::quickstart::binary;
    use crate::quickstart::manifest::acquire_lease_in;

    pub(super) const RELEASE_BASE_URL: &str = "https://github.com/agentscm/agentscm";
    pub(super) const SIGNATURE_DOMAIN: &[u8] = b"agentscm.release-sha256sums/v1\n";
    const CHECK_INTERVAL_SECS: i64 = 6 * 60 * 60;
    pub(super) const SUMS_MAX_BYTES: usize = 64 * 1024;
    const SIG_MAX_BYTES: usize = 1024;
    // Matches client_service::executable_hash, which refuses larger binaries at handoff.
    const BINARY_MAX_BYTES: usize = 128 * 1024 * 1024;
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
    const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
    const RETAIN_MANAGED_COUNT: usize = 2;
    // Bare client identifier only: never include version, OS, architecture, install ID or telemetry.
    const USER_AGENT: &str = "agentscm";

    #[derive(Clone)]
    pub(crate) struct Source<'a> {
        pub(crate) base_url: &'a str,
        pub(crate) verifying_key: VerifyingKey,
        pub(crate) current_version: &'a str,
        pub(crate) target: Option<&'static str>,
        pub(crate) allow_http_loopback: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum CheckOutcome {
        SkippedDevBuild,
        Disabled,
        IntervalNotElapsed,
        UnsupportedPlatform,
        UpToDate {
            version: String,
        },
        Updated {
            version: String,
            executable: PathBuf,
            sha256: String,
        },
    }

    pub(crate) fn decode_lower_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
        if text.len() != N * 2 {
            return None;
        }
        let mut out = [0_u8; N];
        for (dst, chunk) in out.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
            let hi = match chunk[0] {
                b'0'..=b'9' => chunk[0] - b'0',
                b'a'..=b'f' => chunk[0] - b'a' + 10,
                _ => return None,
            };
            let lo = match chunk[1] {
                b'0'..=b'9' => chunk[1] - b'0',
                b'a'..=b'f' => chunk[1] - b'a' + 10,
                _ => return None,
            };
            *dst = (hi << 4) | lo;
        }
        Some(out)
    }

    pub(crate) fn compiled_verifying_key() -> Result<VerifyingKey> {
        parse_verifying_key_hex(RELEASE_PUBLIC_KEY_HEX)
    }

    pub(crate) fn parse_verifying_key_hex(hex: &str) -> Result<VerifyingKey> {
        let bytes = decode_lower_hex::<32>(hex)
            .ok_or_else(|| invalid("auto-update verifying key hex is invalid"))?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| invalid("auto-update verifying key bytes are invalid"))?;
        if key.is_weak() {
            return Err(invalid("auto-update verifying key is weak"));
        }
        Ok(key)
    }

    pub(crate) fn release_target() -> Option<&'static str> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Some("aarch64-apple-darwin")
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            Some("x86_64-apple-darwin")
        }
        #[cfg(not(all(
            target_os = "macos",
            any(target_arch = "aarch64", target_arch = "x86_64")
        )))]
        {
            None
        }
    }

    pub(crate) fn asset_name(target: &str) -> String {
        format!("agentscm-{target}")
    }

    pub(crate) fn installed_file_name(version: &str) -> String {
        format!("agentscm-{version}")
    }

    pub(crate) fn verify_sha256sums_signature(
        verifying_key: &VerifyingKey,
        version: &str,
        sums_bytes: &[u8],
        sig_bytes: &[u8],
    ) -> Result<()> {
        if parse_plain_stable_semver(version).is_none() {
            return Err(invalid("release version is not a plain stable SemVer"));
        }
        if sums_bytes.is_empty() || sums_bytes.len() > SUMS_MAX_BYTES {
            return Err(invalid("release SHA256SUMS size is outside allowed bounds"));
        }
        let sig_text = std::str::from_utf8(sig_bytes)
            .map_err(|_| invalid("release SHA256SUMS.sig is not valid UTF-8"))?;
        let sig_hex = sig_text.strip_suffix('\n').unwrap_or(sig_text);
        let raw_sig = decode_lower_hex::<64>(sig_hex).ok_or_else(|| {
            invalid("release SHA256SUMS.sig is not a 128-char lowercase hex signature")
        })?;
        let signature = Signature::from_bytes(&raw_sig);
        let mut payload =
            Vec::with_capacity(SIGNATURE_DOMAIN.len() + 2 + version.len() + sums_bytes.len());
        payload.extend_from_slice(SIGNATURE_DOMAIN);
        payload.push(b'v');
        payload.extend_from_slice(version.as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(sums_bytes);
        verifying_key
            .verify_strict(&payload, &signature)
            .map_err(|_| invalid("release SHA256SUMS Ed25519 signature verification failed"))
    }

    pub(crate) fn parse_sha256sums(sums_text: &str, asset: &str) -> Result<String> {
        if sums_text.contains('\r') {
            return Err(invalid("SHA256SUMS contains invalid line endings"));
        }
        let trimmed = sums_text.strip_suffix('\n').unwrap_or(sums_text);
        if trimmed.is_empty() {
            return Err(invalid("SHA256SUMS is empty"));
        }
        let mut matched = None;
        let mut count = 0usize;
        for line in trimmed.split('\n') {
            let Some((digest, file)) = line.split_once("  ") else {
                return Err(invalid("SHA256SUMS has a malformed line"));
            };
            if decode_lower_hex::<32>(digest).is_none() || !is_valid_sums_asset_name(file) {
                return Err(invalid("SHA256SUMS has a malformed line"));
            }
            if file == asset {
                count += 1;
                if count == 1 {
                    matched = Some(digest.to_owned());
                }
            }
        }
        if count != 1 {
            return Err(invalid(format!(
                "SHA256SUMS must list {asset} exactly once"
            )));
        }
        matched.ok_or_else(|| invalid(format!("SHA256SUMS does not list {asset}")))
    }

    fn is_valid_sums_asset_name(name: &str) -> bool {
        let Some(rest) = name.strip_prefix("agentscm-") else {
            return false;
        };
        let core = rest.strip_suffix(".exe").unwrap_or(rest);
        !core.is_empty()
            && core
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    }

    /// Follows at most 5 redirects, HTTPS only (tests may use plain HTTP), without a Referer.
    fn http_client(timeout: Duration, allow_http_loopback: bool) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .https_only(!allow_http_loopback)
            .redirect(reqwest::redirect::Policy::limited(5))
            .referer(false)
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .build()
            .map_err(|_| invalid("could not build auto-update HTTP client"))
    }

    fn request_failed(error: reqwest::Error) -> Error {
        invalid(format!("release request failed: {}", error.without_url()))
    }

    /// Follows `/releases/latest` and reads the version from the final `/releases/tag/v…` URL,
    /// which must stay on the base URL's scheme and host.
    pub(crate) async fn fetch_latest_stable_version(
        client: &reqwest::Client,
        base_url: &str,
    ) -> Result<String> {
        let base = reqwest::Url::parse(base_url.trim_end_matches('/'))
            .map_err(|_| invalid("invalid release base URL"))?;
        let latest = format!("{}/releases/latest", base.as_str().trim_end_matches('/'));
        let response = client.get(latest).send().await.map_err(request_failed)?;
        let resolved = response.url();
        if resolved.scheme() != base.scheme() || resolved.host_str() != base.host_str() {
            return Err(invalid(
                "auto-update release redirect changed host unexpectedly",
            ));
        }
        let tag = resolved
            .path()
            .strip_prefix(base.path().trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix("/releases/tag/v"))
            .ok_or_else(|| invalid("latest release URL did not point to /releases/tag/v"))?;
        if parse_plain_stable_semver(tag).is_none() {
            return Err(invalid("latest release tag is not a plain stable SemVer"));
        }
        Ok(tag.to_owned())
    }

    async fn get_ok(
        client: &reqwest::Client,
        url: &str,
        max_bytes: usize,
    ) -> Result<reqwest::Response> {
        let response = client.get(url).send().await.map_err(request_failed)?;
        if !response.status().is_success() {
            return Err(invalid(format!(
                "release request failed with HTTP {}",
                response.status().as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(invalid("release download exceeded byte cap"));
        }
        Ok(response)
    }

    async fn fetch_bytes_bounded(
        client: &reqwest::Client,
        url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let mut response = get_ok(client, url, max_bytes).await?;
        let mut buf = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_failed)? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(invalid("release metadata exceeded byte cap"));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    /// Streams the binary into a private temp file in `dir`, removed on drop unless persisted.
    async fn download_to_temp_verified(
        client: &reqwest::Client,
        url: &str,
        dir: &Path,
        expected_sha256: &str,
    ) -> Result<tempfile::NamedTempFile> {
        let mut response = get_ok(client, url, BINARY_MAX_BYTES).await?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let mut hasher = Sha256::new();
        let mut total = 0usize;
        while let Some(chunk) = response.chunk().await.map_err(request_failed)? {
            total = total
                .checked_add(chunk.len())
                .filter(|&len| len <= BINARY_MAX_BYTES)
                .ok_or_else(|| invalid("release binary exceeded maximum size"))?;
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        file.as_file().sync_all()?;
        if agentscm::store::hex_encode(&hasher.finalize()) != expected_sha256 {
            return Err(invalid("downloaded release binary SHA-256 mismatch"));
        }
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
        Ok(file)
    }

    pub(super) fn ensure_bin_dir(dir: &Path) -> Result<()> {
        if !dir.try_exists()? {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid("install bin directory is not a regular directory"));
        }
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(invalid(
                "install bin directory owner differs from current user",
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub(crate) fn install_link_is_ahead(
        home: &Path,
        latest_semver: &semver::Version,
    ) -> Result<bool> {
        let bin_dir = binary::bin_dir(home);
        let link = bin_dir.join(binary::LINK);
        match std::fs::symlink_metadata(&link) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(meta) if !meta.file_type().is_symlink() => {
                return Err(invalid(format!(
                    "{} exists and is not a symlink; refusing to replace",
                    link.display()
                )));
            }
            Ok(_) => {}
        }
        let Ok(target) = std::fs::read_link(&link) else {
            return Ok(true);
        };
        let stays_in_bin_dir = if target.is_absolute() {
            target.parent() == Some(bin_dir.as_path())
        } else {
            target.components().count() == 1
                && matches!(
                    target.components().next(),
                    Some(std::path::Component::Normal(_))
                )
        };
        if !stays_in_bin_dir {
            return Ok(true);
        }
        let Some(version) = crate::client_service::version_from_binary_name(&target) else {
            return Ok(true);
        };
        Ok(parse_plain_stable_semver(&version).is_none_or(|linked| linked > *latest_semver))
    }

    fn swap_install_link(dir: &Path, versioned_name: &str) -> Result<()> {
        let link = dir.join(binary::LINK);
        if link
            .symlink_metadata()
            .is_ok_and(|meta| !meta.file_type().is_symlink())
        {
            return Err(invalid(format!(
                "{} exists and is not a symlink; refusing to replace",
                link.display()
            )));
        }
        if std::fs::read_link(&link).ok().as_deref() == Some(Path::new(versioned_name)) {
            return Ok(());
        }
        tempfile::Builder::new()
            .make_in(dir, |temp| std::os::unix::fs::symlink(versioned_name, temp))?
            .persist(&link)
            .map_err(|error| error.error)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn record_check(state: &mut State, now: i64, result: &str, error: Option<&str>) {
        state.last_checked_at = Some(now);
        state.last_result = Some(result.to_owned());
        state.last_error = error.map(sanitize_error);
    }

    fn add_protected(set: &mut BTreeSet<PathBuf>, path: &Path) {
        set.insert(path.to_path_buf());
        if let Ok(canon) = path.canonicalize() {
            set.insert(canon);
        }
    }

    fn collect_protected_paths(
        home: &Path,
        config: &Path,
        extra: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        let mut protected = BTreeSet::new();
        for path in extra {
            add_protected(&mut protected, path);
        }
        if let Ok(exe) = std::env::current_exe() {
            add_protected(&mut protected, &exe);
        }
        let link = binary::bin_dir(home).join(binary::LINK);
        add_protected(&mut protected, &link);
        if let Ok(target) = std::fs::read_link(&link) {
            add_protected(&mut protected, &binary::bin_dir(home).join(target));
        }
        if let Some(manifest) = read_manifest_if_present(config)?
            && let Some(native_hub) = manifest.native_hub
        {
            add_protected(&mut protected, &native_hub.executable);
        }
        Ok(protected)
    }

    /// Remove only older binaries recorded in `auto-update.json`'s own `managed_versions` ledger,
    /// retaining at least the 2 newest existing managed versions plus every protected executable.
    /// Protected paths are compared in canonical form, and every candidate is a regular file
    /// directly in the canonical bin directory (a plain SemVer name has no separator).
    pub(crate) fn prune_managed_binaries_with(
        home: &Path,
        config: &Path,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
    ) -> Result<Vec<String>> {
        prune_managed_binaries_with_live_scan(
            home,
            config,
            extra_protected,
            pending_exists,
            crate::client_session::live_mcp_proxy_executables,
        )
    }

    pub(crate) fn prune_managed_binaries_with_live_scan(
        home: &Path,
        config: &Path,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
        live_proxies: impl FnOnce(&Path) -> Option<BTreeSet<PathBuf>>,
    ) -> Result<Vec<String>> {
        if pending_exists {
            return Ok(Vec::new());
        }
        let _lease = acquire_lease_in(config)?;
        let mut state = load_state(config)?;
        if state.managed_versions.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(canon_dir) = binary::bin_dir(home).canonicalize() else {
            return Ok(Vec::new());
        };
        let mut protected = collect_protected_paths(home, config, extra_protected)?;
        let Some(live_paths) = live_proxies(home) else {
            return Err(invalid("process table is unavailable; skipping prune"));
        };
        for path in &live_paths {
            add_protected(&mut protected, path);
        }

        let mut existing: Vec<(semver::Version, String, PathBuf)> = Vec::new();
        for version in &state.managed_versions {
            let Some(parsed) = parse_plain_stable_semver(version) else {
                continue;
            };
            let candidate = canon_dir.join(installed_file_name(version));
            if candidate
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_file())
            {
                existing.push((parsed, version.clone(), candidate));
            }
        }
        existing.sort_by(|a, b| b.0.cmp(&a.0));
        existing.dedup_by(|a, b| a.1 == b.1);

        let mut kept_versions = Vec::new();
        let mut removed_versions = Vec::new();
        for (idx, (_, version, candidate)) in existing.into_iter().enumerate() {
            if idx < RETAIN_MANAGED_COUNT || protected.contains(&candidate) {
                kept_versions.push(version);
                continue;
            }
            if let Some(expected_sha) = state.managed_sha256.get(&version)
                && crate::client_service::executable_hash(&candidate)
                    .ok()
                    .as_deref()
                    != Some(expected_sha.as_str())
            {
                continue;
            }
            match std::fs::remove_file(&candidate) {
                Ok(()) => removed_versions.push(version),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Store oldest-to-newest order deterministically.
        kept_versions.reverse();
        let old_sha = state.managed_sha256.clone();
        state
            .managed_sha256
            .retain(|v, _| kept_versions.contains(v));
        if state.managed_versions != kept_versions || state.managed_sha256 != old_sha {
            state.managed_versions = kept_versions;
            save_state(config, &state)?;
        }
        Ok(removed_versions)
    }

    pub(crate) async fn check_and_install_with(
        home: &Path,
        config: &Path,
        source: &Source<'_>,
        now: i64,
        extra_protected: &BTreeSet<PathBuf>,
        pending_exists: bool,
    ) -> Result<CheckOutcome> {
        let Some(current_semver) = parse_plain_stable_semver(source.current_version) else {
            return Ok(CheckOutcome::SkippedDevBuild);
        };
        let Some(target) = source.target else {
            return Ok(CheckOutcome::UnsupportedPlatform);
        };
        let initial = load_state(config)?;
        if !initial.enabled {
            return Ok(CheckOutcome::Disabled);
        }
        if initial
            .last_checked_at
            .is_some_and(|last| last <= now && now.saturating_sub(last) < CHECK_INTERVAL_SECS)
        {
            return Ok(CheckOutcome::IntervalNotElapsed);
        }
        let outcome: Result<CheckOutcome> = async {
            let meta_client = http_client(REQUEST_TIMEOUT, source.allow_http_loopback)?;
            let latest_version = fetch_latest_stable_version(&meta_client, source.base_url).await?;
            let latest_semver = parse_plain_stable_semver(&latest_version)
                .ok_or_else(|| invalid("latest version is not plain stable SemVer"))?;
            // The install link can lead the resident (install without handoff, rolled-back
            // handoff, a hand-linked dev build). Never move it backwards or off a non-stable build.
            let link_ahead = install_link_is_ahead(home, &latest_semver)?;
            if latest_semver <= current_semver || link_ahead {
                let result = if link_ahead {
                    "link_ahead"
                } else {
                    "up_to_date"
                };
                update_state(config, |state| {
                    record_check(state, now, result, None);
                    state.latest_seen_version = Some(latest_version.clone());
                    Ok(())
                })?;
                return Ok(CheckOutcome::UpToDate {
                    version: latest_version,
                });
            }

            let tag_base = format!(
                "{}/releases/download/v{latest_version}",
                source.base_url.trim_end_matches('/')
            );
            let sums_bytes = fetch_bytes_bounded(
                &meta_client,
                &format!("{tag_base}/SHA256SUMS"),
                SUMS_MAX_BYTES,
            )
            .await?;
            let sig_bytes = fetch_bytes_bounded(
                &meta_client,
                &format!("{tag_base}/SHA256SUMS.sig"),
                SIG_MAX_BYTES,
            )
            .await?;
            verify_sha256sums_signature(
                &source.verifying_key,
                &latest_version,
                &sums_bytes,
                &sig_bytes,
            )?;
            let sums_text = std::str::from_utf8(&sums_bytes)
                .map_err(|_| invalid("SHA256SUMS is not valid UTF-8"))?;
            let asset = asset_name(target);
            let expected_sha256 = parse_sha256sums(sums_text, &asset)?;

            let bin_dir = binary::bin_dir(home);
            ensure_bin_dir(&bin_dir)?;
            let name = installed_file_name(&latest_version);
            let versioned = bin_dir.join(&name);
            // A binary already at the versioned path (e.g. from install.sh) is reused only when it
            // matches the signed digest, and is never claimed in managed_versions.
            let staged = if versioned.symlink_metadata().is_ok() {
                if crate::client_service::executable_hash(&versioned)? != expected_sha256 {
                    return Err(invalid(format!(
                        "{} already exists with a different checksum; refusing to overwrite",
                        versioned.display()
                    )));
                }
                None
            } else {
                let client = http_client(DOWNLOAD_TIMEOUT, source.allow_http_loopback)?;
                let url = format!("{tag_base}/{asset}");
                Some(download_to_temp_verified(&client, &url, &bin_dir, &expected_sha256).await?)
            };
            let installed = update_state(config, |state| {
                if !state.enabled {
                    return Err(invalid("auto-update disabled while installing"));
                }
                if install_link_is_ahead(home, &latest_semver)? {
                    record_check(state, now, "link_ahead", None);
                    state.latest_seen_version = Some(latest_version.clone());
                    return Ok(false);
                }
                if let Some(staged) = staged {
                    staged
                        .persist_noclobber(&versioned)
                        .map_err(|error| error.error)?;
                    if !state.managed_versions.contains(&latest_version) {
                        state.managed_versions.push(latest_version.clone());
                    }
                    state
                        .managed_sha256
                        .insert(latest_version.clone(), expected_sha256.clone());
                }
                swap_install_link(&bin_dir, &name)?;
                record_check(state, now, "updated", None);
                state.latest_seen_version = Some(latest_version.clone());
                Ok(true)
            })?;
            if !installed {
                return Ok(CheckOutcome::UpToDate {
                    version: latest_version,
                });
            }
            let _ = prune_managed_binaries_with(home, config, extra_protected, pending_exists);
            Ok(CheckOutcome::Updated {
                version: latest_version,
                executable: versioned.canonicalize()?,
                sha256: expected_sha256,
            })
        }
        .await;
        if let Err(error) = &outcome {
            let _ = update_state(config, |state| {
                record_check(state, now, "error", Some(&error.to_string()));
                Ok(())
            });
        }
        outcome
    }

    pub(crate) fn production_source() -> Result<Source<'static>> {
        Ok(Source {
            base_url: RELEASE_BASE_URL,
            verifying_key: compiled_verifying_key()?,
            current_version: env!("AGENTSCM_INSTALL_VERSION"),
            target: release_target(),
            allow_http_loopback: false,
        })
    }

    pub(crate) fn record_result_in(config: &Path, result: &str, error: Option<&str>) {
        let _ = update_state(config, |state| {
            state.last_result = Some(result.to_owned());
            state.last_error = error.map(sanitize_error);
            Ok(())
        });
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn try_prune_when_settled() -> bool {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        return true;
    };
    let Ok((protected, pending_exists)) = crate::client_service::resident_protection() else {
        return false;
    };
    if pending_exists {
        return false;
    }
    let Ok(config) = crate::hub_cli::config_dir() else {
        return true;
    };
    match engine::prune_managed_binaries_with(&home, &config, &protected, false) {
        Ok(_) => true,
        Err(err)
            if err
                .to_string()
                .contains("another agentscm quickstart or uninstall is running") =>
        {
            false
        }
        Err(_) => true,
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn try_prune_when_settled() -> bool {
    true
}

#[cfg(target_os = "macos")]
pub(crate) async fn maybe_check_and_update() {
    let Ok(source) = engine::production_source() else {
        return;
    };
    if parse_plain_stable_semver(source.current_version).is_none() {
        return;
    }
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        return;
    };
    let Ok(config) = crate::hub_cli::config_dir() else {
        return;
    };
    let Ok((protected, pending_exists)) = crate::client_service::resident_protection() else {
        return;
    };
    if let Ok(engine::CheckOutcome::Updated {
        executable, sha256, ..
    }) = engine::check_and_install_with(
        &home,
        &config,
        &source,
        agentscm::hub::store::unix_now(),
        &protected,
        pending_exists,
    )
    .await
    {
        match crate::client_service::schedule_self_handoff(&executable, &sha256) {
            Ok(true) | Ok(false) => {}
            Err(err) => engine::record_result_in(&config, "handoff_failed", Some(&err.to_string())),
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) async fn maybe_check_and_update() {}

#[cfg(all(test, unix))]
#[path = "client_update_test.rs"]
mod tests;
