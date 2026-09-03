//! Aggregation model for the allocation stream: per-class totals, per-interval
//! EMA-smoothed rates, "hot" (▲) detection with sticky hold, allocation sites,
//! and memory-status formatting. Faithful port of heapstream.py's cmd_allocs
//! state machine.

use crate::agent::AllocEvent;
use std::collections::HashMap;

pub const HOT_MIN_EVENTS: u64 = 10; // ignore tiny blips when flagging ▲
pub const HOT_STICKY: u32 = 4; // keep ▲ visible this many refreshes
pub const WARMUP_SNAPS: u32 = 2; // no "▲ new" until baselines have formed

#[derive(Debug, Clone, Copy, Default)]
pub struct ClassAgg {
    pub count: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RateInfo {
    pub rate: f64,           // EMA-smoothed events/sec
    pub growth: Option<f64>, // this interval's rate / trailing rate
    pub hot: bool,           // ▲ (growth ≥2× or hot-new), sticky
}

pub type Rates = HashMap<String, RateInfo>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sort {
    Rate,
    Growth,
    Bytes,
    Count,
}

impl Sort {
    pub fn name(self) -> &'static str {
        match self {
            Sort::Rate => "rate",
            Sort::Growth => "growth",
            Sort::Bytes => "bytes",
            Sort::Count => "count",
        }
    }
    pub fn cycle(self) -> Sort {
        match self {
            Sort::Rate => Sort::Growth,
            Sort::Growth => Sort::Bytes,
            Sort::Bytes => Sort::Count,
            Sort::Count => Sort::Rate,
        }
    }
}

/// Cap on distinct thread names tracked for the report; overflow lands in
/// "(other threads)".
const THREAD_TRACK_CAP: usize = 64;

pub struct Stats {
    pub agg: HashMap<String, ClassAgg>,
    pub sites: HashMap<(String, Vec<String>), ClassAgg>,
    pub total_events: u64,
    pub total_bytes: u64,
    /// log2-bucketed allocation-size histogram (bucket i = sizes in
    /// [2^i, 2^(i+1))) — feeds the report's p50/p90/p99 size percentiles.
    pub size_hist: [u64; 48],
    /// Events per allocating thread — feeds the report's thread table.
    pub thread_counts: HashMap<String, u64>,
    window: HashMap<String, u64>, // per-interval count, reset each snapshot
    ema: HashMap<String, f64>,    // trailing per-class rate (events/sec)
    hot_hold: HashMap<String, (Option<f64>, u32)>, // (growth, intervals left)
    snaps: u32,
}

impl Default for Stats {
    fn default() -> Self {
        Stats {
            agg: HashMap::new(),
            sites: HashMap::new(),
            total_events: 0,
            total_bytes: 0,
            size_hist: [0; 48],
            thread_counts: HashMap::new(),
            window: HashMap::new(),
            ema: HashMap::new(),
            hot_hold: HashMap::new(),
            snaps: 0,
        }
    }
}

impl Stats {
    pub fn record(&mut self, ev: &AllocEvent) {
        self.total_events += 1;
        self.total_bytes += ev.size;
        let e = self.agg.entry(ev.fqcn.clone()).or_default();
        e.count += 1;
        e.bytes += ev.size;
        *self.window.entry(ev.fqcn.clone()).or_default() += 1;
        let bucket = (63 - ev.size.max(1).leading_zeros() as usize).min(self.size_hist.len() - 1);
        self.size_hist[bucket] += 1;
        if self.thread_counts.len() < THREAD_TRACK_CAP
            || self.thread_counts.contains_key(&ev.thread)
        {
            *self.thread_counts.entry(ev.thread.clone()).or_default() += 1;
        } else {
            *self
                .thread_counts
                .entry("(other threads)".into())
                .or_default() += 1;
        }
        if !ev.stack.is_empty() {
            let s = self
                .sites
                .entry((ev.fqcn.clone(), ev.stack.clone()))
                .or_default();
            s.count += 1;
            s.bytes += ev.size;
        }
    }

    /// Fold the current interval into the smoothed per-class rates and growth
    /// flags, then reset the window. The displayed rate is the EMA (not the
    /// raw interval count), and a ▲ flag sticks around for HOT_STICKY
    /// refreshes — both keep the live table stable instead of reshuffling
    /// every tick.
    pub fn snapshot_rates(&mut self, dt: f64) -> Rates {
        self.snaps += 1;
        let window = std::mem::take(&mut self.window);
        let mut growth_now: HashMap<String, f64> = HashMap::new();

        for (fqcn, &wcount) in &window {
            let rate = wcount as f64 / dt;
            match self.ema.get(fqcn).copied() {
                None => {
                    // First sighting: no baseline yet — hot if it burst in
                    // fast. Suppressed during warmup, when everything is new.
                    if wcount >= HOT_MIN_EVENTS && self.snaps > WARMUP_SNAPS {
                        self.hot_hold.insert(fqcn.clone(), (None, HOT_STICKY));
                    }
                    self.ema.insert(fqcn.clone(), rate);
                }
                Some(prev) => {
                    let growth = rate / prev.max(0.5);
                    growth_now.insert(fqcn.clone(), growth);
                    if wcount >= HOT_MIN_EVENTS && growth >= 2.0 {
                        self.hot_hold
                            .insert(fqcn.clone(), (Some(growth), HOT_STICKY));
                    }
                    self.ema.insert(fqcn.clone(), 0.6 * prev + 0.4 * rate);
                }
            }
        }
        // Classes silent this interval decay toward zero so a later burst
        // registers as growth again.
        for (fqcn, v) in self.ema.iter_mut() {
            if !window.contains_key(fqcn) {
                *v *= 0.6;
            }
        }

        let mut rates: Rates = HashMap::with_capacity(self.ema.len());
        for (fqcn, &smoothed) in &self.ema {
            let info = match self.hot_hold.get(fqcn) {
                Some(&(g, _)) => RateInfo {
                    rate: smoothed,
                    growth: g,
                    hot: true,
                },
                None => RateInfo {
                    rate: smoothed,
                    growth: growth_now.get(fqcn).copied(),
                    hot: false,
                },
            };
            rates.insert(fqcn.clone(), info);
        }
        self.hot_hold.retain(|_, (_, left)| {
            if *left <= 1 {
                false
            } else {
                *left -= 1;
                true
            }
        });
        rates
    }
}

/// Order the per-class aggregates for display. rate/growth need `rates` (the
/// live view); without them they degrade to count order.
pub fn sorted_rows(
    agg: &HashMap<String, ClassAgg>,
    top: usize,
    sort: Sort,
    rates: Option<&Rates>,
) -> Vec<(String, ClassAgg)> {
    let sort = match (sort, rates) {
        (Sort::Rate | Sort::Growth, None) => Sort::Count,
        (s, _) => s,
    };
    let key = |fqcn: &str, a: &ClassAgg| -> (f64, f64, f64) {
        match sort {
            Sort::Count => (a.count as f64, a.bytes as f64, 0.0),
            Sort::Bytes => (a.bytes as f64, a.count as f64, 0.0),
            Sort::Rate => {
                let r = rates
                    .and_then(|r| r.get(fqcn))
                    .map(|r| r.rate)
                    .unwrap_or(0.0);
                (r, a.bytes as f64, 0.0)
            }
            Sort::Growth => match rates.and_then(|r| r.get(fqcn)) {
                None => (0.0, 0.0, a.bytes as f64),
                Some(info) => {
                    // hot-new classes (growth None) rank above any finite ratio
                    let g = if info.hot && info.growth.is_none() {
                        f64::INFINITY
                    } else {
                        info.growth.unwrap_or(0.0)
                    };
                    (g, info.rate, a.bytes as f64)
                }
            },
        }
    };
    let mut rows: Vec<(String, ClassAgg)> = agg.iter().map(|(k, v)| (k.clone(), *v)).collect();
    rows.sort_by(|a, b| {
        let (a1, a2, a3) = key(&a.0, &a.1);
        let (b1, b2, b3) = key(&b.0, &b.1);
        b1.total_cmp(&a1)
            .then(b2.total_cmp(&a2))
            .then(b3.total_cmp(&a3))
    });
    rows.truncate(top);
    rows
}

pub fn fmt_bytes(n: i64) -> String {
    if n.unsigned_abs() < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    for unit in ["KiB", "MiB", "GiB"] {
        v /= 1024.0;
        if v.abs() < 1024.0 {
            return format!("{v:.1} {unit}");
        }
    }
    format!("{:.1} TiB", v / 1024.0)
}

/// Format an agent MEM report as ("anon+swap X / Y (Z%)  Δ+N", fraction).
/// `baseline_kb` is the anon+swap value at stream start, for the delta.
pub fn mem_status(
    mem: Option<crate::agent::MemSample>,
    baseline_kb: Option<u64>,
) -> Option<(String, f64)> {
    let m = mem?;
    let used_kb = m.anon_kb + m.swap_kb;
    let frac = if m.total_kb > 0 {
        used_kb as f64 / m.total_kb as f64
    } else {
        0.0
    };
    let mut text = format!(
        "anon+swap {} / {} ({:.1}%)",
        fmt_bytes((used_kb * 1024) as i64),
        fmt_bytes((m.total_kb * 1024) as i64),
        frac * 100.0
    );
    if let Some(base) = baseline_kb {
        let delta = (used_kb as i64 - base as i64) * 1024;
        text.push_str(&format!(
            "  Δ{}{}",
            if delta >= 0 { "+" } else { "" },
            fmt_bytes(delta)
        ));
    }
    match (m.java_kb, m.native_kb, m.java_limit_kb) {
        (Some(java), Some(native), Some(limit)) => text.push_str(&format!(
            "  ·  java heap {} / {} limit ({:.1}%)  ·  native {}",
            fmt_bytes((java * 1024) as i64),
            fmt_bytes((limit * 1024) as i64),
            java as f64 / limit as f64 * 100.0,
            fmt_bytes((native * 1024) as i64),
        )),
        (Some(java), Some(native), None) => text.push_str(&format!(
            "  ·  heap {} (java {} + native {})",
            fmt_bytes(((java + native) * 1024) as i64),
            fmt_bytes((java * 1024) as i64),
            fmt_bytes((native * 1024) as i64),
        )),
        _ => {}
    }
    Some((text, frac))
}

/// Gauge line: the managed heap's growth progress toward its effective
/// ceiling — Runtime.maxMemory(), i.e. dalvik.vm.heapgrowthlimit or, with
/// android:largeHeap, dalvik.vm.heapsize (the 256/512m tier). This is the
/// limit OutOfMemoryError enforces, so the fraction is "distance to OOM".
/// None when the agent doesn't report it (fall back to mem_status).
pub fn heap_gauge(mem: Option<crate::agent::MemSample>) -> Option<(String, f64)> {
    let m = mem?;
    let (java, limit) = (m.java_kb?, m.java_limit_kb?);
    let frac = java as f64 / limit as f64;
    let mut text = format!(
        "java heap {} / {} limit ({:.1}%)",
        fmt_bytes((java * 1024) as i64),
        fmt_bytes((limit * 1024) as i64),
        frac * 100.0
    );
    if let Some(native) = m.native_kb {
        text.push_str(&format!(
            "  ·  native {}",
            fmt_bytes((native * 1024) as i64)
        ));
    }
    Some((text, frac))
}

/// Trend cell for a class: (text, style tag) where the tag is one of
/// "hot" (red), "up" (yellow), "down" (dim), "" (none).
pub fn trend_of(info: Option<&RateInfo>) -> (String, &'static str) {
    let Some(i) = info else {
        return (String::new(), "");
    };
    if i.hot && i.growth.is_none() {
        ("▲ new".into(), "hot")
    } else if i.hot {
        (format!("▲ ×{:.1}", i.growth.unwrap_or(0.0)), "hot")
    } else if i.growth.is_some_and(|g| g >= 1.2) {
        (format!("↑ ×{:.1}", i.growth.unwrap()), "up")
    } else if i.growth.is_some_and(|g| g <= 0.8) && i.rate >= 0.5 {
        ("↓".into(), "down")
    } else {
        (String::new(), "")
    }
}
