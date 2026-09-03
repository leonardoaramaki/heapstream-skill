//! Post-run Markdown report with mermaid charts: memory/heap consumption
//! over time, allocation rate, biggest and fastest-growing classes, size and
//! rate percentiles, thread attribution, and allocation sites. Written after
//! every `allocs` run unless --no-report.

use crate::stats::fmt_bytes;
use crate::Shared;
use anyhow::Result;
use std::fmt::Write as _;
use std::path::PathBuf;

pub struct ReportCtx<'a> {
    pub package: &'a str,
    pub prefixes: &'a [String],
    pub excludes: &'a [String],
    pub sample: u32,
    pub duration_s: f64,
    pub dropped: u64,
    pub seen: u64,
    pub died: Option<&'a str>,
    pub process_alive: Option<bool>,
}

/// Average-downsample a series to at most `max` points.
pub(crate) fn downsample(points: &[(f64, f64)], max: usize) -> Vec<(f64, f64)> {
    if points.len() <= max {
        return points.to_vec();
    }
    let chunk = points.len().div_ceil(max);
    points
        .chunks(chunk)
        .map(|c| {
            let n = c.len() as f64;
            (
                c.iter().map(|p| p.0).sum::<f64>() / n,
                c.iter().map(|p| p.1).sum::<f64>() / n,
            )
        })
        .collect()
}

pub(crate) fn fmt_axis(vals: impl Iterator<Item = f64>) -> String {
    vals.map(|v| format!("{v:.1}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Approximate percentile of the log2-bucketed size histogram, interpolating
/// linearly inside the winning bucket.
fn size_percentile(hist: &[u64], q: f64) -> u64 {
    let total: u64 = hist.iter().sum();
    if total == 0 {
        return 0;
    }
    let target = (total as f64 * q).ceil() as u64;
    let mut seen = 0u64;
    for (i, &n) in hist.iter().enumerate() {
        if n == 0 {
            continue;
        }
        if seen + n >= target {
            let lo = 1u64 << i;
            let hi = 1u64 << (i + 1);
            let frac = (target - seen) as f64 / n as f64;
            return lo + ((hi - lo) as f64 * frac) as u64;
        }
        seen += n;
    }
    1u64 << (hist.len() - 1)
}

fn rate_percentile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len());
    sorted[idx - 1]
}

/// Trim an FQCN to its interesting tail for chart labels.
fn short_label(fqcn: &str, max: usize) -> String {
    let tail = fqcn.rsplit('.').next().unwrap_or(fqcn);
    let tail = if tail.len() > max {
        &tail[tail.len() - max..]
    } else {
        tail
    };
    tail.replace('"', "'")
}

pub(crate) fn timestamp() -> String {
    std::process::Command::new("date")
        .args(["+%Y%m%d-%H%M%S"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "report".into())
}

pub fn write(path: Option<&str>, ctx: &ReportCtx, s: &Shared) -> Result<PathBuf> {
    let path = match path {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(format!("heapstream-report-{}.md", timestamp())),
    };
    let mut md = String::new();
    let stats = &s.stats;

    // ── header ────────────────────────────────────────────────
    let _ = writeln!(md, "# heapstream allocation report — `{}`\n", ctx.package);
    let scope: Vec<String> = ctx
        .prefixes
        .iter()
        .map(|p| format!("`{p}`"))
        .chain(ctx.excludes.iter().map(|e| format!("`-{e}`")))
        .collect();
    let _ = writeln!(md, "| | |\n|---|---|");
    let _ = writeln!(md, "| Duration | {:.1}s |", ctx.duration_s);
    let _ = writeln!(
        md,
        "| Events | {} recorded ({} seen{}) — {:.0} ev/s |",
        stats.total_events,
        ctx.seen,
        if ctx.sample > 1 {
            format!(", sampled 1/{}", ctx.sample)
        } else {
            String::new()
        },
        stats.total_events as f64 / ctx.duration_s.max(1e-6),
    );
    let _ = writeln!(md, "| Bytes | {} |", fmt_bytes(stats.total_bytes as i64));
    if ctx.dropped > 0 {
        let _ = writeln!(md, "| Dropped | {} (agent buffer full) |", ctx.dropped);
    }
    if !scope.is_empty() {
        let _ = writeln!(md, "| Filter | {} |", scope.join(", "));
    }
    if let Some(m) = s.last_mem {
        let mut line = format!(
            "anon+swap {} / RAM {}",
            fmt_bytes(((m.anon_kb + m.swap_kb) * 1024) as i64),
            fmt_bytes((m.total_kb * 1024) as i64)
        );
        if let (Some(java), Some(limit)) = (m.java_kb, m.java_limit_kb) {
            let _ = write!(
                line,
                " · java heap {} / {} limit ({:.1}%)",
                fmt_bytes((java * 1024) as i64),
                fmt_bytes((limit * 1024) as i64),
                java as f64 / limit as f64 * 100.0
            );
        }
        if let Some(native) = m.native_kb {
            let _ = write!(line, " · native {}", fmt_bytes((native * 1024) as i64));
        }
        let _ = writeln!(md, "| Final memory | {line} |");
    }
    if let Some(died) = ctx.died {
        let verdict = match ctx.process_alive {
            Some(false) => "the app process is gone — it crashed or was killed mid-stream",
            Some(true) => "the app process survived; the agent connection dropped",
            None => "",
        };
        let _ = writeln!(
            md,
            "\n> ⚠️ **Stream ended unexpectedly** ({died}). {verdict}"
        );
    }

    // ── memory over time ──────────────────────────────────────
    if s.mem_history.len() >= 2 {
        let anon = downsample(&s.mem_history, 48);
        let heap = downsample(&s.heap_history, 48);
        let java = downsample(&s.java_history, 48);
        let limit_mib = s
            .last_mem
            .and_then(|m| m.java_limit_kb)
            .map(|kb| kb as f64 / 1024.0);
        let y_max = anon
            .iter()
            .chain(heap.iter())
            .map(|p| p.1)
            .fold(limit_mib.unwrap_or(0.0), f64::max)
            * 1.08;
        let _ = writeln!(md, "\n## Memory over time\n");
        let _ = writeln!(md, "```mermaid\nxychart-beta");
        let _ = writeln!(md, "    title \"Memory (MiB) over elapsed seconds\"");
        let _ = writeln!(md, "    x-axis [{}]", fmt_axis(anon.iter().map(|p| p.0)));
        let _ = writeln!(md, "    y-axis \"MiB\" 0 --> {y_max:.0}");
        let _ = writeln!(md, "    line [{}]", fmt_axis(anon.iter().map(|p| p.1)));
        let mut series = vec!["anon RSS + swap (process footprint)"];
        if heap.len() >= 2 {
            let _ = writeln!(md, "    line [{}]", fmt_axis(heap.iter().map(|p| p.1)));
            series.push("heap java+native");
        }
        if java.len() >= 2 {
            let _ = writeln!(md, "    line [{}]", fmt_axis(java.iter().map(|p| p.1)));
            series.push("java (managed) heap");
        }
        if let Some(limit) = limit_mib {
            let _ = writeln!(md, "    line [{}]", fmt_axis(anon.iter().map(|_| limit)));
            series.push("managed-heap growth limit (OOM ceiling)");
        }
        let _ = writeln!(md, "```");
        let numbered: Vec<String> = series
            .iter()
            .enumerate()
            .map(|(i, name)| format!("{}. {name}", i + 1))
            .collect();
        let _ = writeln!(
            md,
            "\n*Series (top to bottom of the chart legend-less order):* {}",
            numbered.join("  ")
        );
    }

    // ── allocation rate over time ─────────────────────────────
    if s.rate_secs.len() >= 2 {
        let pts: Vec<(f64, f64)> = s
            .rate_secs
            .iter()
            .enumerate()
            .map(|(i, &n)| (i as f64, n as f64))
            .collect();
        let pts = downsample(&pts, 48);
        let y_max = pts.iter().map(|p| p.1).fold(1.0, f64::max) * 1.1;
        let _ = writeln!(md, "\n## Allocation rate over time\n");
        let _ = writeln!(md, "```mermaid\nxychart-beta");
        let _ = writeln!(md, "    title \"Recorded allocations per second\"");
        let _ = writeln!(md, "    x-axis [{}]", fmt_axis(pts.iter().map(|p| p.0)));
        let _ = writeln!(md, "    y-axis \"events/s\" 0 --> {y_max:.0}");
        let _ = writeln!(md, "    bar [{}]", fmt_axis(pts.iter().map(|p| p.1)));
        let _ = writeln!(md, "```");
    }

    // ── percentiles ───────────────────────────────────────────
    let _ = writeln!(md, "\n## Percentiles\n");
    let _ = writeln!(md, "| Metric | p50 | p90 | p99 | peak/mean |");
    let _ = writeln!(md, "|---|---|---|---|---|");
    let mean = if stats.total_events > 0 {
        stats.total_bytes / stats.total_events
    } else {
        0
    };
    let _ = writeln!(
        md,
        "| Allocation size | {} | {} | {} | mean {} |",
        fmt_bytes(size_percentile(&stats.size_hist, 0.50) as i64),
        fmt_bytes(size_percentile(&stats.size_hist, 0.90) as i64),
        fmt_bytes(size_percentile(&stats.size_hist, 0.99) as i64),
        fmt_bytes(mean as i64),
    );
    let mut rates = s.rate_secs.clone();
    rates.sort_unstable();
    let _ = writeln!(
        md,
        "| Allocation rate (ev/s) | {} | {} | {} | peak {} |",
        rate_percentile(&rates, 0.50),
        rate_percentile(&rates, 0.90),
        rate_percentile(&rates, 0.99),
        rates.last().copied().unwrap_or(0),
    );
    let _ = writeln!(
        md,
        "\n*Size percentiles are interpolated from a log2 histogram — treat them as \
         bucket-accurate, not byte-exact.*"
    );

    // ── top classes ───────────────────────────────────────────
    let mut top: Vec<(&String, &crate::stats::ClassAgg)> = stats.agg.iter().collect();
    top.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
    if !top.is_empty() {
        let _ = writeln!(md, "\n## Where the bytes went\n");
        let shown = &top[..top.len().min(8)];
        let shown_bytes: u64 = shown.iter().map(|(_, a)| a.bytes).sum();
        let other = stats.total_bytes.saturating_sub(shown_bytes);
        let _ = writeln!(md, "```mermaid\npie showData");
        let _ = writeln!(md, "    title Bytes by class (top {})", shown.len());
        for (fqcn, a) in shown {
            let _ = writeln!(md, "    \"{}\" : {}", short_label(fqcn, 28), a.bytes);
        }
        if other > 0 {
            let _ = writeln!(md, "    \"(other)\" : {other}");
        }
        let _ = writeln!(md, "```");

        let _ = writeln!(md, "\n| Class | Count | Bytes | % of total |");
        let _ = writeln!(md, "|---|---|---|---|");
        for (fqcn, a) in top.iter().take(15) {
            let _ = writeln!(
                md,
                "| `{}` | {} | {} | {:.1}% |",
                fqcn,
                a.count,
                fmt_bytes(a.bytes as i64),
                a.bytes as f64 / stats.total_bytes.max(1) as f64 * 100.0,
            );
        }
    }

    // ── growth timelines ──────────────────────────────────────
    let mut growers: Vec<(&String, &Vec<(f64, u64)>)> = s
        .class_timeline
        .iter()
        .filter(|(_, series)| series.len() >= 3)
        .collect();
    // "Largest growing" = biggest count delta over the sampled window.
    growers.sort_by_key(|(_, series)| {
        std::cmp::Reverse(
            series.last().map(|p| p.1).unwrap_or(0) - series.first().map(|p| p.1).unwrap_or(0),
        )
    });
    if !growers.is_empty() {
        let _ = writeln!(md, "\n## Largest growing classes\n");
        let _ = writeln!(
            md,
            "Cumulative recorded instances over time for the run's heaviest classes \
             (sampled every ~2s). A straight climb is steady churn; an elbow marks the \
             moment a flow started allocating.\n"
        );
        for (fqcn, series) in growers.iter().take(5) {
            let pts: Vec<(f64, f64)> = series.iter().map(|&(t, c)| (t, c as f64)).collect();
            let pts = downsample(&pts, 40);
            let y_max = pts.iter().map(|p| p.1).fold(1.0, f64::max) * 1.1;
            let _ = writeln!(md, "```mermaid\nxychart-beta");
            let _ = writeln!(md, "    title \"{}\"", short_label(fqcn, 60));
            let _ = writeln!(md, "    x-axis [{}]", fmt_axis(pts.iter().map(|p| p.0)));
            let _ = writeln!(md, "    y-axis \"count\" 0 --> {y_max:.0}");
            let _ = writeln!(md, "    line [{}]", fmt_axis(pts.iter().map(|p| p.1)));
            let _ = writeln!(md, "```");
            let delta = series.last().unwrap().1 - series.first().unwrap().1;
            let _ = writeln!(
                md,
                "*`{fqcn}` — +{delta} instances over the sampled window.*\n"
            );
        }
    }

    // ── threads ───────────────────────────────────────────────
    if !stats.thread_counts.is_empty() {
        let mut threads: Vec<(&String, &u64)> = stats.thread_counts.iter().collect();
        threads.sort_by(|a, b| b.1.cmp(a.1));
        let _ = writeln!(md, "\n## Allocating threads\n");
        let _ = writeln!(md, "```mermaid\npie showData");
        let _ = writeln!(
            md,
            "    title Events by thread (top {})",
            threads.len().min(8)
        );
        for (name, count) in threads.iter().take(8) {
            let label = if name.is_empty() {
                "(unnamed)"
            } else {
                name.as_str()
            };
            let _ = writeln!(md, "    \"{}\" : {}", label.replace('"', "'"), count);
        }
        let _ = writeln!(md, "```");
    }

    // ── allocation sites ──────────────────────────────────────
    if !stats.sites.is_empty() {
        let mut sites: Vec<_> = stats.sites.iter().collect();
        sites.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
        let _ = writeln!(md, "\n## Top allocation sites\n");
        for (i, ((fqcn, stack), a)) in sites.iter().take(5).enumerate() {
            let _ = writeln!(
                md,
                "**#{} — {}× `{}` ({})**\n",
                i + 1,
                a.count,
                fqcn,
                fmt_bytes(a.bytes as i64)
            );
            let _ = writeln!(md, "```");
            for frame in stack.iter().take(10) {
                let _ = writeln!(md, "at {frame}");
            }
            if stack.len() > 10 {
                let _ = writeln!(md, "… +{} frames", stack.len() - 10);
            }
            let _ = writeln!(md, "```\n");
        }
    }

    let _ = writeln!(
        md,
        "\n---\n*Generated by `heapstream allocs` — JVMTI VMObjectAlloc stream; \
         counts are recorded events{} and exclude allocations before attach.*",
        if ctx.sample > 1 { " (sampled)" } else { "" }
    );

    std::fs::write(&path, md)?;
    Ok(path)
}
