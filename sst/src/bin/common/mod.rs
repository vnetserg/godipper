pub fn parse_count(input: &str) -> Result<usize, &'static str> {
    let mut chars = input.chars();
    let (digits, multiplier) = match chars.next_back() {
        Some('k' | 'K') => (chars.as_str(), 1_000),
        Some('m' | 'M') => (chars.as_str(), 1_000_000),
        Some('g' | 'G') => (chars.as_str(), 1_000_000_000),
        _ => (input, 1),
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or("expected a whole number, optionally followed by k, m, or g")
}

#[test]
fn count_suffixes_are_decimal_and_case_insensitive() {
    for (input, expected) in [
        ("42", 42),
        ("100000k", 100_000_000),
        ("2K", 2_000),
        ("100m", 100_000_000),
        ("3M", 3_000_000),
        ("1g", 1_000_000_000),
        ("2G", 2_000_000_000),
    ] {
        assert_eq!(parse_count(input), Ok(expected), "{input}");
    }
}

#[test]
fn counts_reject_invalid_suffixes_and_overflow() {
    for input in ["m", "1.5g", "2mk", "4t"] {
        assert!(parse_count(input).is_err(), "{input}");
    }
    for suffix in ["k", "m", "g"] {
        assert!(parse_count(&format!("{}{suffix}", usize::MAX)).is_err());
    }
}
