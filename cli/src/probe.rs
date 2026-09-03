//! `heapstream probe` — LSPlant-backed method probes for performance
//! bottlenecks. Resolves presets/targets into PROBE_ADD lines, streams
//! timing events, classifies each target (blocking / compute / redundant /
//! allocation-heavy / Compose-unstable) and ranks them. Hooks never outlive
//! the command: PROBE_CLEAR runs on every exit path once anything was added.

use crate::agent::{parse_mem_line, AgentConnection, MemSample, DEFAULT_PORT};
use crate::classify::{
    compose_info, parse_probe_line, summarize, ProbeEvent, ProbeSort, ProbeStats, TargetMeta,
};
use crate::presets::{self, Overrides, Preset, ReportKind, TargetSpec};
use crate::render::c;
use crate::{probe_render, probe_report, probe_tui};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct ProbeArgs {
    /// Android package name (omit with --list-presets)
    #[arg(required_unless_present = "list_presets")]
    pub package: Option<String>,
    /// Local TCP port for adb forward
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// Preset name (jank, looper, coroutines, db, network, lists, compose,
    /// startup) or a path to a .toml preset. Repeatable.
    #[arg(long)]
    pub preset: Vec<String>,
    /// Extra method to probe as Class.method[:jni-sig]. Repeatable. Without a
    /// signature every overload is probed.
    #[arg(long)]
    pub target: Vec<String>,
    /// Slow-call threshold in ms (overrides preset thresholds; default per
    /// preset, 16 ms for --target)
    #[arg(long)]
    pub slow_ms: Option<f64>,
    /// Stop automatically after this many seconds
    #[arg(long)]
    pub duration: Option<f64>,
    /// Live per-target table (ratatui TUI on a terminal; HEAPSTREAM_PLAIN=1
    /// forces the plain renderer)
    #[arg(long)]
    pub summary: bool,
    /// Refresh interval for --summary, in seconds
    #[arg(long, default_value_t = 1.0)]
    pub interval: f64,
    /// Rows in the target table
    #[arg(long, default_value_t = 25)]
    pub top: usize,
    /// Live table order
    #[arg(long, value_enum)]
    pub sort: Option<ProbeSortArg>,
    /// jsonl: one JSON object per event plus a final summary object
    #[arg(long, value_enum, default_value_t = ProbeFormat::Text)]
    pub format: ProbeFormat,
    /// Write a post-run Markdown report. Bare --report writes
    /// ./heapstream-probe-<timestamp>.md; pass PATH to place it.
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    pub report: Option<String>,
    /// Record bytes allocated per call (turns on the allocation listener)
    #[arg(long)]
    pub alloc: bool,
    /// Time only every Nth call per target (others are counted)
    #[arg(long, default_value_t = 1)]
    pub sample: u32,
    /// Deoptimize a caller (Class.method) so an inlined probe target starts
    /// hitting. Repeatable.
    #[arg(long, value_name = "Class.method")]
    pub deopt_caller: Vec<String>,
    /// Print the built-in presets and exit
    #[arg(long)]
    pub list_presets: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ProbeSortArg {
    Rate,
    P99,
    Main,
    Redundant,
}

impl From<ProbeSortArg> for ProbeSort {
    fn from(s: ProbeSortArg) -> ProbeSort {
        match s {
            ProbeSortArg::Rate => ProbeSort::Rate,
            ProbeSortArg::P99 => ProbeSort::P99,
            ProbeSortArg::Main => ProbeSort::Main,
            ProbeSortArg::Redundant => ProbeSort::Redundant,
        }
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub enum ProbeFormat {
    Text,
    Jsonl,
}

/// Agent MEM reports folded into the histories the gauge and charts read.
#[derive(Default)]
pub struct MemTrack {
    pub last: Option<MemSample>,
    pub baseline: Option<u64>,
    pub mem_history: Vec<(f64, f64)>,
    pub heap_history: Vec<(f64, f64)>,
    pub java_history: Vec<(f64, f64)>,
}

impl MemTrack {
    pub fn absorb(&mut self, mem: MemSample, elapsed: f64) {
        const CAP: usize = 14_400;
        if self.baseline.is_none() {
            self.baseline = Some(mem.anon_kb + mem.swap_kb);
        }
        self.last = Some(mem);
        self.mem_history
            .push((elapsed, (mem.anon_kb + mem.swap_kb) as f64 / 1024.0));
        if let Some(heap_kb) = mem.heap_kb() {
            self.heap_history.push((elapsed, heap_kb as f64 / 1024.0));
        }
        if let Some(java_kb) = mem.java_kb {
            self.java_history.push((elapsed, java_kb as f64 / 1024.0));
        }
        for h in [
            &mut self.mem_history,
            &mut self.heap_history,
            &mut self.java_history,
        ] {
            if h.len() > CAP {
                let drop = h.len() - CAP;
                h.drain(..drop);
            }
        }
    }
}

/// State shared between the socket pump and the renderer.
pub struct ProbeShared {
    pub stats: ProbeStats,
    pub mem: MemTrack,
    pub start: Instant,
    pub stream_died: Option<String>,
    pub end_line: Option<String>,
    pub skipped: Vec<String>,
}

/// A resolved target: where it came from and how to add it.
struct Planned {
    spec: TargetSpec,
    preset: Option<String>,
    report: ReportKind,
}

pub fn cmd_probe(args: ProbeArgs) -> Result<()> {
    if args.list_presets {
        list_presets();
        return Ok(());
    }
    let package = args.package.clone().context("package name required")?;
    let jsonl = args.format == ProbeFormat::Jsonl;

    // ── plan ──────────────────────────────────────────────────
    let mut presets_loaded: Vec<Preset> = Vec::new();
    for p in &args.preset {
        presets_loaded.push(presets::load(p)?);
    }
    let compose_active = presets_loaded.iter().any(|p| p.name == "compose");
    let mut plan: Vec<Planned> = Vec::new();
    for p in &presets_loaded {
        for t in &p.targets {
            plan.push(Planned {
                spec: t.clone(),
                preset: Some(p.name.clone()),
                report: p.report,
            });
        }
    }
    for t in &args.target {
        let mut spec = TargetSpec::from_cli(t)?;
        // Ad-hoc targets always fingerprint arguments: redundancy ("same
        // arguments over and over") is one of the primary findings, and
        // hashCode() per argument is cheap next to the hook itself.
        spec.fingerprint = true;
        if compose_active {
            // Composables: per-parameter hashes drive unstable-model
            // detection; class names for the first few args label them.
            spec.fingerprint = true;
            spec.argsfp = true;
            spec.show_args = (0..10)
                .map(|i| presets::ShowArg {
                    index: i,
                    kind: presets::ShowKind::Class,
                    name: None,
                })
                .collect();
        }
        plan.push(Planned {
            spec,
            preset: None,
            report: ReportKind::Histogram,
        });
    }
    if plan.is_empty() {
        bail!("nothing to probe: pass --preset NAME and/or --target Class.method (see --list-presets)");
    }
    let overrides = Overrides {
        slow_ms: args.slow_ms,
        alloc: args.alloc,
        sample: args.sample.max(1),
    };

    // ── connect + stale-agent check ───────────────────────────
    let mut conn = crate::commands::connect_or_die(&package, args.port)?;
    if let Err(e) = conn.send_command_multiline("PROBE_LIST") {
        conn.close();
        conn.cleanup_forward();
        if e.to_string().contains("unknown command") {
            eprintln!(
                "{}Hint: the attached agent predates PROBE_*. Force-stop the app and \
                 re-attach to load the new libheapstream.so.{}",
                c::DIM,
                c::RESET
            );
        }
        return Err(e);
    }

    // ── add probes ────────────────────────────────────────────
    let mut stats = ProbeStats::default();
    let mut skipped: Vec<String> = Vec::new();
    let mut per_preset: HashMap<String, usize> = HashMap::new();
    let mut added = 0usize;
    let result = (|| -> Result<()> {
        for planned in &plan {
            let cmd = planned.spec.probe_add_cmd(&overrides);
            let resp = conn.send_command(&cmd)?;
            let Some(payload) = resp.strip_prefix("OK ") else {
                let reason = resp.strip_prefix("ERR ").unwrap_or(&resp).to_string();
                let not_loaded =
                    reason.starts_with("class not found") || reason.starts_with("method not found");
                if reason.starts_with("already probed") {
                    // Same method in two presets (e.g. doFrame in jank and
                    // startup): the first hook serves both.
                    skipped.push(format!(
                        "{} (already covered by another preset)",
                        planned.spec.label()
                    ));
                    if let Some(p) = &planned.preset {
                        *per_preset.entry(p.clone()).or_default() += 1;
                    }
                    continue;
                }
                if planned.spec.optional && not_loaded {
                    skipped.push(format!("{} ({reason})", planned.spec.label()));
                    continue;
                }
                if not_loaded {
                    // Preset or --target: a class that isn't loaded (or a
                    // renamed method) shouldn't sink the whole run. It is
                    // listed under "skipped"; an all-empty run still errors.
                    skipped.push(format!("{} ({reason})", planned.spec.label()));
                    continue;
                }
                bail!("{}: {reason}", planned.spec.label());
            };
            added += 1;
            if let Some(p) = &planned.preset {
                *per_preset.entry(p.clone()).or_default() += 1;
            }
            let field = |k: &str| -> Option<String> {
                payload
                    .split_whitespace()
                    .find_map(|t| t.strip_prefix(&format!("{k}=")).map(str::to_string))
            };
            let id: u64 = field("id")
                .and_then(|v| v.parse().ok())
                .context("PROBE_ADD reply without id")?;
            let is_static = field("static").as_deref() == Some("1");
            let sig = field("sig").unwrap_or_default();
            let spec = &planned.spec;
            let is_frame = spec.class == "android.view.Choreographer" && spec.method == "doFrame";
            stats.add_target(TargetMeta {
                id,
                label: spec.label(),
                class: spec.class.clone(),
                method: spec.method.clone(),
                is_static,
                slow_us: spec.slow_us(&overrides),
                preset: planned.preset.clone(),
                arg_names: spec
                    .show_args
                    .iter()
                    .filter_map(|a| a.name.clone().map(|n| (a.index, n)))
                    .collect(),
                compose: compose_info(&sig, is_static),
                is_frame,
                is_state_write: spec.class.ends_with("SnapshotMutableStateImpl")
                    && spec.method == "setValue",
                is_lifecycle: planned.report == ReportKind::Timeline && !is_frame,
                sig,
            });
        }
        // A preset whose library isn't in this app is a warning as long as
        // something else resolved; only an empty run is an error.
        for p in &presets_loaded {
            if per_preset.get(&p.name).copied().unwrap_or(0) == 0 {
                eprintln!(
                    "{}warning: no targets from preset {} resolved in this app (is the library present?){}",
                    c::YELLOW,
                    p.name,
                    c::RESET
                );
            }
        }
        if added == 0 {
            bail!("no probe targets resolved in this app");
        }
        for caller in &args.deopt_caller {
            let Some((class, method)) = caller.rsplit_once('.') else {
                bail!("--deopt-caller expects Class.method, got {caller:?}");
            };
            let resp = conn.send_command(&format!("PROBE_DEOPT {class} {method}"))?;
            if !jsonl {
                eprintln!("{}deopt {caller}: {resp}{}", c::DIM, c::RESET);
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        if added > 0 {
            let _ = conn.send_command("PROBE_CLEAR");
        }
        conn.close();
        conn.cleanup_forward();
        return Err(e);
    }

    // ── stream ────────────────────────────────────────────────
    let ok = match conn.send_command("PROBE_STREAM") {
        Ok(resp) if resp.starts_with("OK") => resp,
        Ok(resp) => {
            let _ = conn.send_command("PROBE_CLEAR");
            conn.close();
            conn.cleanup_forward();
            bail!(resp);
        }
        Err(e) => {
            conn.close();
            conn.cleanup_forward();
            return Err(e);
        }
    };
    stats.overhead_us = ok
        .split_whitespace()
        .find_map(|t| t.strip_prefix("overhead_us="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);

    let live = args.summary && !jsonl;
    let is_tty = std::io::stdout().is_terminal();
    let live_sort: ProbeSort = args.sort.map(Into::into).unwrap_or(ProbeSort::Main);
    let interval = Duration::from_secs_f64(args.interval.max(0.1));
    if !jsonl {
        let until = match args.duration {
            Some(d) => format!(" for {d}s"),
            None => " (Ctrl-C to stop)".to_string(),
        };
        let what: Vec<String> = stats.meta.values().map(|m| m.label.clone()).collect();
        eprintln!(
            "{}Probing {} target{}{until}: {}{}",
            c::CYAN,
            added,
            if added == 1 { "" } else { "s" },
            what.join(", "),
            c::RESET
        );
        for s in &skipped {
            eprintln!("{}  skipped {s}{}", c::DIM, c::RESET);
        }
        eprintln!("{}{ok}{}", c::DIM, c::RESET);
    }

    let start = Instant::now();
    let deadline = args.duration.map(|d| start + Duration::from_secs_f64(d));
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed));
    }
    let shared = Arc::new(Mutex::new(ProbeShared {
        stats,
        mem: MemTrack::default(),
        start,
        stream_died: None,
        end_line: None,
        skipped: skipped.clone(),
    }));

    let use_tui = live && is_tty && std::env::var_os("HEAPSTREAM_PLAIN").is_none();
    let mut ansi_live_used = false;

    if use_tui {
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
        let tui_res = probe_tui::run(
            shared.clone(),
            stop.clone(),
            &package,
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
            |ev, sh| {
                let label = sh
                    .lock()
                    .unwrap()
                    .stats
                    .meta
                    .get(&ev.id)
                    .map(|m| m.label.clone());
                let mut obj = serde_json::json!({
                    "id": ev.id, "target": label, "thread": ev.thread, "main": ev.main,
                    "wall_us": ev.wall_us, "cpu_us": ev.cpu_us, "excl_us": ev.excl_us,
                    "flags": ev.flags,
                });
                if let Some(t) = ev.ts_us {
                    obj["t_us"] = serde_json::json!(t);
                }
                if let Some(b) = ev.bytes {
                    obj["bytes"] = serde_json::json!(b);
                }
                if let Some(fp) = ev.fp {
                    obj["fp"] = serde_json::json!(format!("{fp:x}"));
                }
                if !ev.argsfp.is_empty() {
                    obj["argsfp"] = serde_json::json!(ev.argsfp);
                }
                if !ev.args.is_empty() {
                    obj["args"] = serde_json::json!(ev
                        .args
                        .iter()
                        .map(|(i, t)| serde_json::json!({"index": i, "text": t}))
                        .collect::<Vec<_>>());
                }
                if !ev.stack.is_empty() {
                    obj["stack"] = serde_json::json!(ev.stack);
                }
                let mut out = stdout.lock();
                let _ = writeln!(out, "{obj}");
            },
            |sh| {
                let mem = sh.lock().unwrap().mem.last;
                if mem.is_some() && mem != last_mem_emitted {
                    last_mem_emitted = mem;
                    let m = mem.unwrap();
                    let mut obj = serde_json::json!({"mem": {
                        "rss_anon_kb": m.anon_kb, "swap_kb": m.swap_kb, "mem_total_kb": m.total_kb,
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
                let elapsed = start.elapsed().as_secs_f64();
                let rows = summarize(&s.stats, &rates, elapsed);
                let mut frame = vec![
                format!(
                    "{}probes — {} events across {} targets, {elapsed:.0}s{}  {}sort={}  overhead {:.1}µs/call{}",
                    c::BOLD,
                    s.stats.total_events,
                    s.stats.targets.values().filter(|t| t.count > 0).count(),
                    c::RESET,
                    c::DIM,
                    live_sort.name(),
                    s.stats.overhead_us,
                    c::RESET
                ),
                crate::render::mem_bar(s.mem.last, s.mem.baseline, 24),
                String::new(),
            ];
                frame.extend(probe_render::table_lines(&rows, args.top, live_sort));
                frame.push(String::new());
                frame.extend(probe_render::slow_lines(&s.stats, 5));
                drop(s);
                let mut out = std::io::stdout().lock();
                if is_tty {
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
        // Event mode: one line per timed call.
        pump(
            &mut conn,
            &shared,
            &stop,
            deadline,
            |ev, sh| {
                let label = sh
                    .lock()
                    .unwrap()
                    .stats
                    .meta
                    .get(&ev.id)
                    .map(|m| m.label.clone())
                    .unwrap_or_else(|| format!("#{}", ev.id));
                println!("{}", probe_render::event_line(ev, &label));
            },
            |_| {},
        );
    }

    if ansi_live_used {
        print!("\x1b[?25h\n");
        let _ = std::io::stdout().flush();
    }

    // ── unhook + close ────────────────────────────────────────
    let clear = conn.send_command("PROBE_CLEAR");
    conn.close();
    conn.cleanup_forward();

    // ── final accounting ──────────────────────────────────────
    let elapsed = start.elapsed().as_secs_f64();
    let s = Arc::try_unwrap(shared)
        .ok()
        .expect("shared still referenced");
    let s = s.into_inner().unwrap();
    let end_line = s.end_line.clone().unwrap_or_default();
    let dropped = crate::agent::end_field(&end_line, "dropped").unwrap_or(0);
    let errors = crate::agent::end_field(&end_line, "errors").unwrap_or(0);
    let rows = summarize(&s.stats, &HashMap::new(), elapsed);

    if let Some(report_path) = &args.report {
        let ctx = probe_report::Ctx {
            package: &package,
            presets: &args.preset,
            targets: &args.target,
            duration_s: elapsed,
            dropped,
            errors,
            died: s.stream_died.as_deref(),
        };
        let path = (!report_path.is_empty()).then_some(report_path.as_str());
        match probe_report::write(path, &ctx, &s, &rows) {
            Ok(path) => eprintln!("{}Report: {}{}", c::DIM, path.display(), c::RESET),
            Err(e) => eprintln!("{}report failed: {e}{}", c::YELLOW, c::RESET),
        }
    }

    if jsonl {
        println!(
            "{}",
            serde_json::json!({ "summary": probe_render::summary_json(&s, &rows, elapsed, dropped, errors) })
        );
        return Ok(());
    }

    if let Some(died) = &s.stream_died {
        println!(
            "\n{}{}⚠ probe stream ended unexpectedly{} {}({died}){}",
            c::RED,
            c::BOLD,
            c::RESET,
            c::DIM,
            c::RESET
        );
        match crate::adb::get_pid(&package) {
            None => println!(
                "{}The app process is gone — it crashed or was killed mid-stream.{}",
                c::RED,
                c::RESET
            ),
            Some(pid) => println!(
                "{}The app process is still running (pid {pid}); the agent connection dropped.{}",
                c::YELLOW,
                c::RESET
            ),
        }
    }
    probe_render::print_final(&s, &rows, args.top, elapsed, dropped, errors);
    match clear {
        Ok(r) if r.starts_with("OK") => {
            if r.contains("failed=0") {
                println!("{}hooks removed: {r}{}", c::DIM, c::RESET);
            } else {
                println!("{}hooks removed with failures: {r} — force-stop the app to be sure it runs unmodified{}", c::YELLOW, c::RESET);
            }
        }
        Ok(r) => println!("{}PROBE_CLEAR: {r}{}", c::YELLOW, c::RESET),
        Err(e) => println!(
            "{}could not confirm hook removal ({e}); the agent unhooks on disconnect, force-stop the app to be sure{}",
            c::YELLOW,
            c::RESET
        ),
    }
    Ok(())
}

fn list_presets() {
    for p in presets::embedded() {
        println!(
            "{}{}{}  {}{}{}",
            c::BOLD,
            p.name,
            c::RESET,
            c::DIM,
            p.description,
            c::RESET
        );
        for t in &p.targets {
            let opt = if t.optional { " (optional)" } else { "" };
            println!("    {}.{}{}", t.class, t.method, opt);
        }
    }
    println!(
        "\n{}--preset also accepts a path to a .toml file with the same schema.{}",
        c::DIM,
        c::RESET
    );
}

/// Drive the stream: record events, absorb MEM lines, honor stop/deadline by
/// sending PROBE_STOP and draining to END.
fn pump(
    conn: &mut AgentConnection,
    shared: &Mutex<ProbeShared>,
    stop: &AtomicBool,
    deadline: Option<Instant>,
    mut on_event: impl FnMut(&ProbeEvent, &Mutex<ProbeShared>),
    mut on_pulse: impl FnMut(&Mutex<ProbeShared>),
) {
    conn.set_read_timeout(Duration::from_millis(300));
    let mut stop_sent = false;
    loop {
        let want_stop =
            stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() >= d);
        if want_stop && !stop_sent {
            stop_sent = true;
            if conn.send_line("PROBE_STOP").is_err() {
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
                    let elapsed = s.start.elapsed().as_secs_f64();
                    s.mem.absorb(mem, elapsed);
                } else if let Some(ev) = parse_probe_line(&line) {
                    {
                        let mut s = shared.lock().unwrap();
                        // Prefer the agent's own clock (µs since PROBE_STREAM
                        // started) so frame/startup timelines don't jitter
                        // with socket latency; fall back to arrival time.
                        let elapsed = ev
                            .ts_us
                            .map(|t| t as f64 / 1e6)
                            .unwrap_or_else(|| s.start.elapsed().as_secs_f64());
                        s.stats.record(&ev, elapsed);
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
                        Some("timeout waiting for END after PROBE_STOP".into());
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
