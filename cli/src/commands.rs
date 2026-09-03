//! One-shot inspection commands, the interactive REPL, and the generic
//! Kotlin/JVM drill helpers (ArrayList iteration, LinkedHashMap traversal,
//! StateFlow deref, JsonElement read) that replaced core/lib.py.

use crate::agent::{AgentConnection, FieldInfo};
use crate::render::c;
use crate::stats::fmt_bytes;
use anyhow::{Context, Result};
use std::io::{BufRead, Write};

/// Attach + connect + ping, or error out. Callers must `close()` +
/// `cleanup_forward()` when done — use `with_conn` for that.
pub fn connect_or_die(package: &str, port: u16) -> Result<AgentConnection> {
    let mut conn = AgentConnection::new(package, port);
    conn.attach()?;
    if let Err(e) = conn.connect() {
        conn.cleanup_forward();
        return Err(e);
    }
    if !conn.ping() {
        conn.close();
        conn.cleanup_forward();
        anyhow::bail!("agent did not respond to PING");
    }
    Ok(conn)
}

pub fn with_conn(
    package: &str,
    port: u16,
    f: impl FnOnce(&mut AgentConnection) -> Result<()>,
) -> Result<()> {
    let mut conn = connect_or_die(package, port)?;
    let res = f(&mut conn);
    conn.close();
    conn.cleanup_forward();
    res
}

pub fn print_field_table(fields: &[FieldInfo]) {
    if fields.is_empty() {
        println!("  {}(no fields){}", c::DIM, c::RESET);
        return;
    }
    let name_w = fields.iter().map(|f| f.name.len()).max().unwrap_or(0);
    let type_w = fields.iter().map(|f| f.typ.len()).max().unwrap_or(0);
    for f in fields {
        let tag_hint = match f.ref_tag {
            Some(t) => format!(" {}[tag={t}]{}", c::DIM, c::RESET),
            None => String::new(),
        };
        let val = if f.value == "null" {
            format!("{}null{}", c::DIM, c::RESET)
        } else if f.value.starts_with("tag=") {
            // Show string previews green, bare tags blue.
            if f.value.contains('"') {
                format!("{}{}{}", c::GREEN, f.value, c::RESET)
            } else {
                format!("{}{}{}", c::BLUE, f.value, c::RESET)
            }
        } else {
            f.value.clone()
        };
        println!(
            "  {:<name_w$}  {}{:<type_w$}{}  {val}{tag_hint}",
            f.name,
            c::DIM,
            f.typ,
            c::RESET
        );
    }
}

// ── one-shot commands ──────────────────────────────────────────

pub fn cmd_ping(package: &str, port: u16) -> Result<()> {
    let mut conn = AgentConnection::new(package, port);
    conn.attach()?;
    if let Err(e) = conn.connect() {
        conn.cleanup_forward();
        return Err(e);
    }
    if conn.ping() {
        println!("{}PONG — agent is alive in {package}{}", c::GREEN, c::RESET);
        if let Ok(caps) = conn.capabilities() {
            println!("{}{caps}{}", c::DIM, c::RESET);
        }
    } else {
        println!("{}Agent did not respond{}", c::RED, c::RESET);
    }
    conn.close();
    conn.cleanup_forward();
    Ok(())
}

pub fn cmd_classes(package: &str, port: u16, prefix: Option<&str>) -> Result<()> {
    with_conn(package, port, |conn| {
        let mut classes = conn.list_classes(prefix)?;
        classes.sort();
        for name in &classes {
            println!("{name}");
        }
        println!("\n{}{} classes{}", c::DIM, classes.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_instances(package: &str, port: u16, fqcn: &str, limit: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let (instances, total, total_bytes) = conn.instances(fqcn, limit)?;
        if instances.is_empty() {
            println!("{}No instances of {fqcn}{}", c::YELLOW, c::RESET);
            return Ok(());
        }
        println!("{}{:>12}  {:>10}{}", c::BOLD, "Tag", "Size", c::RESET);
        println!("{}  {}", "─".repeat(12), "─".repeat(10));
        for (tag, size) in &instances {
            println!("{tag:>12}  {:>10}", fmt_bytes(*size as i64));
        }
        let shown = instances.len() as u64;
        let mut summary = format!(
            "{shown} of {total} instances, {} total",
            fmt_bytes(total_bytes as i64)
        );
        if shown < total {
            summary.push_str(&format!(
                " (showing first {shown}, use --limit to see more)"
            ));
        }
        println!("\n{}{summary}{}", c::DIM, c::RESET);
        Ok(())
    })
}

pub fn cmd_fields(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let fields = conn.fields(tag)?;
        print_field_table(&fields);
        println!("\n{}{} fields{}", c::DIM, fields.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_statics(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let fields = conn.statics(tag)?;
        print_field_table(&fields);
        let s = if fields.len() != 1 { "s" } else { "" };
        println!("\n{}{} static field{s}{}", c::DIM, fields.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_string(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        println!("{}", conn.string(tag)?);
        Ok(())
    })
}

pub fn cmd_methods(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let methods = conn.methods(tag)?;
        if methods.is_empty() {
            println!("  {}(no methods){}", c::DIM, c::RESET);
            return Ok(());
        }
        for m in &methods {
            let modifier = if m.modifiers & 0x0001 != 0 {
                "public "
            } else if m.modifiers & 0x0004 != 0 {
                "protected "
            } else if m.modifiers & 0x0002 != 0 {
                "private "
            } else {
                ""
            };
            println!(
                "  {modifier}{}{}  {}from {}{}",
                m.name,
                m.signature,
                c::DIM,
                m.declaring_class,
                c::RESET
            );
        }
        println!("\n{}{} methods{}", c::DIM, methods.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_invoke(package: &str, port: u16, tag: u64, method: &str) -> Result<()> {
    with_conn(package, port, |conn| {
        println!("{}", conn.invoke(tag, method)?);
        Ok(())
    })
}

pub fn cmd_class_of(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        println!("{}", conn.class_of(tag)?);
        Ok(())
    })
}

pub fn cmd_retainers(package: &str, port: u16, tag: u64, limit: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let (rows, total) = conn.retainers(tag, limit)?;
        if rows.is_empty() {
            println!(
                "{}No retainers found for tag {tag} (object may be unreachable / GC'd){}",
                c::YELLOW,
                c::RESET
            );
            return Ok(());
        }
        // Resolve referrer class names — one extra round-trip per row, but
        // makes the output readable without a follow-up.
        let kind_w = rows.iter().map(|r| r.kind.len()).max().unwrap_or(0);
        for r in &rows {
            let (tag_disp, cls) = if r.is_root() {
                (
                    format!("{}—{}", c::DIM, c::RESET),
                    format!("{}(GC root){}", c::DIM, c::RESET),
                )
            } else {
                (
                    format!("tag={}", r.referrer_tag),
                    conn.class_of(r.referrer_tag)
                        .unwrap_or_else(|_| format!("{}(unknown){}", c::DIM, c::RESET)),
                )
            };
            let kind_color = if r.is_root() { c::CYAN } else { c::BLUE };
            println!(
                "  {kind_color}{:<kind_w$}{}  {tag_disp:<14}  {cls}",
                r.kind,
                c::RESET
            );
        }
        let shown = rows.len() as u64;
        let s = if shown != 1 { "s" } else { "" };
        let mut summary = format!("{shown} retainer{s}");
        if shown < total {
            summary.push_str(&format!(" of {total} (use --limit to see more)"));
        }
        println!("\n{}{summary}{}", c::DIM, c::RESET);
        Ok(())
    })
}

/// Interactive raw-protocol session.
pub fn cmd_attach(package: &str, port: u16) -> Result<()> {
    let mut conn = connect_or_die(package, port)?;
    println!("{}Connected to agent in {package}{}", c::GREEN, c::RESET);
    if let Ok(caps) = conn.capabilities() {
        println!("{}{caps}{}", c::DIM, c::RESET);
    }
    println!(
        "{}Commands: PING, CAPS, LIST_CLASSES [prefix], INSTANCES <fqcn> [limit], \
         FIELDS <tag>, STRING <tag>, METHODS <tag>, INVOKE <tag> <method>, QUIT{}",
        c::CYAN,
        c::RESET
    );
    let stdin = std::io::stdin();
    loop {
        print!("{}> {}", c::BOLD, c::RESET);
        std::io::stdout().flush().ok();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            println!();
            break;
        }
        let cmd = line.trim();
        if cmd.is_empty() {
            continue;
        }
        let upper = cmd.split_whitespace().next().unwrap_or("").to_uppercase();
        if upper == "QUIT" {
            break;
        }
        let result = if matches!(
            upper.as_str(),
            "LIST_CLASSES" | "INSTANCES" | "FIELDS" | "METHODS" | "STATICS" | "RETAINERS"
        ) {
            conn.send_command_multiline(cmd).map(|(lines, end)| {
                for l in lines {
                    println!("{l}");
                }
                println!("{}{end}{}", c::DIM, c::RESET);
            })
        } else {
            conn.send_command(cmd).map(|resp| println!("{resp}"))
        };
        if let Err(e) = result {
            println!("{}{e}{}", c::RED, c::RESET);
            break;
        }
    }
    conn.close();
    conn.cleanup_forward();
    println!("{}Disconnected.{}", c::DIM, c::RESET);
    Ok(())
}

pub fn cmd_build(abi: Option<&str>) -> Result<()> {
    let root = crate::agent::repo_root().context("cannot locate the heapstream checkout")?;
    let script = root.join("jvmti").join("build.sh");
    let mut cmd = std::process::Command::new(&script);
    if let Some(abi) = abi {
        cmd.arg(abi);
    }
    let status = cmd
        .current_dir(root.join("jvmti"))
        .status()
        .context("running build.sh")?;
    anyhow::ensure!(status.success(), "agent build failed");
    Ok(())
}

// ── generic Kotlin/JVM drill helpers (ex core/lib.py) ──────────

fn first_uint(s: &str) -> Option<u64> {
    let start = s.find(|ch: char| ch.is_ascii_digit())?;
    let digits: String = s[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Read ArrayList (or any Iterable) elements via iterator()/hasNext()/next().
/// Why not fields()? On Object[] arrays that returns ART shadow fields, not
/// the elements — always go through the iterator for list contents.
pub fn list_elements(conn: &mut AgentConnection, list_tag: u64) -> Vec<u64> {
    let Some(iter_tag) = conn
        .invoke(list_tag, "iterator")
        .ok()
        .and_then(|r| first_uint(&r))
    else {
        return Vec::new();
    };
    let mut tags = Vec::new();
    loop {
        match conn.invoke(iter_tag, "hasNext") {
            Ok(r) if matches!(r.trim(), "false" | "0") => break,
            Ok(_) => {}
            Err(_) => break,
        }
        match conn
            .invoke(iter_tag, "next")
            .ok()
            .and_then(|r| first_uint(&r))
        {
            Some(t) => tags.push(t),
            None => break,
        }
    }
    tags
}

/// Yield (key_tag, value_tag) per LinkedHashMap entry, insertion order.
/// Walks the head→after chain (bucket arrays aren't readable via JVMTI field
/// queries); visited-set guards against circular chains.
pub fn linked_hash_map_entries(
    conn: &mut AgentConnection,
    map_tag: u64,
) -> Vec<(Option<u64>, Option<u64>)> {
    let mut out = Vec::new();
    let Ok(fields) = conn.fields(map_tag) else {
        return out;
    };
    let mut entry = fields
        .iter()
        .find(|f| f.name == "head")
        .and_then(|f| f.ref_tag);
    let mut visited = std::collections::HashSet::new();
    while let Some(tag) = entry {
        if !visited.insert(tag) {
            break;
        }
        let Ok(ef) = conn.fields(tag) else { break };
        let get = |name: &str| ef.iter().find(|f| f.name == name).and_then(|f| f.ref_tag);
        if ef.iter().any(|f| f.name == "key") && ef.iter().any(|f| f.name == "value") {
            out.push((get("key"), get("value")));
        }
        entry = get("after");
    }
    out
}

/// Deref a MutableStateFlow's current value: flow → _state$volatile → tag.
pub fn stateflow_value_tag(conn: &mut AgentConnection, flow_tag: u64) -> Option<u64> {
    conn.fields(flow_tag)
        .ok()?
        .iter()
        .find(|f| f.name == "_state$volatile")
        .and_then(|f| f.ref_tag)
}

/// Read a kotlinx.serialization JsonElement as text: JsonPrimitive carries
/// `content`; arrays/objects fall back to toString().
pub fn read_json_element(conn: &mut AgentConnection, tag: u64) -> String {
    if let Ok(fields) = conn.fields(tag) {
        if let Some(f) = fields.iter().find(|f| f.name == "content") {
            if let Some(rt) = f.ref_tag {
                if let Ok(s) = conn.string(rt) {
                    return s;
                }
            }
            if !f.value.is_empty() && f.value != "null" {
                return f.value.clone();
            }
        }
    }
    match conn.invoke(tag, "toString") {
        Ok(r) => match first_uint(&r) {
            Some(t) if r.contains("tag=") => conn.string(t).unwrap_or(r),
            _ => r.trim().chars().take(200).collect(),
        },
        Err(_) => "(unreadable)".to_string(),
    }
}

pub fn cmd_list_elements(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let tags = list_elements(conn, tag);
        for t in &tags {
            let cls = conn.class_of(*t).unwrap_or_else(|_| "?".into());
            println!("{t:>12}  {cls}");
        }
        println!("\n{}{} elements{}", c::DIM, tags.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_map_entries(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        let entries = linked_hash_map_entries(conn, tag);
        for (k, v) in &entries {
            let disp = |t: &Option<u64>, conn: &mut AgentConnection| match t {
                Some(t) => {
                    let cls = conn.class_of(*t).unwrap_or_else(|_| "?".into());
                    format!("tag={t} ({cls})")
                }
                None => "null".to_string(),
            };
            let kd = disp(k, conn);
            let vd = disp(v, conn);
            println!("  {kd}  →  {vd}");
        }
        println!("\n{}{} entries{}", c::DIM, entries.len(), c::RESET);
        Ok(())
    })
}

pub fn cmd_stateflow(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        match stateflow_value_tag(conn, tag) {
            None => println!("{}(no current value){}", c::DIM, c::RESET),
            Some(t) => {
                let cls = conn.class_of(t).unwrap_or_else(|_| "?".into());
                println!("tag={t}  {cls}");
                if cls == "java.lang.String" {
                    if let Ok(s) = conn.string(t) {
                        println!("{s:?}");
                    }
                }
            }
        }
        Ok(())
    })
}

pub fn cmd_json_element(package: &str, port: u16, tag: u64) -> Result<()> {
    with_conn(package, port, |conn| {
        println!("{}", read_json_element(conn, tag));
        Ok(())
    })
}
