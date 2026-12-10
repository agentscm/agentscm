//! Files whose contents are credentials by convention, recognized by name.
//!
//! Shape-based redaction (`crate::redact`) cannot recognize a secret that has no distinctive
//! shape, such as a database password in `.env`. When a tool call names one of these files, the
//! capture adapters keep what the agent saw on the computer and share only the action and the
//! path. Matching is by file name and conservative: a false match withholds an ordinary body,
//! while a miss is covered only by shape-based redaction.

use serde_json::Value;

/// Name parts after the first that mark a file as a template rather than a live secret:
/// `.env.example`, `secrets.sample.yml`. A first part names the file (`example.com.key`).
const TEMPLATE_PARTS: [&str; 4] = ["example", "sample", "template", "dist"];

/// Suffixes of key material and state, which are never templates whatever their name.
const NEVER_TEMPLATES: [&str; 8] = [
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".tfstate",
    ".tfstate.backup",
];

/// Command-line words that end in `.env` but name a program's environment, not a file, alone or
/// after a dot (`globalThis.process.env`).
const ENVIRONMENT_OBJECTS: [&str; 8] = [
    "process.env",
    "meta.env",
    "bun.env",
    "deno.env",
    "this.env",
    "ctx.env",
    "c.env",
    "cmd.env",
];

/// Exact (lowercase) file names that hold credentials.
const EXACT_NAMES: [&str; 8] = [
    ".env",
    ".envrc",
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".git-credentials",
    ".pgpass",
    "credentials.json",
];

/// File name suffixes (lowercase) that hold credentials or key material.
const SUFFIXES: [&str; 10] = [
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".jks",
    ".keystore",
    ".tfvars",
    ".tfvars.json",
    ".tfstate",
    ".tfstate.backup",
];

/// Extensions of a `secrets.*` file that holds values, as opposed to code or docs about secrets
/// (`secrets.py`, `secrets.md`).
const SECRETS_EXTENSIONS: [&str; 10] = [
    "yml",
    "yaml",
    "json",
    "toml",
    "env",
    "ini",
    "conf",
    "cfg",
    "properties",
    "txt",
];

/// SSH private key name prefixes; the matching `.pub` file is public.
const SSH_KEY_PREFIXES: [&str; 4] = ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"];

/// Fields of a tool input that name one file or a search root.
const PATH_FIELDS: [&str; 8] = [
    "file_path",
    "filePath",
    "path",
    "notebook_path",
    "target_file",
    "filename",
    "file",
    "glob",
];

/// Most paths reported for one tool call.
const MAX_PATHS: usize = 16;

/// Whether a path names a file whose contents are credentials by convention. `shell_word` is set
/// for a word taken from a command line, where a bare `credentials` is too common a word to count
/// unless it carries a directory (`~/.aws/credentials`), and a hidden `.key` name such as the
/// jq filter `.data.key` is not taken for a key file, nor `process.env` for an env file.
pub fn is_secret_path(path: &str, shell_word: bool) -> bool {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let name = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name
        .split('.')
        .skip(1)
        .any(|part| TEMPLATE_PARTS.contains(&part))
        && !NEVER_TEMPLATES.iter().any(|suffix| name.ends_with(suffix))
    {
        return false;
    }
    if name == "credentials" {
        return !shell_word || trimmed.contains(['/', '\\']);
    }
    EXACT_NAMES.contains(&name.as_str())
        || name.starts_with(".env.")
        || (name.ends_with(".env")
            && !(shell_word
                && !trimmed.contains(['/', '\\'])
                && names_an_environment_object(&name)))
        || (name.starts_with("secrets.")
            && name
                .rsplit_once('.')
                .is_some_and(|(_, extension)| SECRETS_EXTENSIONS.contains(&extension)))
        || (!(shell_word && name.starts_with('.') && name.ends_with(".key"))
            && SUFFIXES
                .iter()
                .any(|suffix| name.len() > suffix.len() && name.ends_with(suffix)))
        || (SSH_KEY_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && !name.ends_with(".pub"))
}

/// The secret files one tool call names, from its input: path fields, a shell command (a string
/// or an argument vector), a patch's file headers, and Codex's per-file `changes`. Empty when the
/// call names none. Paths are reported as the input gave them, at most 16.
pub fn tool_input_paths(input: Option<&Value>) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(Value::Object(input)) = input else {
        return paths;
    };
    let mut add = |path: &str, shell_word: bool| {
        let candidate = if shell_word {
            path.trim_start_matches('~')
        } else {
            path
        };
        let literal = strip_glob(candidate);
        let globbed = literal.len() != candidate.len();
        if paths.len() < MAX_PATHS
            && (is_secret_path(&literal, shell_word) || (globbed && names_a_suffix(&literal)))
            && !paths.iter().any(|known: &String| known == path)
        {
            paths.push(path.to_owned());
        }
    };
    for field in PATH_FIELDS {
        if let Some(path) = input.get(field).and_then(Value::as_str) {
            add(path, false);
        }
    }
    for path in input
        .get("paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        add(path, false);
    }
    match input.get("changes") {
        Some(Value::Object(changes)) => changes.keys().for_each(|path| add(path, false)),
        Some(Value::Array(changes)) => changes
            .iter()
            .filter_map(|change| change.get("path").and_then(Value::as_str))
            .for_each(|path| add(path, false)),
        _ => {}
    }
    for field in ["command", "cmd"] {
        match input.get(field) {
            Some(Value::String(command)) => shell_words(command).for_each(|word| add(word, true)),
            Some(Value::Array(argv)) => argv
                .iter()
                .filter_map(Value::as_str)
                .flat_map(shell_words)
                .for_each(|word| add(word, true)),
            _ => {}
        }
    }
    for field in ["patch", "input"] {
        if let Some(patch) = input.get(field).and_then(Value::as_str) {
            patch_paths(patch).for_each(|path| add(path, false));
        }
    }
    paths
}

/// The body that replaces what a tool call on secret files sent or returned: the action and the
/// paths stay, the contents do not.
pub fn withheld_body(tool_name: Option<&str>, paths: &[String]) -> Value {
    serde_json::json!({
        "tool_name": tool_name,
        "withheld": {"reason": "secret_file", "paths": paths},
    })
}

/// Whether a body was already replaced by [`withheld_body`].
pub fn is_withheld(body: &Value) -> bool {
    body.get("withheld")
        .and_then(|withheld| withheld.get("reason"))
        .and_then(Value::as_str)
        == Some("secret_file")
}

/// Whether a lowercase command-line word is a program's environment object such as `process.env`.
fn names_an_environment_object(name: &str) -> bool {
    let name = name.trim_start_matches('!');
    ENVIRONMENT_OBJECTS.iter().any(|object| {
        name.strip_suffix(object)
            .is_some_and(|before| before.is_empty() || before.ends_with('.'))
    })
}

/// Words of a command line, split on whitespace, quotes and shell operators, so `$(cat .env)`,
/// `--env-file=.env` and `<.env` each yield `.env`.
fn shell_words(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '|' | ';'
                        | '&'
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '`'
                        | '\''
                        | '"'
                        | '='
                        | ','
                        | '$'
                        | '{'
                        | '}'
                )
        })
        .filter(|word| !word.is_empty())
}

/// File paths named by an `apply_patch` envelope's headers.
fn patch_paths(patch: &str) -> impl Iterator<Item = &str> {
    patch.lines().filter_map(|line| {
        [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .iter()
        .find_map(|header| line.strip_prefix(header))
        .map(str::trim)
    })
}

/// Whether a glob reduced by [`strip_glob`] names every file with a secret suffix: `*.pem`
/// leaves `.pem`, `**/*.tfstate` leaves `**/.tfstate`.
fn names_a_suffix(literal: &str) -> bool {
    let name = literal.rsplit(['/', '\\']).next().unwrap_or(literal);
    SUFFIXES.contains(&name.to_ascii_lowercase().as_str())
}

/// A glob reduced to the literal name it matches against: `.env*` to `.env`, `**/*.pem` to
/// `**/.pem` (which [`names_a_suffix`] recognizes).
fn strip_glob(path: &str) -> String {
    path.chars()
        .filter(|c| !matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recognizes_secret_file_names() {
        for path in [
            ".env",
            "app/.env.local",
            ".env.production",
            "/home/a/.envrc",
            "~/.ssh/id_rsa",
            "keys/id_ed25519",
            "certs/server.pem",
            "tls.key",
            "store.p12",
            "prod.tfvars",
            "infra/terraform.tfstate",
            "config/secrets.yml",
            ".npmrc",
            ".git-credentials",
            "C:\\Users\\a\\.aws\\credentials",
            "credentials",
            "credentials.json",
        ] {
            assert!(is_secret_path(path, false), "{path}");
        }
        for path in [
            ".env.example",
            ".env.sample",
            "secrets.example.yml",
            "id_rsa.pub",
            "environment.rs",
            "src/key.rs",
            ".pem",
            "README.md",
            "monkey",
            "tokens.json",
            "secrets.py",
            "src/secrets.ts",
            "docs/secrets.md",
            "",
        ] {
            assert!(!is_secret_path(path, false), "{path}");
        }
    }

    #[test]
    fn names_ending_in_env_are_secret() {
        for path in ["prod.env", "deploy/hub.env", "saas-dev-backup.env", "X.ENV"] {
            assert!(is_secret_path(path, false), "{path}");
        }
        assert!(!is_secret_path(".venv", false));
        assert_eq!(
            tool_input_paths(Some(&json!({"command": "set -a; . ./prod.env"}))),
            ["./prod.env"]
        );
        assert!(
            tool_input_paths(Some(
                &json!({"command": "grep -rn 'process.env\\|import.meta.env\\|Bun.env' src"})
            ))
            .is_empty()
        );
        assert!(
            tool_input_paths(Some(
                &json!({"command": "rg '!globalThis.process.env' src"})
            ))
            .is_empty()
        );
        assert!(is_secret_path("deploy.env", true));
        assert!(is_secret_path("deploy/cmd.env", true));
    }

    #[test]
    fn template_words_exempt_only_a_later_name_part_and_never_key_material() {
        for path in [
            "example.com.key",
            "certs/example.com.pem",
            "sample.org.p12",
            "dist.tfvars",
            "example.tfstate",
            "infra/state.example.tfstate",
        ] {
            assert!(is_secret_path(path, false), "{path}");
        }
        for path in [
            ".env.example",
            ".env.dist",
            "secrets.sample.yml",
            "prod.example.tfvars",
            "deploy.template.env",
        ] {
            assert!(!is_secret_path(path, false), "{path}");
        }
    }

    #[test]
    fn a_bare_credentials_word_counts_only_with_a_directory_on_a_command_line() {
        assert!(!is_secret_path("credentials", true));
        assert!(is_secret_path(".aws/credentials", true));
        assert!(!is_secret_path(".data.key", true));
        assert!(is_secret_path("tls.key", true));
    }

    #[test]
    fn finds_paths_in_file_tools() {
        assert_eq!(
            tool_input_paths(Some(&json!({"file_path": "/repo/.env"}))),
            ["/repo/.env"]
        );
        assert_eq!(
            tool_input_paths(Some(&json!({"notebook_path": "a.ipynb"}))),
            Vec::<String>::new()
        );
        assert_eq!(
            tool_input_paths(Some(&json!({"pattern": "KEY", "glob": ".env*"}))),
            [".env*"]
        );
        for glob in ["*.tfvars", "**/*.tfstate", "*.pem", "certs/*.KEY"] {
            assert_eq!(
                tool_input_paths(Some(&json!({"pattern": "pass", "glob": glob}))),
                [glob]
            );
        }
        assert!(tool_input_paths(Some(&json!({"glob": "*.rs"}))).is_empty());
        assert!(tool_input_paths(Some(&json!({"file_path": "src/main.rs"}))).is_empty());
        assert!(tool_input_paths(None).is_empty());
        assert!(tool_input_paths(Some(&json!("cat .env"))).is_empty());
    }

    #[test]
    fn finds_paths_in_shell_commands() {
        for (command, expected) in [
            ("cat .env", vec![".env"]),
            ("source .env && npm start", vec![".env"]),
            (
                "env $(cat .env.local | xargs) node app.js",
                vec![".env.local"],
            ),
            ("docker run --env-file=.env img", vec![".env"]),
            ("grep KEY <config/secrets.json", vec!["config/secrets.json"]),
            ("cat ~/.aws/credentials", vec!["~/.aws/credentials"]),
            ("cp .env.example .env", vec![".env"]),
            ("cat *.tfvars", vec!["*.tfvars"]),
            ("grep pass infra/*.tfstate", vec!["infra/*.tfstate"]),
            ("jq '.data.key' out.json", vec![]),
            (
                "cat .deploy.pem .prod.tfvars",
                vec![".deploy.pem", ".prod.tfvars"],
            ),
            ("git commit -m \"never log secrets.\"", vec![]),
            ("echo credentials are rotated", vec![]),
            ("cargo test --locked", vec![]),
        ] {
            assert_eq!(
                tool_input_paths(Some(&json!({"command": command}))),
                expected,
                "{command}"
            );
        }
        assert_eq!(
            tool_input_paths(Some(&json!({"command": ["bash", "-lc", "cat id_rsa"]}))),
            ["id_rsa"]
        );
    }

    #[test]
    fn finds_paths_in_patches_and_codex_changes() {
        let patch = "*** Begin Patch\n*** Update File: deploy/prod.tfvars\n@@\n-a\n+b\n*** Add File: src/credentials.rs\n*** End Patch";
        assert_eq!(
            tool_input_paths(Some(&json!({"input": patch}))),
            ["deploy/prod.tfvars"]
        );
        assert_eq!(
            tool_input_paths(Some(&json!({"changes": {".env": {}, "src/lib.rs": {}}}))),
            [".env"]
        );
        assert_eq!(
            tool_input_paths(Some(&json!({"changes": [{"path": "a/.npmrc"}]}))),
            ["a/.npmrc"]
        );
    }

    #[test]
    fn reports_each_path_once_and_at_most_sixteen() {
        assert_eq!(
            tool_input_paths(Some(&json!({"command": "cat .env .env"}))),
            [".env"]
        );
        let many = (0..40)
            .map(|i| format!("k{i}.pem"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            tool_input_paths(Some(&json!({"command": many}))).len(),
            MAX_PATHS
        );
    }

    #[test]
    fn withheld_body_keeps_action_and_paths_only() {
        let body = withheld_body(Some("Read"), &[".env".to_owned()]);
        assert!(is_withheld(&body));
        assert_eq!(body["tool_name"], "Read");
        assert_eq!(body["withheld"]["paths"], json!([".env"]));
        assert!(!is_withheld(&json!({"tool_name": "Read"})));
    }
}
