//! Per-class heap snapshots: capture (count, bytes) per FQCN, persist as
//! JSON (schema v1, same files the Python CLI wrote), list, and diff.

use crate::agent::AgentConnection;
use crate::commands::with_conn;
use crate::render::c;
use crate::stats::fmt_bytes;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

const SNAPSHOT_SCHEMA_VERSION: u64 = 1;

fn base_dir() -> PathBuf {
    match std::env::var_os("HEAPSTREAM_HOME") {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join(".cache")
            .join("heapstream"),
    }
}

fn snapshot_dir(package: &str) -> PathBuf {
    base_dir().join("snapshots").join(package)
}

fn snapshot_path(package: &str, name: &str) -> PathBuf {
    snapshot_dir(package).join(format!("{name}.json"))
}

fn utc_now_iso() -> String {
    // Seconds-precision UTC timestamp without a chrono dependency.
    std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "?".to_string())
}

/// Walk every loaded class (optionally prefix-filtered) and record
/// (count, total_bytes) per FQCN. Tags aren't stable across attaches, so
/// snapshots store class-level aggregates only — enough for "what grew"
/// diffs. limit=1 keeps the wire payload tiny; totals come from END.
fn take_snapshot(
    conn: &mut AgentConnection,
    prefix: Option<&str>,
) -> Result<BTreeMap<String, (u64, u64)>> {
    let classes = conn.list_classes(prefix)?;
    let total = classes.len();
    let mut out = BTreeMap::new();
    let mut last_print = std::time::Instant::now() - std::time::Duration::from_secs(1);
    for (i, fqcn) in classes.iter().enumerate() {
        // Some classes (arrays, primitives, agent-internals) may error —
        // skip rather than abort the whole snapshot.
        if let Ok((_, count, bytes)) = conn.instances(fqcn, 1) {
            if count > 0 {
                out.insert(fqcn.clone(), (count, bytes));
            }
        }
        // Throttle progress redraws to ~10 Hz.
        if last_print.elapsed().as_millis() >= 100 || i + 1 == total {
            last_print = std::time::Instant::now();
            let short: String = if fqcn.chars().count() <= 60 {
                fqcn.clone()
            } else {
                let tail: String = fqcn.chars().skip(fqcn.chars().count() - 59).collect();
                format!("…{tail}")
            };
            eprint!(
                "\r{}  [{}/{}] {:<60}{}",
                c::DIM,
                i + 1,
                total,
                short,
                c::RESET
            );
            let _ = std::io::stderr().flush();
        }
    }
    eprint!("\r{}\r", " ".repeat(80));
    let _ = std::io::stderr().flush();
    Ok(out)
}

pub fn cmd_save(package: &str, port: u16, name: &str, prefix: Option<&str>) -> Result<()> {
    let scope = prefix
        .map(|p| format!("prefix={p}"))
        .unwrap_or_else(|| "full heap".into());
    println!(
        "{}Capturing snapshot '{name}' ({scope})...{}",
        c::CYAN,
        c::RESET
    );
    let name = name.to_string();
    let prefix_owned = prefix.map(str::to_string);
    let package_owned = package.to_string();
    with_conn(package, port, move |conn| {
        let data = take_snapshot(conn, prefix_owned.as_deref())?;
        let path = snapshot_path(&package_owned, &name);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let payload = serde_json::json!({
            "version": SNAPSHOT_SCHEMA_VERSION,
            "package": package_owned,
            "captured_at": utc_now_iso(),
            "prefix": prefix_owned,
            "classes": data.iter()
                .map(|(k, (count, bytes))| (k.clone(), serde_json::json!([count, bytes])))
                .collect::<serde_json::Map<_, _>>(),
        });
        std::fs::write(&path, serde_json::to_string_pretty(&payload)?)?;
        let total_objs: u64 = data.values().map(|v| v.0).sum();
        let total_bytes: u64 = data.values().map(|v| v.1).sum();
        println!(
            "{}Saved {} classes / {total_objs} objects / {} → {}{}",
            c::GREEN,
            data.len(),
            fmt_bytes(total_bytes as i64),
            path.display(),
            c::RESET
        );
        Ok(())
    })
}

fn load_snapshot(package: &str, name: &str) -> Result<serde_json::Value> {
    let path = snapshot_path(package, name);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("no snapshot '{name}' for {package} at {}", path.display()))?;
    let payload: serde_json::Value = serde_json::from_str(&text)?;
    if payload.get("version").and_then(|v| v.as_u64()) != Some(SNAPSHOT_SCHEMA_VERSION) {
        bail!(
            "snapshot {} has an unsupported schema version",
            path.display()
        );
    }
    Ok(payload)
}

fn classes_of(payload: &serde_json::Value) -> BTreeMap<String, (i64, i64)> {
    payload["classes"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let arr = v.as_array()?;
                    Some((k.clone(), (arr.first()?.as_i64()?, arr.get(1)?.as_i64()?)))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn cmd_list(package: Option<&str>) -> Result<()> {
    match package {
        Some(pkg) => {
            let dir = snapshot_dir(pkg);
            let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.extension().is_some_and(|x| x == "json"))
                        .collect()
                })
                .unwrap_or_default();
            files.sort();
            if files.is_empty() {
                println!("{}No snapshots for {pkg}{}", c::DIM, c::RESET);
                return Ok(());
            }
            println!("{}Snapshots for {pkg}:{}", c::BOLD, c::RESET);
            for f in files {
                let stem = f
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                match std::fs::read_to_string(&f)
                    .map_err(anyhow::Error::from)
                    .and_then(|t| Ok(serde_json::from_str::<serde_json::Value>(&t)?))
                {
                    Ok(p) => {
                        let ts = p["captured_at"].as_str().unwrap_or("?");
                        let n = p["classes"].as_object().map(|m| m.len()).unwrap_or(0);
                        let pfx = p["prefix"].as_str().unwrap_or("(full)");
                        println!("  {stem:<24}  {ts}  {n} classes  {pfx}");
                    }
                    Err(e) => println!("  {stem:<24}  {}corrupt: {e}{}", c::RED, c::RESET),
                }
            }
        }
        None => {
            let base = base_dir().join("snapshots");
            let mut pkgs: Vec<String> = std::fs::read_dir(&base)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default();
            pkgs.sort();
            if pkgs.is_empty() {
                println!("{}No snapshots in {}{}", c::DIM, base.display(), c::RESET);
                return Ok(());
            }
            for pkg in pkgs {
                let count = std::fs::read_dir(base.join(&pkg))
                    .map(|rd| {
                        rd.filter_map(|e| e.ok())
                            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                            .count()
                    })
                    .unwrap_or(0);
                println!("  {pkg:<40}  {count} snapshot(s)");
            }
        }
    }
    Ok(())
}

pub struct DiffArgs<'a> {
    pub package: &'a str,
    pub before: &'a str,
    pub after: &'a str,
    pub top: usize,
    pub by_bytes: bool,
    pub min_delta: i64,
    pub filter: Option<&'a str>,
    pub json: bool,
}

pub fn cmd_diff(a: DiffArgs) -> Result<()> {
    let before_payload = load_snapshot(a.package, a.before)?;
    let after_payload = load_snapshot(a.package, a.after)?;
    let before = classes_of(&before_payload);
    let after = classes_of(&after_payload);

    struct Row {
        fqcn: String,
        bc: i64,
        ac: i64,
        bb: i64,
        ab: i64,
    }
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut rows: Vec<Row> = keys
        .into_iter()
        .filter_map(|k| {
            let (bc, bb) = before.get(k).copied().unwrap_or((0, 0));
            let (ac, ab) = after.get(k).copied().unwrap_or((0, 0));
            ((bc, bb) != (ac, ab)).then(|| Row {
                fqcn: k.clone(),
                bc,
                ac,
                bb,
                ab,
            })
        })
        .collect();

    if let Some(pat) = a.filter {
        let re = regex_lite::Regex::new(pat).context("invalid --filter regex")?;
        rows.retain(|r| re.is_match(&r.fqcn));
    }
    rows.retain(|r| (r.ac - r.bc).abs() >= a.min_delta);

    if rows.is_empty() {
        println!(
            "{}No changes between '{}' and '{}'.{}",
            c::GREEN,
            a.before,
            a.after,
            c::RESET
        );
        return Ok(());
    }
    if a.by_bytes {
        rows.sort_by_key(|r| std::cmp::Reverse((r.ab - r.bb).abs()));
    } else {
        rows.sort_by_key(|r| std::cmp::Reverse(((r.ac - r.bc).abs(), (r.ab - r.bb).abs())));
    }

    if a.json {
        let out: Vec<serde_json::Value> = rows
            .iter()
            .take(a.top)
            .map(|r| {
                serde_json::json!({
                    "fqcn": r.fqcn,
                    "before_count": r.bc, "after_count": r.ac,
                    "before_bytes": r.bb, "after_bytes": r.ab,
                    "delta_count": r.ac - r.bc, "delta_bytes": r.ab - r.bb,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let shown = &rows[..rows.len().min(a.top)];
    let fqcn_w = shown
        .iter()
        .map(|r| r.fqcn.chars().count())
        .max()
        .unwrap_or(4)
        .min(60);

    let color_int = |n: i64| -> String {
        if n > 0 {
            format!("{}+{n}{}", c::RED, c::RESET)
        } else if n < 0 {
            format!("{}{n}{}", c::GREEN, c::RESET)
        } else {
            format!("{}0{}", c::DIM, c::RESET)
        }
    };
    let color_bytes = |n: i64| -> String {
        let s = if n != 0 { fmt_bytes(n) } else { "0 B".into() };
        if n > 0 {
            format!("{}+{s}{}", c::RED, c::RESET)
        } else if n < 0 {
            format!("{}{s}{}", c::GREEN, c::RESET)
        } else {
            format!("{}{s}{}", c::DIM, c::RESET)
        }
    };

    println!(
        "{}{:<fqcn_w$}  {:>10}  {:>14}  {:>14}  {:>22}{}",
        c::BOLD,
        "FQCN",
        "Δcount",
        "count",
        "Δbytes",
        "bytes",
        c::RESET
    );
    println!(
        "{}  {}  {}  {}  {}",
        "─".repeat(fqcn_w),
        "─".repeat(10),
        "─".repeat(14),
        "─".repeat(14),
        "─".repeat(22)
    );
    for r in shown {
        let n = r.fqcn.chars().count();
        let fqcn = if n <= fqcn_w {
            r.fqcn.clone()
        } else {
            let tail: String = r.fqcn.chars().skip(n - (fqcn_w - 1)).collect();
            format!("…{tail}")
        };
        let dc = r.ac - r.bc;
        let db = r.ab - r.bb;
        // Pad with raw width since the colored deltas include ANSI codes.
        let dc_pad = " ".repeat(10usize.saturating_sub(dc.to_string().len() + usize::from(dc > 0)));
        let db_pad = " ".repeat(14usize.saturating_sub(fmt_bytes(db).len() + usize::from(db > 0)));
        println!(
            "{fqcn:<fqcn_w$}  {dc_pad}{}  {:>14}  {db_pad}{}  {:>22}",
            color_int(dc),
            format!("{}→{}", r.bc, r.ac),
            color_bytes(db),
            format!("{}→{}", fmt_bytes(r.bb), fmt_bytes(r.ab)),
        );
    }
    let hidden = rows.len() - shown.len();
    let mut summary = format!(
        "{} changed classes, showing top {}",
        rows.len(),
        shown.len()
    );
    if hidden > 0 {
        summary.push_str(&format!(" (use --top {} for all)", rows.len()));
    }
    println!("\n{}{summary}{}", c::DIM, c::RESET);
    println!(
        "{}before: {}  after: {}{}",
        c::DIM,
        before_payload["captured_at"].as_str().unwrap_or("?"),
        after_payload["captured_at"].as_str().unwrap_or("?"),
        c::RESET
    );
    Ok(())
}
