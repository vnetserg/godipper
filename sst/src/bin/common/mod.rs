pub fn parse_count(input: &str) -> Result<usize, &'static str> {
    let (digits, multiplier) = match input.strip_suffix(['k', 'K']) {
        Some(digits) => (digits, 1000),
        None => (input, 1),
    };
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or("expected a whole number, optionally followed by k")
}
