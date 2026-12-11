//! Target-level filter parsing without heavy regex dependencies.

use std::cmp::min;

use tracing::metadata::LevelFilter;
use tracing_subscriber::filter::Targets;

/// Third-party crates capped at `WARN` unless explicitly overridden in the filter spec.
const NOISY_TARGETS: &[&str] = &[
    "hyper",
    "hyper_util",
    "reqwest",
    "rustls",
    "h2",
    "tokio_util",
    "gpui",
    "gpui_kit",
    "gpui_pre",
    "wgpu",
    "wgpu_core",
    "wgpu_hal",
    "naga",
    "notify",
    "cosmic_text",
    "font_kit",
    "accesskit",
    "tracing::span",
];

fn parse_level(raw: &str) -> Option<LevelFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::OFF),
        "error" => Some(LevelFilter::ERROR),
        "warn" | "warning" => Some(LevelFilter::WARN),
        "info" => Some(LevelFilter::INFO),
        "debug" => Some(LevelFilter::DEBUG),
        "trace" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

/// Parses a level or comma-separated `target=level` directive string into [`Targets`].
///
/// Examples: `"info"`, `"debug"`, `"info,bd_cloudfiles=debug,bd_graph=trace"`.
pub fn parse_filter(spec: &str) -> Targets {
    let mut default_level = LevelFilter::INFO;
    let mut target_rules: Vec<(String, LevelFilter)> = Vec::new();

    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((target, lvl_str)) = part.split_once('=') {
            if let Some(lvl) = parse_level(lvl_str) {
                let target = target.trim();
                if !target.is_empty() {
                    target_rules.push((target.to_owned(), lvl));
                }
            }
        } else if let Some(lvl) = parse_level(part) {
            default_level = lvl;
        }
    }

    let noisy_cap = min(default_level, LevelFilter::WARN);
    let mut targets = Targets::new().with_default(default_level);
    for &noisy in NOISY_TARGETS {
        if !target_rules.iter().any(|(t, _)| t == noisy) {
            targets = targets.with_target(noisy, noisy_cap);
        }
    }
    for (target, lvl) in target_rules {
        targets = targets.with_target(target, lvl);
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_filter_handles_plain_and_targeted_directives() {
        let t = parse_filter("debug,bd_graph=trace,hyper=info");
        assert_eq!(t.default_level(), Some(LevelFilter::DEBUG));
        let mut pairs: Vec<(&str, LevelFilter)> = t.iter().collect();
        pairs.sort_by_key(|(name, _)| *name);
        assert!(pairs.contains(&("bd_graph", LevelFilter::TRACE)));
        assert!(pairs.contains(&("hyper", LevelFilter::INFO)));
        assert!(pairs.contains(&("reqwest", LevelFilter::WARN)));
    }

    #[test]
    fn parse_filter_respects_error_default_for_noisy_crates() {
        let t = parse_filter("error");
        assert_eq!(t.default_level(), Some(LevelFilter::ERROR));
        let reqwest_lvl = t.iter().find(|(n, _)| *n == "reqwest").map(|(_, l)| l);
        assert_eq!(reqwest_lvl, Some(LevelFilter::ERROR));
    }
}
