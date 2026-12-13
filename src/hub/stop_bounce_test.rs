use super::*;

fn fail_input(digest: &str, latency_ms: u64) -> FastStopInput {
    FastStopInput {
        check_id: "fast-stop".to_owned(),
        status: "fail".to_owned(),
        digest: Some(digest.to_owned()),
        hook_latency_ms: latency_ms,
    }
}

fn pass_input(latency_ms: u64) -> FastStopInput {
    FastStopInput {
        check_id: "fast-stop".to_owned(),
        status: "pass".to_owned(),
        digest: None,
        hook_latency_ms: latency_ms,
    }
}

#[test]
fn clamp_enforces_five_lines_and_350_utf16_chars() {
    let raw = "l1\nl2\nl3\nl4\nl5\nl6\nl7";
    let clamped = clamp_bounce_digest(raw);
    assert_eq!(clamped.lines().count(), 5);
    assert!(!clamped.contains("l6"));

    let long = "a".repeat(500);
    let clamped_long = clamp_bounce_digest(&long);
    assert!(utf16_len(&clamped_long) <= MAX_BOUNCE_UTF16_CHARS);
    assert!(clamped_long.ends_with("..."));

    // Multi-unit UTF-16 characters (emoji = 2 UTF-16 code units).
    let emoji_long = "🚀".repeat(200);
    let clamped_emoji = clamp_bounce_digest(&emoji_long);
    assert!(utf16_len(&clamped_emoji) <= MAX_BOUNCE_UTF16_CHARS);
}

fn ctx<'a>(session: &'a str, stop_hook_active: bool, now: i64) -> StopBounceContext<'a> {
    StopBounceContext {
        repo: "acme/app",
        token_id: "tok",
        session,
        stop_hook_active,
        can_block: true,
        now,
    }
}

#[test]
fn clean_stop_emits_zero_bounce_and_clean_pass() {
    let tracker = StopBounceTracker::default();
    let d = tracker.evaluate(ctx("s1", false, 1_000), &pass_input(42));
    assert!(d.block_reason.is_none());
    assert_eq!(d.finish_state, "clean_pass");
    assert!(!d.observation.bounced);
    assert_eq!(d.observation.reply_chars, 0);
    assert_eq!(d.observation.resolved_in_turns, None);
    assert_eq!(d.observation.hook_latency_ms, 42);
}

#[test]
fn concrete_failure_bounces_once_and_passing_retry_resolves_in_one_turn() {
    let tracker = StopBounceTracker::default();
    let d1 = tracker.evaluate(
        ctx("s1", false, 1_000),
        &fail_input(
            "fast-stop failed [rustfmt]: 1 file\nFix: cd engine && cargo fmt",
            88,
        ),
    );
    assert!(d1.block_reason.is_some());
    assert_eq!(d1.finish_state, "bounced");
    assert!(d1.observation.bounced);
    assert_eq!(d1.observation.turn_attempt, 1);
    assert!(d1.observation.reply_chars > 0 && d1.observation.reply_chars <= 350);

    let d2 = tracker.evaluate(ctx("s1", true, 1_010), &pass_input(35));
    assert!(d2.block_reason.is_none());
    assert_eq!(d2.finish_state, "held_then_passed");
    assert!(!d2.observation.bounced);
    assert_eq!(d2.observation.turn_attempt, 2);
    assert_eq!(d2.observation.resolved_in_turns, Some(1));
}

#[test]
fn second_failure_allows_finish_with_zero_infinite_loops() {
    let tracker = StopBounceTracker::default();
    let fail = fail_input(
        "fast-stop failed [rustfmt]: 1 file\nFix: cd engine && cargo fmt",
        60,
    );
    let d1 = tracker.evaluate(ctx("s2", false, 1_000), &fail);
    assert!(d1.block_reason.is_some());

    // Retry still fails (stop_hook_active == true) -> allow finish.
    let d2 = tracker.evaluate(ctx("s2", true, 1_005), &fail);
    assert!(d2.block_reason.is_none());
    assert_eq!(d2.finish_state, "pushed_while_failing");
    assert!(!d2.observation.bounced);
    assert_eq!(d2.observation.turn_attempt, 2);
    assert_eq!(d2.observation.resolved_in_turns, None);
}

#[test]
fn bounce_cap_blocks_even_if_host_omits_stop_hook_active() {
    let tracker = StopBounceTracker::default();
    let fail = fail_input(
        "fast-stop failed [hub_surface]: routes over\nFix: python3 -B .github/hub_surface.py",
        90,
    );
    let d1 = tracker.evaluate(ctx("s3", false, 1_000), &fail);
    assert!(d1.block_reason.is_some());

    // Even if stop_hook_active is mistakenly false, bounce_count >= 1 caps at 1 retry.
    let d2 = tracker.evaluate(ctx("s3", false, 1_005), &fail);
    assert!(d2.block_reason.is_none());
    assert_eq!(d2.finish_state, "pushed_while_failing");
    assert!(!d2.observation.bounced);
}

#[test]
fn unknown_incomplete_and_timeout_never_bounce() {
    let tracker = StopBounceTracker::default();
    for status in ["unknown", "incomplete", "timeout"] {
        let inp = FastStopInput {
            check_id: "fast-stop".to_owned(),
            status: status.to_owned(),
            digest: Some("should not bounce".to_owned()),
            hook_latency_ms: 501,
        };
        let d = tracker.evaluate(ctx("s4", false, 1_000), &inp);
        assert!(d.block_reason.is_none(), "must never bounce on {status}");
        assert_eq!(d.finish_state, "suppressed_unknown_or_timeout");
        assert!(!d.observation.bounced);
        assert_eq!(d.observation.reply_chars, 0);
    }
}
