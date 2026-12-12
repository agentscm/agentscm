//! Compact failing-only output formatter for `local-validation run` (#964).

use std::fmt::Write as _;

use super::{CommandResult, StopReason};

const MAX_EXCERPT_LINES: usize = 30;
const FALLBACK_TAIL_LINES: usize = 25;
const MAX_LINE_CHARS: usize = 512;

pub struct CommandLog<'a> {
    pub result: &'a CommandResult,
    pub stdout: &'a [u8],
    pub stderr: &'a [u8],
    pub stdout_path: &'a str,
    pub stderr_path: &'a str,
}

fn passed(r: &CommandResult) -> bool {
    r.stop == StopReason::Exited && r.exit_code == Some(0) && !r.truncated && !r.incomplete
}

fn bound_line(line: &str) -> String {
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(MAX_LINE_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn is_passing_noise(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty()
        && ((t.starts_with("test ") && t.ends_with(" ... ok"))
            || ["PASS [", "PASS ", "ok   ", "✓ "]
                .iter()
                .any(|p| t.starts_with(p)))
}

fn is_failure_signal(line: &str) -> bool {
    const MARKERS: &str = "FAIL |FAIL[|FAIL\t|FAILED |error:|error[|thread '|panicked at |assertion |left:|right:|test result: FAILED|Summary |failures:|---- ";
    let t = line.trim();
    (t.starts_with("test ") && t.ends_with(" ... FAILED"))
        || MARKERS.split('|').any(|p| t.starts_with(p))
}

fn compact_excerpt(stdout: &str, stderr: &str) -> Vec<String> {
    let lines: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|l| !is_passing_noise(l))
        .collect();
    let (mut matched, mut carry) = (Vec::new(), 0usize);
    for line in &lines {
        if is_failure_signal(line) {
            matched.push(bound_line(line));
            carry = 2;
        } else if carry > 0 && !line.trim().is_empty() {
            matched.push(bound_line(line));
            carry -= 1;
        }
        if matched.len() >= MAX_EXCERPT_LINES {
            break;
        }
    }
    if !matched.is_empty() {
        return matched;
    }
    lines[lines.len().saturating_sub(FALLBACK_TAIL_LINES)..]
        .iter()
        .map(|l| bound_line(l))
        .collect()
}

pub fn format_run_output(commands: &[CommandLog<'_>], overall_pass: bool, verbose: bool) -> String {
    let total = commands.len();
    let ok = commands.iter().filter(|c| passed(c.result)).count();
    let fail = total - ok;
    let status = if overall_pass && fail == 0 {
        "PASS"
    } else {
        "FAIL"
    };
    let extra = if overall_pass {
        ""
    } else {
        " [attestation shortfall]"
    };
    let mut out = String::new();
    match (commands.iter().find(|c| !passed(c.result)), commands.last()) {
        (Some(f), _) => {
            let (id, so, se) = (&f.result.id, f.stdout_path, f.stderr_path);
            let _ = writeln!(
                out,
                "local-validation: {status} ({ok}/{total} passed, {fail} failed: {id}) — full logs: {so} , {se}"
            );
        }
        (None, Some(l)) => {
            let (so, se) = (l.stdout_path, l.stderr_path);
            let _ = writeln!(
                out,
                "local-validation: {status} ({ok}/{total} passed, 0 failed{extra}) — full logs: {so} , {se}"
            );
        }
        (None, None) => {
            let _ = writeln!(
                out,
                "local-validation: {status} (0/0 passed, 0 failed{extra})"
            );
        }
    }
    if verbose {
        for c in commands {
            let (id, code, so, se) = (
                &c.result.id,
                c.result.exit_code,
                c.stdout_path,
                c.stderr_path,
            );
            let _ = writeln!(out, "--- {id} (exit {code:?}, logs: {so}, {se}) ---");
            for s in [c.stdout, c.stderr] {
                let text = String::from_utf8_lossy(s);
                if !text.is_empty() {
                    let _ = writeln!(out, "{}", text.trim_end_matches('\n'));
                }
            }
        }
        return out;
    }
    for c in commands.iter().filter(|c| !passed(c.result)) {
        if fail > 1 {
            let (id, so, se) = (&c.result.id, c.stdout_path, c.stderr_path);
            let _ = writeln!(out, "--- {id} (logs: {so}, {se}) ---");
        }
        let (so, se) = (
            String::from_utf8_lossy(c.stdout),
            String::from_utf8_lossy(c.stderr),
        );
        for line in compact_excerpt(&so, &se) {
            let _ = writeln!(out, "  {line}");
        }
    }
    out
}

#[cfg(test)]
#[path = "output_test.rs"]
mod tests;
