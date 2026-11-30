#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::btree_map::Entry;

pub const RESERVED_NAMES: [&str; 4] = [".git", ".agentscm", ".agentscm-workspace", "agentscm-data"];

pub fn uses_reserved_namespace(path: &str) -> bool {
    path.split('/').any(|part| {
        RESERVED_NAMES
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    })
}

#[cfg(unix)]
#[derive(Default)]
pub struct PortableSpellings {
    prefixes: BTreeMap<String, String>,
}

#[cfg(unix)]
impl PortableSpellings {
    pub fn insert(&mut self, path: &str) -> Option<String> {
        let mut alias = None;
        for end in path
            .match_indices('/')
            .map(|(index, _)| index)
            .chain(std::iter::once(path.len()))
        {
            let prefix = &path[..end];
            match self.prefixes.entry(prefix.to_ascii_lowercase()) {
                Entry::Vacant(entry) => {
                    entry.insert(prefix.to_owned());
                }
                Entry::Occupied(entry) if entry.get() != prefix && alias.is_none() => {
                    alias = Some(entry.get().clone());
                }
                Entry::Occupied(_) => {}
            }
        }
        alias
    }

    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.prefixes.len()
    }
}

#[cfg(test)]
mod tests {
    /// Tracked files must stay eligible for native capture, so none may use a reserved name.
    #[test]
    fn tracked_paths_avoid_reserved_namespaces() {
        let Ok(out) = std::process::Command::new("git")
            .args(["ls-files", "-z"])
            .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .output()
        else {
            eprintln!("skipped: git is unavailable");
            return;
        };
        if !out.status.success() {
            eprintln!("skipped: not a git checkout");
            return;
        }
        let paths = String::from_utf8_lossy(&out.stdout);
        let reserved: Vec<&str> = paths
            .split('\0')
            .filter(|p| crate::git_path_profile::uses_reserved_namespace(p))
            .collect();
        assert!(reserved.is_empty(), "reserved tracked paths: {reserved:?}");
    }
}
