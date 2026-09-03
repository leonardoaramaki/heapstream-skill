//! Post-run Markdown report for `heapstream probe`: ranked bottlenecks with
//! evidence and fix categories, frame timeline (mermaid), per-target rate
//! curves, startup timeline, Compose recompositions vs state writes, and the
//! per-target table.

use crate::classify::{fmt_dur_us, frame_buckets, Kind, TargetSummary};
use crate::probe::ProbeShared;
use crate::probe_render::largest_gap;
use crate::report::{downsample, fmt_axis, timestamp};
use crate::stats::fmt_bytes;
use anyhow::Result;
use std::fmt::Write as _;
use std::path::PathBuf;

pub struct Ctx<'a> {
    pub package: &'a str,
    pub presets: &'a [String],
    pub targets: &'a [String],
    pub duration_s: f64,
    pub dropped: u64,
    pub errors: u64,
    pub died: Option<&'a str>,
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

pub fn write(
    path: Option<&str>,
    ctx: &Ctx,
    s: &ProbeShared,
    rows: &[TargetSummary],
) -> Result<PathBuf> {
    let path = match path {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(format!("heapstream-probe-{}.md", timestamp())),
    };
    let stats = &s.stats;
    let mut md = String::new();

    let _ = writeln!(md, "# heapstream probe report — `{}`\n", ctx.package);
    let _ = writeln!(md, "| | |\n|---|---|");
    let _ = writeln!(md, "| Duration | {:.1}s |", ctx.duration_s);
    if !ctx.presets.is_empty() {
        let _ = writeln!(
            md,
            "| Presets | {} |",
            ctx.presets
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !ctx.targets.is_empty() {
        let _ = writeln!(
            md,
            "| Targets | {} |",
            ctx.targets
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let _ = writeln!(md, "| Timed calls | {} |", stats.total_events);
    let _ = writeln!(
        md,
        "| Hook overhead | {:.1} µs/call (durations are net of it) |",
        stats.overhead_us
    );
    if ctx.dropped > 0 {
        let _ = writeln!(md, "| Dropped | {} (agent buffer full) |", ctx.dropped);
    }
    if ctx.errors > 0 {
        let _ = writeln!(md, "| Callback errors | {} |", ctx.errors);
    }
    if let Some(died) = ctx.died {
        let _ = writeln!(md, "\n> ⚠️ **Stream ended unexpectedly** ({died}).");
    }
    let _ = writeln!(
        md,
        "\n*Debuggable-build numbers: rankings, ratios and percentiles are trustworthy; \
         absolute milliseconds are not comparable to release builds.*"
    );

    // ── ranked bottlenecks ────────────────────────────────────
    let _ = writeln!(md, "\n## Bottlenecks\n");
    let ranked: Vec<&TargetSummary> = rows.iter().filter(|r| !r.classes.is_empty()).collect();
    if ranked.is_empty() {
        let _ = writeln!(
            md,
            "Nothing crossed the classification thresholds in this run."
        );
    }
    for (i, r) in ranked.iter().enumerate() {
        let _ = writeln!(
            md,
            "### #{} {} — {} calls · p50 {} · p99 {} · main {:.0}% ({:.0} ms)\n",
            i + 1,
            md_escape(&r.label),
            r.count,
            fmt_dur_us(r.p.wall_p50),
            fmt_dur_us(r.p.wall_p99),
            r.main_pct,
            r.main_ms
        );
        for k in &r.classes {
            let _ = writeln!(
                md,
                "- **{}** — {}  \n  *fix:* {}",
                k.kind.name(),
                md_escape(&k.evidence),
                k.kind.fix()
            );
        }
        let _ = writeln!(md);
    }

    // ── frames ────────────────────────────────────────────────
    if let Some(agg) = stats.frame_target().and_then(|id| stats.targets.get(&id)) {
        if agg.timeline.len() >= 2 {
            let (frames, over16, over33) = frame_buckets(agg);
            let _ = writeln!(md, "## Frames\n");
            let _ = writeln!(
                md,
                "{frames} frames · {over16} over 16.6 ms · {over33} over 33 ms · p99 {}\n",
                fmt_dur_us(agg.percentiles().wall_p99)
            );
            let pts: Vec<(f64, f64)> = agg
                .timeline
                .iter()
                .map(|(t, w)| (*t, *w as f64 / 1000.0))
                .collect();
            let pts = downsample(&pts, 60);
            let y_max = pts.iter().map(|p| p.1).fold(16.7, f64::max) * 1.1;
            let _ = writeln!(md, "```mermaid\nxychart-beta");
            let _ = writeln!(md, "    title \"Frame duration (ms) over elapsed seconds\"");
            let _ = writeln!(md, "    x-axis [{}]", fmt_axis(pts.iter().map(|p| p.0)));
            let _ = writeln!(md, "    y-axis \"ms\" 0 --> {y_max:.0}");
            let _ = writeln!(md, "    line [{}]", fmt_axis(pts.iter().map(|p| p.1)));
            let _ = writeln!(md, "    line [{}]", fmt_axis(pts.iter().map(|_| 16.7)));
            let _ = writeln!(
                md,
                "```\n*Frame time (averaged per bucket) vs the 16.7 ms budget line.*\n"
            );
            for call in agg.top_slow.iter().take(3) {
                let _ = writeln!(
                    md,
                    "**{} frame at {:.1}s**\n",
                    fmt_dur_us(call.wall_us),
                    call.elapsed
                );
                if !call.stack.is_empty() {
                    let _ = writeln!(md, "```");
                    for f in call.stack.iter().take(10) {
                        let _ = writeln!(md, "at {f}");
                    }
                    let _ = writeln!(md, "```\n");
                }
            }
        }
    }

    // ── slow looper messages ──────────────────────────────────
    if let Some(m) = stats
        .meta
        .values()
        .find(|m| m.class == "android.os.Handler")
    {
        if let Some(agg) = stats.targets.get(&m.id) {
            if !agg.top_slow.is_empty() {
                let _ = writeln!(md, "## Slowest main-looper messages\n");
                let _ = writeln!(md, "| Duration | Thread | Message |\n|---|---|---|");
                for call in &agg.top_slow {
                    let text: Vec<String> = call.args.iter().map(|(_, t)| t.clone()).collect();
                    let _ = writeln!(
                        md,
                        "| {} | {} | `{}` |",
                        fmt_dur_us(call.wall_us),
                        call.thread,
                        md_escape(&text.join(" "))
                    );
                }
                let _ = writeln!(md);
            }
        }
    }

    // ── startup timeline ──────────────────────────────────────
    if !stats.startup.is_empty() {
        let _ = writeln!(md, "## Startup timeline\n");
        let _ = writeln!(
            md,
            "| t | gap | Event | Detail | Duration |\n|---|---|---|---|---|"
        );
        let mut prev: Option<f64> = None;
        for e in &stats.startup {
            let gap = prev
                .map(|p| format!("+{:.0} ms", (e.elapsed - p) * 1000.0))
                .unwrap_or_default();
            prev = Some(e.elapsed);
            let _ = writeln!(
                md,
                "| {:.3}s | {gap} | {} | `{}` | {} |",
                e.elapsed,
                e.label,
                md_escape(&e.detail),
                fmt_dur_us(e.wall_us)
            );
        }
        if let Some((gap, label)) = largest_gap(stats) {
            let _ = writeln!(
                md,
                "\n**Largest gap:** {:.0} ms before {}.",
                gap * 1000.0,
                md_escape(&label)
            );
        }
        let _ = writeln!(md);
    }

    // ── compose ───────────────────────────────────────────────
    let composables: Vec<_> = stats
        .meta
        .values()
        .filter(|m| m.compose.is_some())
        .collect();
    let state_write = stats.meta.values().find(|m| m.is_state_write);
    if !composables.is_empty() || state_write.is_some() {
        let _ = writeln!(md, "## Compose\n");
        let mut series: Vec<(String, Vec<u64>)> = Vec::new();
        for m in &composables {
            if let Some(v) = stats.per_sec.get(&m.id) {
                series.push((format!("{} recompositions", m.label), v.clone()));
            }
        }
        if let Some(m) = state_write {
            if let Some(v) = stats.per_sec.get(&m.id) {
                series.push(("state writes".into(), v.clone()));
            }
        }
        if let Some(fid) = stats.frame_target() {
            if let Some(v) = stats.per_sec.get(&fid) {
                series.push(("frames".into(), v.clone()));
            }
        }
        let len = series.iter().map(|(_, v)| v.len()).max().unwrap_or(0);
        if len >= 2 && !series.is_empty() {
            let y_max = series
                .iter()
                .flat_map(|(_, v)| v.iter())
                .copied()
                .max()
                .unwrap_or(1) as f64
                * 1.1;
            let _ = writeln!(md, "```mermaid\nxychart-beta");
            let _ = writeln!(
                md,
                "    title \"Per second: recompositions, state writes, frames\""
            );
            let _ = writeln!(md, "    x-axis [{}]", fmt_axis((0..len).map(|i| i as f64)));
            let _ = writeln!(md, "    y-axis \"count/s\" 0 --> {y_max:.0}");
            for (_, v) in &series {
                let _ = writeln!(
                    md,
                    "    line [{}]",
                    fmt_axis((0..len).map(|i| v.get(i).copied().unwrap_or(0) as f64))
                );
            }
            let _ = writeln!(md, "```");
            let names: Vec<String> = series
                .iter()
                .enumerate()
                .map(|(i, (n, _))| format!("{}. {n}", i + 1))
                .collect();
            let _ = writeln!(md, "*Series:* {}\n", names.join("  "));
        }
        for m in &composables {
            if let Some(a) = stats.targets.get(&m.id) {
                let _ = writeln!(
                    md,
                    "- **{}**: {} recompositions",
                    md_escape(&m.label),
                    a.count
                );
                let mut parts: Vec<_> = a.unstable.iter().collect();
                parts.sort_by_key(|(i, _)| **i);
                for (i, u) in parts {
                    let _ = writeln!(
                        md,
                        "  - unstable parameter {i} (`{}`): equal inputs flagged changed {}×",
                        u.class.clone().unwrap_or_else(|| "?".into()),
                        u.count
                    );
                }
            }
        }
        let _ = writeln!(md);
    }

    // ── per-target rate curves ────────────────────────────────
    let mut busiest: Vec<(&u64, &Vec<u64>)> =
        stats.per_sec.iter().filter(|(_, v)| v.len() >= 3).collect();
    busiest.sort_by_key(|(_, v)| std::cmp::Reverse(v.iter().sum::<u64>()));
    if !busiest.is_empty() {
        let _ = writeln!(md, "## Call rate over time\n");
        for (id, v) in busiest.iter().take(4) {
            let label = stats
                .meta
                .get(id)
                .map(|m| m.label.clone())
                .unwrap_or_else(|| format!("#{id}"));
            let pts: Vec<(f64, f64)> = v
                .iter()
                .enumerate()
                .map(|(i, n)| (i as f64, *n as f64))
                .collect();
            let pts = downsample(&pts, 48);
            let y_max = pts.iter().map(|p| p.1).fold(1.0, f64::max) * 1.1;
            let _ = writeln!(md, "```mermaid\nxychart-beta");
            let _ = writeln!(
                md,
                "    title \"{} — calls per second\"",
                label.replace('"', "'")
            );
            let _ = writeln!(md, "    x-axis [{}]", fmt_axis(pts.iter().map(|p| p.0)));
            let _ = writeln!(md, "    y-axis \"calls/s\" 0 --> {y_max:.0}");
            let _ = writeln!(md, "    bar [{}]", fmt_axis(pts.iter().map(|p| p.1)));
            let _ = writeln!(md, "```\n");
        }
    }

    // ── table ─────────────────────────────────────────────────
    let _ = writeln!(md, "## All targets\n");
    let _ = writeln!(md, "| Target | Preset | Calls | p50 | p99 | max | cpu% | main% | redundant | bytes/call | flags | classes |");
    let _ = writeln!(md, "|---|---|---|---|---|---|---|---|---|---|---|---|");
    for r in rows {
        let preset = stats
            .meta
            .get(&r.id)
            .and_then(|m| m.preset.clone())
            .unwrap_or_else(|| "--target".into());
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} | {:.0} | {:.0} | {} | {} | {} | {} |",
            md_escape(&r.label),
            preset,
            r.count,
            fmt_dur_us(r.p.wall_p50),
            fmt_dur_us(r.p.wall_p99),
            fmt_dur_us(r.p.wall_max),
            r.cpu_pct,
            r.main_pct,
            r.redundant_pct
                .map(|p| format!("{p:.0}%"))
                .unwrap_or_else(|| "-".into()),
            r.bytes_per_call
                .map(|b| fmt_bytes(b as i64))
                .unwrap_or_else(|| "-".into()),
            r.flags(),
            r.classes
                .iter()
                .map(|k| k.kind.name())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let silent: Vec<String> = stats
        .meta
        .values()
        .filter(|m| stats.targets.get(&m.id).map_or(true, |t| t.count == 0))
        .map(|m| format!("`{}`", m.label))
        .collect();
    if !silent.is_empty() {
        let _ = writeln!(
            md,
            "\nNo hits: {} — not exercised during the run, or inlined into a caller.",
            silent.join(", ")
        );
    }
    if !s.skipped.is_empty() {
        let _ = writeln!(
            md,
            "\nSkipped: {}",
            s.skipped
                .iter()
                .map(|x| md_escape(x))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    let kinds = [
        Kind::Blocking,
        Kind::Compute,
        Kind::Redundant,
        Kind::AllocationHeavy,
        Kind::ComposeUnstable,
    ];
    let _ = writeln!(md, "\n### Classification key\n");
    for k in kinds {
        let _ = writeln!(md, "- **{}** → {}", k.name(), k.fix());
    }
    let _ = writeln!(
        md,
        "\n---\n*Generated by `heapstream probe` — LSPlant method hooks, removed when the command exited.*"
    );

    std::fs::write(&path, md)?;
    Ok(path)
}
