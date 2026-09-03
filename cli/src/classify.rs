//! Probe event model, per-target aggregation, and bottleneck classification.
//!
//! Events arrive as `P` lines from the agent (see jvmti/src/probe.rs). Each
//! probed target accumulates wall/CPU samples, main-thread share, argument
//! fingerprints (redundancy), allocation bytes, slow calls with stacks, and
//! — for composables — per-parameter stability evidence. `summarize` turns
//! that into a ranked list of classified bottlenecks.

use std::collections::{HashMap, VecDeque};

pub const FLAG_SUSPENDED: u32 = 1;
pub const FLAG_EXCEPTION: u32 = 2;
pub const FLAG_SLOW: u32 = 4;
// Flag bit 8 (arguments rendered) is implied by a non-empty `args` list.

/// Reservoir size for per-target latency samples.
const SAMPLE_CAP: usize = 50_000;
const DISTINCT_FP_CAP: usize = 20_000;
const SLOW_KEEP: usize = 10;
const TIMELINE_CAP: usize = 100_000;

// ── events ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeEvent {
    pub id: u64,
    pub thread: String,
    pub main: bool,
    pub wall_us: u64,
    pub cpu_us: u64,
    pub excl_us: u64,
    /// None when the probe didn't ask for allocation bytes (-1 on the wire).
    pub bytes: Option<u64>,
    pub fp: Option<u64>,
    pub flags: u32,
    /// Per-argument hashCodes (argsfp=1), in args-array order.
    pub argsfp: Vec<u32>,
    /// Rendered arguments: (args index, text).
    pub args: Vec<(usize, String)>,
    pub stack: Vec<String>,
    /// Agent-side timestamp: µs since PROBE_STREAM started (`t=`). Preferred
    /// over arrival time for frame and startup timelines.
    pub ts_us: Option<u64>,
}

impl ProbeEvent {
    pub fn is_slow(&self) -> bool {
        self.flags & FLAG_SLOW != 0
    }
    pub fn is_suspended(&self) -> bool {
        self.flags & FLAG_SUSPENDED != 0
    }
    pub fn threw(&self) -> bool {
        self.flags & FLAG_EXCEPTION != 0
    }
}

/// Undo the agent's escaping of rendered argument text.
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(';') => out.push(';'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Split on unescaped ';' (the args= field separator).
fn split_unescaped(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push('\\');
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ';' {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\');
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Parse one `P` line. Returns None for anything else.
pub fn parse_probe_line(line: &str) -> Option<ProbeEvent> {
    let mut it = line.split('\t');
    if it.next()? != "P" {
        return None;
    }
    let id = it.next()?.parse().ok()?;
    let thread = it.next()?.to_string();
    let main = it.next()? == "1";
    let wall_us = it.next()?.parse().ok()?;
    let cpu_us = it.next()?.parse().ok()?;
    let excl_us = it.next()?.parse().ok()?;
    let bytes: i64 = it.next()?.parse().ok()?;
    let fp = match it.next()? {
        "-" => None,
        h => Some(u64::from_str_radix(h, 16).ok()?),
    };
    let flags = it.next()?.parse().ok()?;
    let mut ev = ProbeEvent {
        id,
        thread,
        main,
        wall_us,
        cpu_us,
        excl_us,
        bytes: (bytes >= 0).then_some(bytes as u64),
        fp,
        flags,
        argsfp: Vec::new(),
        args: Vec::new(),
        stack: Vec::new(),
        ts_us: None,
    };
    for field in it {
        if let Some(v) = field.strip_prefix("t=") {
            ev.ts_us = v.parse().ok();
        } else if let Some(v) = field.strip_prefix("argsfp=") {
            ev.argsfp = v
                .split(',')
                .filter(|s| !s.is_empty())
                .filter_map(|h| u32::from_str_radix(h, 16).ok())
                .collect();
        } else if let Some(v) = field.strip_prefix("args=") {
            ev.args = split_unescaped(v)
                .into_iter()
                .filter_map(|kv| {
                    let (i, text) = kv.split_once('=')?;
                    Some((i.parse().ok()?, unescape(text)))
                })
                .collect();
        } else if let Some(v) = field.strip_prefix("stack=") {
            ev.stack = v
                .split(';')
                .filter(|f| !f.is_empty())
                .map(str::to_string)
                .collect();
        }
    }
    Some(ev)
}

// ── target metadata ────────────────────────────────────────────

/// What a Compose-compiled composable looks like on the wire: real params,
/// then `Composer $composer`, `int $changed`[, `int $default`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeInfo {
    /// Args-array index of the first real parameter (1 for instance methods).
    pub first_param: usize,
    pub n_params: usize,
    /// Args-array index of `$changed`.
    pub changed_idx: usize,
}

/// Split a JNI method signature into parameter descriptors.
pub fn sig_params(sig: &str) -> Vec<String> {
    let inner = sig
        .strip_prefix('(')
        .and_then(|s| s.split_once(')'))
        .map(|(p, _)| p)
        .unwrap_or("");
    let mut out = Vec::new();
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let start = i;
        while i < chars.len() && chars[i] == '[' {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == 'L' {
            while i < chars.len() && chars[i] != ';' {
                i += 1;
            }
        }
        i += 1;
        out.push(chars[start..i.min(chars.len())].iter().collect());
    }
    out
}

/// Number of parameters in a JNI method signature such as `(ILjava/lang/String;[J)V`.
pub fn jni_param_count(sig: &str) -> usize {
    let Some(inner) = sig.strip_prefix('(').and_then(|r| r.split(')').next()) else {
        return 0;
    };
    let b = inner.as_bytes();
    let (mut i, mut n) = (0, 0);
    while i < b.len() {
        while i < b.len() && b[i] == b'[' {
            i += 1;
        }
        if i < b.len() && b[i] == b'L' {
            while i < b.len() && b[i] != b';' {
                i += 1;
            }
        }
        i += 1;
        n += 1;
    }
    n
}

pub fn compose_info(sig: &str, is_static: bool) -> Option<ComposeInfo> {
    let params = sig_params(sig);
    let composer = params
        .iter()
        .position(|p| p == "Landroidx/compose/runtime/Composer;")?;
    if params.get(composer + 1).map(String::as_str) != Some("I") {
        return None;
    }
    let first_param = if is_static { 0 } else { 1 };
    Some(ComposeInfo {
        first_param,
        n_params: composer,
        changed_idx: first_param + composer + 1,
    })
}

#[derive(Debug, Clone)]
pub struct TargetMeta {
    pub id: u64,
    pub label: String,
    pub class: String,
    pub method: String,
    pub is_static: bool,
    pub sig: String,
    pub slow_us: u64,
    pub preset: Option<String>,
    /// Names for rendered args, by args index.
    pub arg_names: HashMap<usize, String>,
    pub compose: Option<ComposeInfo>,
    pub is_frame: bool,
    pub is_state_write: bool,
    pub is_lifecycle: bool,
}

// ── aggregation ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SlowCall {
    pub elapsed: f64,
    pub thread: String,
    pub wall_us: u64,
    pub cpu_us: u64,
    pub args: Vec<(usize, String)>,
    pub stack: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Unstable {
    pub count: u64,
    pub class: Option<String>,
}

#[derive(Debug, Default)]
pub struct TargetAgg {
    pub count: u64,
    pub wall_total: u64,
    pub cpu_total: u64,
    pub excl_total: u64,
    pub main_count: u64,
    pub main_wall: u64,
    pub bytes_total: u64,
    pub bytes_count: u64,
    pub suspended: u64,
    pub exceptions: u64,
    pub slow_count: u64,
    /// (wall_us, cpu_us) reservoir.
    pub samples: Vec<(u32, u32)>,
    pub fp_counts: HashMap<u64, u64>,
    pub fp_example: HashMap<u64, Vec<(usize, String)>>,
    pub fp_overflow: bool,
    pub recent_slow: VecDeque<SlowCall>,
    pub top_slow: Vec<SlowCall>,
    pub stack_counts: HashMap<Vec<String>, u64>,
    /// (elapsed s, wall_us) per recorded event — frame and rate timelines.
    pub timeline: Vec<(f64, u32)>,
    pub unstable: HashMap<usize, Unstable>,
    prev_argsfp: Option<Vec<u32>>,
    window: u64,
    ema: f64,
    seen_intervals: u32,
}

impl TargetAgg {
    fn record(&mut self, ev: &ProbeEvent, elapsed: f64, meta: Option<&TargetMeta>) {
        self.count += 1;
        self.wall_total += ev.wall_us;
        self.cpu_total += ev.cpu_us;
        self.excl_total += ev.excl_us;
        if ev.main {
            self.main_count += 1;
            self.main_wall += ev.wall_us;
        }
        if let Some(b) = ev.bytes {
            self.bytes_total += b;
            self.bytes_count += 1;
        }
        if ev.is_suspended() {
            self.suspended += 1;
        }
        if ev.threw() {
            self.exceptions += 1;
        }
        self.window += 1;

        let sample = (
            ev.wall_us.min(u32::MAX as u64) as u32,
            ev.cpu_us.min(u32::MAX as u64) as u32,
        );
        if self.samples.len() < SAMPLE_CAP {
            self.samples.push(sample);
        } else {
            // Reservoir: keep a uniform sample of the whole run.
            let j = (self.count as usize * 2_654_435_761usize) % self.count as usize;
            if j < SAMPLE_CAP {
                self.samples[j] = sample;
            }
        }
        if self.timeline.len() < TIMELINE_CAP {
            self.timeline.push((elapsed, sample.0));
        }

        if let Some(fp) = ev.fp {
            if self.fp_counts.len() < DISTINCT_FP_CAP || self.fp_counts.contains_key(&fp) {
                *self.fp_counts.entry(fp).or_default() += 1;
                if !ev.args.is_empty() && !self.fp_example.contains_key(&fp) {
                    self.fp_example.insert(fp, ev.args.clone());
                }
            } else {
                self.fp_overflow = true;
            }
        }

        if ev.is_slow() {
            self.slow_count += 1;
            let call = SlowCall {
                elapsed,
                thread: ev.thread.clone(),
                wall_us: ev.wall_us,
                cpu_us: ev.cpu_us,
                args: ev.args.clone(),
                stack: ev.stack.clone(),
            };
            if !ev.stack.is_empty() {
                *self.stack_counts.entry(ev.stack.clone()).or_default() += 1;
            }
            if self.recent_slow.len() >= SLOW_KEEP {
                self.recent_slow.pop_front();
            }
            self.recent_slow.push_back(call.clone());
            self.top_slow.push(call);
            if self.top_slow.len() > 5 {
                self.top_slow.sort_by(|a, b| b.wall_us.cmp(&a.wall_us));
                self.top_slow.truncate(5);
            }
        }

        if let Some(ci) = meta.and_then(|m| m.compose.as_ref()) {
            self.record_compose(ev, ci);
        }
    }

    /// Compose stability heuristic. `$changed` reserves bit 0; each parameter
    /// then owns 3 bits starting at bit 1: 0b000 uncertain, 0b001 same,
    /// 0b010 different, 0b011 static. A parameter whose hashCode equals the
    /// previous call's value yet arrives flagged "different" is one Compose
    /// could not prove stable — the classic unstable-model recomposition.
    /// Approximation: the previous call to this *target*, not per call site.
    fn record_compose(&mut self, ev: &ProbeEvent, ci: &ComposeInfo) {
        let Some(&changed) = ev.argsfp.get(ci.changed_idx) else {
            return;
        };
        if let Some(prev) = &self.prev_argsfp {
            for i in 0..ci.n_params {
                let idx = ci.first_param + i;
                let (Some(cur), Some(old)) = (ev.argsfp.get(idx), prev.get(idx)) else {
                    continue;
                };
                let slice = (changed >> (1 + 3 * i)) & 0b111;
                if cur == old && slice == 0b010 {
                    let u = self.unstable.entry(i).or_default();
                    u.count += 1;
                    if u.class.is_none() {
                        u.class = ev
                            .args
                            .iter()
                            .find(|(j, _)| *j == idx)
                            .map(|(_, t)| t.clone());
                    }
                }
            }
        }
        if !ev.argsfp.is_empty() {
            self.prev_argsfp = Some(ev.argsfp.clone());
        }
    }

    pub fn distinct_fps(&self) -> usize {
        self.fp_counts.len()
    }

    /// Redundancy as a fraction of calls that repeated an earlier fingerprint.
    pub fn redundant_frac(&self) -> Option<f64> {
        if self.fp_counts.is_empty() || self.count == 0 {
            return None;
        }
        let fp_calls: u64 = self.fp_counts.values().sum();
        Some(1.0 - self.fp_counts.len() as f64 / fp_calls.max(1) as f64)
    }

    pub fn most_repeated(&self) -> Option<(u64, u64, Option<&Vec<(usize, String)>>)> {
        let (fp, n) = self.fp_counts.iter().max_by_key(|(_, n)| **n)?;
        Some((*fp, *n, self.fp_example.get(fp)))
    }

    pub fn top_stack(&self) -> Option<(&Vec<String>, u64)> {
        self.stack_counts
            .iter()
            .max_by_key(|(_, n)| **n)
            .map(|(s, n)| (s, *n))
    }

    pub fn percentiles(&self) -> Percentiles {
        let mut wall: Vec<u32> = self.samples.iter().map(|s| s.0).collect();
        let mut cpu: Vec<u32> = self.samples.iter().map(|s| s.1).collect();
        wall.sort_unstable();
        cpu.sort_unstable();
        Percentiles {
            wall_p50: pct(&wall, 0.50),
            wall_p90: pct(&wall, 0.90),
            wall_p99: pct(&wall, 0.99),
            cpu_p50: pct(&cpu, 0.50),
            wall_max: wall.last().copied().unwrap_or(0) as u64,
        }
    }

    pub fn bytes_per_call(&self) -> Option<f64> {
        (self.bytes_count > 0).then(|| self.bytes_total as f64 / self.bytes_count as f64)
    }

    fn fold_rate(&mut self, dt: f64) -> f64 {
        let rate = self.window as f64 / dt.max(1e-6);
        self.window = 0;
        self.seen_intervals += 1;
        self.ema = if self.seen_intervals == 1 {
            rate
        } else {
            0.6 * self.ema + 0.4 * rate
        };
        self.ema
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Percentiles {
    pub wall_p50: u64,
    pub wall_p90: u64,
    pub wall_p99: u64,
    pub cpu_p50: u64,
    pub wall_max: u64,
}

fn pct(sorted: &[u32], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len());
    sorted[idx - 1] as u64
}

/// One ordered lifecycle/frame event for the startup timeline.
#[derive(Debug, Clone)]
pub struct TimelineEntry {
    pub elapsed: f64,
    pub label: String,
    pub detail: String,
    pub wall_us: u64,
}

#[derive(Default)]
pub struct ProbeStats {
    pub meta: HashMap<u64, TargetMeta>,
    pub targets: HashMap<u64, TargetAgg>,
    pub total_events: u64,
    pub overhead_us: f64,
    /// Events per elapsed second per target — compose "per frame/second" and
    /// per-target rate curves.
    pub per_sec: HashMap<u64, Vec<u64>>,
    pub startup: Vec<TimelineEntry>,
    awaiting_first_frame: bool,
}

impl ProbeStats {
    pub fn add_target(&mut self, meta: TargetMeta) {
        self.targets.entry(meta.id).or_default();
        self.meta.insert(meta.id, meta);
    }

    pub fn record(&mut self, ev: &ProbeEvent, elapsed: f64) {
        self.total_events += 1;
        let meta = self.meta.get(&ev.id).cloned();
        self.targets
            .entry(ev.id)
            .or_default()
            .record(ev, elapsed, meta.as_ref());
        let sec = elapsed.max(0.0) as usize;
        if sec < 14_400 {
            let v = self.per_sec.entry(ev.id).or_default();
            if v.len() <= sec {
                v.resize(sec + 1, 0);
            }
            v[sec] += 1;
        }
        if let Some(m) = meta {
            let mut push = |detail: String| {
                if self.startup.len() < 500 {
                    self.startup.push(TimelineEntry {
                        elapsed,
                        label: m.label.clone(),
                        detail,
                        wall_us: ev.wall_us,
                    });
                }
            };
            if m.is_lifecycle {
                let detail = ev.args.first().map(|(_, t)| t.clone()).unwrap_or_default();
                push(detail);
                if m.method == "onResume" {
                    self.awaiting_first_frame = true;
                }
            } else if m.is_frame && self.awaiting_first_frame {
                self.awaiting_first_frame = false;
                push("first frame after resume".into());
            }
        }
    }

    /// Fold the interval into per-target EMA rates (calls/s).
    pub fn snapshot_rates(&mut self, dt: f64) -> HashMap<u64, f64> {
        self.targets
            .iter_mut()
            .map(|(id, t)| (*id, t.fold_rate(dt)))
            .collect()
    }

    pub fn frame_target(&self) -> Option<u64> {
        self.meta.values().find(|m| m.is_frame).map(|m| m.id)
    }
}

// ── classification ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Blocking,
    Compute,
    Redundant,
    AllocationHeavy,
    ComposeUnstable,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Blocking => "Blocking",
            Kind::Compute => "Compute",
            Kind::Redundant => "Redundant",
            Kind::AllocationHeavy => "Allocation-heavy",
            Kind::ComposeUnstable => "Compose-unstable",
        }
    }
    pub fn fix(self) -> &'static str {
        match self {
            Kind::Blocking => "move off the main thread (or batch the I/O)",
            Kind::Compute => "make it cheaper: reduce work per call, precompute, or move off main",
            Kind::Redundant => "cache or dedupe: the same inputs keep being reprocessed",
            Kind::AllocationHeavy => "cut per-call allocation: reuse buffers, avoid boxing/copies",
            Kind::ComposeUnstable => "stabilize the model class (@Immutable/@Stable, immutable collections) to let Compose skip",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Classification {
    pub kind: Kind,
    pub evidence: String,
}

#[derive(Debug, Clone)]
pub struct TargetSummary {
    pub id: u64,
    pub label: String,
    pub count: u64,
    pub rate: f64,
    pub p: Percentiles,
    pub cpu_pct: f64,
    pub main_pct: f64,
    pub main_ms: f64,
    pub redundant_pct: Option<f64>,
    pub bytes_per_call: Option<f64>,
    pub blocked: bool,
    pub suspend_only: bool,
    pub too_fast: bool,
    pub classes: Vec<Classification>,
}

impl TargetSummary {
    pub fn flags(&self) -> String {
        let mut f = String::new();
        if self.blocked {
            f.push('B');
        }
        if self.suspend_only {
            f.push('S');
        }
        if self.too_fast {
            f.push('!');
        }
        f
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProbeSort {
    Rate,
    P99,
    Main,
    Redundant,
}

impl ProbeSort {
    pub fn name(self) -> &'static str {
        match self {
            ProbeSort::Rate => "rate",
            ProbeSort::P99 => "p99",
            ProbeSort::Main => "main",
            ProbeSort::Redundant => "redundant",
        }
    }
    pub fn cycle(self) -> ProbeSort {
        match self {
            ProbeSort::Rate => ProbeSort::P99,
            ProbeSort::P99 => ProbeSort::Main,
            ProbeSort::Main => ProbeSort::Redundant,
            ProbeSort::Redundant => ProbeSort::Rate,
        }
    }
}

fn fmt_us(us: u64) -> String {
    if us >= 1_000_000 {
        format!("{:.2}s", us as f64 / 1e6)
    } else if us >= 1000 {
        format!("{:.1}ms", us as f64 / 1000.0)
    } else {
        format!("{us}µs")
    }
}

pub fn fmt_dur_us(us: u64) -> String {
    fmt_us(us)
}

/// Build the ranked summary. `rates` are the latest EMA calls/s (empty for
/// the final report, where the run-average is used instead).
pub fn summarize(
    stats: &ProbeStats,
    rates: &HashMap<u64, f64>,
    elapsed_s: f64,
) -> Vec<TargetSummary> {
    let bytes_median = {
        let mut v: Vec<f64> = stats
            .targets
            .values()
            .filter_map(|t| t.bytes_per_call())
            .collect();
        v.sort_by(|a, b| a.total_cmp(b));
        // Lower median: with two probes the smaller one is the baseline.
        v.get(v.len().saturating_sub(1) / 2).copied()
    };
    let mut out: Vec<TargetSummary> = stats
        .targets
        .iter()
        .filter(|(_, t)| t.count > 0)
        .map(|(id, t)| {
            let meta = stats.meta.get(id);
            let label = meta
                .map(|m| m.label.clone())
                .unwrap_or_else(|| format!("probe #{id}"));
            let p = t.percentiles();
            let cpu_pct = if t.wall_total > 0 {
                t.cpu_total as f64 / t.wall_total as f64 * 100.0
            } else {
                0.0
            };
            let main_pct = t.main_count as f64 / t.count as f64 * 100.0;
            let main_ms = t.main_wall as f64 / 1000.0;
            let rate = rates.get(id).copied().unwrap_or(if elapsed_s > 0.0 {
                t.count as f64 / elapsed_s
            } else {
                0.0
            });
            let too_fast =
                stats.overhead_us > 0.0 && (p.wall_p50 as f64) < 10.0 * stats.overhead_us;
            let suspend_only = t.suspended > 0 && t.suspended * 2 >= t.count;
            let blocked =
                p.wall_p50 as f64 >= 1.5 * (p.cpu_p50 as f64).max(1.0) && p.wall_p50 >= 100;
            let redundant = t.redundant_frac();
            let slow_us = meta.map(|m| m.slow_us).unwrap_or(16_000);

            let mut classes = Vec::new();
            if !too_fast {
                if main_pct >= 50.0
                    && p.wall_p50 as f64 >= 1.5 * (p.cpu_p50 as f64).max(1.0)
                    && p.wall_p50 >= 100
                {
                    let mut ev = format!(
                        "p50 wall {} vs CPU {} ({:.0}% of calls on main)",
                        fmt_us(p.wall_p50),
                        fmt_us(p.cpu_p50),
                        main_pct
                    );
                    if let Some((stack, n)) = t.top_stack() {
                        ev.push_str(&format!(
                            "; top slow stack ({n}×): {}",
                            stack.first().cloned().unwrap_or_default()
                        ));
                    }
                    classes.push(Classification {
                        kind: Kind::Blocking,
                        evidence: ev,
                    });
                }
                if (p.wall_p50 as f64) <= 1.2 * (p.cpu_p50 as f64).max(1.0)
                    && p.wall_p99 >= slow_us
                    && p.wall_p99 > 0
                {
                    let mut ev =
                        format!("p99 {} with CPU ≈ wall (compute-bound)", fmt_us(p.wall_p99));
                    if let Some((stack, n)) = t.top_stack() {
                        ev.push_str(&format!(
                            "; top slow stack ({n}×): {}",
                            stack.first().cloned().unwrap_or_default()
                        ));
                    }
                    classes.push(Classification {
                        kind: Kind::Compute,
                        evidence: ev,
                    });
                }
                // Fingerprints of a zero-parameter method (or one whose only
                // argument is the receiver) are constant by construction, so
                // redundancy is only meaningful with at least one parameter.
                let has_params = meta.map_or(true, |m| jni_param_count(&m.sig) >= 1);
                if let Some(r) = redundant.filter(|_| has_params) {
                    if t.count >= 20 && (t.distinct_fps() as f64) <= 0.2 * t.count as f64 {
                        let mut ev = format!(
                            "{:.0}% of {} calls repeated an earlier input ({} distinct)",
                            r * 100.0,
                            t.count,
                            t.distinct_fps()
                        );
                        if let Some((_, n, Some(example))) = t.most_repeated() {
                            let text: Vec<String> = example
                                .iter()
                                .map(|(i, v)| {
                                    let name = meta
                                        .and_then(|m| m.arg_names.get(i).cloned())
                                        .unwrap_or_else(|| format!("arg{i}"));
                                    format!("{name}={v}")
                                })
                                .collect();
                            ev.push_str(&format!("; most repeated ({n}×): {}", text.join(", ")));
                        }
                        classes.push(Classification {
                            kind: Kind::Redundant,
                            evidence: ev,
                        });
                    }
                }
                if let (Some(bpc), Some(med)) = (t.bytes_per_call(), bytes_median) {
                    if bpc >= 3.0 * med && bpc >= 4096.0 {
                        classes.push(Classification {
                            kind: Kind::AllocationHeavy,
                            evidence: format!(
                                "{} allocated per call (median across probes {})",
                                crate::stats::fmt_bytes(bpc as i64),
                                crate::stats::fmt_bytes(med as i64)
                            ),
                        });
                    }
                }
            }
            if !t.unstable.is_empty() {
                let mut parts: Vec<(usize, &Unstable)> =
                    t.unstable.iter().map(|(i, u)| (*i, u)).collect();
                parts.sort_by_key(|(i, _)| *i);
                let text: Vec<String> = parts
                    .iter()
                    .map(|(i, u)| {
                        format!(
                            "param {i} ({}) equal but flagged changed {}×",
                            u.class.clone().unwrap_or_else(|| "class unknown".into()),
                            u.count
                        )
                    })
                    .collect();
                classes.push(Classification {
                    kind: Kind::ComposeUnstable,
                    evidence: text.join("; "),
                });
            }
            TargetSummary {
                id: *id,
                label,
                count: t.count,
                rate,
                p,
                cpu_pct,
                main_pct,
                main_ms,
                redundant_pct: redundant.map(|r| r * 100.0),
                bytes_per_call: t.bytes_per_call(),
                blocked,
                suspend_only,
                too_fast,
                classes,
            }
        })
        .collect();
    rank(&mut out);
    out
}

/// Ranking: too-fast targets sink to the bottom; otherwise main-thread
/// milliseconds total, then p99.
pub fn rank(rows: &mut [TargetSummary]) {
    rows.sort_by(|a, b| {
        a.too_fast
            .cmp(&b.too_fast)
            .then(b.main_ms.total_cmp(&a.main_ms))
            .then(b.p.wall_p99.cmp(&a.p.wall_p99))
            .then(b.count.cmp(&a.count))
    });
}

pub fn sort_rows(rows: &mut [TargetSummary], sort: ProbeSort) {
    match sort {
        ProbeSort::Rate => {
            rows.sort_by(|a, b| b.rate.total_cmp(&a.rate).then(b.count.cmp(&a.count)))
        }
        ProbeSort::P99 => rows.sort_by(|a, b| b.p.wall_p99.cmp(&a.p.wall_p99)),
        ProbeSort::Main => rows.sort_by(|a, b| b.main_ms.total_cmp(&a.main_ms)),
        ProbeSort::Redundant => rows.sort_by(|a, b| {
            b.redundant_pct
                .unwrap_or(-1.0)
                .total_cmp(&a.redundant_pct.unwrap_or(-1.0))
        }),
    }
}

/// Frame buckets for the jank section: (frames, >16.6ms, >33ms).
pub fn frame_buckets(agg: &TargetAgg) -> (usize, usize, usize) {
    let n = agg.timeline.len();
    let over16 = agg.timeline.iter().filter(|(_, w)| *w > 16_667).count();
    let over33 = agg.timeline.iter().filter(|(_, w)| *w > 33_334).count();
    (n, over16, over33)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_jni_params() {
        assert_eq!(jni_param_count("()V"), 0);
        assert_eq!(jni_param_count("(I)V"), 1);
        assert_eq!(
            jni_param_count("(ILjava/lang/String;[J[[Lfoo/Bar;Z)Ljava/lang/Object;"),
            5
        );
        assert_eq!(jni_param_count("bogus"), 0);
    }

    fn meta(id: u64, label: &str, slow_us: u64) -> TargetMeta {
        TargetMeta {
            id,
            label: label.into(),
            class: "a.B".into(),
            method: "m".into(),
            is_static: false,
            sig: "(Ljava/lang/String;)V".into(),
            slow_us,
            preset: None,
            arg_names: HashMap::new(),
            compose: None,
            is_frame: false,
            is_state_write: false,
            is_lifecycle: false,
        }
    }

    fn ev(id: u64, main: bool, wall: u64, cpu: u64) -> ProbeEvent {
        ProbeEvent {
            id,
            thread: if main { "main".into() } else { "worker".into() },
            main,
            wall_us: wall,
            cpu_us: cpu,
            excl_us: wall,
            bytes: None,
            fp: None,
            flags: 0,
            argsfp: vec![],
            args: vec![],
            stack: vec![],
            ts_us: None,
        }
    }

    #[test]
    fn parses_event_line_with_escapes() {
        let line = "P\t3\tmain\t1\t1200\t300\t900\t-1\tabc\t12\targsfp=1,2\targs=0=SELECT \\;x\\tq;2=foo\tstack=a.B.c;d.E.f";
        let e = parse_probe_line(line).unwrap();
        assert_eq!(e.id, 3);
        assert!(e.main && e.is_slow() && !e.is_suspended());
        assert_eq!((e.wall_us, e.cpu_us, e.excl_us), (1200, 300, 900));
        assert_eq!(e.bytes, None);
        assert_eq!(e.fp, Some(0xabc));
        assert_eq!(e.argsfp, vec![1, 2]);
        assert_eq!(
            e.args,
            vec![(0, "SELECT ;x\tq".to_string()), (2, "foo".to_string())]
        );
        assert_eq!(e.stack, vec!["a.B.c", "d.E.f"]);
        let bare = parse_probe_line("P\t3\tmain\t0\t10\t5\t10\t4096\t-\t0").unwrap();
        assert_eq!(bare.bytes, Some(4096));
        assert!(bare.fp.is_none() && bare.args.is_empty());
        assert!(parse_probe_line("MEM 1 2 3").is_none());
        assert!(parse_probe_line("P\tx").is_none());
    }

    #[test]
    fn sig_parsing_and_compose_detection() {
        assert_eq!(
            sig_params("(ILjava/lang/String;[JLa/B;)V"),
            vec!["I", "Ljava/lang/String;", "[J", "La/B;"]
        );
        let ci = compose_info("(La/Model;ZLandroidx/compose/runtime/Composer;II)V", true).unwrap();
        assert_eq!(
            ci,
            ComposeInfo {
                first_param: 0,
                n_params: 2,
                changed_idx: 3
            }
        );
        let ci = compose_info("(La/Model;Landroidx/compose/runtime/Composer;I)V", false).unwrap();
        assert_eq!(
            ci,
            ComposeInfo {
                first_param: 1,
                n_params: 1,
                changed_idx: 3
            }
        );
        assert!(compose_info("(La/Model;)V", true).is_none());
    }

    #[test]
    fn classifies_blocking_compute_redundant_alloc() {
        let mut s = ProbeStats {
            overhead_us: 3.0,
            ..Default::default()
        };
        s.add_target(meta(1, "db", 8_000));
        s.add_target(meta(2, "crunch", 1_000));
        s.add_target(meta(3, "decode", 1_000));
        s.add_target(meta(4, "tiny", 1_000));
        s.add_target(meta(5, "alloc", 1_000));
        for i in 0..30 {
            // blocking: main thread, wall >> cpu
            s.record(&ev(1, true, 20_000, 500), i as f64 * 0.1);
            // compute: wall ≈ cpu, p99 above slow threshold
            s.record(&ev(2, false, 5_000, 4_900), i as f64 * 0.1);
            // redundant: 30 calls, 2 distinct fingerprints
            let mut e = ev(3, false, 200, 200);
            e.fp = Some((i % 2) as u64);
            e.args = vec![(1, format!("payload{}", i % 2))];
            s.record(&e, i as f64 * 0.1);
            // too fast to time
            s.record(&ev(4, true, 10, 10), i as f64 * 0.1);
            // allocation heavy vs the others
            let mut a = ev(5, false, 300, 300);
            a.bytes = Some(65_536);
            s.record(&a, i as f64 * 0.1);
            let mut b = ev(2, false, 5_000, 4_900);
            b.bytes = Some(100);
            s.record(&b, i as f64 * 0.1);
        }
        let rows = summarize(&s, &HashMap::new(), 3.0);
        let by = |l: &str| rows.iter().find(|r| r.label == l).unwrap();
        assert!(by("db").classes.iter().any(|c| c.kind == Kind::Blocking));
        assert!(by("db").blocked);
        assert!(by("crunch").classes.iter().any(|c| c.kind == Kind::Compute));
        let red = by("decode");
        assert!(
            red.classes.iter().any(|c| c.kind == Kind::Redundant),
            "{:?}",
            red.classes
        );
        assert!(red.classes.iter().any(|c| c.evidence.contains("payload")));
        assert!(by("tiny").too_fast && by("tiny").classes.is_empty());
        assert!(by("alloc")
            .classes
            .iter()
            .any(|c| c.kind == Kind::AllocationHeavy));
        // ranking: main-thread ms first, too-fast last
        assert_eq!(rows[0].label, "db");
        assert_eq!(rows.last().unwrap().label, "tiny");
    }

    #[test]
    fn compose_unstable_detection() {
        let mut s = ProbeStats::default();
        let mut m = meta(7, "Screen", 16_000);
        m.is_static = true;
        m.compose = compose_info("(La/Model;ILandroidx/compose/runtime/Composer;I)V", true);
        s.add_target(m);
        // $changed: param0 "different" (0b010 << 1 = 0b100 = 4), param1 "same" (0b001 << 4 = 16)
        let changed = 4 | 16;
        for _ in 0..3 {
            let mut e = ev(7, true, 500, 500);
            e.argsfp = vec![0xdead, 5, 0, changed];
            e.args = vec![(0, "a.Model".into())];
            s.record(&e, 0.0);
        }
        let rows = summarize(&s, &HashMap::new(), 1.0);
        let c = rows[0]
            .classes
            .iter()
            .find(|c| c.kind == Kind::ComposeUnstable)
            .expect("unstable");
        assert!(
            c.evidence.contains("param 0 (a.Model)") && c.evidence.contains("2×"),
            "{}",
            c.evidence
        );
        assert_eq!(s.targets[&7].unstable.len(), 1);
    }

    #[test]
    fn startup_timeline_and_frames() {
        let mut s = ProbeStats::default();
        let mut resume = meta(1, "Activity.onResume", 20_000);
        resume.method = "onResume".into();
        resume.is_lifecycle = true;
        let mut frame = meta(2, "frame", 16_000);
        frame.is_frame = true;
        s.add_target(resume);
        s.add_target(frame);
        let mut e = ev(1, true, 3000, 3000);
        e.args = vec![(0, "a.MainActivity".into())];
        s.record(&e, 0.5);
        s.record(&ev(2, true, 20_000, 20_000), 0.6);
        s.record(&ev(2, true, 40_000, 40_000), 0.7);
        s.record(&ev(2, true, 5_000, 5_000), 0.8);
        assert_eq!(s.startup.len(), 2);
        assert_eq!(s.startup[0].detail, "a.MainActivity");
        assert_eq!(s.startup[1].detail, "first frame after resume");
        assert_eq!(frame_buckets(&s.targets[&2]), (3, 2, 1));
        assert_eq!(s.frame_target(), Some(2));
    }

    #[test]
    fn sort_orders() {
        let mut s = ProbeStats::default();
        s.add_target(meta(1, "a", 1000));
        s.add_target(meta(2, "b", 1000));
        for _ in 0..5 {
            s.record(&ev(1, true, 100, 100), 0.0);
        }
        s.record(&ev(2, false, 10_000, 10_000), 0.0);
        let mut rows = summarize(&s, &HashMap::new(), 1.0);
        sort_rows(&mut rows, ProbeSort::P99);
        assert_eq!(rows[0].label, "b");
        sort_rows(&mut rows, ProbeSort::Main);
        assert_eq!(rows[0].label, "a");
        sort_rows(&mut rows, ProbeSort::Rate);
        assert_eq!(rows[0].label, "a");
        assert_eq!(
            ProbeSort::Rate.cycle().cycle().cycle().cycle(),
            ProbeSort::Rate
        );
    }
}
