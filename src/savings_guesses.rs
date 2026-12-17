//! The engine's savings guesses, kept once so no surface carries its own copy. All are low on
//! purpose and labelled as guesses, never Measured.

/// Estimated tokens one runtime savings event avoids, by its count key.
pub const TOKENS_PER_EVENT: [(&str, u64); 5] = [
    ("discovery_slices", 1_800),
    ("thrash_halts", 4_500),
    ("ast_auto_merges", 12_000),
    ("compact_vetoes", 8_000),
    ("mcp_compacts", 2_400),
];

/// Minutes per change that collided with another author's, a low guess at untangling it.
/// `collisions --history --estimate` gives it only to a replayed conflict.
pub const COLLIDED_MINUTES: u64 = 10;
/// Assumed engineering rate for delivery capacity (not payroll).
pub const ASSUMED_RATE_USD_PER_HOUR: u64 = 120;

/// The tokens for a count key; 0 for an unknown one, so a missing guess never adds savings.
pub fn tokens_per_event(key: &str) -> u64 {
    TOKENS_PER_EVENT
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(0, |(_, n)| *n)
}

/// Saved minutes said modestly: rounded down, to 5 min under an hour and 15 min above it.
pub const fn modest_minutes(minutes: u64) -> u64 {
    if minutes < 5 {
        minutes
    } else if minutes < 60 {
        minutes - minutes % 5
    } else {
        minutes - minutes % 15
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modest_minutes_round_down_and_never_up() {
        for (exact, said) in [
            (0, 0),
            (4, 4),
            (5, 5),
            (59, 55),
            (60, 60),
            (74, 60),
            (75, 75),
            (999, 990),
        ] {
            assert_eq!(modest_minutes(exact), said, "{exact}");
        }
        assert!((0..2000).all(|m| modest_minutes(m) <= m));
    }
}
