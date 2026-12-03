//! The wall clock.

fn arg(name: &str) -> Option<String> {
    let args = rune::extra_args();
    args.iter().position(|x| x == name).and_then(|i| args.get(i + 1).cloned())
}

fn fixed_clock() -> Option<&'static (rune::time::Instant, i64)> {
    static FIXED: std::sync::OnceLock<Option<(rune::time::Instant, i64)>> = std::sync::OnceLock::new();
    FIXED
        .get_or_init(|| {
            arg("--clock")
                .filter(|_| rune::is_headless())
                .and_then(|v| v.parse().ok())
                .map(|ms| (rune::time::Instant::now(), ms))
        })
        .as_ref()
}

/// The wall clock in Unix ms. A headless run given `--clock <unix ms>` starts its clock there, so a
/// capture's "Today", "Yesterday" and "3h ago" read as they did when official was captured.
pub fn wall_ms() -> i64 {
    if let Some((from, ms)) = fixed_clock() {
        return ms + from.elapsed().as_millis() as i64;
    }
    #[allow(clippy::disallowed_methods)]
    rune::time::SystemTime::now()
        .duration_since(rune::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Live wall clock in Unix milliseconds with sub-millisecond fractional precision.
/// Uses `rune::time` (native precision clock / browser clock on `wasm32`) and respects headless
/// `--clock <unix ms>`.
pub fn wall_ms_f64() -> f64 {
    if let Some((from, ms)) = fixed_clock() {
        return *ms as f64 + from.elapsed().as_secs_f64() * 1000.0;
    }
    #[allow(clippy::disallowed_methods)]
    rune::time::SystemTime::now()
        .duration_since(rune::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}
