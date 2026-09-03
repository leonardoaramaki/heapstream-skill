//! Agent lifecycle (push / attach / connect) and the line protocol.
//!
//! Mirrors heapstream.py's AgentConnection: reuse an already-attached agent
//! when reachable; otherwise push the .so (atomic-rename deploy — overwriting
//! a mapped .so in place makes the host app SIGSEGV on torn code pages) and
//! `cmd activity attach-agent`.

use crate::adb::{
    adb, adb_timeout, adb_unchecked, get_device_abi, get_pid, is_debuggable, is_rooted,
};
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const AGENT_SO_NAME: &str = "libheapstream.so";
pub const SOCKET_NAME: &str = "heapstream";
pub const DEFAULT_PORT: u16 = 19876;
const DEVICE_TMP_DIR: &str = "/data/local/tmp";

// ── repo root discovery ────────────────────────────────────────

/// Locate the heapstream checkout (the directory containing `jvmti/`).
/// Order: $HEAPSTREAM_ROOT, cwd and its parents, the compile-time crate dir's
/// parent (dev builds), the executable's ancestors.
pub fn repo_root() -> Option<PathBuf> {
    let has_jvmti = |p: &Path| p.join("jvmti").is_dir();
    if let Ok(root) = std::env::var("HEAPSTREAM_ROOT") {
        let p = PathBuf::from(root);
        if has_jvmti(&p) {
            return Some(p);
        }
    }
    if let Ok(mut cwd) = std::env::current_dir() {
        loop {
            if has_jvmti(&cwd) {
                return Some(cwd);
            }
            if !cwd.pop() {
                break;
            }
        }
    }
    if let Some(parent) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        if has_jvmti(parent) {
            return Some(parent.to_path_buf());
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut p = exe;
        while p.pop() {
            if has_jvmti(&p) {
                return Some(p.clone());
            }
        }
    }
    None
}

fn find_agent_so(root: &Path, abi: &str) -> Option<PathBuf> {
    let p = root
        .join("jvmti")
        .join("build")
        .join(abi)
        .join(AGENT_SO_NAME);
    p.exists().then_some(p)
}

// ── prebuilt download (curl + tar, matching the Python flow) ───

fn prebuilt_release_url(root: &Path) -> Option<String> {
    let pkg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("package.json")).ok()?).ok()?;
    let version = pkg.get("version")?.as_str()?;
    let repo_url = pkg.get("repository")?.get("url")?.as_str()?;
    let idx = repo_url.find("github.com")?;
    let rest = &repo_url[idx + "github.com".len() + 1..]; // skip ':' or '/'
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?.trim_end_matches(".git");
    Some(format!(
        "https://github.com/{owner}/{repo}/releases/download/v{version}/heapstream-prebuilt-v{version}.tar.gz"
    ))
}

fn download_agent(root: &Path, abi: &str) -> Option<PathBuf> {
    if std::env::var_os("HEAPSTREAM_NO_DOWNLOAD").is_some() {
        return None;
    }
    let url = prebuilt_release_url(root)?;
    let target = root
        .join("jvmti")
        .join("build")
        .join(abi)
        .join(AGENT_SO_NAME);
    std::fs::create_dir_all(target.parent()?).ok()?;

    eprintln!("Fetching prebuilt agent for {abi}...\n  {url}");
    let tmp =
        std::env::temp_dir().join(format!("heapstream-prebuilt-{}.tar.gz", std::process::id()));
    let curl = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "60", "-o"])
        .arg(&tmp)
        .arg(&url)
        .status()
        .ok()?;
    if !curl.success() {
        eprintln!("  download failed — will try local build");
        let _ = std::fs::remove_file(&tmp);
        return None;
    }

    let want_suffix = format!("/{abi}/{AGENT_SO_NAME}");
    let list = std::process::Command::new("tar")
        .args(["-tzf"])
        .arg(&tmp)
        .output()
        .ok()?;
    let member = String::from_utf8_lossy(&list.stdout)
        .lines()
        .find(|l| l.ends_with(&want_suffix))
        .map(str::to_string);
    let Some(member) = member else {
        eprintln!("  no prebuilt for {abi} in release tarball");
        let _ = std::fs::remove_file(&tmp);
        return None;
    };

    let bytes = std::process::Command::new("tar")
        .args(["-xzf"])
        .arg(&tmp)
        .args(["-O", &member])
        .output()
        .ok()?;
    let _ = std::fs::remove_file(&tmp);
    if !bytes.status.success() || bytes.stdout.is_empty() {
        return None;
    }

    // Atomic write so an interrupted extraction leaves no partial file.
    let staging = target.with_file_name(format!("{AGENT_SO_NAME}.partial"));
    std::fs::write(&staging, &bytes.stdout).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&staging, &target).ok()?;
    eprintln!("  ✓ {} ({} bytes)", target.display(), bytes.stdout.len());
    Some(target)
}

fn build_agent(root: &Path, abi: &str) -> Result<PathBuf> {
    let script = root.join("jvmti").join("build.sh");
    if !script.exists() {
        bail!("{} not found", script.display());
    }
    eprintln!("Building agent for {abi} (local NDK build)...");
    let status = std::process::Command::new(&script)
        .arg(abi)
        .current_dir(root.join("jvmti"))
        .status()
        .context("running build.sh")?;
    if !status.success() {
        bail!("agent build failed");
    }
    find_agent_so(root, abi).context("build succeeded but .so not found")
}

// ── connection ─────────────────────────────────────────────────

pub struct AgentConnection {
    pub package: String,
    pub port: u16,
    stream: Option<TcpStream>,
    rbuf: Vec<u8>,
}

impl AgentConnection {
    pub fn new(package: &str, port: u16) -> Self {
        Self {
            package: package.into(),
            port,
            stream: None,
            rbuf: Vec::new(),
        }
    }

    fn device_agent_path(&self) -> String {
        format!("/data/data/{}/code_cache/{}", self.package, AGENT_SO_NAME)
    }

    fn ensure_agent_pushed(&self) -> Result<String> {
        let abi = get_device_abi()?;
        let root = repo_root().context(
            "cannot locate the heapstream checkout (set HEAPSTREAM_ROOT to the repo dir)",
        )?;
        let so_path = find_agent_so(&root, &abi)
            .or_else(|| download_agent(&root, &abi))
            .map(Ok)
            .unwrap_or_else(|| build_agent(&root, &abi))?;

        let tmp_path = format!("{DEVICE_TMP_DIR}/{AGENT_SO_NAME}");
        let dest_path = self.device_agent_path();
        eprintln!("Pushing {AGENT_SO_NAME} to device...");
        adb(&["push", &so_path.to_string_lossy(), &tmp_path])?;
        // Deploy via copy-to-sibling + atomic rename, never by overwriting
        // dest_path in place: rename() swaps the directory entry, so an
        // already-attached agent keeps executing its original inode.
        let staging = format!("{dest_path}.staging");
        adb(&["shell", "run-as", &self.package, "cp", &tmp_path, &staging])?;
        adb(&["shell", "run-as", &self.package, "chmod", "755", &staging])?;
        adb(&["shell", "run-as", &self.package, "mv", &staging, &dest_path])?;
        let _ = adb_unchecked(&["shell", "rm", "-f", &tmp_path]);
        Ok(dest_path)
    }

    /// Push agent (if needed), attach to the app, set up port forwarding.
    /// Reuses an already-attached agent if reachable.
    pub fn attach(&mut self) -> Result<()> {
        let Some(pid) = get_pid(&self.package) else {
            bail!("process {} not running", self.package);
        };
        if !is_rooted() && !is_debuggable(&self.package) {
            eprintln!(
                "Warning: device not rooted and app may not be debuggable.\n\
                 JVMTI attach requires a debuggable app or rooted device."
            );
        }
        eprintln!(
            "Forwarding tcp:{} -> localabstract:{}",
            self.port, SOCKET_NAME
        );
        adb(&[
            "forward",
            &format!("tcp:{}", self.port),
            &format!("localabstract:{SOCKET_NAME}"),
        ])?;

        if self.connect_once(Duration::from_millis(200)).is_ok() && self.ping() {
            eprintln!("Agent already attached (pid {pid})");
            self.disconnect();
            return Ok(());
        }
        self.disconnect();

        let device_path = self.ensure_agent_pushed()?;
        eprintln!("Attaching agent to {} (pid {pid})...", self.package);
        adb_timeout(
            &[
                "shell",
                "cmd",
                "activity",
                "attach-agent",
                &pid.to_string(),
                &device_path,
            ],
            Duration::from_secs(10),
        )
        .context("attach-agent failed (is the app debuggable? device API 26+?)")?;
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }

    fn connect_once(&mut self, timeout: Duration) -> Result<()> {
        let addr = format!("127.0.0.1:{}", self.port);
        let stream = TcpStream::connect_timeout(&addr.parse()?, timeout)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        self.stream = Some(stream);
        self.rbuf.clear();
        Ok(())
    }

    pub fn connect(&mut self) -> Result<()> {
        let mut last = None;
        for attempt in 0..3 {
            match self.connect_once(Duration::from_secs(2)) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        }
        bail!(
            "cannot connect to agent on port {}: {}",
            self.port,
            last.unwrap()
        )
    }

    pub fn disconnect(&mut self) {
        self.stream = None;
        self.rbuf.clear();
    }

    pub fn set_read_timeout(&mut self, d: Duration) {
        if let Some(s) = &self.stream {
            let _ = s.set_read_timeout(Some(d));
        }
    }

    pub fn send_line(&mut self, cmd: &str) -> Result<()> {
        let s = self.stream.as_mut().context("not connected")?;
        s.write_all(format!("{cmd}\n").as_bytes())?;
        Ok(())
    }

    /// Read one \n-terminated line. Buffered — a must for the allocation
    /// stream, where thousands of lines/second arrive.
    /// Err(WouldBlock/TimedOut) surfaces read timeouts to the caller.
    pub fn recv_line(&mut self) -> std::io::Result<String> {
        loop {
            if let Some(nl) = self.rbuf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.rbuf.drain(..=nl).collect();
                let mut text = String::from_utf8_lossy(&line[..nl]).into_owned();
                if text.ends_with('\r') {
                    text.pop();
                }
                return Ok(text);
            }
            let mut chunk = [0u8; 65536];
            let s = self.stream.as_mut().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotConnected, "not connected")
            })?;
            let n = s.read(&mut chunk)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Connection closed by agent",
                ));
            }
            self.rbuf.extend_from_slice(&chunk[..n]);
        }
    }

    pub fn send_command(&mut self, cmd: &str) -> Result<String> {
        self.send_line(cmd)?;
        Ok(self.recv_line()?)
    }

    pub fn ping(&mut self) -> bool {
        matches!(self.send_command("PING").as_deref(), Ok("PONG"))
    }

    pub fn close(&mut self) {
        if self.stream.is_some() {
            let _ = self.send_line("QUIT");
        }
        self.disconnect();
    }

    pub fn cleanup_forward(&self) {
        let _ = adb_unchecked(&["forward", "--remove", &format!("tcp:{}", self.port)]);
    }
}

// ── stream protocol types ──────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AllocEvent {
    pub size: u64,
    pub fqcn: String,
    pub thread: String,
    pub stack: Vec<String>,
}

pub fn parse_alloc_line(line: &str) -> Option<AllocEvent> {
    let mut parts = line.splitn(4, '\t');
    let size: u64 = parts.next()?.parse().ok()?;
    let fqcn = parts.next()?.to_string();
    let thread = parts.next().unwrap_or("").to_string();
    let stack = match parts.next() {
        Some(s) if !s.is_empty() => s.split(';').map(str::to_string).collect(),
        _ => Vec::new(),
    };
    Some(AllocEvent {
        size,
        fqcn,
        thread,
        stack,
    })
}

/// One agent MEM report. anon+swap is the OOM-relevant process footprint;
/// java/native are the app's heap split (ART managed heap via Runtime,
/// malloc heap via mallinfo) — absent when an older agent sent the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemSample {
    pub anon_kb: u64,
    pub swap_kb: u64,
    pub total_kb: u64,
    pub java_kb: Option<u64>,
    pub native_kb: Option<u64>,
    /// The managed heap's effective ceiling (Runtime.maxMemory()):
    /// dalvik.vm.heapgrowthlimit, or dalvik.vm.heapsize with largeHeap.
    pub java_limit_kb: Option<u64>,
}

impl MemSample {
    /// Managed + native heap in kB, when the agent reports the split.
    pub fn heap_kb(&self) -> Option<u64> {
        Some(self.java_kb? + self.native_kb?)
    }
}

/// "MEM <anon_kb> <swap_kb> <total_kb> [<java_kb> <native_kb> [<java_limit_kb>]]".
/// A zero java limit (agent couldn't resolve Runtime) parses as absent.
pub fn parse_mem_line(line: &str) -> Option<MemSample> {
    let mut it = line.split_whitespace();
    if it.next()? != "MEM" {
        return None;
    }
    Some(MemSample {
        anon_kb: it.next()?.parse().ok()?,
        swap_kb: it.next()?.parse().ok()?,
        total_kb: it.next()?.parse().ok()?,
        java_kb: it.next().and_then(|v| v.parse().ok()),
        native_kb: it.next().and_then(|v| v.parse().ok()),
        java_limit_kb: it.next().and_then(|v| v.parse().ok()).filter(|&v| v > 0),
    })
}

/// Build the ALLOC_STREAM command line the agent expects.
pub fn alloc_stream_cmd(
    sample: u32,
    prefixes: &[String],
    excludes: &[String],
    stacks: u32,
) -> Result<String> {
    let mut tokens: Vec<String> = prefixes.to_vec();
    tokens.extend(excludes.iter().map(|e| format!("-{e}")));
    for t in &tokens {
        if t.contains(',') || t.contains(' ') {
            bail!("invalid package prefix: {t:?}");
        }
    }
    let mut cmd = format!("ALLOC_STREAM {}", sample.max(1));
    if !tokens.is_empty() {
        cmd.push(' ');
        cmd.push_str(&tokens.join(","));
    } else if stacks > 0 {
        cmd.push_str(" -"); // placeholder filter so depth lands in slot 3
    }
    if stacks > 0 {
        cmd.push_str(&format!(" {stacks}"));
    }
    Ok(cmd)
}

// ── typed one-shot queries (Phase 1/2 commands) ────────────────

#[derive(Debug, Clone)]
pub struct FieldInfo {
    pub name: String,
    pub typ: String,
    pub value: String,
    /// Parsed from a value of the form "tag=N ..." — the referenced object.
    pub ref_tag: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MethodInfo {
    pub name: String,
    pub signature: String,
    pub modifiers: u32,
    pub declaring_class: String,
}

#[derive(Debug, Clone)]
pub struct Retainer {
    pub kind: String,
    pub referrer_tag: u64,
    #[allow(dead_code)]
    pub referrer_class_tag: u64,
}

impl Retainer {
    pub fn is_root(&self) -> bool {
        self.kind.starts_with("ROOT_")
    }
}

fn parse_ref_tag(value: &str) -> Option<u64> {
    let rest = value.strip_prefix("tag=")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Extract "name=<u64>" from an END line.
pub fn end_field(end: &str, name: &str) -> Option<u64> {
    end.split_whitespace()
        .find_map(|t| t.strip_prefix(&format!("{name}=")))
        .and_then(|v| v.parse().ok())
}

impl AgentConnection {
    /// Send a command that returns multiple lines terminated by "END …" or
    /// "ERR …". Returns (data_lines, end_line); ERR is surfaced as an error.
    pub fn send_command_multiline(&mut self, cmd: &str) -> Result<(Vec<String>, String)> {
        self.send_line(cmd)?;
        let mut lines = Vec::new();
        loop {
            let line = self.recv_line()?;
            if line.starts_with("END") {
                return Ok((lines, line));
            }
            if line.starts_with("ERR") {
                bail!(line);
            }
            lines.push(line);
        }
    }

    fn expect_ok(&mut self, cmd: &str) -> Result<String> {
        let resp = self.send_command(cmd)?;
        match resp.strip_prefix("OK ") {
            Some(payload) => Ok(payload.to_string()),
            None => bail!(resp),
        }
    }

    pub fn capabilities(&mut self) -> Result<String> {
        self.send_command("CAPS")
    }

    pub fn list_classes(&mut self, prefix: Option<&str>) -> Result<Vec<String>> {
        let cmd = match prefix {
            Some(p) => format!("LIST_CLASSES {p}"),
            None => "LIST_CLASSES".to_string(),
        };
        Ok(self.send_command_multiline(&cmd)?.0)
    }

    /// Returns (tagged_instances as (tag, size), total_count, total_bytes).
    /// Totals reflect ALL instances on the heap; the list is capped at `limit`.
    pub fn instances(&mut self, fqcn: &str, limit: u64) -> Result<(Vec<(u64, u64)>, u64, u64)> {
        let (lines, end) = self.send_command_multiline(&format!("INSTANCES {fqcn} {limit}"))?;
        let rows: Vec<(u64, u64)> = lines
            .iter()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .collect();
        let total = end_field(&end, "total").unwrap_or(rows.len() as u64);
        let total_bytes =
            end_field(&end, "total_bytes").unwrap_or_else(|| rows.iter().map(|r| r.1).sum());
        Ok((rows, total, total_bytes))
    }

    fn parse_field_lines(lines: Vec<String>) -> Vec<FieldInfo> {
        lines
            .into_iter()
            .filter_map(|l| {
                let mut it = l.splitn(3, '\t');
                let name = it.next()?.to_string();
                let typ = it.next()?.to_string();
                let value = it.next()?.to_string();
                let ref_tag = parse_ref_tag(&value);
                Some(FieldInfo {
                    name,
                    typ,
                    value,
                    ref_tag,
                })
            })
            .collect()
    }

    pub fn fields(&mut self, tag: u64) -> Result<Vec<FieldInfo>> {
        let (lines, _) = self.send_command_multiline(&format!("FIELDS {tag}"))?;
        Ok(Self::parse_field_lines(lines))
    }

    pub fn statics(&mut self, tag: u64) -> Result<Vec<FieldInfo>> {
        let (lines, _) = self.send_command_multiline(&format!("STATICS {tag}"))?;
        Ok(Self::parse_field_lines(lines))
    }

    pub fn string(&mut self, tag: u64) -> Result<String> {
        self.expect_ok(&format!("STRING {tag}"))
    }

    pub fn methods(&mut self, tag: u64) -> Result<Vec<MethodInfo>> {
        let (lines, _) = self.send_command_multiline(&format!("METHODS {tag}"))?;
        Ok(lines
            .into_iter()
            .filter_map(|l| {
                let mut it = l.splitn(4, '\t');
                Some(MethodInfo {
                    name: it.next()?.to_string(),
                    signature: it.next()?.to_string(),
                    modifiers: u32::from_str_radix(it.next()?, 16).ok()?,
                    declaring_class: it.next()?.to_string(),
                })
            })
            .collect())
    }

    /// Invoke a no-arg method on a tagged object. Returns the OK payload.
    pub fn invoke(&mut self, tag: u64, method: &str) -> Result<String> {
        self.expect_ok(&format!("INVOKE {tag} {method}"))
    }

    pub fn class_of(&mut self, tag: u64) -> Result<String> {
        self.expect_ok(&format!("CLASS_OF {tag}"))
    }

    /// One-hop retainers of a tagged object. Untagged referrers get tagged in
    /// the process so the caller can drill into them. Returns (rows, total).
    pub fn retainers(&mut self, tag: u64, limit: u64) -> Result<(Vec<Retainer>, u64)> {
        let (lines, end) = self.send_command_multiline(&format!("RETAINERS {tag} {limit}"))?;
        let rows: Vec<Retainer> = lines
            .iter()
            .filter_map(|l| {
                let mut it = l.split('\t');
                Some(Retainer {
                    kind: it.next()?.to_string(),
                    referrer_tag: it.next()?.parse().ok()?,
                    referrer_class_tag: it.next()?.parse().ok()?,
                })
            })
            .collect();
        let total = end_field(&end, "total").unwrap_or(rows.len() as u64);
        Ok((rows, total))
    }
}
