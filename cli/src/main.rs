//! heapstream — the CLI driver for the JVMTI heap-inspection agent.
//!
//! Attach lifecycle (push / attach-agent / port forward), realtime
//! allocation streaming with a ratatui live view, one-shot heap queries
//! (classes/instances/fields/retainers/…), generic Kotlin/JVM drill helpers,
//! per-class heap snapshots, and the live Hilt component-tree dump.

mod adb;
mod agent;
mod classify;
mod commands;
mod hilt;
mod presets;
mod probe;
mod probe_render;
mod probe_report;
mod probe_tui;
mod render;
mod report;
mod snapshot;
mod stats;
mod tui;

use agent::{
    alloc_stream_cmd, parse_alloc_line, parse_mem_line, AgentConnection, AllocEvent, MemSample,
    DEFAULT_PORT,
};
use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use render::c;
use stats::{fmt_bytes, mem_status, Sort, Stats};
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "heapstream",
    version,
    about = "JVMTI agent driver for realtime Android allocation streaming and method probes"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct Target {
    /// Android package name
    package: String,
    /// Local TCP port for adb forward
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
}

#[derive(clap::Args)]
struct TagArgs {
    #[command(flatten)]
    target: Target,
    /// Heap tag of the object
    tag: u64,
}

#[derive(Subcommand)]
enum Cmd {
    /// Stream object allocations in realtime (JVMTI VMObjectAlloc).
    ///
    /// Ctrl-C (or --duration) stops the stream and prints a per-class
    /// aggregate. While streaming, ART leaves its fast-path allocators, so
    /// expect the app to slow down — scope with --prefix and/or --sample.
    Allocs(AllocsArgs),
    /// Time named methods live (LSPlant hooks) and rank performance
    /// bottlenecks: blocking, compute, redundant, allocation-heavy,
    /// Compose-unstable. Presets cover jank, looper, coroutines, db,
    /// network, lists, compose and startup; --target adds any method.
    /// Hooks are removed when the command exits.
    Probe(probe::ProbeArgs),
    /// Build the JVMTI agent .so (requires Rust toolchain + Android NDK)
    Build {
        #[arg(long, value_parser = ["arm64-v8a", "armeabi-v7a", "x86_64"])]
        abi: Option<String>,
    },
    /// Attach and open an interactive raw-protocol session
    Attach(Target),
    /// Attach, ping the agent, detach
    Ping(Target),
    /// List loaded classes
    Classes {
        #[command(flatten)]
        target: Target,
        /// Only classes whose FQCN starts with this prefix
        #[arg(long)]
        prefix: Option<String>,
    },
    /// List instances of a class (tags + sizes; totals cover the whole heap)
    Instances {
        #[command(flatten)]
        target: Target,
        /// Fully qualified class name
        fqcn: String,
        #[arg(long, default_value_t = 1000)]
        limit: u64,
    },
    /// Inspect fields of a tagged object
    Fields(TagArgs),
    /// Static fields of a tagged object's class (works on Kotlin `object`s)
    Statics(TagArgs),
    /// Resolve a String object's value
    String(TagArgs),
    /// List instance methods callable on a tagged object
    Methods(TagArgs),
    /// Invoke a no-arg method on a tagged object
    Invoke {
        #[command(flatten)]
        target: Target,
        tag: u64,
        /// Method name (no-arg methods only)
        method: String,
    },
    /// FQCN of a tagged object
    ClassOf(TagArgs),
    /// One-hop retainers of a tagged object (tags referrers for drilling)
    Retainers {
        #[command(flatten)]
        target: Target,
        tag: u64,
        #[arg(long, default_value_t = 100)]
        limit: u64,
    },
    /// Read List/Iterable elements via iterator() (tag per element)
    ListElements(TagArgs),
    /// Walk a LinkedHashMap's entries in insertion order (key/value tags)
    MapEntries(TagArgs),
    /// Deref a MutableStateFlow's current value (tag + class, string payloads printed)
    Stateflow(TagArgs),
    /// Read a kotlinx.serialization JsonElement as text
    JsonElement(TagArgs),
    /// Dump the live Hilt component/module/binding tree
    HiltTree {
        #[command(flatten)]
        target: Target,
        /// Bound the class scan by FQCN prefix (strongly recommended)
        #[arg(long)]
        prefix: Option<String>,
        /// Max bindings listed per (component, state) group
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// Max live instances dumped per component class
        #[arg(long, default_value_t = 10)]
        max_instances: u64,
    },
    /// Capture/list/diff per-class heap snapshots
    Snapshot {
        #[command(subcommand)]
        cmd: SnapshotCmd,
    },
}

#[derive(Subcommand)]
enum SnapshotCmd {
    /// Capture a heap snapshot (count, bytes per FQCN)
    Save {
        #[command(flatten)]
        target: Target,
        /// Snapshot name (e.g. 'before', 'after-login')
        name: String,
        /// Only snapshot classes whose FQCN starts with this prefix (faster)
        #[arg(long)]
        prefix: Option<String>,
    },
    /// List saved snapshots
    List {
        /// Show snapshots for a specific package (omit for all packages)
        package: Option<String>,
    },
    /// Compare two snapshots; show what grew/shrank/appeared
    Diff {
        package: String,
        before: String,
        after: String,
        #[arg(long, default_value_t = 30)]
        top: usize,
        /// Sort by byte delta instead of count delta
        #[arg(long)]
        by_bytes: bool,
        /// Hide rows where |Δcount| is below this
        #[arg(long, default_value_t = 1)]
        min_delta: i64,
        /// Regex; only show FQCNs that match
        #[arg(long)]
        filter: Option<String>,
        #[arg(long, value_parser = ["table", "json"], default_value = "table")]
        format: String,
    },
}

#[derive(clap::Args)]
struct AllocsArgs {
    /// Android package name
    package: String,
    /// Local TCP port for adb forward
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Only stream classes from this FQCN prefix (agent-side filter; repeatable)
    #[arg(long)]
    prefix: Vec<String>,
    /// Drop classes from this FQCN prefix (agent-side filter; repeatable)
    #[arg(long)]
    exclude: Vec<String>,
    /// Record every Nth allocation (1 = all)
    #[arg(long, default_value_t = 1)]
    sample: u32,
    /// Stop automatically after this many seconds
    #[arg(long)]
    duration: Option<f64>,
    /// Live-updating per-class table (ratatui TUI on a terminal;
    /// HEAPSTREAM_PLAIN=1 forces the plain renderer)
    #[arg(long)]
    summary: bool,
    /// Refresh interval for --summary, in seconds
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Rows in the aggregate table
    #[arg(long, default_value_t = 25)]
    top: usize,
    /// Capture the allocating call stack (up to DEPTH frames) per event and
    /// report the top allocation sites. Expensive: pair with a narrow --prefix.
    #[arg(long, value_name = "DEPTH", num_args = 0..=1, default_missing_value = "12", default_value_t = 0)]
    stacks: u32,
    /// Table order. rate: current allocs/sec (live default). growth: classes
    /// accelerating vs their own trailing rate. bytes (final default) / count.
    #[arg(long, value_enum)]
    sort: Option<SortArg>,
    /// jsonl: one JSON object per event plus a final summary object
    #[arg(long, value_enum, default_value_t = FormatArg::Text)]
    format: FormatArg,
    /// Write a post-run Markdown report with mermaid charts. Bare --report
    /// writes ./heapstream-report-<timestamp>.md; pass PATH to place it.
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    report: Option<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum SortArg {
    Rate,
    Growth,
    Bytes,
    Count,
}

impl From<SortArg> for Sort {
    fn from(s: SortArg) -> Sort {
        match s {
            SortArg::Rate => Sort::Rate,
            SortArg::Growth => Sort::Growth,
            SortArg::Bytes => Sort::Bytes,
            SortArg::Count => Sort::Count,
        }
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum FormatArg {
    Text,
    Jsonl,
}

/// State shared between the socket pump and the renderer.
pub struct Shared {
    pub stats: Stats,
    pub last_mem: Option<MemSample>,
    /// anon+swap kB at stream start, for the Δ in memory reports.
    pub mem_baseline: Option<u64>,
    /// Stream start, the x-origin of the memory chart.
    pub start: Instant,
    /// (elapsed seconds, anon+swap MiB) per agent MEM report (~1/s) — the
    /// realtime memory chart's data. Capped so day-long streams stay light.
    pub mem_history: Vec<(f64, f64)>,
    /// (elapsed seconds, java+native heap MiB) — the chart's second line;
    /// empty when the agent doesn't report the heap split.
    pub heap_history: Vec<(f64, f64)>,
    /// (elapsed seconds, managed heap MiB) — the report's heap-vs-limit chart.
    pub java_history: Vec<(f64, f64)>,
    /// Events recorded per elapsed second — the report's rate chart and
    /// rate percentiles. Index = second since stream start.
    pub rate_secs: Vec<u64>,
    /// Cumulative count over time for the run's heaviest classes, sampled
    /// every ~2s in the pump — the report's per-class growth charts.
    pub class_timeline: std::collections::HashMap<String, Vec<(f64, u64)>>,
    /// Set when the agent connection dies mid-stream (app crashed / was
    /// killed / quit) — triggers the post-mortem summary.
    pub stream_died: Option<String>,
    /// "END <sent> dropped=<n> seen=<n>" from a clean stop.
    pub end_line: Option<String>,
}

fn main() {
    let cli = Cli::parse();
    let needs_device = !matches!(
        cli.command,
        Cmd::Build { .. }
            | Cmd::Probe(probe::ProbeArgs {
                list_presets: true,
                ..
            })
            | Cmd::Snapshot {
                cmd: SnapshotCmd::List { .. } | SnapshotCmd::Diff { .. }
            }
    );
    let result = (|| -> Result<()> {
        if needs_device {
            adb::check_device()?;
        }
        match cli.command {
            Cmd::Allocs(args) => cmd_allocs(args),
            Cmd::Probe(args) => probe::cmd_probe(args),
            Cmd::Build { abi } => commands::cmd_build(abi.as_deref()),
            Cmd::Attach(t) => commands::cmd_attach(&t.package, t.port),
            Cmd::Ping(t) => commands::cmd_ping(&t.package, t.port),
            Cmd::Classes { target: t, prefix } => {
                commands::cmd_classes(&t.package, t.port, prefix.as_deref())
            }
            Cmd::Instances {
                target: t,
                fqcn,
                limit,
            } => commands::cmd_instances(&t.package, t.port, &fqcn, limit),
            Cmd::Fields(a) => commands::cmd_fields(&a.target.package, a.target.port, a.tag),
            Cmd::Statics(a) => commands::cmd_statics(&a.target.package, a.target.port, a.tag),
            Cmd::String(a) => commands::cmd_string(&a.target.package, a.target.port, a.tag),
            Cmd::Methods(a) => commands::cmd_methods(&a.target.package, a.target.port, a.tag),
            Cmd::Invoke {
                target: t,
                tag,
                method,
            } => commands::cmd_invoke(&t.package, t.port, tag, &method),
            Cmd::ClassOf(a) => commands::cmd_class_of(&a.target.package, a.target.port, a.tag),
            Cmd::Retainers {
                target: t,
                tag,
                limit,
            } => commands::cmd_retainers(&t.package, t.port, tag, limit),
            Cmd::ListElements(a) => {
                commands::cmd_list_elements(&a.target.package, a.target.port, a.tag)
            }
            Cmd::MapEntries(a) => {
                commands::cmd_map_entries(&a.target.package, a.target.port, a.tag)
            }
            Cmd::Stateflow(a) => commands::cmd_stateflow(&a.target.package, a.target.port, a.tag),
            Cmd::JsonElement(a) => {
                commands::cmd_json_element(&a.target.package, a.target.port, a.tag)
            }
            Cmd::HiltTree {
                target: t,
                prefix,
                top,
                max_instances,
            } => hilt::cmd_hilt_tree(&t.package, t.port, prefix.as_deref(), top, max_instances),
            Cmd::Snapshot { cmd } => match cmd {
                SnapshotCmd::Save {
                    target: t,
                    name,
                    prefix,
                } => snapshot::cmd_save(&t.package, t.port, &name, prefix.as_deref()),
                SnapshotCmd::List { package } => snapshot::cmd_list(package.as_deref()),
                SnapshotCmd::Diff {
                    package,
                    before,
                    after,
                    top,
                    by_bytes,
                    min_delta,
                    filter,
                    format,
                } => snapshot::cmd_diff(snapshot::DiffArgs {
                    package: &package,
                    before: &before,
                    after: &after,
                    top,
                    by_bytes,
                    min_delta,
                    filter: filter.as_deref(),
                    json: format == "json",
                }),
            },
        }
    })();
    if let Err(e) = result {
        eprintln!("{}{}{}", c::RED, e, c::RESET);
        std::process::exit(1);
    }
}

// ── the pump: socket → shared state ────────────────────────────

/// Drive the stream: record events into `shared`, absorb MEM lines, honor
/// stop/deadline by sending ALLOC_STOP and draining to the END marker.
/// `on_event` fires per recorded event; `on_pulse` fires every iteration.
fn pump(
    conn: &mut AgentConnection,
    shared: &Mutex<Shared>,
    stop: &AtomicBool,
    deadline: Option<Instant>,
    mut on_event: impl FnMut(&AllocEvent, &Mutex<Shared>),
    mut on_pulse: impl FnMut(&Mutex<Shared>),
) {
    conn.set_read_timeout(Duration::from_millis(300));
    let mut stop_sent = false;
    let mut last_growth_sample = Instant::now();
    loop {
        // Sample cumulative counts of the heaviest classes for the report's
        // growth charts (~2s cadence; at most 40 classes ever tracked).
        if last_growth_sample.elapsed() >= Duration::from_secs(2) {
            last_growth_sample = Instant::now();
            let mut s = shared.lock().unwrap();
            let elapsed = s.start.elapsed().as_secs_f64();
            let mut top: Vec<(String, u64, u64)> = s
                .stats
                .agg
                .iter()
                .map(|(k, v)| (k.clone(), v.bytes, v.count))
                .collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            top.truncate(10);
            for (fqcn, _, count) in top {
                let tracked = s.class_timeline.contains_key(&fqcn);
                if tracked || s.class_timeline.len() < 40 {
                    let series = s.class_timeline.entry(fqcn).or_default();
                    if series.len() < 14_400 {
                        series.push((elapsed, count));
                    }
                }
            }
        }
        let want_stop =
            stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d);
        if want_stop && !stop_sent {
            stop_sent = true;
            if conn.send_line("ALLOC_STOP").is_err() {
                shared.lock().unwrap().stream_died = Some("connection lost sending STOP".into());
                return;
            }
            conn.set_read_timeout(Duration::from_secs(10));
        }
        match conn.recv_line() {
            Ok(line) => {
                if line.starts_with("END") {
                    shared.lock().unwrap().end_line = Some(line);
                    return;
                }
                if line.starts_with("ERR") {
                    shared.lock().unwrap().stream_died = Some(line);
                    return;
                }
                if let Some(mem) = parse_mem_line(&line) {
                    let mut s = shared.lock().unwrap();
                    if s.mem_baseline.is_none() {
                        s.mem_baseline = Some(mem.anon_kb + mem.swap_kb);
                    }
                    s.last_mem = Some(mem);
                    let elapsed = s.start.elapsed().as_secs_f64();
                    s.mem_history
                        .push((elapsed, (mem.anon_kb + mem.swap_kb) as f64 / 1024.0));
                    if let Some(heap_kb) = mem.heap_kb() {
                        s.heap_history.push((elapsed, heap_kb as f64 / 1024.0));
                    }
                    if let Some(java_kb) = mem.java_kb {
                        s.java_history.push((elapsed, java_kb as f64 / 1024.0));
                    }
                    const MEM_HISTORY_CAP: usize = 14_400; // ~4h at 1/s
                    fn cap(hist: &mut Vec<(f64, f64)>) {
                        if hist.len() > MEM_HISTORY_CAP {
                            let drop = hist.len() - MEM_HISTORY_CAP;
                            hist.drain(..drop);
                        }
                    }
                    cap(&mut s.mem_history);
                    cap(&mut s.heap_history);
                    cap(&mut s.java_history);
                } else if let Some(ev) = parse_alloc_line(&line) {
                    {
                        let mut s = shared.lock().unwrap();
                        s.stats.record(&ev);
                        let sec = s.start.elapsed().as_secs() as usize;
                        if sec < 14_400 {
                            if s.rate_secs.len() <= sec {
                                s.rate_secs.resize(sec + 1, 0);
                            }
                            s.rate_secs[sec] += 1;
                        }
                    }
                    on_event(&ev, shared);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if stop_sent {
                    shared.lock().unwrap().stream_died =
                        Some("timeout waiting for END after ALLOC_STOP".into());
                    return;
                }
            }
            Err(e) => {
                shared.lock().unwrap().stream_died = Some(e.to_string());
                return;
            }
        }
        on_pulse(shared);
    }
}

// ── allocs command ─────────────────────────────────────────────

fn cmd_allocs(args: AllocsArgs) -> Result<()> {
    let mut conn = AgentConnection::new(&args.package, args.port);
    conn.attach()?;
    if let Err(e) = conn.connect() {
        conn.cleanup_forward();
        return Err(e);
    }
    if !conn.ping() {
        conn.close();
        conn.cleanup_forward();
        bail!("agent did not respond to PING");
    }

    let jsonl = args.format == FormatArg::Jsonl;
    let live = args.summary && !jsonl;
    let is_tty = std::io::stdout().is_terminal();
    let live_sort: Sort = args.sort.map(Into::into).unwrap_or(Sort::Rate);
    let final_sort: Sort = args.sort.map(Into::into).unwrap_or(Sort::Bytes);
    let interval = Duration::from_secs_f64(args.interval.max(0.1));

    let cmd = alloc_stream_cmd(args.sample, &args.prefix, &args.exclude, args.stacks)?;
    let ok = match conn.send_command(&cmd) {
        Ok(resp) if resp.starts_with("OK") => resp,
        Ok(resp) => {
            conn.close();
            conn.cleanup_forward();
            if resp.contains("unknown command") {
                eprintln!(
                    "{}Hint: the attached agent predates ALLOC_STREAM. Force-stop \
                     the app and re-attach to load the new libheapstream.so.{}",
                    c::DIM,
                    c::RESET
                );
            }
            bail!(resp);
        }
        Err(e) => {
            conn.close();
            conn.cleanup_forward();
            return Err(e);
        }
    };

    if !jsonl {
        let mut scope = String::new();
        if !args.prefix.is_empty() {
            scope.push_str(&format!(" prefix={}", args.prefix.join(",")));
        }
        if !args.exclude.is_empty() {
            scope.push_str(&format!(" exclude={}", args.exclude.join(",")));
        }
        let rate = if args.sample > 1 {
            format!(" sample=1/{}", args.sample)
        } else {
            String::new()
        };
        let until = match args.duration {
            Some(d) => format!(" for {d}s"),
            None => " (Ctrl-C to stop)".to_string(),
        };
        eprintln!(
            "{}Streaming allocations{scope}{rate}{until}...{}",
            c::CYAN,
            c::RESET
        );
        eprintln!("{}{ok}{}", c::DIM, c::RESET);
    }

    let start = Instant::now();
    let deadline = args.duration.map(|d| start + Duration::from_secs_f64(d));
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed));
    }
    let shared = Arc::new(Mutex::new(Shared {
        stats: Stats::default(),
        last_mem: None,
        mem_baseline: None,
        start,
        mem_history: Vec::new(),
        heap_history: Vec::new(),
        java_history: Vec::new(),
        rate_secs: Vec::new(),
        class_timeline: std::collections::HashMap::new(),
        stream_died: None,
        end_line: None,
    }));

    let use_tui = live && is_tty && std::env::var_os("HEAPSTREAM_PLAIN").is_none();
    let mut ansi_live_used = false;

    if use_tui {
        // Reader thread owns the connection; the UI reads shared state.
        let shared_r = shared.clone();
        let stop_r = stop.clone();
        let mut conn_moved = conn;
        let handle = std::thread::spawn(move || {
            pump(
                &mut conn_moved,
                &shared_r,
                &stop_r,
                deadline,
                |_, _| {},
                |_| {},
            );
            conn_moved
        });
        let tui_res = tui::run(
            shared.clone(),
            stop.clone(),
            &args.package,
            interval,
            args.top,
            live_sort,
            start,
            deadline,
        );
        stop.store(true, Ordering::Relaxed);
        conn = handle.join().expect("pump thread panicked");
        tui_res?;
    } else if jsonl {
        let mut last_mem_emitted: Option<MemSample> = None;
        let stdout = std::io::stdout();
        pump(
            &mut conn,
            &shared,
            &stop,
            deadline,
            |ev, _| {
                let mut obj = serde_json::json!({
                    "size": ev.size, "class": ev.fqcn, "thread": ev.thread,
                });
                if !ev.stack.is_empty() {
                    obj["stack"] = serde_json::json!(ev.stack);
                }
                let mut out = stdout.lock();
                let _ = writeln!(out, "{obj}");
            },
            |sh| {
                let mem = sh.lock().unwrap().last_mem;
                if mem.is_some() && mem != last_mem_emitted {
                    last_mem_emitted = mem;
                    let m = mem.unwrap();
                    let mut obj = serde_json::json!({"mem": {
                        "rss_anon_kb": m.anon_kb, "swap_kb": m.swap_kb,
                        "mem_total_kb": m.total_kb,
                    }});
                    if let (Some(java), Some(native)) = (m.java_kb, m.native_kb) {
                        obj["mem"]["java_heap_kb"] = serde_json::json!(java);
                        obj["mem"]["native_heap_kb"] = serde_json::json!(native);
                    }
                    if let Some(limit) = m.java_limit_kb {
                        obj["mem"]["java_heap_limit_kb"] = serde_json::json!(limit);
                    }
                    let mut out = stdout.lock();
                    let _ = writeln!(out, "{obj}");
                }
            },
        );
    } else if live {
        // Plain --summary renderer: repaint-in-place on a tty, block prints
        // otherwise. (HEAPSTREAM_PLAIN=1 lands here on a tty too.)
        let mut last_draw = start;
        let mut first_frame = true;
        pump(
            &mut conn,
            &shared,
            &stop,
            deadline,
            |_, _| {},
            |sh| {
                if last_draw.elapsed() < interval {
                    return;
                }
                let dt = last_draw.elapsed().as_secs_f64().max(1e-6);
                last_draw = Instant::now();
                let mut s = sh.lock().unwrap();
                let rates = s.stats.snapshot_rates(dt);
                let elapsed = start.elapsed().as_secs_f64().max(1e-6);
                let mut frame = vec![
                format!(
                    "{}allocations — {} events, {}, {:.0} ev/s{}  {}sort={}  ▲ = ≥2× own trailing rate{}",
                    c::BOLD,
                    s.stats.total_events,
                    fmt_bytes(s.stats.total_bytes as i64),
                    s.stats.total_events as f64 / elapsed,
                    c::RESET,
                    c::DIM,
                    live_sort.name(),
                    c::RESET
                ),
                render::mem_bar(s.last_mem, s.mem_baseline, 24),
                String::new(),
            ];
                frame.extend(render::table_lines(
                    &s.stats.agg,
                    args.top,
                    live_sort,
                    Some(&rates),
                ));
                drop(s);
                let mut out = std::io::stdout().lock();
                if is_tty {
                    // Repaint in place: home the cursor, rewrite each line erasing
                    // its tail, clear anything below. One buffered write, no
                    // full-screen clear — no flicker.
                    if first_frame {
                        first_frame = false;
                        ansi_live_used = true;
                        let _ = write!(out, "\x1b[2J\x1b[?25l");
                    }
                    let body: String = frame.iter().map(|l| format!("{l}\x1b[K\n")).collect();
                    let _ = write!(out, "\x1b[H{body}\x1b[J");
                    let _ = out.flush();
                } else {
                    let _ = writeln!(out, "{}\n", frame.join("\n"));
                }
            },
        );
    } else {
        // Event mode: one line per allocation + a dim memory ticker.
        let mut last_note = start;
        let note_every = Duration::from_secs_f64(args.interval.max(2.0));
        pump(
            &mut conn,
            &shared,
            &stop,
            deadline,
            |ev, _| {
                let thr = if ev.thread.is_empty() {
                    String::new()
                } else {
                    format!("  {}[{}]{}", c::DIM, ev.thread, c::RESET)
                };
                println!("  {:>10}  {}{}", fmt_bytes(ev.size as i64), ev.fqcn, thr);
            },
            |sh| {
                if last_note.elapsed() >= note_every {
                    let s = sh.lock().unwrap();
                    let bar = render::mem_bar(s.last_mem, s.mem_baseline, 24);
                    if !bar.is_empty() {
                        last_note = Instant::now();
                        println!("{}— {bar} —{}", c::DIM, c::RESET);
                    }
                }
            },
        );
    }

    if ansi_live_used {
        print!("\x1b[?25h\n"); // restore the cursor
        let _ = std::io::stdout().flush();
    }
    conn.close();
    conn.cleanup_forward();

    // ── final accounting ───────────────────────────────────────
    let elapsed = start.elapsed().as_secs_f64();
    let s = Arc::try_unwrap(shared)
        .ok()
        .expect("shared still referenced");
    let mut s = s.into_inner().unwrap();

    let end_line = s.end_line.clone().unwrap_or_default();
    let field = |name: &str| -> Option<u64> {
        end_line
            .split_whitespace()
            .find_map(|t| t.strip_prefix(&format!("{name}=")))
            .and_then(|v| v.parse().ok())
    };
    let dropped = field("dropped").unwrap_or(0);
    let seen = field("seen").unwrap_or(s.stats.total_events);

    if let Some(report_path) = &args.report {
        let process_alive = s
            .stream_died
            .as_ref()
            .map(|_| adb::get_pid(&args.package).is_some());
        let ctx = report::ReportCtx {
            package: &args.package,
            prefixes: &args.prefix,
            excludes: &args.exclude,
            sample: args.sample,
            duration_s: elapsed,
            dropped,
            seen,
            died: s.stream_died.as_deref(),
            process_alive,
        };
        let path = (!report_path.is_empty()).then_some(report_path.as_str());
        match report::write(path, &ctx, &s) {
            Ok(path) => eprintln!("{}Report: {}{}", c::DIM, path.display(), c::RESET),
            Err(e) => eprintln!("{}report failed: {e}{}", c::YELLOW, c::RESET),
        }
    }

    if let Some(died) = s.stream_died.clone() {
        if !jsonl {
            post_mortem(&args, &mut s, &died, elapsed);
            return Ok(());
        }
    }

    if jsonl {
        let mut classes: Vec<_> = s.stats.agg.iter().collect();
        classes.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
        let mut summary = serde_json::json!({
            "events": s.stats.total_events,
            "bytes": s.stats.total_bytes,
            "dropped": dropped,
            "seen": seen,
            "elapsed_sec": (elapsed * 1000.0).round() / 1000.0,
            "classes": classes.iter().map(|(k, v)| {
                (k.to_string(), serde_json::json!({"count": v.count, "bytes": v.bytes}))
            }).collect::<serde_json::Map<_, _>>(),
        });
        if let Some(m) = s.last_mem {
            summary["mem"] = serde_json::json!({
                "rss_anon_kb": m.anon_kb, "swap_kb": m.swap_kb, "mem_total_kb": m.total_kb,
                "baseline_anon_swap_kb": s.mem_baseline,
            });
            if let (Some(java), Some(native)) = (m.java_kb, m.native_kb) {
                summary["mem"]["java_heap_kb"] = serde_json::json!(java);
                summary["mem"]["native_heap_kb"] = serde_json::json!(native);
            }
            if let Some(limit) = m.java_limit_kb {
                summary["mem"]["java_heap_limit_kb"] = serde_json::json!(limit);
            }
        }
        if let Some(died) = &s.stream_died {
            summary["stream_died"] = serde_json::json!(died);
            summary["process_alive"] = serde_json::json!(adb::get_pid(&args.package).is_some());
        }
        if !s.stats.sites.is_empty() {
            let mut sites: Vec<_> = s.stats.sites.iter().collect();
            sites.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes));
            summary["sites"] = serde_json::json!(sites
                .iter()
                .take(args.top)
                .map(|((fqcn, stack), v)| serde_json::json!({
                    "class": fqcn, "count": v.count, "bytes": v.bytes, "stack": stack,
                }))
                .collect::<Vec<_>>());
        }
        println!("{}", serde_json::json!({ "summary": summary }));
        return Ok(());
    }

    println!();
    for line in render::table_lines(&s.stats.agg, args.top, final_sort, None) {
        println!("{line}");
    }
    if !s.stats.sites.is_empty() {
        println!("\n{}Top allocation sites:{}", c::BOLD, c::RESET);
        render::print_sites(&s.stats.sites, args.top.min(10));
    }
    let hidden = s.stats.agg.len().saturating_sub(args.top);
    let mut summary = format!(
        "{} allocations / {} in {elapsed:.1}s ({:.0} ev/s)",
        s.stats.total_events,
        fmt_bytes(s.stats.total_bytes as i64),
        if elapsed > 0.0 {
            s.stats.total_events as f64 / elapsed
        } else {
            0.0
        }
    );
    if args.sample > 1 {
        summary.push_str(&format!(", sampled 1/{} of {seen} seen", args.sample));
    }
    if dropped > 0 {
        summary.push_str(&format!(
            ", {}{dropped} dropped{} (agent buffer full)",
            c::YELLOW,
            c::RESET
        ));
    }
    if hidden > 0 {
        summary.push_str(&format!("; {hidden} more classes (use --top)"));
    }
    println!("\n{}{summary}{}", c::DIM, c::RESET);
    if let Some((text, _)) = mem_status(s.last_mem, s.mem_baseline) {
        println!("{}{text}{}", c::DIM, c::RESET);
    }
    Ok(())
}

/// Post-mortem: the app crashed, was killed, or quit mid-stream. Everything
/// recorded is scoped to the active --prefix/--exclude filters, so this table
/// answers "what grew the most (and how much memory did it take) before the
/// app died".
fn post_mortem(args: &AllocsArgs, s: &mut Shared, died: &str, elapsed: f64) {
    let pid_now = adb::get_pid(&args.package);
    let final_rates = s.stats.snapshot_rates(1.0);
    println!(
        "\n{}{}⚠ allocation stream ended unexpectedly{} {}({died}){}",
        c::RED,
        c::BOLD,
        c::RESET,
        c::DIM,
        c::RESET
    );
    match pid_now {
        None => println!(
            "{}The app process is gone — it crashed or was killed mid-stream.{}",
            c::RED,
            c::RESET
        ),
        Some(pid) => println!(
            "{}The app process is still running (pid {pid}) — the agent connection \
             dropped; the app may have restarted.{}",
            c::YELLOW,
            c::RESET
        ),
    }
    if let Some((text, frac)) = mem_status(s.last_mem, s.mem_baseline) {
        let verdict = if pid_now.is_none() && frac >= 0.5 {
            format!(
                "  {}← high anonymous footprint; OOM kill is the likely cause{}",
                c::RED,
                c::RESET
            )
        } else {
            String::new()
        };
        println!("{}Last memory report: {text}{}{verdict}", c::BOLD, c::RESET);
    }
    println!(
        "\n{}Most memory allocated during the stream (Δ/s and ▲ = activity at time of death):{}",
        c::BOLD,
        c::RESET
    );
    for line in render::table_lines(&s.stats.agg, args.top, Sort::Bytes, Some(&final_rates)) {
        println!("{line}");
    }
    if !s.stats.sites.is_empty() {
        println!(
            "\n{}Top allocation sites before death:{}",
            c::BOLD,
            c::RESET
        );
        render::print_sites(&s.stats.sites, args.top.min(10));
    }
    let sampled = if args.sample > 1 {
        format!(", sampled 1/{}", args.sample)
    } else {
        String::new()
    };
    println!(
        "\n{}{} allocations / {} recorded in {elapsed:.1}s before the stream died{sampled}{}",
        c::DIM,
        s.stats.total_events,
        fmt_bytes(s.stats.total_bytes as i64),
        c::RESET
    );
}
