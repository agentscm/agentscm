//! Redaction by value: secrets this computer can see, matched wherever they appear.
//!
//! Shape-based redaction (`crate::redact`) cannot recognize a secret with no distinctive shape.
//! The client often knows the values themselves: they sit in the checkout's dotenv files, in the
//! agent's secret-named environment variables, and in Prismor's local secret store when it is
//! installed. Those values are read once per process, kept in memory only and never written
//! anywhere; each is matched exactly and in its base64, base64url, hex and percent-encoded forms.
//! Prismor's `@@SECRET:name@@` placeholders are names, not values, and pass through.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};

/// What replaces a known value.
pub const REPLACEMENT: &str = "[REDACTED:known]";
/// Shortest value matched by value. Shorter values are too likely to be ordinary text.
pub const MIN_VALUE_BYTES: usize = 12;
/// Shortest value matched from Prismor's store, whose entries a person registered as secrets.
const MIN_REGISTERED_BYTES: usize = 8;
const MAX_VALUE_BYTES: usize = 4096;
/// Shortest encoded form matched; shorter cores of base64 are too likely to occur by chance.
const MIN_ENCODED_BYTES: usize = 16;
/// Shortest value from a `.env` file under a name that does not look secret, which then must
/// also look random (see [`looks_random`]).
const MIN_RANDOM_BYTES: usize = 16;
const MAX_VALUES: usize = 256;
const MAX_ENV_FILES: usize = 32;
/// Directories read below the checkout root for dotenv files, and how many levels down.
const MAX_ENV_DIRECTORIES: usize = 256;
const MAX_ENV_DEPTH: usize = 3;
/// Entries read from one directory while searching, so one huge directory stays cheap.
const MAX_DIRECTORY_ENTRIES: usize = 4096;
/// Directories never searched for dotenv files: dependencies and build output.
const SKIPPED_DIRECTORIES: [&str; 3] = ["node_modules", "target", "vendor"];
const MAX_ENV_FILE_BYTES: u64 = 64 * 1024;
const MAX_REGISTERED_FILES: usize = 256;
/// Directories searched upward from the working directory for the checkout root.
const MAX_ROOT_DEPTH: usize = 16;
/// Bytes that key the needle index; every needle is at least this long.
const KEY_BYTES: usize = 8;

/// Values to redact and their encoded forms, indexed for one linear scan of a text.
#[derive(Debug, Default)]
pub struct KnownSecrets {
    /// Needles by their first [`KEY_BYTES`] bytes, longest first.
    index: HashMap<[u8; KEY_BYTES], Vec<Vec<u8>>>,
}

impl KnownSecrets {
    /// Index values and their encoded forms. Values shorter than [`KEY_BYTES`] are ignored.
    pub fn from_values<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut needles = BTreeSet::new();
        for value in values.into_iter().take(MAX_VALUES) {
            let value = value.as_ref().as_bytes();
            if value.len() < KEY_BYTES || value.len() > MAX_VALUE_BYTES {
                continue;
            }
            needles.insert(value.to_vec());
            for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
                // A value inside a longer encoded text starts at one of three byte offsets; only
                // the characters that encode the value's own bits are matched.
                for offset in 0..3 {
                    let mut input = vec![0u8; offset];
                    input.extend_from_slice(value);
                    let encoded = engine.encode(&input);
                    let start = (offset * 8).div_ceil(6);
                    let end = ((offset + value.len()) * 8) / 6;
                    if end > start && end - start >= MIN_ENCODED_BYTES {
                        needles.insert(encoded.as_bytes()[start..end].to_vec());
                    }
                }
            }
            let hex: String = value.iter().map(|byte| format!("{byte:02x}")).collect();
            needles.insert(hex.to_ascii_uppercase().into_bytes());
            needles.insert(hex.into_bytes());
            for lowercase in [false, true] {
                let percent = percent_encode(value, lowercase);
                if percent.as_bytes() != value {
                    needles.insert(percent.into_bytes());
                }
            }
        }
        let mut index: HashMap<[u8; KEY_BYTES], Vec<Vec<u8>>> = HashMap::new();
        for needle in needles {
            if let Some(key) = key_of(&needle) {
                index.entry(key).or_default().push(needle);
            }
        }
        for candidates in index.values_mut() {
            candidates.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
        }
        Self { index }
    }

    /// Values this computer holds: dotenv files in `cwd` and in and below the checkout root above
    /// it (see [`env_files`]), secret-named variables of `env`, and Prismor's store under `home`.
    pub fn load(
        cwd: Option<&Path>,
        home: Option<&Path>,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let mut values = BTreeSet::new();
        for (name, value) in env {
            if crate::redact::is_secret_name(name.as_bytes()) && usable(&value, MIN_VALUE_BYTES) {
                values.insert(value);
            }
        }
        for file in cwd.map(env_files).unwrap_or_default() {
            for (name, value) in read_env_file(&file) {
                let secret_name = crate::redact::is_secret_name(name.as_bytes());
                if usable(&value, MIN_VALUE_BYTES) && (secret_name || looks_random(&value)) {
                    values.insert(value);
                }
            }
        }
        if let Some(home) = home {
            values.extend(registered_values(&home.join(".prismor").join("secrets")));
        }
        Self::from_values(values)
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The text with every known value replaced by [`REPLACEMENT`] and the number replaced, or
    /// `None` when nothing matched. Matching is leftmost-first, longest needle first.
    pub fn redact(&self, text: &str) -> Option<(String, usize)> {
        if self.index.is_empty() || text.len() < KEY_BYTES {
            return None;
        }
        let bytes = text.as_bytes();
        let mut out = String::new();
        let mut copied = 0;
        let mut count = 0;
        let mut i = 0;
        while i + KEY_BYTES <= bytes.len() {
            let found = key_of(&bytes[i..])
                .and_then(|key| self.index.get(&key))
                .and_then(|candidates| {
                    candidates
                        .iter()
                        .find(|needle| bytes[i..].starts_with(needle))
                });
            match found {
                Some(needle) => {
                    // Needles are valid UTF-8 and so is the text, so both ends are boundaries.
                    out.push_str(&text[copied..i]);
                    out.push_str(REPLACEMENT);
                    i += needle.len();
                    copied = i;
                    count += 1;
                }
                None => i += 1,
            }
        }
        (count > 0).then(|| {
            out.push_str(&text[copied..]);
            (out, count)
        })
    }
}

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// The directory [`process`] loads dotenv files from in place of the working directory: the
/// checkout the agent works in, which a hook's own working directory need not be. Only the first
/// call counts, and only before the first redaction.
pub fn set_root(root: &Path) {
    let _ = ROOT.set(root.to_path_buf());
}

/// The values this process can see, loaded on first use from the directory [`set_root`] gave
/// (else the working directory), its environment and the home directory. Nothing is loaded until
/// something is redacted.
pub fn process() -> &'static KnownSecrets {
    static KNOWN: OnceLock<KnownSecrets> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let cwd = ROOT.get().cloned().or_else(|| std::env::current_dir().ok());
        let home = home_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"));
        KnownSecrets::load(cwd.as_deref(), home.as_deref(), std::env::vars())
    })
}

/// `HOME`, else Windows' `USERPROFILE`.
fn home_from(home: Option<OsString>, profile: Option<OsString>) -> Option<PathBuf> {
    home.filter(|home| !home.is_empty())
        .or(profile.filter(|profile| !profile.is_empty()))
        .map(PathBuf::from)
}

fn key_of(bytes: &[u8]) -> Option<[u8; KEY_BYTES]> {
    bytes.get(..KEY_BYTES)?.try_into().ok()
}

/// A value worth matching: long enough, one word, and not a path, a plain URL, a number or a
/// placeholder, which would replace ordinary text.
fn usable(value: &str, min: usize) -> bool {
    if value.contains("://") && !value.contains('@') {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    value.len() >= min
        && value.len() <= MAX_VALUE_BYTES
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        && !value.starts_with(['/', '~', '.'])
        && !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && ![
            "example",
            "changeme",
            "placeholder",
            "your-",
            "your_",
            "xxxxxxxx",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
        && !value.starts_with("@@SECRET:")
        && !value.contains("${")
}

/// A value whose characters span at least three of lowercase, uppercase, digits and symbols, as
/// a generated secret does and a name, host or setting rarely does. A date or timestamp
/// (`2024-01-01T00:00:00Z`) is not.
fn looks_random(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() > 4 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-' {
        return false;
    }
    let classes = [
        value.bytes().any(|byte| byte.is_ascii_lowercase()),
        value.bytes().any(|byte| byte.is_ascii_uppercase()),
        value.bytes().any(|byte| byte.is_ascii_digit()),
        value.bytes().any(|byte| !byte.is_ascii_alphanumeric()),
    ];
    value.len() >= MIN_RANDOM_BYTES && classes.iter().filter(|class| **class).count() >= 3
}

fn percent_encode(value: &[u8], lowercase: bool) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for &byte in value {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else if lowercase {
            out.push_str(&format!("%{byte:02x}"));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Dotenv files (`.env`, `.env.*`, `*.env`; not templates) directly in `cwd`, then in the
/// nearest directory above it that holds `.git` and in that checkout's directories up to
/// [`MAX_ENV_DEPTH`] levels below, such as `apps/api/.env`. Hidden directories and
/// [`SKIPPED_DIRECTORIES`] are not searched, and no more than [`MAX_ENV_DIRECTORIES`] are read.
fn env_files(cwd: &Path) -> Vec<PathBuf> {
    let root = cwd
        .ancestors()
        .take(MAX_ROOT_DEPTH)
        .find(|directory| directory.join(".git").exists());
    // The root's own files come first in the search below.
    let mut files = match root {
        Some(root) if root == cwd => Vec::new(),
        _ => env_directory(cwd).0,
    };
    let Some(root) = root else {
        files.truncate(MAX_ENV_FILES);
        return files;
    };
    let mut level = vec![root.to_path_buf()];
    let mut read = 0;
    for depth in 0..=MAX_ENV_DEPTH {
        let mut below = Vec::new();
        for directory in level {
            if read == MAX_ENV_DIRECTORIES || files.len() >= MAX_ENV_FILES {
                break;
            }
            read += 1;
            let (found, directories) = env_directory(&directory);
            for file in found {
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            if depth < MAX_ENV_DEPTH {
                below.extend(directories);
            }
        }
        level = below;
    }
    files.truncate(MAX_ENV_FILES);
    files
}

/// The dotenv files of one directory and the subdirectories worth searching, each sorted, from
/// its first [`MAX_DIRECTORY_ENTRIES`] entries. Symbolic links to directories are not followed.
fn env_directory(directory: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut files, mut directories) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .take(MAX_DIRECTORY_ENTRIES)
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if !name.starts_with('.') && !SKIPPED_DIRECTORIES.contains(&name.as_ref()) {
                directories.push(entry.path());
            }
        } else if is_env_file(&name) && entry.path().is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    directories.sort();
    (files, directories)
}

/// Whether a file name is a dotenv file that holds live values.
fn is_env_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.starts_with(".env") || lower.ends_with(".env"))
        && crate::secret_files::is_secret_path(name, false)
}

/// `NAME=value` pairs of a dotenv file: `export ` prefixes, quotes and trailing comments of
/// unquoted values are removed; other lines are skipped.
fn read_env_file(path: &Path) -> Vec<(String, String)> {
    let Some(text) = read_small(path, MAX_ENV_FILE_BYTES) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            if line.starts_with('#') {
                return None;
            }
            let (name, value) = line.split_once('=')?;
            let value = value.trim();
            let value = match value.as_bytes().first() {
                Some(quote @ (b'"' | b'\'')) => value[1..]
                    .rsplit_once(char::from(*quote))
                    .map_or(&value[1..], |(inside, _)| inside),
                _ => value.split(" #").next().unwrap_or(value).trim(),
            };
            Some((name.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

/// Prismor's secret store: one value per file.
fn registered_values(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .take(MAX_REGISTERED_FILES)
        .filter_map(|entry| read_small(&entry.path(), MAX_VALUE_BYTES as u64))
        .map(|value| value.trim_end_matches(['\r', '\n']).to_owned())
        .filter(|value| usable(value, MIN_REGISTERED_BYTES))
        .collect()
}

fn read_small(path: &Path, limit: u64) -> Option<String> {
    use std::io::Read as _;
    // Checked before opening: opening a FIFO would block the hook.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SECRET: &str = "Plain-Shapeless-Value-4417";

    fn redact(known: &KnownSecrets, text: &str) -> (String, usize) {
        known.redact(text).unwrap_or_else(|| (text.to_owned(), 0))
    }

    #[test]
    fn redacts_a_value_and_its_encoded_forms() {
        let known = KnownSecrets::from_values([SECRET]);
        assert_eq!(
            redact(&known, &format!("salt is {SECRET}.")),
            ("salt is [REDACTED:known].".to_owned(), 1)
        );
        let in_basic_auth = STANDARD_NO_PAD.encode(format!("user:{SECRET}"));
        let in_url_safe = URL_SAFE_NO_PAD.encode(format!("ab{SECRET}"));
        let hex: String = SECRET.bytes().map(|byte| format!("{byte:02x}")).collect();
        for text in [
            format!("Authorization: Basic {in_basic_auth}"),
            format!("token={in_url_safe}"),
            format!("0x{hex}"),
            format!("0x{}", hex.to_ascii_uppercase()),
        ] {
            let (redacted, count) = redact(&known, &text);
            assert!(count >= 1, "{text}");
            assert!(redacted.contains(REPLACEMENT), "{text} -> {redacted}");
        }
        let percent = KnownSecrets::from_values(["p@ss/word+value"]);
        assert_eq!(
            redact(&percent, "pw=p%40ss%2Fword%2Bvalue&x=1").0,
            "pw=[REDACTED:known]&x=1"
        );
    }

    #[test]
    fn leaves_other_text_and_multibyte_text_alone() {
        let known = KnownSecrets::from_values([SECRET]);
        assert!(known.redact("nothing to see — ünïcödé here").is_none());
        assert_eq!(
            redact(&known, &format!("ü{SECRET}ü{SECRET}")),
            ("ü[REDACTED:known]ü[REDACTED:known]".to_owned(), 2)
        );
        assert!(KnownSecrets::from_values(["short"]).is_empty());
        assert!(KnownSecrets::default().redact(SECRET).is_none());
    }

    #[test]
    fn loads_secret_named_and_random_values_but_not_ordinary_settings() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let app = repo.join("app");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&app).unwrap();
        fs::write(
            repo.join(".env"),
            format!(
                "# comment\nexport SIGNUP_SALT={SECRET}\nAPP_NAME=my-cool-application\nDB_PASSWORD='quoted pass value'\nAPI_BASE=https://api.internal.test\nDATABASE_URL=\"postgres://u:pw-123456@db/app\" # primary\nPORT=3000\nRELEASED_AT=2024-01-01T00:00:00Z\nAPI_KEY=${{VAULT_API_KEY}}\n"
            ),
        )
        .unwrap();
        fs::write(
            repo.join(".env.example"),
            "EXAMPLE_TOKEN=Template-Value-9999-xyz\n",
        )
        .unwrap();
        fs::write(
            app.join(".env.local"),
            "STRIPE_SECRET=AppLocalSecret-2222\n",
        )
        .unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".prismor/secrets")).unwrap();
        fs::write(home.join(".prismor/secrets/openai"), "short-ok1\n").unwrap();
        #[cfg(unix)]
        assert!(
            std::process::Command::new("mkfifo")
                .arg(home.join(".prismor/secrets/pipe"))
                .status()
                .unwrap()
                .success()
        );
        let env = [
            (
                "GITHUB_TOKEN".to_owned(),
                "EnvironmentToken-31337".to_owned(),
            ),
            ("LS_COLORS".to_owned(), "rs=0:di=01;34:ln=01;36".to_owned()),
            ("SSH_AUTH_SOCK".to_owned(), "/tmp/ssh-agent.sock".to_owned()),
        ];
        let known = KnownSecrets::load(Some(&app), Some(&home), env);
        for value in [
            SECRET,
            "postgres://u:pw-123456@db/app",
            "AppLocalSecret-2222",
            "short-ok1",
            "EnvironmentToken-31337",
        ] {
            assert_eq!(redact(&known, value).0, REPLACEMENT, "{value}");
        }
        for value in [
            "my-cool-application",
            "quoted pass value",
            "https://api.internal.test",
            "Template-Value-9999-xyz",
            "rs=0:di=01;34:ln=01;36",
            "/tmp/ssh-agent.sock",
            "2024-01-01T00:00:00Z",
            "${VAULT_API_KEY}",
        ] {
            assert!(known.redact(value).is_none(), "{value}");
        }
    }

    #[test]
    fn redacts_lowercase_percent_encoding() {
        let known = KnownSecrets::from_values(["p@ss/word+value"]);
        assert_eq!(
            redact(&known, "pw=p%40ss%2fword%2bvalue&x=1").0,
            "pw=[REDACTED:known]&x=1"
        );
    }

    #[test]
    fn home_falls_back_to_userprofile() {
        let profile = || Some(OsString::from("C:\\Users\\a"));
        assert_eq!(
            home_from(None, profile()),
            Some(PathBuf::from("C:\\Users\\a"))
        );
        assert_eq!(
            home_from(Some(OsString::new()), profile()),
            Some(PathBuf::from("C:\\Users\\a"))
        );
        assert_eq!(
            home_from(Some("/home/a".into()), profile()),
            Some(PathBuf::from("/home/a"))
        );
        assert_eq!(home_from(None, None), None);
    }

    #[test]
    fn loads_dotenv_files_below_the_checkout_root() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let write = |path: &str, text: &str| {
            let path = repo.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        fs::create_dir_all(repo.join(".git")).unwrap();
        write(
            "apps/control-plane/.env",
            "DB_SECRET=ControlPlane-Value-01\n",
        );
        write("deploy/prod.env", "API_SECRET=ProdDotEnv-Value-02\n");
        write("a/b/c/.env", "DEEP_SECRET=ThreeDown-Value-03\n");
        write("a/b/c/d/.env", "DEEP_SECRET=FourDown-Value-04\n");
        write("node_modules/pkg/.env", "PKG_SECRET=Dependency-Value-05\n");
        write(".cache/.env", "CACHE_SECRET=HiddenDir-Value-06\n");
        write("apps/api/.env.example", "API_SECRET=Template-Value-07\n");
        let known = KnownSecrets::load(Some(&repo), None, []);
        for value in [
            "ControlPlane-Value-01",
            "ProdDotEnv-Value-02",
            "ThreeDown-Value-03",
        ] {
            assert_eq!(redact(&known, value).0, REPLACEMENT, "{value}");
        }
        for value in [
            "FourDown-Value-04",
            "Dependency-Value-05",
            "HiddenDir-Value-06",
            "Template-Value-07",
        ] {
            assert!(known.redact(value).is_none(), "{value}");
        }
    }

    #[test]
    fn prismor_placeholders_pass_through() {
        let known = KnownSecrets::from_values([SECRET]);
        assert!(
            known
                .redact("curl -H 'Authorization: Bearer @@SECRET:stripe@@'")
                .is_none()
        );
        // A store entry or variable that holds a placeholder is not loaded as a value.
        assert!(!usable("@@SECRET:stripe_live@@", MIN_REGISTERED_BYTES));
    }
}
