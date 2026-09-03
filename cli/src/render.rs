//! Plain-text/ANSI rendering: the aggregate table, allocation sites, memory
//! bar, post-mortem, and final summary — used by the non-TUI paths and after
//! the TUI exits.

use crate::stats::{
    fmt_bytes, heap_gauge, mem_status, sorted_rows, trend_of, ClassAgg, Rates, Sort,
};
use std::collections::HashMap;

pub mod c {
    pub const RED: &str = "\x1b[91m";
    pub const GREEN: &str = "\x1b[92m";
    pub const YELLOW: &str = "\x1b[93m";
    pub const BLUE: &str = "\x1b[94m";
    pub const CYAN: &str = "\x1b[96m";
    pub const DIM: &str = "\x1b[2m";
    pub const BOLD: &str = "\x1b[1m";
    pub const RESET: &str = "\x1b[0m";
}

/// Render the per-class aggregate table as a list of lines. `rates` adds
/// Δ/s + trend columns: ▲ marks a class whose rate spiked to ≥2× its own
/// trailing average (or a brand-new class allocating fast).
pub fn table_lines(
    agg: &HashMap<String, ClassAgg>,
    top: usize,
    sort: Sort,
    rates: Option<&Rates>,
) -> Vec<String> {
    let rows = sorted_rows(agg, top, sort, rates);
    if rows.is_empty() {
        return vec![format!("  {}(no allocations seen yet){}", c::DIM, c::RESET)];
    }
    let fqcn_w = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(5)
        .min(64);
    let mut header = format!("{:<fqcn_w$}  {:>10}  {:>12}", "Class", "Count", "Bytes");
    if rates.is_some() {
        header.push_str(&format!("  {:>8}  trend", "Δ/s"));
    }
    let mut lines = vec![format!("{}{}{}", c::BOLD, header, c::RESET)];
    let mut rule = format!(
        "{}  {}  {}",
        "─".repeat(fqcn_w),
        "─".repeat(10),
        "─".repeat(12)
    );
    if rates.is_some() {
        rule.push_str(&format!("  {}  {}", "─".repeat(8), "─".repeat(8)));
    }
    lines.push(rule);

    for (fqcn, a) in &rows {
        let name = ellipsize(fqcn, fqcn_w);
        let pad = fqcn_w.saturating_sub(name.chars().count());
        let mut line = format!(
            "{name}{}  {:>10}  {:>12}",
            " ".repeat(pad),
            a.count,
            fmt_bytes(a.bytes as i64)
        );
        if let Some(rates) = rates {
            let info = rates.get(fqcn);
            let rate = info.map(|i| i.rate).unwrap_or(0.0);
            let rate_s = if rate >= 0.5 {
                format!("{rate:.0}")
            } else {
                String::new()
            };
            let (trend, tag) = trend_of(info);
            let trend = match tag {
                "hot" => {
                    // Hot classes get their name painted red too.
                    line = format!("{}{}{}{}", c::RED, name, c::RESET, &line[name.len()..]);
                    format!("{}{}{}", c::RED, trend, c::RESET)
                }
                "up" => format!("{}{}{}", c::YELLOW, trend, c::RESET),
                "down" => format!("{}{}{}", c::DIM, trend, c::RESET),
                _ => trend,
            };
            line.push_str(&format!("  {rate_s:>8}  {trend}"));
        }
        lines.push(line);
    }
    lines
}

fn ellipsize(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(n - (max - 1)).collect();
        format!("…{tail}")
    }
}

/// Unique allocation call stacks, heaviest (by bytes) first.
pub fn print_sites(sites: &HashMap<(String, Vec<String>), ClassAgg>, top: usize) {
    const MAX_FRAMES: usize = 10;
    let mut rows: Vec<_> = sites.iter().collect();
    rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
    for (i, ((fqcn, stack), a)) in rows.into_iter().take(top).enumerate() {
        println!(
            "\n  {}#{}  {}× {}  {}{}{}{}",
            c::BOLD,
            i + 1,
            a.count,
            fqcn,
            c::RESET,
            c::YELLOW,
            fmt_bytes(a.bytes as i64),
            c::RESET
        );
        for frame in stack.iter().take(MAX_FRAMES) {
            println!("      {}at{} {}", c::DIM, c::RESET, frame);
        }
        if stack.len() > MAX_FRAMES {
            println!(
                "      {}… +{} frames{}",
                c::DIM,
                stack.len() - MAX_FRAMES,
                c::RESET
            );
        }
    }
}

/// One-line memory report + bracket bar. The bar fills by the managed
/// heap's growth toward its effective limit (heapgrowthlimit / heapsize
/// with largeHeap — distance to OOM) when the agent reports it, falling
/// back to the anon+swap footprint out of device RAM.
pub fn mem_bar(
    mem: Option<crate::agent::MemSample>,
    baseline_kb: Option<u64>,
    width: usize,
) -> String {
    match mem_status(mem, baseline_kb) {
        None => String::new(),
        Some((text, anon_frac)) => {
            let frac = heap_gauge(mem).map(|(_, f)| f).unwrap_or(anon_frac);
            let filled = ((frac.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
            format!(
                "{text}  [{}{}]",
                "█".repeat(filled),
                "░".repeat(width - filled)
            )
        }
    }
}
