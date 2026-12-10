//! How setup and init-repo print: one row per file, color only on a terminal without NO_COLOR,
//! and a unified diff only when asked for.
use std::io::IsTerminal;
use std::path::Path;
use std::sync::OnceLock;

/// How much a setup step prints about the files it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Show {
    Quiet,
    Summary,
    /// The summary, with each file's diff before it is written.
    Diff,
}

fn color() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    })
}

fn paint(code: &str, text: &str) -> String {
    if color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub(crate) fn bold(text: &str) -> String {
    paint("1", text)
}

pub(crate) fn dim(text: &str) -> String {
    paint("2", text)
}

/// `  ✓ path   note`, with the mark colored by what it means.
pub(crate) fn row(mark: char, path: &str, note: &str) -> String {
    let code = match mark {
        '✓' | '+' => "32",
        '~' => "33",
        _ => "31",
    };
    let mark = paint(code, &mark.to_string());
    if note.is_empty() {
        return format!("  {mark} {path}");
    }
    format!("  {mark} {path:<30} {}", dim(note))
}

/// `path` with the home directory shown as `~`.
pub(crate) fn home_relative(path: &Path) -> String {
    match std::env::var_os("HOME").map(std::path::PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        _ => path.display().to_string(),
    }
}

pub(crate) fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// The unified diff from `old` to `new`, colored on a terminal.
pub(crate) fn diff(name: &str, old: &str, new: &str) -> String {
    let mut options = diffy::DiffOptions::new();
    options
        .set_original_filename(format!("a/{name}"))
        .set_modified_filename(format!("b/{name}"));
    let patch = options.create_patch(old, new);
    let formatter = if color() {
        diffy::PatchFormatter::new().with_color()
    } else {
        diffy::PatchFormatter::new()
    };
    formatter.fmt_patch(&patch).to_string()
}

/// How many lines a change touches: the larger of lines added and lines removed.
pub(crate) fn changed_lines(old: &str, new: &str) -> usize {
    let patch = diffy::create_patch(old, new);
    let (mut added, mut removed) = (0, 0);
    for line in patch.hunks().iter().flat_map(|hunk| hunk.lines()) {
        match line {
            diffy::Line::Insert(_) => added += 1,
            diffy::Line::Delete(_) => removed += 1,
            diffy::Line::Context(_) => {}
        }
    }
    added.max(removed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_changed_line_counts_once() {
        assert_eq!(super::changed_lines("a\nb\nc\n", "a\nB\nc\nd\n"), 2);
        assert_eq!(super::changed_lines("", "one\n"), 1);
        assert_eq!(super::changed_lines("same\n", "same\n"), 0);
    }

    #[test]
    fn rows_line_up_and_plain_output_has_no_escapes() {
        if !super::color() {
            let row = super::row('+', "CLAUDE.md", "new, 1 line");
            assert_eq!(row, format!("  + {:<30} new, 1 line", "CLAUDE.md"));
            assert!(!super::diff("x", "a\n", "b\n").contains('\x1b'));
        }
        assert_eq!(super::plural(1, "hook"), "1 hook");
        assert_eq!(super::plural(3, "file"), "3 files");
    }
}
