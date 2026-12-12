//! Adds `~/.agentscm/bin` to the user's shell startup file during `quickstart`
//! and removes only the marked `# agentscm` line during `uninstall`.
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MARKER: &str = "# agentscm";
const BIN_SUFFIX: &str = ".agentscm/bin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shell {
    Zsh,
    Bash,
    Fish,
    Posix,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShellTarget {
    pub(crate) shell: Shell,
    pub(crate) rc_file: PathBuf,
}

impl ShellTarget {
    /// The idempotent line appended to the user's shell rc file.
    pub(crate) fn rc_line(&self) -> &'static str {
        match self.shell {
            Shell::Fish => "fish_add_path -p \"$HOME/.agentscm/bin\" # agentscm",
            Shell::Zsh | Shell::Bash | Shell::Posix => {
                "export PATH=\"$HOME/.agentscm/bin:$PATH\" # agentscm"
            }
        }
    }

    /// The immediate command a user can run in their current terminal without reopening it.
    pub(crate) fn immediate_command(&self) -> &'static str {
        match self.shell {
            Shell::Fish => "fish_add_path -p \"$HOME/.agentscm/bin\"",
            Shell::Zsh | Shell::Bash | Shell::Posix => "export PATH=\"$HOME/.agentscm/bin:$PATH\"",
        }
    }

    /// The command to reload `shown_rc` in the detected shell (`.` for POSIX `sh`/`dash`).
    pub(crate) fn source_command(&self, shown_rc: &str) -> String {
        match self.shell {
            Shell::Posix => format!(". {shown_rc}"),
            Shell::Zsh | Shell::Bash | Shell::Fish => format!("source {shown_rc}"),
        }
    }
}

/// Returns `true` when `bin_dir` is already an entry in `path_env`.
pub(crate) fn is_on_path(bin_dir: &Path, path_env: Option<&OsStr>) -> bool {
    let Some(path_env) = path_env else {
        return false;
    };
    let canonical_bin = bin_dir.canonicalize().ok();
    std::env::split_paths(path_env).any(|entry| {
        if entry == bin_dir {
            return true;
        }
        canonical_bin
            .as_ref()
            .is_some_and(|canon| entry.canonicalize().ok().as_ref() == Some(canon))
    })
}

/// Detects the user's shell and target rc file from `$SHELL`.
pub(crate) fn detect(home: &Path) -> ShellTarget {
    let shell_env = std::env::var("SHELL").ok();
    detect_for(home, shell_env.as_deref(), cfg!(target_os = "macos"))
}

pub(crate) fn detect_for(home: &Path, shell_env: Option<&str>, is_macos: bool) -> ShellTarget {
    let name = shell_env
        .and_then(|value| Path::new(value.trim()).file_name())
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    match name {
        "zsh" => ShellTarget {
            shell: Shell::Zsh,
            rc_file: home.join(".zshrc"),
        },
        "bash" => {
            let bashrc = home.join(".bashrc");
            let bash_profile = home.join(".bash_profile");
            let rc_file = if is_macos {
                if bash_profile.exists() || !bashrc.exists() {
                    bash_profile
                } else {
                    bashrc
                }
            } else if bashrc.exists() || !bash_profile.exists() {
                bashrc
            } else {
                bash_profile
            };
            ShellTarget {
                shell: Shell::Bash,
                rc_file,
            }
        }
        "fish" => ShellTarget {
            shell: Shell::Fish,
            rc_file: home.join(".config").join("fish").join("config.fish"),
        },
        _ => ShellTarget {
            shell: Shell::Posix,
            rc_file: home.join(".profile"),
        },
    }
}

/// Returns `true` if `content` already contains an active (non-comment) reference to `.agentscm/bin`.
pub(crate) fn has_agentscm_path(content: &str) -> bool {
    content.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with('#') && trimmed.contains(BIN_SUFFIX)
    })
}

/// Returns `true` if the rc file exists and already configures `.agentscm/bin`.
pub(crate) fn rc_has_agentscm_path(rc_file: &Path) -> bool {
    std::fs::read_to_string(rc_file)
        .map(|content| has_agentscm_path(&content))
        .unwrap_or(false)
}

fn is_managed_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.starts_with('#') && trimmed.ends_with(MARKER) && trimmed.contains(BIN_SUFFIX)
}

/// Appends the marked PATH line to `target.rc_file` if `.agentscm/bin` is not already configured.
/// Returns `Ok(true)` when the file was modified, `Ok(false)` when already present.
pub(crate) fn add_to_rc(target: &ShellTarget) -> Result<bool, String> {
    let existing = match std::fs::read_to_string(&target.rc_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    if has_agentscm_path(&existing) {
        return Ok(false);
    }
    let line = target.rc_line();
    let updated = if existing.is_empty() {
        format!("{line}\n")
    } else if existing.ends_with('\n') {
        format!("{existing}{line}\n")
    } else {
        format!("{existing}\n{line}\n")
    };
    write_preserving(&target.rc_file, &updated)?;
    Ok(true)
}

/// Removes only `# agentscm`-marked PATH lines from `rc_file`, preserving all other lines
/// and existing file permissions. Returns `Ok(true)` when the file was modified.
pub(crate) fn remove_from_rc(rc_file: &Path) -> Result<bool, String> {
    let existing = match std::fs::read_to_string(rc_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let mut updated = String::with_capacity(existing.len());
    let mut removed = false;
    for segment in existing.split_inclusive('\n') {
        let bare = segment.trim_end_matches(['\r', '\n']);
        if is_managed_line(bare) {
            removed = true;
        } else {
            updated.push_str(segment);
        }
    }
    if !removed {
        return Ok(false);
    }
    write_preserving(rc_file, &updated)?;
    Ok(true)
}

/// Writes `content` to `path` atomically, preserving existing permissions and following symlinks
/// so dotfiles symlinks are written through rather than replaced.
fn write_preserving(path: &Path, content: &str) -> Result<(), String> {
    let target = match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::canonicalize(path).map_err(|error| error.to_string())?
        }
        _ => path.to_path_buf(),
    };
    let parent = target
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", target.display()))?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let existing_mode = match target.metadata() {
        Ok(meta) => {
            // Rename only checks parent directory permission; honor read-only rc files.
            OpenOptions::new()
                .write(true)
                .open(&target)
                .map_err(|error| error.to_string())?;
            Some(meta.permissions().mode() & 0o777)
        }
        Err(_) => None,
    };
    let file_name = target.file_name().and_then(OsStr::to_str).unwrap_or("rc");
    let temp = parent.join(format!(".{file_name}.agentscm-tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        if let Some(mode) = existing_mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    if let Err(error) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.to_string());
    }
    let _ = super::sync_dir(parent);
    Ok(())
}

#[cfg(test)]
#[path = "shell_path_test.rs"]
mod tests;
