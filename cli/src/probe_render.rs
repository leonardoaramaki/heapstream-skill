//! Plain-text output for `heapstream probe`: the per-target table, the live
//! slow-call pane, event lines, the final ranked report with preset
//! sections, and the jsonl summary object.

use crate::classify::{
    fmt_dur_us, frame_buckets, sort_rows, Kind, ProbeEvent, ProbeSort, ProbeStats, SlowCall,
    TargetSummary,
};
use crate::probe::ProbeShared;
use crate::render::c;
use crate::stats::fmt_bytes;

fn ellipsize(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(n - (max - 1)).collect();
        format!("…{tail}")
    }
}

fn pct_cell(v: Option<f64>) -> String {
    match v {
        Some(p) => format!("{p:.0}%"),
        None => "-".into(),
    }
}

/// Per-target table, `sort` order, `top` rows.
pub fn table_lines(rows: &[TargetSummary], top: usize, sort: ProbeSort) -> Vec<String> {
    let mut rows: Vec<TargetSummary> = rows.to_vec();
    sort_rows(&mut rows, sort);
    rows.truncate(top);
    if rows.is_empty() {
        return vec![format!(
            "  {}(no probe hits yet — drive the flow){}",
            c::DIM,
            c::RESET
        )];
    }
    let w = rows
        .iter()
        .map(|r| r.label.chars().count())
        .max()
        .unwrap_or(6)
        .clamp(6, 40);
    let header = format!(
        "{:<w$}  {:>8}  {:>7}  {:>8}  {:>8}  {:>5}  {:>5}  {:>6}  {:>9}  flags",
        "Target", "Calls", "/s", "p50", "p99", "cpu%", "main%", "redund", "B/call"
    );
    let mut lines = vec![format!("{}{header}{}", c::BOLD, c::RESET)];
    lines.push(format!(
        "{}  {}  {}  {}  {}  {}  {}  {}  {}  {}",
        "─".repeat(w),
        "─".repeat(8),
        "─".repeat(7),
        "─".repeat(8),
        "─".repeat(8),
        "─".repeat(5),
        "─".repeat(5),
        "─".repeat(6),
        "─".repeat(9),
        "─".repeat(5)
    ));
    for r in &rows {
        let name = ellipsize(&r.label, w);
        let pad = w.saturating_sub(name.chars().count());
        let rate = if r.rate >= 0.05 {
            format!("{:.1}", r.rate)
        } else {
            String::new()
        };
        let bpc = r
            .bytes_per_call
            .map(|b| fmt_bytes(b as i64))
            .unwrap_or_else(|| "-".into());
        let flags = r.flags();
        let flags = if flags.contains('B') {
            format!("{}{flags}{}", c::YELLOW, c::RESET)
        } else if flags.contains('!') {
            format!("{}{flags}{}", c::DIM, c::RESET)
        } else {
            flags
        };
        let mut line = format!(
            "{name}{}  {:>8}  {:>7}  {:>8}  {:>8}  {:>5}  {:>5}  {:>6}  {:>9}  {flags}",
            " ".repeat(pad),
            r.count,
            rate,
            fmt_dur_us(r.p.wall_p50),
            fmt_dur_us(r.p.wall_p99),
            format!("{:.0}", r.cpu_pct.min(999.0)),
            format!("{:.0}", r.main_pct),
            pct_cell(r.redundant_pct),
            bpc,
        );
        if r.too_fast {
            line = format!("{}{line}{}", c::DIM, c::RESET);
        } else if r.classes.iter().any(|k| k.kind == Kind::Blocking) {
            line = format!("{}{}{}{}", c::RED, name, c::RESET, &line[name.len()..]);
        }
        lines.push(line);
    }
    lines
}

/// The most recent slow calls across all targets, newest first.
pub fn recent_slow(stats: &ProbeStats, n: usize) -> Vec<(String, SlowCall)> {
    let mut all: Vec<(String, SlowCall)> = stats
        .targets
        .iter()
        .flat_map(|(id, t)| {
            let label = stats
                .meta
                .get(id)
                .map(|m| m.label.clone())
                .unwrap_or_else(|| format!("#{id}"));
            t.recent_slow
                .iter()
                .cloned()
                .map(move |c| (label.clone(), c))
        })
        .collect();
    all.sort_by(|a, b| b.1.elapsed.total_cmp(&a.1.elapsed));
    all.truncate(n);
    all
}

pub fn fmt_call_args(stats: &ProbeStats, label: &str, args: &[(usize, String)]) -> String {
    let meta = stats.meta.values().find(|m| m.label == label);
    args.iter()
        .map(|(i, t)| match meta.and_then(|m| m.arg_names.get(i)) {
            Some(n) => format!("{n}={t}"),
            None => format!("arg{i}={t}"),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn slow_lines(stats: &ProbeStats, n: usize) -> Vec<String> {
    let recent = recent_slow(stats, n);
    if recent.is_empty() {
        return vec![format!("{}slow calls: none yet{}", c::DIM, c::RESET)];
    }
    let mut lines = vec![format!("{}Recent slow calls{}", c::BOLD, c::RESET)];
    for (label, call) in recent {
        let args = fmt_call_args(stats, &label, &call.args);
        lines.push(format!(
            "  {:>7.1}s  {}{:>9}{} ({} cpu)  [{}]  {label}  {}{}{}",
            call.elapsed,
            c::YELLOW,
            fmt_dur_us(call.wall_us),
            c::RESET,
            fmt_dur_us(call.cpu_us),
            call.thread,
            c::DIM,
            ellipsize(&args, 80),
            c::RESET
        ));
        if let Some(top) = call.stack.first() {
            lines.push(format!("           {}at {top}{}", c::DIM, c::RESET));
        }
    }
    lines
}

pub fn event_line(ev: &ProbeEvent, label: &str) -> String {
    let mut flags = String::new();
    if ev.is_slow() {
        flags.push_str(&format!(" {}SLOW{}", c::YELLOW, c::RESET));
    }
    if ev.is_suspended() {
        flags.push_str(&format!(" {}suspended{}", c::DIM, c::RESET));
    }
    if ev.threw() {
        flags.push_str(&format!(" {}threw{}", c::RED, c::RESET));
    }
    let args = if ev.args.is_empty() {
        String::new()
    } else {
        format!(
            "  {}{}{}",
            c::DIM,
            ev.args
                .iter()
                .map(|(i, t)| format!("arg{i}={t}"))
                .collect::<Vec<_>>()
                .join(" "),
            c::RESET
        )
    };
    format!(
        "  {:>9} wall {:>9} cpu  {}[{}]{}  {label}{args}{flags}",
        fmt_dur_us(ev.wall_us),
        fmt_dur_us(ev.cpu_us),
        c::DIM,
        ev.thread,
        c::RESET
    )
}

/// The final text report.
pub fn print_final(
    s: &ProbeShared,
    rows: &[TargetSummary],
    top: usize,
    elapsed: f64,
    dropped: u64,
    errors: u64,
) {
    let stats = &s.stats;
    println!(
        "\n{}hook overhead ≈ {:.1} µs/call — durations below are net of it; targets marked ! are too fast to time and show counts only{}",
        c::DIM, stats.overhead_us, c::RESET
    );

    // ── ranked bottlenecks ────────────────────────────────────
    let ranked: Vec<&TargetSummary> = rows.iter().filter(|r| !r.classes.is_empty()).collect();
    println!(
        "\n{}Bottlenecks (ranked by main-thread time, then p99):{}",
        c::BOLD,
        c::RESET
    );
    if ranked.is_empty() {
        println!(
            "  {}none classified — nothing crossed the thresholds in this run{}",
            c::DIM,
            c::RESET
        );
    }
    for (i, r) in ranked.iter().enumerate() {
        println!(
            "\n  {}#{} {}{}  {}{} calls · p50 {} · p99 {} · main {:.0}% ({:.0} ms total){}",
            c::BOLD,
            i + 1,
            r.label,
            c::RESET,
            c::DIM,
            r.count,
            fmt_dur_us(r.p.wall_p50),
            fmt_dur_us(r.p.wall_p99),
            r.main_pct,
            r.main_ms,
            c::RESET
        );
        for k in &r.classes {
            let color = match k.kind {
                Kind::Blocking => c::RED,
                Kind::Compute => c::YELLOW,
                Kind::Redundant => c::CYAN,
                Kind::AllocationHeavy => c::BLUE,
                Kind::ComposeUnstable => c::GREEN,
            };
            println!("     {color}{}{}  {}", k.kind.name(), c::RESET, k.evidence);
            println!("     {}fix: {}{}", c::DIM, k.kind.fix(), c::RESET);
        }
    }

    // ── preset sections ───────────────────────────────────────
    if let Some(fid) = stats.frame_target() {
        if let Some(agg) = stats.targets.get(&fid) {
            let (frames, over16, over33) = frame_buckets(agg);
            if frames > 0 {
                let p = agg.percentiles();
                println!("\n{}Frames:{} {frames} frames, {over16} over 16.6 ms ({:.1}%), {over33} over 33 ms · p50 {} · p99 {} · worst {}",
                    c::BOLD, c::RESET, over16 as f64 / frames as f64 * 100.0, fmt_dur_us(p.wall_p50), fmt_dur_us(p.wall_p99), fmt_dur_us(p.wall_max));
                for call in agg.top_slow.iter().take(3) {
                    println!(
                        "  {:>7.1}s  {} frame",
                        call.elapsed,
                        fmt_dur_us(call.wall_us)
                    );
                    for f in call.stack.iter().take(6) {
                        println!("           {}at {f}{}", c::DIM, c::RESET);
                    }
                }
            }
        }
    }
    if let Some(m) = stats
        .meta
        .values()
        .find(|m| m.class == "android.os.Handler")
    {
        if let Some(agg) = stats.targets.get(&m.id) {
            if !agg.top_slow.is_empty() {
                println!("\n{}Slowest main-looper messages:{}", c::BOLD, c::RESET);
                for call in &agg.top_slow {
                    let args = fmt_call_args(stats, &m.label, &call.args);
                    println!(
                        "  {:>9}  [{}]  {}",
                        fmt_dur_us(call.wall_us),
                        call.thread,
                        ellipsize(&args, 100)
                    );
                    if let Some(f) = call.stack.first() {
                        println!("           {}at {f}{}", c::DIM, c::RESET);
                    }
                }
            }
        }
    }
    if !stats.startup.is_empty() {
        println!("\n{}Startup timeline:{}", c::BOLD, c::RESET);
        let mut prev: Option<f64> = None;
        for e in &stats.startup {
            let gap = match prev {
                Some(p) => format!(
                    "{}+{:>6.0} ms{}",
                    c::DIM,
                    (e.elapsed - p) * 1000.0,
                    c::RESET
                ),
                None => format!("{}          {}", c::DIM, c::RESET),
            };
            prev = Some(e.elapsed);
            println!(
                "  {:>7.3}s  {gap}  {}  {}  {}({}){}",
                e.elapsed,
                e.label,
                e.detail,
                c::DIM,
                fmt_dur_us(e.wall_us),
                c::RESET
            );
        }
        if let Some(gap) = largest_gap(stats) {
            println!(
                "  {}largest gap: {:.0} ms before {}{}",
                c::YELLOW,
                gap.0 * 1000.0,
                gap.1,
                c::RESET
            );
        }
    }
    let composables: Vec<_> = stats
        .meta
        .values()
        .filter(|m| m.compose.is_some())
        .collect();
    let state_write = stats.meta.values().find(|m| m.is_state_write);
    if !composables.is_empty() || state_write.is_some() {
        println!("\n{}Compose:{}", c::BOLD, c::RESET);
        let secs = elapsed.max(1.0);
        let frames = stats
            .frame_target()
            .and_then(|id| stats.targets.get(&id))
            .map(|a| a.count)
            .filter(|n| *n > 0);
        let per = |count: u64| -> String {
            match frames {
                Some(f) => format!(
                    "{:.1}/s, {:.2}/frame",
                    count as f64 / secs,
                    count as f64 / f as f64
                ),
                None => format!("{:.1}/s", count as f64 / secs),
            }
        };
        for m in &composables {
            if let Some(a) = stats.targets.get(&m.id) {
                println!(
                    "  {} recomposed {} times ({})",
                    m.label,
                    a.count,
                    per(a.count)
                );
                let mut parts: Vec<_> = a.unstable.iter().collect();
                parts.sort_by_key(|(i, _)| **i);
                for (i, u) in parts {
                    println!(
                        "    {}unstable param {i} ({}): equal inputs flagged changed {}×{}",
                        c::YELLOW,
                        u.class.clone().unwrap_or_else(|| "?".into()),
                        u.count,
                        c::RESET
                    );
                }
            }
        }
        if let Some(m) = state_write {
            if let Some(a) = stats.targets.get(&m.id) {
                println!("  state writes: {} ({})", a.count, per(a.count));
                if let Some((fp, n, Some(ex))) = a.most_repeated() {
                    let _ = fp;
                    println!(
                        "    {}most written holder ({n}×): {}{}",
                        c::DIM,
                        fmt_call_args(stats, &m.label, ex),
                        c::RESET
                    );
                }
            }
        }
    }
    let bind = stats.meta.values().find(|m| m.method == "onBindViewHolder");
    let create = stats
        .meta
        .values()
        .find(|m| m.method == "onCreateViewHolder");
    if let (Some(b), Some(cr)) = (bind, create) {
        let (bn, cn) = (
            stats.targets.get(&b.id).map(|a| a.count).unwrap_or(0),
            stats.targets.get(&cr.id).map(|a| a.count).unwrap_or(0),
        );
        if bn + cn > 0 {
            println!("\n{}RecyclerView:{} {bn} binds, {cn} creates (bind:create {:.1}) — a low ratio means poor view recycling", c::BOLD, c::RESET, bn as f64 / cn.max(1) as f64);
        }
    }

    // ── table ─────────────────────────────────────────────────
    println!();
    for line in table_lines(rows, top, ProbeSort::Main) {
        println!("{line}");
    }
    let mut summary = format!(
        "{} timed calls across {} targets in {elapsed:.1}s",
        stats.total_events,
        stats.targets.values().filter(|t| t.count > 0).count()
    );
    if dropped > 0 {
        summary.push_str(&format!(
            ", {}{dropped} dropped{} (agent buffer full)",
            c::YELLOW,
            c::RESET
        ));
    }
    if errors > 0 {
        summary.push_str(&format!(", {}{errors} callback errors{}", c::RED, c::RESET));
    }
    let silent: Vec<&str> = stats
        .meta
        .values()
        .filter(|m| stats.targets.get(&m.id).map_or(true, |t| t.count == 0))
        .map(|m| m.label.as_str())
        .collect();
    println!("\n{}{summary}{}", c::DIM, c::RESET);
    if !silent.is_empty() {
        println!("{}no hits: {} — not exercised, or inlined into a caller (try --deopt-caller Class.method){}", c::YELLOW, silent.join(", "), c::RESET);
    }
    for sk in &s.skipped {
        println!("{}skipped: {sk}{}", c::DIM, c::RESET);
    }
    if let Some((text, _)) = crate::stats::mem_status(s.mem.last, s.mem.baseline) {
        println!("{}{text}{}", c::DIM, c::RESET);
    }
}

/// (gap seconds, label) of the largest gap in the startup timeline.
pub fn largest_gap(stats: &ProbeStats) -> Option<(f64, String)> {
    stats
        .startup
        .windows(2)
        .map(|w| {
            (
                w[1].elapsed - w[0].elapsed,
                format!("{} {}", w[1].label, w[1].detail),
            )
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
}

pub fn summary_json(
    s: &ProbeShared,
    rows: &[TargetSummary],
    elapsed: f64,
    dropped: u64,
    errors: u64,
) -> serde_json::Value {
    let stats = &s.stats;
    let targets: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let meta = stats.meta.get(&r.id);
            serde_json::json!({
                "id": r.id, "label": r.label, "count": r.count, "rate": r.rate,
                "class": meta.map(|m| m.class.clone()), "method": meta.map(|m| m.method.clone()),
                "sig": meta.map(|m| m.sig.clone()), "static": meta.map(|m| m.is_static),
                "preset": meta.and_then(|m| m.preset.clone()),
                "p50_us": r.p.wall_p50, "p90_us": r.p.wall_p90, "p99_us": r.p.wall_p99, "max_us": r.p.wall_max,
                "cpu_pct": r.cpu_pct, "main_pct": r.main_pct, "main_ms": r.main_ms,
                "redundant_pct": r.redundant_pct, "bytes_per_call": r.bytes_per_call,
                "blocked": r.blocked, "suspend_only": r.suspend_only, "too_fast": r.too_fast,
                "classes": r.classes.iter().map(|k| serde_json::json!({
                    "kind": k.kind.name(), "evidence": k.evidence, "fix": k.kind.fix(),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let ranked: Vec<serde_json::Value> = rows
        .iter()
        .filter(|r| !r.classes.is_empty())
        .map(|r| serde_json::json!({"label": r.label, "classes": r.classes.iter().map(|k| k.kind.name()).collect::<Vec<_>>()}))
        .collect();
    let mut presets = serde_json::Map::new();
    if let Some(agg) = stats.frame_target().and_then(|id| stats.targets.get(&id)) {
        let (frames, over16, over33) = frame_buckets(agg);
        presets.insert(
            "jank".into(),
            serde_json::json!({"frames": frames, "over_16ms": over16, "over_33ms": over33}),
        );
    }
    if !stats.startup.is_empty() {
        presets.insert(
            "startup".into(),
            serde_json::json!(stats
                .startup
                .iter()
                .map(|e| serde_json::json!({
                    "t": e.elapsed, "label": e.label, "detail": e.detail, "wall_us": e.wall_us
                }))
                .collect::<Vec<_>>()),
        );
    }
    let unstable: Vec<serde_json::Value> = stats
        .meta
        .values()
        .filter(|m| m.compose.is_some())
        .flat_map(|m| {
            let t = stats.targets.get(&m.id);
            t.map(|t| t.unstable.iter().map(|(i, u)| serde_json::json!({"target": m.label, "param": i, "class": u.class, "count": u.count})).collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect();
    if !unstable.is_empty() {
        presets.insert("compose_unstable".into(), serde_json::json!(unstable));
    }
    let mut out = serde_json::json!({
        "overhead_us": stats.overhead_us,
        "events": stats.total_events,
        "elapsed_sec": (elapsed * 1000.0).round() / 1000.0,
        "dropped": dropped,
        "errors": errors,
        "targets": targets,
        "ranked": ranked,
        "presets": presets,
        "skipped": s.skipped,
    });
    if let Some(died) = &s.stream_died {
        out["stream_died"] = serde_json::json!(died);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{summarize, TargetMeta};
    use std::collections::HashMap;
    use std::time::Instant;

    #[test]
    fn summary_json_shape() {
        let mut stats = ProbeStats::default();
        stats.overhead_us = 2.0;
        stats.add_target(TargetMeta {
            id: 1,
            label: "frame (doFrame)".into(),
            class: "android.view.Choreographer".into(),
            method: "doFrame".into(),
            is_static: false,
            sig: "(J)V".into(),
            slow_us: 16_000,
            preset: Some("jank".into()),
            arg_names: HashMap::new(),
            compose: None,
            is_frame: true,
            is_state_write: false,
            is_lifecycle: false,
        });
        for w in [5_000u64, 20_000, 40_000] {
            stats.record(
                &ProbeEvent {
                    id: 1,
                    thread: "main".into(),
                    main: true,
                    wall_us: w,
                    cpu_us: w,
                    excl_us: w,
                    bytes: None,
                    fp: None,
                    flags: if w > 16_000 { 4 } else { 0 },
                    argsfp: vec![],
                    args: vec![],
                    stack: vec![],
                    ts_us: None,
                },
                0.1,
            );
        }
        let shared = ProbeShared {
            stats,
            mem: Default::default(),
            start: Instant::now(),
            stream_died: None,
            end_line: None,
            skipped: vec!["x".into()],
        };
        let rows = summarize(&shared.stats, &HashMap::new(), 1.0);
        let j = summary_json(&shared, &rows, 1.0, 0, 0);
        assert_eq!(j["overhead_us"], 2.0);
        assert_eq!(j["events"], 3);
        assert_eq!(j["targets"][0]["label"], "frame (doFrame)");
        assert_eq!(j["targets"][0]["count"], 3);
        assert_eq!(j["presets"]["jank"]["frames"], 3);
        assert_eq!(j["presets"]["jank"]["over_16ms"], 2);
        assert_eq!(j["skipped"][0], "x");
        assert!(j["ranked"].is_array());
        let lines = table_lines(&rows, 10, ProbeSort::Main);
        assert!(lines.iter().any(|l| l.contains("frame (doFrame)")));
    }
}
