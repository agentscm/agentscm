#!/bin/sh
# Installs the AgentSCM release binary into ~/.agentscm/bin and starts setup (https://app.agentscm.ai by default).
# Mirrors packages/npm/lib/install.js; keep the two in step.
set -eu

AGENTSCM_DEFAULT_VERSION=""  # set by release.yml
VERSION="${AGENTSCM_VERSION:-$AGENTSCM_DEFAULT_VERSION}"
REPO="agentscm/agentscm"
SUMS_MAX=65536
BINARY_MAX=209715200
VERIFY_OUTPUT_MAX=1048576
PROVENANCE_AUTH_TIMEOUT_SECS=5
REQUIRED_PROVENANCE_AUTH_TIMEOUT_SECS=30
PROVENANCE_VERIFY_TIMEOUT_SECS=15
REQUIRED_PROVENANCE_VERIFY_TIMEOUT_SECS=60
tmp=""

die() { echo "agentscm: $*" >&2; exit 1; }
verbose() { [ "${AGENTSCM_INSTALL_VERBOSE:-}" = 1 ]; }

is_plain_stable_semver() { # is_plain_stable_semver <version>
  case "$1" in
    "" | .* | *. | *..* | *[!0123456789.]*) return 1 ;;
  esac
  case "$1" in
    *.*.*.*) return 1 ;;
    *.*.*) ;;
    *) return 1 ;;
  esac
  _major="${1%%.*}"
  _rest="${1#*.}"
  _minor="${_rest%.*}"
  _patch="${_rest#*.}"
  case "$_major" in 0?*) return 1 ;; esac
  case "$_minor" in 0?*) return 1 ;; esac
  case "$_patch" in 0?*) return 1 ;; esac
}

resolve_latest_version() {
  command -v curl >/dev/null 2>&1 || die "curl is required to resolve the latest release; install curl or set AGENTSCM_VERSION"
  _latest_url="https://github.com/$REPO/releases/latest"
  _resolved="$(curl -fsSLI --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --max-redirs 5 --connect-timeout 15 --max-time 30 \
    -o /dev/null -w '%{url_effective}' "$_latest_url")" ||
    die "could not resolve latest release from $_latest_url; set AGENTSCM_VERSION"
  _prefix="https://github.com/$REPO/releases/tag/v"
  case "$_resolved" in
    "$_prefix"*) ;;
    *) die "latest release redirect did not point to https://github.com/$REPO/releases/tag/v" ;;
  esac
  _tag="${_resolved#"$_prefix"}"
  is_plain_stable_semver "$_tag" || die "latest release tag is not a plain stable SemVer"
  VERSION="$_tag"
  if verbose; then echo "Resolved latest stable version: v$VERSION"; fi
}

run_with_timeout() { # run_with_timeout <seconds> <cmd...>
  _timeout_s="$1"; shift
  if command -v timeout >/dev/null 2>&1 && timeout 1 true 2>/dev/null; then
    timeout "$_timeout_s" "$@"
    return $?
  fi
  "$@" </dev/null &
  _cmd_pid=$!
  (
    trap - EXIT
    _sleep_pid=""
    trap '[ -n "$_sleep_pid" ] && kill "$_sleep_pid" 2>/dev/null || true; exit 0' TERM
    sleep "$_timeout_s" &
    _sleep_pid=$!
    wait "$_sleep_pid" 2>/dev/null || true
    kill -TERM "$_cmd_pid" 2>/dev/null || true
  ) </dev/null >/dev/null 2>&1 &
  _timer_pid=$!
  if wait "$_cmd_pid"; then
    _rc=0
  else
    _rc=$?
  fi
  kill -TERM "$_timer_pid" 2>/dev/null || true
  wait "$_timer_pid" 2>/dev/null || true
  return "$_rc"
}

show_verify_output() { # show_verify_output <file>
  bytes="$(wc -c <"$1" | tr -d ' ')"
  head -c "$VERIFY_OUTPUT_MAX" "$1" >&2
  [ "$bytes" -le "$VERIFY_OUTPUT_MAX" ] || echo >&2 "agentscm: GitHub CLI output truncated after $VERIFY_OUTPUT_MAX bytes"
}

fetch() { # fetch <url> <output file> <max bytes>
  case "$1" in
    https://*) ;;
    *) die "refusing non-HTTPS download URL: $1" ;;
  esac
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 15 --max-time 600 \
      --max-filesize "$3" -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --timeout=30 -O "$2" "$1"
  else
    die "curl or wget is required"
  fi || return 1
  [ "$(wc -c <"$2" | tr -d ' ')" -le "$3" ] || die "download exceeds the $3 byte limit: $1"
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "sha256sum or shasum is required"
  fi
}

# Prints why provenance cannot be checked; prints nothing when gh is installed and signed in.
provenance_gap() {
  if [ "${AGENTSCM_REQUIRE_PROVENANCE:-}" = 1 ]; then
    _auth_timeout="$REQUIRED_PROVENANCE_AUTH_TIMEOUT_SECS"
  else
    _auth_timeout="$PROVENANCE_AUTH_TIMEOUT_SECS"
  fi
  if ! command -v gh >/dev/null 2>&1; then
    echo "the GitHub CLI (gh) is not installed"
  elif ! run_with_timeout "$_auth_timeout" gh auth status --hostname github.com </dev/null >/dev/null 2>&1; then
    echo "the GitHub CLI (gh) is not signed in to github.com or cannot reach it (see \`gh auth status\`)"
  fi
}

# Without a usable gh the checksum comes from the same release as the binary: that catches corruption, not forgery.
provenance() { # provenance <file>; computes $gap lazily when provenance is optional
  if [ -z "${gap_checked:-}" ]; then
    gap="$(provenance_gap)"
    gap_checked=1
  fi
  if [ -z "$gap" ]; then
    if [ "${AGENTSCM_REQUIRE_PROVENANCE:-}" = 1 ]; then
      _verify_timeout="$REQUIRED_PROVENANCE_VERIFY_TIMEOUT_SECS"
    else
      _verify_timeout="$PROVENANCE_VERIFY_TIMEOUT_SECS"
    fi
    if run_with_timeout "$_verify_timeout" env GH_HOST=github.com gh attestation verify "$1" --repo "$REPO" \
      --signer-workflow "$REPO/.github/workflows/release.yml" \
      --source-ref "refs/tags/v$VERSION" --deny-self-hosted-runners \
      </dev/null >"$tmp/gh-verify.log" 2>&1; then
      if verbose; then show_verify_output "$tmp/gh-verify.log"; fi
      provenance_verified=1
    else
      show_verify_output "$tmp/gh-verify.log"
      die "build provenance verification failed; not running the binary"
    fi
  elif [ "${AGENTSCM_REQUIRE_PROVENANCE:-}" = 1 ]; then
    die "AGENTSCM_REQUIRE_PROVENANCE=1 but $gap"
  else
    provenance_verified=0
  fi
  return 0
}

main() {
  cat <<'TEXT'
This script downloads the AgentSCM release binary for your platform from
GitHub Releases, verifies its SHA-256 checksum and build provenance, and then
starts the setup guide (connecting to AgentSCM Hosted Hub at
https://app.agentscm.ai by default; pass `--hub-url URL` for another Hub, or
run `agentscm login` to sign in directly). It does not run install scripts.
No usage is reported: telemetry stays off unless it is configured and you run
`agentscm telemetry on` (`--no-telemetry`, `AGENTSCM_TELEMETRY=off` or
`DO_NOT_TRACK=1` keep it off). `agentscm quickstart --dry-run` previews every
change setup makes; `agentscm uninstall` reverses it.

TEXT

  if [ -n "$VERSION" ]; then
    case "$VERSION" in
      . | .. | *..* | *[!A-Za-z0-9._-]*) die "invalid version" ;;
    esac
    # A release script trusts only its own release's signing identity.
    [ -z "$AGENTSCM_DEFAULT_VERSION" ] || [ "$VERSION" = "$AGENTSCM_DEFAULT_VERSION" ] ||
      die "this script is pinned to $AGENTSCM_DEFAULT_VERSION; download install.sh from the requested release"
  else
    resolve_latest_version
  fi

  case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) target=x86_64-unknown-linux-musl ;;
    Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
    Darwin/x86_64) target=x86_64-apple-darwin ;;
    Darwin/arm64) target=aarch64-apple-darwin ;;
    *)
      die "no AgentSCM release binary for $(uname -s)/$(uname -m).
Prebuilt release binaries are published for Linux (x86_64, arm64), macOS (arm64, x86_64) and Windows (x86_64 via npx agentscm).
See https://github.com/$REPO/blob/v$VERSION/docs/install.md"
      ;;
  esac

  if [ "${AGENTSCM_REQUIRE_PROVENANCE:-}" = 1 ]; then
    gap="$(provenance_gap)" # required mode fails closed before download
    gap_checked=1
    [ -z "$gap" ] || die "AGENTSCM_REQUIRE_PROVENANCE=1 but $gap"
  else
    gap=""
    gap_checked=""
  fi

  base="https://github.com/$REPO/releases/download/v$VERSION"
  asset="agentscm-$target"
  dir="$HOME/.agentscm/bin"
  link="$dir/agentscm"
  bin="$dir/agentscm-$VERSION"
  mkdir -p "$dir"
  chmod 700 "$dir"
  [ ! -e "$link" ] || [ -L "$link" ] || die "$link exists and is not a symlink; remove it"
  tmp="$(mktemp -d "$dir/.install.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" "$SUMS_MAX" || die "could not download SHA256SUMS for v$VERSION"
  verbose && echo "Checksums from the GitHub release."
  # Strict, like the npm package: every line must be well formed and the target listed exactly once.
  if grep -qv -E '^[0-9a-f]{64}  agentscm-[a-z0-9_-]+(\.exe)?$' "$tmp/SHA256SUMS"; then
    die "SHA256SUMS has a malformed line"
  fi
  [ "$(grep -c -E "^[0-9a-f]{64}  $asset\$" "$tmp/SHA256SUMS")" = 1 ] || die "SHA256SUMS must list $asset exactly once"
  expected="$(grep -E "^[0-9a-f]{64}  $asset\$" "$tmp/SHA256SUMS" | cut -d ' ' -f 1)"

  # Order: checksum, provenance, chmod, move, link, exec. Nothing is installed or linked before both checks pass.
  if [ -e "$bin" ]; then
    [ "$(sha256 "$bin")" = "$expected" ] || die "$bin does not match the release checksum; delete it and retry"
    provenance "$bin"
    verbose && echo "Using the verified $bin"
  else
    fetch "$base/$asset" "$tmp/$asset" "$BINARY_MAX" || die "could not download $asset"
    [ "$(sha256 "$tmp/$asset")" = "$expected" ] || die "checksum mismatch for $asset; nothing was installed"
    provenance "$tmp/$asset"
    chmod 755 "$tmp/$asset"
    mv "$tmp/$asset" "$bin"
  fi
  ln -s "agentscm-$VERSION" "$tmp/link"
  mv -f "$tmp/link" "$link"

  if [ "$provenance_verified" = 1 ]; then
    echo "Verified provenance with GitHub attestations. Set AGENTSCM_INSTALL_VERBOSE=1 for details."
  else
    echo "Checked the SHA-256 checksum from the release (provenance not checked: $gap)."
  fi

  # Same rule as the npm package: no arguments or a leading flag starts the setup guide.
  if [ "$#" -eq 0 ]; then
    set -- quickstart
  else
    case "$1" in -*) set -- quickstart "$@" ;; esac
  fi
  rm -rf "$tmp"
  trap - EXIT # exec below skips the trap
  # Process-only assertion from this verified installer. The binary records an installation only
  # after its telemetry disclosure/choice gates are effective and clears this from its sender.
  AGENTSCM_VERIFIED_INSTALL=1
  export AGENTSCM_VERIFIED_INSTALL
  # Under `curl ... | sh` stdin is the script; give the guide the terminal so it can prompt.
  if [ ! -t 0 ] && (: </dev/tty) 2>/dev/null; then
    exec "$bin" "$@" </dev/tty
  fi
  exec "$bin" "$@"
}

main "$@"
