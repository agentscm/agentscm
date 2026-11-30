//! Local access leases and quarantine checks for the native store.
use crate::lease::Lease;
use crate::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::sync::Arc;
pub const LOCK: &str = ".agentscm-local-access.lock";
pub const QUARANTINE: &str = ".agentscm-recovery/quarantine.json";

/// A lifetime lease. Clones retain the same open file description and lease.
#[derive(Clone, Debug)]
pub struct AccessGuard {
    _file: Arc<Lease>,
}

impl AccessGuard {
    pub fn shared(root: &Path) -> Result<Self> {
        Self::acquire(root, false, false)
    }

    /// Read-only callers require an already provisioned control file. Missing
    /// state fails closed; this opener never creates a lock or data directory.
    pub fn shared_existing(root: &Path) -> Result<Self> {
        Self::acquire_existing(root, false, false, true)
    }

    pub fn exclusive(root: &Path) -> Result<Self> {
        Self::acquire(root, true, false)
    }

    pub fn workspace(metadata: &Path) -> Result<Self> {
        Self::acquire(metadata, false, true)
    }

    /// Existing workspace lock only; never creates one.
    pub fn workspace_existing(metadata: &Path) -> Result<Self> {
        Self::acquire_existing(metadata, false, true, true)
    }

    pub fn exclusive_workspace(metadata: &Path) -> Result<Self> {
        Self::acquire(metadata, true, true)
    }

    fn acquire(root: &Path, exclusive: bool, workspace: bool) -> Result<Self> {
        Self::acquire_existing(root, exclusive, workspace, false)
    }

    fn acquire_existing(
        root: &Path,
        exclusive: bool,
        workspace: bool,
        existing_only: bool,
    ) -> Result<Self> {
        require_directory(root)?;
        let root = fs::canonicalize(root)?;
        check_quarantine(&root, workspace)?;
        let lease = lock_access_file(&root, exclusive, existing_only)?;
        check_quarantine(&root, workspace)?;
        Ok(Self {
            _file: Arc::new(lease),
        })
    }
}

pub fn check_before_create(path: &Path, workspace: bool) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = absolute.as_path();
    let mut missing = Vec::new();
    let mut resolved = loop {
        match fs::canonicalize(existing) {
            Ok(path) => break path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // An unresolved parent traversal can make mkdir_all create a
                // temporary prefix outside the final canonical ancestry.
                let name = existing.file_name().ok_or_else(|| {
                    Error::Invalid(
                        "cannot resolve missing recovery path with parent traversal".into(),
                    )
                })?;
                missing.push(name.to_os_string());
                existing = existing.parent().ok_or_else(|| {
                    Error::Invalid("recovery path has no existing ancestor".into())
                })?;
            }
            Err(error) => return Err(error.into()),
        }
    };
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    check_quarantine(&resolved, workspace)
}

fn check_quarantine(root: &Path, workspace: bool) -> Result<()> {
    // Kind is provided by the managed caller, never inferred from user filenames.
    let skip = if workspace { 2 } else { 0 };
    for ancestor in root.ancestors().skip(skip) {
        match fs::symlink_metadata(ancestor.join(QUARANTINE)) {
            Ok(_) => {
                return Err(Error::Conflict(
                    "restored state requires explicit recovery activation".into(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Hold the filesystem lease used by offline activation. The lease alone provides
/// no store access. Opening an engine still checks the quarantine marker.
pub fn hold_for_activation(root: &Path) -> Result<Lease> {
    require_directory(root)?;
    lock_access_file(&fs::canonicalize(root)?, true, false)
}

fn lock_access_file(root: &Path, exclusive: bool, existing_only: bool) -> Result<Lease> {
    let file = if existing_only {
        require_regular(&root.join(LOCK))?;
        File::open(root.join(LOCK))?
    } else {
        new_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(LOCK))?
    };
    if exclusive {
        Lease::try_exclusive(file)
    } else {
        Lease::try_shared(file)
    }
    .map_err(|error| {
        Error::Conflict(format!(
            "local access is active at {}: {error}",
            root.display()
        ))
    })
}

pub fn require_regular(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() || m.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    Ok(())
}
pub fn require_directory(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || m.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    Ok(())
}
pub fn new_options() -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    o
}

pub fn create_private_directory(path: &Path) -> Result<()> {
    if path.exists() {
        require_directory(path)?;
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = fs::DirBuilder::new();
        b.mode(0o700).recursive(true).create(path)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(path)?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}
// Windows cannot open a directory as a file; NTFS journals renames, so there is nothing to sync.
pub fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
