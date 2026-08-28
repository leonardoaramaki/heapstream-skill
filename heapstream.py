#!/usr/bin/env python3
"""
heapstream — JVMTI agent driver for fast, targeted Android heap inspection.

Builds, pushes, and attaches a JVMTI agent to a running Android app process,
then communicates over a socket for heap queries.

Usage:
    # Build the native agent (requires Rust toolchain + Android NDK)
    python3 heapstream.py build

    # Attach and open interactive session
    python3 heapstream.py attach com.example.app

    # One-shot: attach, ping, detach
    python3 heapstream.py ping com.example.app

    # List loaded classes matching a prefix
    python3 heapstream.py classes com.example.app --prefix com.example

    # List instances of a class
    python3 heapstream.py instances com.example.app com.example.MyClass

    # Inspect fields of a tagged object
    python3 heapstream.py fields com.example.app <tag>

    # Resolve a String object's value
    python3 heapstream.py string com.example.app <tag>

    # Stream allocations in realtime
    python3 heapstream.py allocs com.example.app --prefix com.example

Requirements:
    - adb in PATH with a connected device
    - Rust toolchain + Android NDK (for build only)
    - Target app must be debuggable OR device must be rooted
    - Android 8.0+ (API 26) for JVMTI support
"""

import argparse
import json
import os
import threading
import platform
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable, Dict, List, Optional, Tuple


# ──────────────────────────────────────────────────────────────
# Terminal colors
# ──────────────────────────────────────────────────────────────
class C:
    RED    = "\033[91m"
    GREEN  = "\033[92m"
    YELLOW = "\033[93m"
    BLUE   = "\033[94m"
    CYAN   = "\033[96m"
    DIM    = "\033[2m"
    BOLD   = "\033[1m"
    RESET  = "\033[0m"


# ──────────────────────────────────────────────────────────────
# ADB helpers
# ──────────────────────────────────────────────────────────────
def adb(*args: str, check: bool = True, timeout: int = 30) -> str:
    """Run an adb command and return stdout."""
    result = subprocess.run(
        ["adb", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if check and result.returncode != 0:
        raise RuntimeError(f"adb {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout.strip()


def get_pid(package: str) -> Optional[int]:
    out = adb("shell", "pidof", "-s", package, check=False)
    if out and out.isdigit():
        return int(out)
    return None


def get_device_abi() -> str:
    return adb("shell", "getprop", "ro.product.cpu.abi")


def is_debuggable(package: str) -> bool:
    out = adb("shell", "run-as", package, "id", check=False)
    return "uid=" in out


def is_rooted() -> bool:
    out = adb("shell", "id", check=False)
    return "uid=0" in out


# ──────────────────────────────────────────────────────────────
# Build
# ──────────────────────────────────────────────────────────────
JVMTI_DIR = Path(__file__).parent / "jvmti"
AGENT_SO_NAME = "libheapstream.so"


def find_agent_so(abi: str) -> Optional[Path]:
    path = JVMTI_DIR / "build" / abi / AGENT_SO_NAME
    if path.exists():
        return path
    return None


def build_agent(abi: Optional[str] = None) -> Path:
    build_script = JVMTI_DIR / "build.sh"
    if not build_script.exists():
        print(f"{C.RED}Error: {build_script} not found{C.RESET}")
        sys.exit(1)

    cmd = [str(build_script)]
    if abi:
        cmd.append(abi)

    print(f"{C.CYAN}Building agent...{C.RESET}")
    result = subprocess.run(cmd, cwd=str(JVMTI_DIR))
    if result.returncode != 0:
        print(f"{C.RED}Build failed{C.RESET}")
        sys.exit(1)

    target_abi = abi or "arm64-v8a"
    so_path = JVMTI_DIR / "build" / target_abi / AGENT_SO_NAME
    if not so_path.exists():
        print(f"{C.RED}Build succeeded but {so_path} not found{C.RESET}")
        sys.exit(1)

    print(f"{C.GREEN}Built: {so_path}{C.RESET}")
    return so_path


# ──────────────────────────────────────────────────────────────
# Prebuilt download
# ──────────────────────────────────────────────────────────────

def _read_package_json() -> Dict:
    try:
        return json.loads((Path(__file__).parent / "package.json").read_text())
    except (OSError, json.JSONDecodeError):
        return {}


def _prebuilt_release_url() -> Optional[str]:
    """Construct the GitHub release URL for the per-version prebuilt tarball.

    Reads version + repo from package.json so forks/branches work transparently.
    Returns None if we can't determine the URL — caller should fall back to a
    local NDK build.
    """
    pkg = _read_package_json()
    version = pkg.get("version")
    repo_url = pkg.get("repository", {}).get("url", "")
    m = re.search(r"github\.com[:/]([^/]+/[^/.]+)", repo_url)
    if not m or not version:
        return None
    owner_repo = m.group(1)
    return (f"https://github.com/{owner_repo}/releases/download/"
            f"v{version}/heapstream-prebuilt-v{version}.tar.gz")


def download_agent(abi: str) -> Optional[Path]:
    """Fetch the prebuilt libheapstream.so for `abi` from the GitHub release
    matching package.json's version. Returns the local .so path on success,
    None on any failure so the caller can fall back to a local build.

    Set HEAPSTREAM_NO_DOWNLOAD=1 to skip this step entirely (e.g. offline /
    air-gapped environments where an NDK build is preferred).
    """
    if os.environ.get("HEAPSTREAM_NO_DOWNLOAD"):
        return None

    url = _prebuilt_release_url()
    if not url:
        return None

    target = JVMTI_DIR / "build" / abi / AGENT_SO_NAME
    target.parent.mkdir(parents=True, exist_ok=True)

    print(f"{C.CYAN}Fetching prebuilt agent for {abi}...{C.RESET}", file=sys.stderr)
    print(f"{C.DIM}  {url}{C.RESET}", file=sys.stderr)

    member_suffix = f"/{abi}/{AGENT_SO_NAME}"
    tmp_path: Optional[Path] = None
    try:
        with tempfile.NamedTemporaryFile(suffix=".tar.gz", delete=False) as tmp:
            tmp_path = Path(tmp.name)

        with urllib.request.urlopen(url, timeout=30) as resp:
            tmp_path.write_bytes(resp.read())

        with tarfile.open(tmp_path, "r:gz") as tar:
            wanted = None
            for member in tar.getmembers():
                if member.name.endswith(member_suffix):
                    wanted = member
                    break
            if wanted is None:
                print(f"{C.YELLOW}  No prebuilt for {abi} in release "
                      f"tarball.{C.RESET}")
                return None

            extracted = tar.extractfile(wanted)
            if extracted is None:
                return None

            # Atomic write so an interrupted download leaves no partial file.
            staging = target.with_name(target.name + ".partial")
            staging.write_bytes(extracted.read())
            staging.chmod(0o755)
            staging.replace(target)

        size = target.stat().st_size
        print(f"{C.GREEN}  ✓ {target.name} ({size:,} bytes){C.RESET}")
        return target

    except urllib.error.HTTPError as e:
        print(f"{C.YELLOW}  HTTP {e.code} — no matching release. "
              f"Will try local build.{C.RESET}")
        return None
    except urllib.error.URLError as e:
        print(f"{C.YELLOW}  Network error ({e.reason}). "
              f"Will try local build.{C.RESET}")
        return None
    except (tarfile.TarError, OSError) as e:
        print(f"{C.YELLOW}  Tarball error: {e}. "
              f"Will try local build.{C.RESET}")
        return None
    finally:
        if tmp_path is not None:
            try:
                tmp_path.unlink()
            except OSError:
                pass


# ──────────────────────────────────────────────────────────────
# Data types for heap query results
# ──────────────────────────────────────────────────────────────
@dataclass
class InstanceInfo:
    """A tagged heap object."""
    tag: int
    size: int


@dataclass
class FieldInfo:
    """A field on a heap object."""
    name: str
    type: str
    value: str
    ref_tag: Optional[int] = None  # set if value is a reference (tag=NNN)


@dataclass
class MethodInfo:
    """A method on a heap object."""
    name: str
    signature: str
    modifiers: int
    declaring_class: str


@dataclass
class AllocEvent:
    """One sampled allocation from the live allocation stream."""
    size: int      # object size in bytes
    fqcn: str      # class being allocated
    thread: str    # allocating thread's name
    stack: List[str] = field(default_factory=list)  # allocation site, callee-first


@dataclass
class Retainer:
    """One incoming reference into a target object."""
    kind: str               # FIELD, STATIC_FIELD, ARRAY_ELEMENT, ROOT_*, etc.
    referrer_tag: int       # 0 if this is a GC-root edge (no parent object)
    referrer_class_tag: int # class tag of the referrer (0 if not yet tagged)

    @property
    def is_root(self) -> bool:
        return self.kind.startswith("ROOT_")


# ──────────────────────────────────────────────────────────────
# Agent lifecycle & query API
# ──────────────────────────────────────────────────────────────
DEVICE_TMP_DIR = "/data/local/tmp"
SOCKET_NAME    = "heapstream"
DEFAULT_PORT   = 19876


class AgentConnection:
    """Manages the lifecycle of a JVMTI agent attached to an Android app."""

    def __init__(self, package: str, port: int = DEFAULT_PORT):
        self.package = package
        self.port = port
        self._sock: Optional[socket.socket] = None
        self._rbuf = b""
        # Latest MEM status from an active allocation stream, in kB:
        # (rss_anon, vm_swap, mem_total). Anon RSS + swap is the app's
        # OOM-relevant footprint; mem_total is the device's RAM.
        self.last_mem: Optional[Tuple[int, int, int]] = None

    # -- lifecycle --

    def _device_agent_path(self) -> str:
        return f"/data/data/{self.package}/code_cache/{AGENT_SO_NAME}"

    def ensure_agent_pushed(self) -> str:
        abi = get_device_abi()
        so_path = find_agent_so(abi)
        if so_path is None:
            # Try the GitHub release first — works without any NDK install.
            so_path = download_agent(abi)
        if so_path is None:
            print(f"{C.YELLOW}Falling back to local NDK build for "
                  f"{abi}...{C.RESET}", file=sys.stderr)
            so_path = build_agent(abi)

        tmp_path = f"{DEVICE_TMP_DIR}/{AGENT_SO_NAME}"
        dest_path = self._device_agent_path()

        print(f"{C.DIM}Pushing {so_path.name} to device...{C.RESET}", file=sys.stderr)
        adb("push", str(so_path), tmp_path)
        # Deploy via copy-to-sibling + atomic rename, never by overwriting
        # dest_path in place: `cp` truncates/rewrites the same inode, and if a
        # running process still has that .so mapped, its cold code pages fault
        # back in torn — observed as a SIGSEGV at a garbage pc inside the
        # agent minutes after a re-push. rename() swaps the directory entry,
        # so an already-attached agent keeps executing its original inode.
        staging_path = f"{dest_path}.staging"
        adb("shell", "run-as", self.package,
            "cp", tmp_path, staging_path, check=True)
        adb("shell", "run-as", self.package,
            "chmod", "755", staging_path, check=True)
        adb("shell", "run-as", self.package,
            "mv", staging_path, dest_path, check=True)
        adb("shell", "rm", "-f", tmp_path, check=False)
        return dest_path

    def attach(self) -> None:
        """Push agent, attach to the app, set up port forwarding.
        Reuses an already-attached agent if reachable."""
        pid = get_pid(self.package)
        if pid is None:
            print(f"{C.RED}Process {self.package} not running{C.RESET}")
            sys.exit(1)

        if not is_rooted() and not is_debuggable(self.package):
            print(f"{C.YELLOW}Warning: device not rooted and app may not be debuggable.")
            print(f"JVMTI attach requires a debuggable app or rooted device.{C.RESET}")

        print(f"{C.DIM}Forwarding tcp:{self.port} -> localabstract:{SOCKET_NAME}{C.RESET}", file=sys.stderr)
        adb("forward", f"tcp:{self.port}", f"localabstract:{SOCKET_NAME}")

        # Check if already reachable
        try:
            self.connect(retries=1, delay=0.2)
            if self.ping():
                print(f"{C.GREEN}Agent already attached (pid {pid}){C.RESET}", file=sys.stderr)
                self._sock.close()
                self._sock = None
                return
            self._sock.close()
            self._sock = None
        except (RuntimeError, OSError):
            pass

        device_path = self.ensure_agent_pushed()

        print(f"{C.CYAN}Attaching agent to {self.package} (pid {pid})...{C.RESET}", file=sys.stderr)
        try:
            adb("shell", "cmd", "activity", "attach-agent",
                str(pid), device_path, timeout=10)
        except RuntimeError as e:
            print(f"{C.RED}attach-agent failed: {e}{C.RESET}")
            print(f"{C.DIM}Hint: is the app debuggable? Is the device API 26+?{C.RESET}")
            sys.exit(1)

        time.sleep(0.5)

    def connect(self, retries: int = 3, delay: float = 0.5) -> None:
        for attempt in range(retries):
            try:
                sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                sock.settimeout(10.0)
                sock.connect(("127.0.0.1", self.port))
                self._sock = sock
                return
            except (ConnectionRefusedError, OSError) as e:
                if attempt < retries - 1:
                    time.sleep(delay)
                else:
                    raise RuntimeError(
                        f"Cannot connect to agent on port {self.port}: {e}"
                    ) from e

    # -- low-level I/O --

    def send_command(self, cmd: str) -> str:
        """Send a command and return the first response line."""
        if self._sock is None:
            raise RuntimeError("Not connected")
        self._sock.sendall((cmd + "\n").encode())
        return self._recv_line()

    def send_command_multiline(self, cmd: str) -> Tuple[List[str], str]:
        """Send a command that returns multiple lines terminated by 'END ...' or 'ERR ...'.
        Returns (data_lines, end_line)."""
        if self._sock is None:
            raise RuntimeError("Not connected")
        self._sock.sendall((cmd + "\n").encode())

        lines: List[str] = []
        while True:
            line = self._recv_line()
            if line.startswith("END") or line.startswith("ERR"):
                return lines, line
            lines.append(line)

    def _recv_line(self) -> str:
        """Read one \\n-terminated line. Buffered — a must for the allocation
        stream, where thousands of lines/second can arrive."""
        while True:
            nl = self._rbuf.find(b"\n")
            if nl >= 0:
                line = self._rbuf[:nl]
                self._rbuf = self._rbuf[nl + 1:]
                return line.decode("utf-8", errors="replace").rstrip("\r")
            chunk = self._sock.recv(65536)
            if not chunk:
                raise RuntimeError("Connection closed by agent")
            self._rbuf += chunk

    # -- Phase 1 commands --

    def ping(self) -> bool:
        try:
            resp = self.send_command("PING")
            return resp == "PONG"
        except Exception:
            return False

    def capabilities(self) -> str:
        return self.send_command("CAPS")

    # -- Phase 2 commands --

    def list_classes(self, prefix: Optional[str] = None) -> List[str]:
        """Return a list of loaded class FQCNs, optionally filtered by prefix."""
        cmd = "LIST_CLASSES"
        if prefix:
            cmd += f" {prefix}"
        lines, end = self.send_command_multiline(cmd)
        if end.startswith("ERR"):
            raise RuntimeError(end)
        return lines

    def instances(self, fqcn: str, limit: int = 1000) -> Tuple[List[InstanceInfo], int, int]:
        """Return (tagged_instances, total_count, total_bytes) for a class.

        total_count/total_bytes reflect ALL instances on the heap,
        while the list is capped at `limit`.
        """
        lines, end = self.send_command_multiline(f"INSTANCES {fqcn} {limit}")
        if end.startswith("ERR"):
            raise RuntimeError(end)
        results = []
        for line in lines:
            parts = line.split()
            if len(parts) >= 2:
                results.append(InstanceInfo(tag=int(parts[0]), size=int(parts[1])))

        # Parse "END <returned> total=<N> total_bytes=<N>"
        total_count = len(results)
        total_bytes = sum(i.size for i in results)
        m = re.search(r"total=(\d+)", end)
        if m:
            total_count = int(m.group(1))
        m = re.search(r"total_bytes=(\d+)", end)
        if m:
            total_bytes = int(m.group(1))

        return results, total_count, total_bytes

    def fields(self, tag: int) -> List[FieldInfo]:
        """Return fields of a tagged object."""
        lines, end = self.send_command_multiline(f"FIELDS {tag}")
        if end.startswith("ERR"):
            raise RuntimeError(end)
        results = []
        for line in lines:
            parts = line.split("\t", 2)
            if len(parts) < 3:
                continue
            name, typ, val = parts
            ref_tag = None
            m = re.match(r"tag=(\d+)", val)
            if m:
                ref_tag = int(m.group(1))
            results.append(FieldInfo(name=name, type=typ, value=val, ref_tag=ref_tag))
        return results

    def string(self, tag: int) -> str:
        """Resolve a String object's value by tag."""
        resp = self.send_command(f"STRING {tag}")
        if resp.startswith("OK "):
            return resp[3:]
        raise RuntimeError(resp)

    def methods(self, tag: int) -> List[MethodInfo]:
        """Return instance methods callable on a tagged object."""
        lines, end = self.send_command_multiline(f"METHODS {tag}")
        if end.startswith("ERR"):
            raise RuntimeError(end)
        results = []
        for line in lines:
            parts = line.split("\t", 3)
            if len(parts) < 4:
                continue
            name, sig, mods_hex, declaring = parts
            results.append(MethodInfo(
                name=name,
                signature=sig,
                modifiers=int(mods_hex, 16),
                declaring_class=declaring,
            ))
        return results

    def invoke(self, tag: int, method_name: str) -> str:
        """Invoke a no-arg method on a tagged object. Returns the OK payload."""
        resp = self.send_command(f"INVOKE {tag} {method_name}")
        if resp.startswith("OK "):
            return resp[3:]
        raise RuntimeError(resp)

    def class_of(self, tag: int) -> str:
        """Return the FQCN of a tagged object."""
        resp = self.send_command(f"CLASS_OF {tag}")
        if resp.startswith("OK "):
            return resp[3:]
        raise RuntimeError(resp)

    def statics(self, tag: int) -> List[FieldInfo]:
        """Return static fields of a tagged object's class.

        `tag` may refer to either an instance (statics of its runtime class)
        or a Class object (statics of that class itself). Useful for Kotlin
        `object` singletons whose interesting state lives on the class as
        statics, not on the singleton instance.
        """
        lines, end = self.send_command_multiline(f"STATICS {tag}")
        if end.startswith("ERR"):
            raise RuntimeError(end)
        results: List[FieldInfo] = []
        for line in lines:
            parts = line.split("\t", 2)
            if len(parts) < 3:
                continue
            name, typ, val = parts
            ref_tag = None
            m = re.match(r"tag=(\d+)", val)
            if m:
                ref_tag = int(m.group(1))
            results.append(FieldInfo(name=name, type=typ, value=val, ref_tag=ref_tag))
        return results

    def retainers(self, tag: int, limit: int = 100) -> Tuple[List[Retainer], int]:
        """Find immediate (one-hop) retainers of a tagged object.

        Walks the reachable heap once via JVMTI FollowReferences. Untagged
        referrers are tagged in the process so the caller can drill into them
        with fields()/class_of() afterwards.

        Returns (rows, total_found). `total_found` may exceed len(rows) if
        the limit was hit.
        """
        lines, end = self.send_command_multiline(f"RETAINERS {tag} {limit}")
        if end.startswith("ERR"):
            raise RuntimeError(end)
        rows: List[Retainer] = []
        for line in lines:
            parts = line.split("\t")
            if len(parts) >= 3:
                rows.append(Retainer(
                    kind=parts[0],
                    referrer_tag=int(parts[1]),
                    referrer_class_tag=int(parts[2]),
                ))
        total = len(rows)
        m = re.search(r"total=(\d+)", end)
        if m:
            total = int(m.group(1))
        return rows, total

    # -- allocation streaming --

    @staticmethod
    def _parse_alloc_line(line: str) -> Optional[AllocEvent]:
        parts = line.split("\t")
        if len(parts) < 2:
            return None
        try:
            size = int(parts[0])
        except ValueError:
            return None
        thread = parts[2] if len(parts) >= 3 else ""
        stack = parts[3].split(";") if len(parts) >= 4 and parts[3] else []
        return AllocEvent(size=size, fqcn=parts[1], thread=thread, stack=stack)

    def _maybe_mem_line(self, line: str) -> bool:
        """Absorb a 'MEM <anon_kb> <swap_kb> <total_kb>' status line into
        self.last_mem. Returns True if the line was a MEM line."""
        if not line.startswith("MEM "):
            return False
        parts = line.split()
        if len(parts) >= 4:
            try:
                self.last_mem = (int(parts[1]), int(parts[2]), int(parts[3]))
            except ValueError:
                pass
        return True

    def alloc_stream_start(self, prefix=None, sample: int = 1,
                           exclude=None, stacks: int = 0) -> str:
        """Start the realtime allocation stream.

        The agent enables JVMTI VMObjectAlloc events (ART fires these for
        every managed allocation) and pushes one line per sampled allocation
        until alloc_stream_stop(). Expect app slowdown while active — ART
        drops out of its fast-path allocators.

        `sample=N` records every Nth allocation. `prefix` (str or list of
        str) keeps only classes whose FQCN starts with any given package
        prefix; `exclude` (str or list) then drops matching classes. Both
        are applied inside the agent, so filtered events never cross the
        socket. `stacks=N` captures the allocating call stack (up to N
        frames, callee-first) for every emitted event — expensive, so pair
        it with a narrow prefix. Returns the agent's "OK streaming ..." line.
        """
        def as_list(v) -> List[str]:
            if v is None:
                return []
            return [v] if isinstance(v, str) else list(v)

        tokens = as_list(prefix) + [f"-{e}" for e in as_list(exclude)]
        for t in tokens:
            if "," in t or " " in t:
                raise ValueError(f"invalid package prefix: {t!r}")

        cmd = f"ALLOC_STREAM {max(1, int(sample))}"
        if tokens:
            cmd += f" {','.join(tokens)}"
        elif stacks:
            cmd += " -"   # placeholder filter so depth lands in slot 3
        if stacks:
            cmd += f" {int(stacks)}"
        resp = self.send_command(cmd)
        if not resp.startswith("OK"):
            raise RuntimeError(resp)
        return resp

    def alloc_events(self, tick: float = 0.5):
        """Yield AllocEvent items from an active stream.

        Yields None on idle ticks (no event within `tick` seconds) so callers
        can check deadlines / stop conditions. Returns when the agent sends
        END (i.e. after alloc_stream_stop() from another path, or an agent-
        side shutdown). Breaking out of the generator is fine — follow up
        with alloc_stream_stop() to drain the stream to its END marker.
        """
        prev_timeout = self._sock.gettimeout()
        self._sock.settimeout(tick)
        try:
            while True:
                try:
                    line = self._recv_line()
                except socket.timeout:
                    yield None
                    continue
                if line.startswith("END"):
                    return
                if line.startswith("ERR"):
                    raise RuntimeError(line)
                if self._maybe_mem_line(line):
                    continue
                ev = self._parse_alloc_line(line)
                if ev is not None:
                    yield ev
        finally:
            self._sock.settimeout(prev_timeout)

    def alloc_stream_stop(self) -> Tuple[List[AllocEvent], str]:
        """Stop an active allocation stream.

        Sends ALLOC_STOP and consumes the remaining buffered event lines up
        to the END marker. Returns (tail_events, end_line) where end_line is
        "END <sent> dropped=<n> seen=<n>".
        """
        if self._sock is None:
            raise RuntimeError("Not connected")
        self._sock.settimeout(10.0)
        self._sock.sendall(b"ALLOC_STOP\n")
        tail: List[AllocEvent] = []
        while True:
            line = self._recv_line()
            if line.startswith("END") or line.startswith("ERR"):
                return tail, line
            if self._maybe_mem_line(line):
                continue
            ev = self._parse_alloc_line(line)
            if ev is not None:
                tail.append(ev)

    # -- cleanup --

    def close(self) -> None:
        if self._sock:
            try:
                self.send_command("QUIT")
            except Exception:
                pass
            try:
                self._sock.close()
            except Exception:
                pass
            self._sock = None

    def cleanup_forward(self) -> None:
        adb("forward", "--remove", f"tcp:{self.port}", check=False)


# ──────────────────────────────────────────────────────────────
# Snapshots
# ──────────────────────────────────────────────────────────────
SNAPSHOT_SCHEMA_VERSION = 1


def _snapshot_dir(package: str) -> Path:
    """Per-package snapshot directory. Override base with HEAPSTREAM_HOME."""
    base = Path(os.environ.get(
        "HEAPSTREAM_HOME",
        Path.home() / ".cache" / "heapstream",
    ))
    return base / "snapshots" / package


def _snapshot_path(package: str, name: str) -> Path:
    return _snapshot_dir(package) / f"{name}.json"


def take_snapshot(
    conn: "AgentConnection",
    prefix: Optional[str] = None,
    progress_cb: Optional[Callable[[int, int, str], None]] = None,
) -> Dict[str, Tuple[int, int]]:
    """Walk every loaded class (optionally filtered by `prefix`) and record
    (count, total_bytes) per FQCN.

    Tags are not stable across attaches, so snapshots store class-level
    aggregates only. That's enough for "what grew between A and B" diffs.

    `progress_cb(done, total, fqcn)` is called after each class.
    """
    classes = conn.list_classes(prefix=prefix)
    out: Dict[str, Tuple[int, int]] = {}
    for i, fqcn in enumerate(classes):
        try:
            # limit=1 keeps the wire payload tiny; we only need totals from END
            _, total_count, total_bytes = conn.instances(fqcn, limit=1)
        except RuntimeError:
            # Some classes (arrays, primitives, agent-internals) may error.
            # Skip rather than abort the whole snapshot.
            continue
        if total_count > 0:
            out[fqcn] = (total_count, total_bytes)
        if progress_cb is not None:
            progress_cb(i + 1, len(classes), fqcn)
    return out


def save_snapshot(
    package: str,
    name: str,
    data: Dict[str, Tuple[int, int]],
    prefix: Optional[str] = None,
) -> Path:
    """Persist a snapshot to disk. Returns the file path."""
    path = _snapshot_path(package, name)
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "version": SNAPSHOT_SCHEMA_VERSION,
        "package": package,
        "captured_at": datetime.now(timezone.utc)
            .replace(microsecond=0).isoformat().replace("+00:00", "Z"),
        "prefix": prefix,
        "classes": {k: list(v) for k, v in sorted(data.items())},
    }
    path.write_text(json.dumps(payload, indent=2))
    return path


def load_snapshot(package: str, name: str) -> Dict:
    """Load a snapshot file. Returns the full payload dict."""
    path = _snapshot_path(package, name)
    if not path.exists():
        raise FileNotFoundError(f"No snapshot '{name}' for {package} at {path}")
    payload = json.loads(path.read_text())
    if payload.get("version") != SNAPSHOT_SCHEMA_VERSION:
        raise RuntimeError(
            f"Snapshot {path} has version {payload.get('version')}, "
            f"expected {SNAPSHOT_SCHEMA_VERSION}"
        )
    return payload


@dataclass
class DiffRow:
    fqcn: str
    before_count: int
    after_count: int
    before_bytes: int
    after_bytes: int

    @property
    def delta_count(self) -> int:
        return self.after_count - self.before_count

    @property
    def delta_bytes(self) -> int:
        return self.after_bytes - self.before_bytes


def diff_snapshots(
    before: Dict[str, Tuple[int, int]],
    after: Dict[str, Tuple[int, int]],
) -> List[DiffRow]:
    """Return one DiffRow per FQCN whose (count, bytes) changed."""
    keys = set(before) | set(after)
    rows: List[DiffRow] = []
    for k in keys:
        b_count, b_bytes = before.get(k, (0, 0))
        a_count, a_bytes = after.get(k, (0, 0))
        if (b_count, b_bytes) != (a_count, a_bytes):
            rows.append(DiffRow(
                fqcn=k,
                before_count=b_count, after_count=a_count,
                before_bytes=b_bytes, after_bytes=a_bytes,
            ))
    return rows


# ──────────────────────────────────────────────────────────────
# Display helpers
# ──────────────────────────────────────────────────────────────

def fmt_bytes(n: int) -> str:
    if abs(n) < 1024:
        return f"{n} B"
    for unit in ["KiB", "MiB", "GiB"]:
        n /= 1024
        if abs(n) < 1024:
            return f"{n:.1f} {unit}"
    return f"{n:.1f} TiB"


def print_field_table(fields: List[FieldInfo]) -> None:
    """Pretty-print a list of fields."""
    if not fields:
        print(f"  {C.DIM}(no fields){C.RESET}")
        return

    name_w = max(len(f.name) for f in fields)
    type_w = max(len(f.type) for f in fields)

    for f in fields:
        tag_hint = ""
        if f.ref_tag is not None:
            tag_hint = f" {C.DIM}[tag={f.ref_tag}]{C.RESET}"
        val_display = f.value
        if val_display == "null":
            val_display = f"{C.DIM}null{C.RESET}"
        elif val_display.startswith("tag="):
            # Show just the string preview if present, else the tag
            if '"' in val_display:
                val_display = f"{C.GREEN}{val_display}{C.RESET}"
            else:
                val_display = f"{C.BLUE}{val_display}{C.RESET}"
        print(f"  {f.name:<{name_w}}  {C.DIM}{f.type:<{type_w}}{C.RESET}  {val_display}{tag_hint}")


# ──────────────────────────────────────────────────────────────
# CLI commands
# ──────────────────────────────────────────────────────────────

def _connect_or_die(args) -> AgentConnection:
    """Attach + connect, returning a live AgentConnection."""
    conn = AgentConnection(args.package, port=args.port)
    conn.attach()
    try:
        conn.connect()
    except RuntimeError as e:
        print(f"{C.RED}{e}{C.RESET}")
        conn.cleanup_forward()
        sys.exit(1)
    if not conn.ping():
        print(f"{C.RED}Agent did not respond to PING{C.RESET}")
        conn.close()
        conn.cleanup_forward()
        sys.exit(1)
    return conn


def cmd_build(args: argparse.Namespace) -> None:
    abi = getattr(args, "abi", None)
    build_agent(abi)


def cmd_attach(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)

    print(f"{C.GREEN}Connected to agent in {args.package}{C.RESET}")
    caps = conn.capabilities()
    print(f"{C.DIM}{caps}{C.RESET}")
    print(f"{C.CYAN}Commands: PING, CAPS, LIST_CLASSES [prefix], "
          f"INSTANCES <fqcn> [limit], FIELDS <tag>, STRING <tag>, "
          f"METHODS <tag>, INVOKE <tag> <method>, QUIT{C.RESET}")

    try:
        while True:
            try:
                cmd = input(f"{C.BOLD}> {C.RESET}").strip()
            except (EOFError, KeyboardInterrupt):
                print()
                break
            if not cmd:
                continue
            upper = cmd.upper().split()[0]
            if upper == "QUIT":
                conn.close()
                break

            try:
                if upper in ("LIST_CLASSES", "INSTANCES", "FIELDS", "METHODS"):
                    lines, end = conn.send_command_multiline(cmd)
                    for line in lines:
                        print(line)
                    print(f"{C.DIM}{end}{C.RESET}")
                else:
                    resp = conn.send_command(cmd)
                    print(resp)
            except RuntimeError as e:
                print(f"{C.RED}{e}{C.RESET}")
                break
    finally:
        conn.close()
        conn.cleanup_forward()
        print(f"{C.DIM}Disconnected.{C.RESET}")


def cmd_ping(args: argparse.Namespace) -> None:
    conn = AgentConnection(args.package, port=args.port)
    conn.attach()
    try:
        conn.connect()
    except RuntimeError as e:
        print(f"{C.RED}{e}{C.RESET}")
        conn.cleanup_forward()
        sys.exit(1)

    if conn.ping():
        print(f"{C.GREEN}PONG — agent is alive in {args.package}{C.RESET}")
        caps = conn.capabilities()
        print(f"{C.DIM}{caps}{C.RESET}")
    else:
        print(f"{C.RED}Agent did not respond{C.RESET}")

    conn.close()
    conn.cleanup_forward()


def cmd_classes(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        classes = conn.list_classes(args.prefix)
        classes.sort()
        for name in classes:
            print(name)
        print(f"\n{C.DIM}{len(classes)} classes{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_instances(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        instances, total_count, total_bytes = conn.instances(args.fqcn, args.limit)
        if not instances:
            print(f"{C.YELLOW}No instances of {args.fqcn}{C.RESET}")
            return

        print(f"{C.BOLD}{'Tag':>12}  {'Size':>10}{C.RESET}")
        print(f"{'─' * 12}  {'─' * 10}")
        for inst in instances:
            print(f"{inst.tag:>12}  {fmt_bytes(inst.size):>10}")

        shown = len(instances)
        summary = f"{shown} of {total_count} instances, {fmt_bytes(total_bytes)} total"
        if shown < total_count:
            summary += f" (showing first {shown}, use --limit to see more)"
        print(f"\n{C.DIM}{summary}{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_fields(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        fields = conn.fields(args.tag)
        print_field_table(fields)
        print(f"\n{C.DIM}{len(fields)} fields{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_string(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        value = conn.string(args.tag)
        print(value)
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_methods(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        methods = conn.methods(args.tag)
        if not methods:
            print(f"  {C.DIM}(no methods){C.RESET}")
            return
        for m in methods:
            if m.modifiers & 0x0001:
                mod = "public "
            elif m.modifiers & 0x0004:
                mod = "protected "
            elif m.modifiers & 0x0002:
                mod = "private "
            else:
                mod = ""
            print(f"  {mod}{m.name}{m.signature}  {C.DIM}from {m.declaring_class}{C.RESET}")
        print(f"\n{C.DIM}{len(methods)} methods{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_invoke(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        result = conn.invoke(args.tag, args.method)
        print(result)
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_class_of(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        print(conn.class_of(args.tag))
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_statics(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        fields = conn.statics(args.tag)
        print_field_table(fields)
        print(f"\n{C.DIM}{len(fields)} static field"
              f"{'s' if len(fields) != 1 else ''}{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_retainers(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        rows, total = conn.retainers(args.tag, args.limit)
        if not rows:
            print(f"{C.YELLOW}No retainers found for tag {args.tag} "
                  f"(object may be unreachable / GC'd){C.RESET}")
            return

        # Resolve referrer class names — one extra round-trip per row, but
        # makes the output readable without a follow-up.
        kind_w = max(len(r.kind) for r in rows)
        for r in rows:
            if r.is_root:
                tag_disp = f"{C.DIM}—{C.RESET}"
                cls = f"{C.DIM}(GC root){C.RESET}"
            else:
                tag_disp = f"tag={r.referrer_tag}"
                try:
                    cls = conn.class_of(r.referrer_tag)
                except RuntimeError:
                    cls = f"{C.DIM}(unknown){C.RESET}"
            kind_color = C.CYAN if r.is_root else C.BLUE
            print(f"  {kind_color}{r.kind:<{kind_w}}{C.RESET}  "
                  f"{tag_disp:<14}  {cls}")

        shown = len(rows)
        summary = f"{shown} retainer{'s' if shown != 1 else ''}"
        if shown < total:
            summary += f" of {total} (use --limit to see more)"
        print(f"\n{C.DIM}{summary}{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


# ──────────────────────────────────────────────────────────────
# Realtime allocation stream CLI
# ──────────────────────────────────────────────────────────────

# fqcn -> (smoothed_rate_per_sec, growth_vs_trailing_avg_or_None, is_hot)
AllocRates = Dict[str, Tuple[float, Optional[float], bool]]


def _sort_alloc_rows(agg: Dict[str, List[int]], top: int, sort: str,
                     rates: Optional[AllocRates]) -> List[Tuple[str, List[int]]]:
    """Order the per-class aggregates for display.

    `sort`: bytes | count | rate | growth. rate/growth need `rates` (the
    live view); without it they degrade to count order.
    """
    if rates is None and sort in ("rate", "growth"):
        sort = "count"

    def sort_key(kv):
        fqcn, (count, nbytes) = kv
        if sort == "count":
            return (count, nbytes)
        if sort == "rate":
            r = rates.get(fqcn)
            return (r[0] if r else 0.0, nbytes)
        if sort == "growth":
            r = rates.get(fqcn)
            if not r:
                return (0.0, 0.0, nbytes)
            rate, growth, hot = r
            # hot-new classes (growth None) rank above any finite ratio
            return (float("inf") if hot and growth is None else (growth or 0.0),
                    rate, nbytes)
        return (nbytes, count)

    return sorted(agg.items(), key=sort_key, reverse=True)[:top]


def _mem_status(mem: Optional[Tuple[int, int, int]],
                baseline_kb: Optional[int]) -> Optional[Tuple[str, float]]:
    """Format an agent MEM report as ('anon+swap X / Y (Z%)  Δ+N', fraction).

    `mem` is (rss_anon_kb, vm_swap_kb, mem_total_kb); `baseline_kb` is the
    anon+swap value at stream start, for the delta.
    """
    if mem is None:
        return None
    anon, swap, total = mem
    used_kb = anon + swap
    frac = used_kb / total if total else 0.0
    text = (f"anon+swap {fmt_bytes(used_kb * 1024)} / "
            f"{fmt_bytes(total * 1024)} ({frac * 100:.1f}%)")
    if baseline_kb is not None:
        delta = (used_kb - baseline_kb) * 1024
        text += f"  Δ{'+' if delta >= 0 else ''}{fmt_bytes(delta)}"
    return text, frac


def _alloc_table_lines(agg: Dict[str, List[int]], top: int,
                       sort: str = "bytes",
                       rates: Optional[AllocRates] = None) -> List[str]:
    """Render the per-class aggregate table as a list of lines.

    `rates` adds Δ/s + trend columns: ▲ marks a class whose rate spiked to
    ≥2× its own trailing average (or a brand-new class allocating fast).
    Rates are exponentially smoothed, so the ordering stays stable between
    refreshes instead of reshuffling on every burst.
    """
    rows = _sort_alloc_rows(agg, top, sort, rates)
    if not rows:
        return [f"  {C.DIM}(no allocations seen yet){C.RESET}"]

    lines: List[str] = []
    fqcn_w = min(64, max(len(k) for k, _ in rows))
    header = f"{'Class':<{fqcn_w}}  {'Count':>10}  {'Bytes':>12}"
    if rates is not None:
        header += f"  {'Δ/s':>8}  trend"
    lines.append(f"{C.BOLD}{header}{C.RESET}")
    lines.append("─" * fqcn_w + "  " + "─" * 10 + "  " + "─" * 12
                 + ("  " + "─" * 8 + "  " + "─" * 8 if rates is not None else ""))

    for fqcn, (count, nbytes) in rows:
        name = fqcn if len(fqcn) <= fqcn_w else "…" + fqcn[-(fqcn_w - 1):]
        line = f"{name:<{fqcn_w}}  {count:>10}  {fmt_bytes(nbytes):>12}"
        if rates is not None:
            rate, growth, hot = rates.get(fqcn, (0.0, None, False))
            rate_s = f"{rate:.0f}" if rate >= 0.5 else ""
            if hot and growth is None:
                trend = f"{C.RED}▲ new{C.RESET}"
                line = f"{C.RED}{name}{C.RESET}" + line[len(name):]
            elif hot:
                trend = f"{C.RED}▲ ×{growth:.1f}{C.RESET}"
                line = f"{C.RED}{name}{C.RESET}" + line[len(name):]
            elif growth is not None and growth >= 1.2:
                trend = f"{C.YELLOW}↑ ×{growth:.1f}{C.RESET}"
            elif growth is not None and growth <= 0.8 and rate >= 0.5:
                trend = f"{C.DIM}↓{C.RESET}"
            else:
                trend = ""
            line += f"  {rate_s:>8}  {trend}"
        lines.append(line)
    return lines


def _print_alloc_table(agg: Dict[str, List[int]], top: int,
                       sort: str = "bytes",
                       rates: Optional[AllocRates] = None) -> None:
    for line in _alloc_table_lines(agg, top, sort=sort, rates=rates):
        print(line)


# (fqcn, stack_frames) -> [count, bytes]
AllocSites = Dict[Tuple[str, Tuple[str, ...]], List[int]]


def _print_alloc_sites(sites: AllocSites, top: int,
                       max_frames: int = 10) -> None:
    """Unique allocation call stacks, heaviest (by bytes) first."""
    rows = sorted(sites.items(), key=lambda kv: kv[1][1], reverse=True)[:top]
    for i, ((fqcn, stack), (count, nbytes)) in enumerate(rows, 1):
        print(f"\n  {C.BOLD}#{i}  {count}× {fqcn}"
              f"  {C.RESET}{C.YELLOW}{fmt_bytes(nbytes)}{C.RESET}")
        for frame in stack[:max_frames]:
            print(f"      {C.DIM}at{C.RESET} {frame}")
        if len(stack) > max_frames:
            print(f"      {C.DIM}… +{len(stack) - max_frames} frames{C.RESET}")


def cmd_allocs(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    agg: Dict[str, List[int]] = {}   # fqcn -> [count, bytes]
    total_events = 0
    total_bytes = 0
    start = time.monotonic()
    deadline = start + args.duration if args.duration else None
    end_line = ""
    jsonl = args.format == "jsonl"
    live = args.summary and not jsonl
    is_tty = sys.stdout.isatty()
    last_draw = start
    # Live view defaults to rate so what's allocating *now* floats to the
    # top; the final cumulative table defaults to bytes.
    live_sort = args.sort or "rate"
    final_sort = args.sort or "bytes"
    live_first_frame = True
    window: Dict[str, int] = {}     # per-interval count, reset each redraw
    ema: Dict[str, float] = {}      # trailing per-class rate (events/sec)
    growth_now: Dict[str, float] = {}          # this interval's growth ratio
    hot_hold: Dict[str, Tuple[Optional[float], int]] = {}  # (growth, intervals left)
    HOT_MIN_EVENTS = 10             # ignore tiny blips when flagging ▲
    HOT_STICKY = 4                  # keep ▲ visible this many refreshes
    WARMUP_SNAPS = 2                # no "▲ new" until baselines have formed
    snaps = 0
    # The Textual UI records events from a pump thread while the UI thread
    # reads aggregates; this lock covers agg/window/totals.
    state_lock = threading.Lock()
    mem_baseline: List[Optional[int]] = [None]   # anon+swap kB at stream start
    # Set when the agent connection dies mid-stream (app crashed / was
    # killed / quit) — triggers the post-mortem summary instead of the
    # normal END accounting.
    stream_died: List[Optional[str]] = [None]

    def current_mem() -> Optional[Tuple[str, float]]:
        mem = conn.last_mem
        if mem is not None and mem_baseline[0] is None:
            mem_baseline[0] = mem[0] + mem[1]
        return _mem_status(mem, mem_baseline[0])

    def mem_bar(width: int = 24) -> str:
        m = current_mem()
        if m is None:
            return ""
        text, frac = m
        filled = max(0, min(width, int(round(frac * width))))
        return f"{text}  [{'█' * filled}{'░' * (width - filled)}]"

    site_agg: AllocSites = {}       # unique allocation stacks (--stacks)

    def record(ev: AllocEvent) -> None:
        nonlocal total_events, total_bytes
        with state_lock:
            total_events += 1
            total_bytes += ev.size
            entry = agg.setdefault(ev.fqcn, [0, 0])
            entry[0] += 1
            entry[1] += ev.size
            window[ev.fqcn] = window.get(ev.fqcn, 0) + 1
            if ev.stack:
                site = site_agg.setdefault((ev.fqcn, tuple(ev.stack)), [0, 0])
                site[0] += 1
                site[1] += ev.size

    def totals_snapshot() -> Tuple[Dict[str, List[int]], int, int]:
        with state_lock:
            return {k: v[:] for k, v in agg.items()}, total_events, total_bytes

    def snapshot_rates(dt: float) -> AllocRates:
        """Fold the current interval into the smoothed per-class rates and
        growth flags, then reset the window.

        The displayed rate is the EMA (not the raw interval count), and a ▲
        flag sticks around for HOT_STICKY refreshes — both keep the live
        table stable and readable instead of reshuffling every tick.
        """
        nonlocal snaps
        snaps += 1
        with state_lock:
            window_copy = dict(window)
            window.clear()
        growth_now.clear()
        for fqcn, wcount in window_copy.items():
            rate = wcount / dt
            prev = ema.get(fqcn)
            if prev is None:
                # First sighting: no baseline yet — hot if it burst in fast.
                # Suppressed during warmup, when *everything* is new.
                if wcount >= HOT_MIN_EVENTS and snaps > WARMUP_SNAPS:
                    hot_hold[fqcn] = (None, HOT_STICKY)
                ema[fqcn] = rate
            else:
                growth = rate / max(prev, 0.5)
                growth_now[fqcn] = growth
                if wcount >= HOT_MIN_EVENTS and growth >= 2.0:
                    hot_hold[fqcn] = (growth, HOT_STICKY)
                ema[fqcn] = 0.6 * prev + 0.4 * rate
        # Classes silent this interval decay toward zero so a later burst
        # registers as growth again.
        for fqcn in ema:
            if fqcn not in window_copy:
                ema[fqcn] *= 0.6

        rates: AllocRates = {}
        for fqcn, smoothed in ema.items():
            held = hot_hold.get(fqcn)
            if held is not None:
                rates[fqcn] = (smoothed, held[0], True)
            else:
                rates[fqcn] = (smoothed, growth_now.get(fqcn), False)
        for fqcn in list(hot_hold):
            g, left = hot_hold[fqcn]
            if left <= 1:
                del hot_hold[fqcn]
            else:
                hot_hold[fqcn] = (g, left - 1)
        return rates

    def emit(ev: AllocEvent) -> None:
        if jsonl:
            obj = {"size": ev.size, "class": ev.fqcn, "thread": ev.thread}
            if ev.stack:
                obj["stack"] = ev.stack
            print(json.dumps(obj), flush=True)
        elif not live:
            thr = f"  {C.DIM}[{ev.thread}]{C.RESET}" if ev.thread else ""
            print(f"  {fmt_bytes(ev.size):>10}  {ev.fqcn}{thr}")

    try:
        try:
            ok = conn.alloc_stream_start(prefix=args.prefix, sample=args.sample,
                                         exclude=args.exclude,
                                         stacks=args.stacks)
        except RuntimeError as e:
            print(f"{C.RED}{e}{C.RESET}")
            if "unknown command" in str(e):
                print(f"{C.DIM}Hint: the attached agent predates ALLOC_STREAM. "
                      f"Force-stop the app and re-attach to load the new "
                      f"libheapstream.so.{C.RESET}")
            return

        if not jsonl:
            scope = ""
            if args.prefix:
                scope += f" prefix={','.join(args.prefix)}"
            if args.exclude:
                scope += f" exclude={','.join(args.exclude)}"
            rate = f" sample=1/{args.sample}" if args.sample > 1 else ""
            until = f" for {args.duration:g}s" if args.duration else " (Ctrl-C to stop)"
            print(f"{C.CYAN}Streaming allocations{scope}{rate}{until}...{C.RESET}")
            print(f"{C.DIM}{ok}{C.RESET}")

        def run_plain() -> None:
            nonlocal last_draw, live_first_frame
            last_note = start          # raw-mode mem ticker timer
            last_mem_emitted = None    # jsonl mem-change detector
            try:
                for ev in conn.alloc_events(tick=0.3):
                    if ev is not None:
                        record(ev)
                        emit(ev)
                    now = time.monotonic()
                    if jsonl and conn.last_mem is not None \
                            and conn.last_mem != last_mem_emitted:
                        last_mem_emitted = conn.last_mem
                        current_mem()   # capture the stream-start baseline
                        anon, swap, total = conn.last_mem
                        print(json.dumps({"mem": {
                            "rss_anon_kb": anon, "swap_kb": swap,
                            "mem_total_kb": total,
                        }}), flush=True)
                    if not live and not jsonl \
                            and now - last_note >= max(args.interval, 2.0):
                        bar = mem_bar()
                        if bar:
                            last_note = now
                            print(f"{C.DIM}— {bar} —{C.RESET}")
                    if live and now - last_draw >= args.interval:
                        dt = max(now - last_draw, 1e-6)
                        last_draw = now
                        rates = snapshot_rates(dt)
                        agg_copy, tot_e, tot_b = totals_snapshot()
                        elapsed = now - start
                        frame = [
                            f"{C.BOLD}allocations — {tot_e} events, "
                            f"{fmt_bytes(tot_b)}, "
                            f"{tot_e / elapsed if elapsed > 0 else 0:.0f} ev/s"
                            f"{C.RESET}  {C.DIM}sort={live_sort}  "
                            f"▲ = ≥2× own trailing rate{C.RESET}",
                            mem_bar(),
                            "",
                        ] + _alloc_table_lines(agg_copy, args.top,
                                               sort=live_sort, rates=rates)
                        if is_tty:
                            # Repaint in place: home the cursor, rewrite each
                            # line erasing its tail, clear anything below. One
                            # buffered write, no full-screen clear — no flicker.
                            if live_first_frame:
                                live_first_frame = False
                                sys.stdout.write("\033[2J\033[?25l")
                            sys.stdout.write(
                                "\033[H"
                                + "".join(line + "\033[K\n" for line in frame)
                                + "\033[J")
                            sys.stdout.flush()
                        else:
                            print("\n".join(frame) + "\n")
                    if deadline is not None and now >= deadline:
                        break
            except KeyboardInterrupt:
                pass
            except (RuntimeError, OSError) as e:
                stream_died[0] = str(e) or type(e).__name__

        def run_tui() -> bool:
            """Textual-based live view (used for --summary when the optional
            `textual` package is installed and stdout is a terminal). Returns
            False when Textual isn't available so the caller can fall back to
            the plain ANSI renderer. Set HEAPSTREAM_PLAIN=1 to skip it."""
            try:
                from rich.text import Text
                from textual.app import App
                from textual.binding import Binding
                from textual.widgets import DataTable, Footer, Static
            except ImportError:
                return False

            sort_modes = ["rate", "growth", "bytes", "count"]
            stop_pump = threading.Event()

            class AllocTui(App):
                TITLE = f"heapstream allocs — {args.package}"
                BINDINGS = [
                    Binding("q", "quit", "Quit"),
                    Binding("s", "cycle_sort", "Cycle sort"),
                ]
                CSS = """
                #totals { height: 1; padding: 0 1; }
                #mem { height: 1; padding: 0 1; }
                DataTable { height: 1fr; }
                """

                def __init__(self) -> None:
                    super().__init__()
                    self.sort_mode = (live_sort if live_sort in sort_modes
                                      else "rate")
                    self._last_tick = time.monotonic()

                def compose(self):
                    yield Static(id="totals")
                    yield Static(id="mem")
                    yield DataTable(id="tbl")
                    yield Footer()

                def on_mount(self) -> None:
                    tbl = self.query_one(DataTable)
                    tbl.cursor_type = "none"
                    tbl.add_columns("Class", "Count", "Bytes", "Δ/s", "trend")
                    self.set_interval(args.interval, self.refresh_view)
                    if deadline is not None:
                        self.set_timer(max(0.0, deadline - time.monotonic()),
                                       lambda: self.exit())
                    self.refresh_view()

                def action_cycle_sort(self) -> None:
                    i = sort_modes.index(self.sort_mode)
                    self.sort_mode = sort_modes[(i + 1) % len(sort_modes)]

                def refresh_view(self) -> None:
                    now = time.monotonic()
                    dt = max(now - self._last_tick, 1e-6)
                    self._last_tick = now
                    rates = snapshot_rates(dt)
                    agg_copy, tot_e, tot_b = totals_snapshot()
                    elapsed = max(now - start, 1e-6)

                    self.query_one("#totals", Static).update(Text.assemble(
                        ("allocations", "bold"),
                        f" — {tot_e} events, {fmt_bytes(tot_b)}, "
                        f"{tot_e / elapsed:.0f} ev/s   ",
                        (f"sort={self.sort_mode}   ▲ = ≥2× own trailing rate",
                         "dim"),
                    ))
                    m = current_mem()
                    if m is not None:
                        text, frac = m
                        width = 30
                        filled = max(0, min(width, int(round(frac * width))))
                        style = ("red" if frac >= 0.5
                                 else "yellow" if frac >= 0.25 else "green")
                        self.query_one("#mem", Static).update(Text.assemble(
                            (text, "bold"), "  ",
                            ("█" * filled, style),
                            ("░" * (width - filled), "dim"),
                        ))

                    tbl = self.query_one(DataTable)
                    # clear() resets the scroll position; capture it and
                    # restore after repopulating (after the next layout pass,
                    # so the new virtual size is in place) — the user's
                    # scroll position survives content refreshes.
                    saved_offset = tbl.scroll_offset
                    tbl.clear()
                    rows = _sort_alloc_rows(agg_copy, args.top,
                                            self.sort_mode, rates)
                    for fqcn, (count, nbytes) in rows:
                        rate, growth, hot = rates.get(fqcn, (0.0, None, False))
                        if hot and growth is None:
                            trend = Text("▲ new", style="red")
                        elif hot:
                            trend = Text(f"▲ ×{growth:.1f}", style="red")
                        elif growth is not None and growth >= 1.2:
                            trend = Text(f"↑ ×{growth:.1f}", style="yellow")
                        elif growth is not None and growth <= 0.8 and rate >= 0.5:
                            trend = Text("↓", style="dim")
                        else:
                            trend = Text("")
                        tbl.add_row(
                            Text(fqcn, style="red" if hot else ""),
                            str(count),
                            fmt_bytes(nbytes),
                            f"{rate:.0f}" if rate >= 0.5 else "",
                            trend,
                        )
                    if saved_offset.y or saved_offset.x:
                        self.call_after_refresh(
                            tbl.scroll_to, saved_offset.x, saved_offset.y,
                            animate=False, force=True)

            app = AllocTui()

            def pump() -> None:
                try:
                    for ev in conn.alloc_events(tick=0.3):
                        if ev is not None:
                            record(ev)
                        if stop_pump.is_set():
                            break
                except (RuntimeError, OSError) as e:
                    stream_died[0] = str(e) or type(e).__name__
                # Stream ended on its own — close the UI from this thread.
                if not stop_pump.is_set():
                    try:
                        app.call_from_thread(app.exit)
                    except Exception:
                        pass

            worker = threading.Thread(target=pump, daemon=True)
            worker.start()
            try:
                app.run()
            except KeyboardInterrupt:
                pass
            finally:
                stop_pump.set()
                worker.join(timeout=5.0)
            return True

        used_tui = False
        if live and is_tty and not os.environ.get("HEAPSTREAM_PLAIN"):
            used_tui = run_tui()
        if not used_tui:
            run_plain()

        if stream_died[0] is None:
            try:
                tail, end_line = conn.alloc_stream_stop()
                for ev in tail:
                    record(ev)
                    emit(ev)
            except (RuntimeError, OSError) as e:
                # Died between the stream loop ending and the STOP handshake.
                stream_died[0] = str(e) or type(e).__name__
    finally:
        if live and is_tty and not live_first_frame:
            sys.stdout.write("\033[?25h\n")   # restore the cursor
            sys.stdout.flush()
        conn.close()
        conn.cleanup_forward()

    elapsed = time.monotonic() - start
    dropped = 0
    seen = total_events
    m = re.search(r"dropped=(\d+)", end_line)
    if m:
        dropped = int(m.group(1))
    m = re.search(r"seen=(\d+)", end_line)
    if m:
        seen = int(m.group(1))

    if stream_died[0] is not None and not jsonl:
        # Post-mortem: the app crashed, was killed, or quit mid-stream.
        # Everything recorded is scoped to the active --prefix/--exclude
        # filters, so this table answers "what grew the most (and how much
        # memory did it take) before the app died".
        pid_now = get_pid(args.package)
        final_rates = snapshot_rates(max(time.monotonic() - last_draw, 1e-6))
        print(f"\n{C.RED}{C.BOLD}⚠ allocation stream ended unexpectedly"
              f"{C.RESET} {C.DIM}({stream_died[0]}){C.RESET}")
        if pid_now is None:
            print(f"{C.RED}The app process is gone — it crashed or was "
                  f"killed mid-stream.{C.RESET}")
        else:
            print(f"{C.YELLOW}The app process is still running "
                  f"(pid {pid_now}) — the agent connection dropped; the app "
                  f"may have restarted.{C.RESET}")
        last_mem = _mem_status(conn.last_mem, mem_baseline[0])
        if last_mem is not None:
            text, frac = last_mem
            verdict = ""
            if pid_now is None and frac >= 0.5:
                verdict = (f"  {C.RED}← high anonymous footprint; "
                           f"OOM kill is the likely cause{C.RESET}")
            print(f"{C.BOLD}Last memory report: {text}{C.RESET}{verdict}")

        print(f"\n{C.BOLD}Most memory allocated during the stream "
              f"(Δ/s and ▲ = activity at time of death):{C.RESET}")
        _print_alloc_table(agg, args.top, sort="bytes", rates=final_rates)
        if site_agg:
            print(f"\n{C.BOLD}Top allocation sites before death:{C.RESET}")
            _print_alloc_sites(site_agg, min(args.top, 10))
        print(f"\n{C.DIM}{total_events} allocations / {fmt_bytes(total_bytes)}"
              f" recorded in {elapsed:.1f}s before the stream died"
              + (f", sampled 1/{args.sample}" if args.sample > 1 else "")
              + f"{C.RESET}")
        return

    if jsonl:
        summary_obj = {
            "events": total_events, "bytes": total_bytes,
            "dropped": dropped, "seen": seen,
            "elapsed_sec": round(elapsed, 3),
            "classes": {k: {"count": v[0], "bytes": v[1]}
                        for k, v in sorted(agg.items(),
                                           key=lambda kv: kv[1][1],
                                           reverse=True)},
        }
        if conn.last_mem is not None:
            anon, swap, total = conn.last_mem
            summary_obj["mem"] = {
                "rss_anon_kb": anon, "swap_kb": swap, "mem_total_kb": total,
                "baseline_anon_swap_kb": mem_baseline[0],
            }
        if stream_died[0] is not None:
            summary_obj["stream_died"] = stream_died[0]
            summary_obj["process_alive"] = get_pid(args.package) is not None
        if site_agg:
            summary_obj["sites"] = [
                {"class": fqcn, "count": v[0], "bytes": v[1],
                 "stack": list(stack)}
                for (fqcn, stack), v in sorted(site_agg.items(),
                                               key=lambda kv: kv[1][1],
                                               reverse=True)[:args.top]
            ]
        print(json.dumps({"summary": summary_obj}))
        return

    print()
    _print_alloc_table(agg, args.top, sort=final_sort)
    if site_agg:
        print(f"\n{C.BOLD}Top allocation sites:{C.RESET}")
        _print_alloc_sites(site_agg, min(args.top, 10))
    hidden = len(agg) - min(len(agg), args.top)
    summary = (f"{total_events} allocations / {fmt_bytes(total_bytes)} "
               f"in {elapsed:.1f}s ({total_events / elapsed if elapsed > 0 else 0:.0f} ev/s)")
    if args.sample > 1:
        summary += f", sampled 1/{args.sample} of {seen} seen"
    if dropped:
        summary += f", {C.YELLOW}{dropped} dropped{C.RESET} (agent buffer full)"
    if hidden:
        summary += f"; {hidden} more classes (use --top)"
    print(f"\n{C.DIM}{summary}{C.RESET}")
    final_mem = current_mem()
    if final_mem is not None:
        print(f"{C.DIM}{final_mem[0]}{C.RESET}")


# ──────────────────────────────────────────────────────────────
# Hilt component-tree CLI
#
# Reconstruct the live Hilt dependency graph from the heap: which components
# are alive, which modules wire them, which @Provides bindings have been
# resolved vs deferred, and which Activity/Fragment owns each scope.
# Implementation lives in core.lib so other tools can reuse the decoding.
# ──────────────────────────────────────────────────────────────

def cmd_hilt_tree(args: argparse.Namespace) -> None:
    # Lazy import so the CLI still loads when core/ is missing or broken.
    from core.lib import (
        HILT_SCOPES, find_hilt_components, find_scope_owner, walk_hilt_component,
    )
    from collections import Counter

    conn = _connect_or_die(args)
    try:
        components_by_scope = find_hilt_components(conn, prefix=args.prefix)
        any_found = any(components_by_scope.values())
        if not any_found:
            print(f"{C.YELLOW}No Hilt component-impl classes found"
                  f"{' under prefix ' + args.prefix if args.prefix else ''}.{C.RESET}")
            print(f"{C.DIM}Tip: pass --prefix <your.app.package> to bound the class scan.{C.RESET}")
            return

        for scope in HILT_SCOPES:
            for fqcn in components_by_scope[scope]:
                instances, total, _ = conn.instances(fqcn, limit=args.max_instances)
                if total == 0:
                    print(f"\n{C.DIM}[ {scope}: 0 live instances ]  ({fqcn.rsplit('.', 1)[-1]}){C.RESET}")
                    continue

                for idx, inst in enumerate(instances, start=1):
                    suffix = f" #{idx}/{total}" if total > 1 else ""
                    header = f"{scope}{suffix} — tag {inst.tag}"
                    print(f"\n{C.BOLD}{'='*78}{C.RESET}")
                    print(f"{C.BOLD}  {header}{C.RESET}")
                    print(f"{C.BOLD}{'='*78}{C.RESET}")
                    print(f"  {C.DIM}{fqcn}{C.RESET}")

                    # Identify the real-world owner (Activity/Fragment/Service) for
                    # non-singleton scopes — singletons are app-rooted, so skip.
                    if scope != 'SingletonC':
                        owner = find_scope_owner(conn, inst.tag)
                        if owner:
                            owner_tag, owner_cls = owner
                            owner_short = owner_cls.rsplit('.', 1)[-1]
                            print(f"  owner: {C.GREEN}{owner_short}{C.RESET} "
                                  f"{C.DIM}(tag={owner_tag}) [{owner_cls}]{C.RESET}")

                    modules, bindings = walk_hilt_component(conn, inst.tag)

                    if modules:
                        print(f"\n  {C.BOLD}Modules ({len(modules)}):{C.RESET}")
                        name_w = max((len(n) for n, _, _ in modules), default=0)
                        for fname, fqcn_mod, _tag in sorted(modules):
                            short = fqcn_mod.rsplit('.', 1)[-1]
                            pkg = '.'.join(fqcn_mod.split('.')[:-1])
                            print(f"    • {fname:<{name_w}}  {short}"
                                  f"   {C.DIM}[{pkg}]{C.RESET}")

                    if not bindings:
                        continue

                    wrapper_counts: Counter[str] = Counter()
                    resolved = []
                    unresolved = []
                    raw = []
                    for b in bindings:
                        wrap_short = b.wrapper_class.rsplit('.', 1)[-1].rsplit('$', 1)[-1]
                        wrapper_counts[wrap_short] += 1
                        if b.state == 'resolved':
                            resolved.append(b)
                        elif b.state == 'unresolved':
                            unresolved.append(b)
                        else:
                            raw.append(b)

                    print(f"\n  {C.BOLD}Bindings: {len(bindings)} total{C.RESET}")
                    print(f"  Wrapper distribution:")
                    for k, v in wrapper_counts.most_common():
                        print(f"    {v:>4}  {k}")

                    def _print_group(title: str, rows, render):
                        if not rows: return
                        print(f"\n  {title}: {len(rows)}")
                        rows_sorted = sorted(rows, key=lambda b: b.field_name)
                        for b in rows_sorted[:args.top]:
                            print(render(b))
                        if len(rows_sorted) > args.top:
                            print(f"    {C.DIM}… +{len(rows_sorted) - args.top} more{C.RESET}")

                    _print_group(
                        f"{C.GREEN}Resolved{C.RESET} (instance built)",
                        resolved,
                        lambda b: (
                            f"    [{b.wrapper_class.rsplit('.', 1)[-1]:<11}] "
                            f"{b.field_name:<48} → "
                            f"{(b.instance_class or '?').rsplit('.', 1)[-1]}"
                        ),
                    )
                    _print_group(
                        f"{C.YELLOW}Unresolved{C.RESET} (wrapped, get() not called)",
                        unresolved,
                        lambda b: (
                            f"    [{b.wrapper_class.rsplit('.', 1)[-1]:<11}] "
                            f"{b.field_name:<48} "
                            f"{C.DIM}(switch id={b.switch_id if b.switch_id is not None else '?'}){C.RESET}"
                        ),
                    )
                    _print_group(
                        f"{C.CYAN}Raw{C.RESET} (no DoubleCheck/SingleCheck wrap)",
                        raw,
                        lambda b: (
                            f"    [{(b.wrapper_class.rsplit('.', 1)[-1]).rsplit('$', 1)[-1]:<18}] "
                            f"{b.field_name:<48}"
                            + (f" {C.DIM}(switch id={b.switch_id}){C.RESET}" if b.switch_id is not None else "")
                        ),
                    )
    finally:
        conn.close()
        conn.cleanup_forward()


# ──────────────────────────────────────────────────────────────
# Snapshot CLI
# ──────────────────────────────────────────────────────────────

def cmd_snapshot_save(args: argparse.Namespace) -> None:
    conn = _connect_or_die(args)
    try:
        scope = f"prefix={args.prefix}" if args.prefix else "full heap"
        print(f"{C.CYAN}Capturing snapshot '{args.name}' ({scope})...{C.RESET}")

        last_print = [0.0]

        def progress(done: int, total: int, fqcn: str) -> None:
            now = time.monotonic()
            # Throttle redraws to ~10 Hz so we don't drown the terminal.
            if now - last_print[0] < 0.1 and done != total:
                return
            last_print[0] = now
            short = fqcn if len(fqcn) <= 60 else "…" + fqcn[-59:]
            sys.stderr.write(
                f"\r{C.DIM}  [{done}/{total}] {short:<60}{C.RESET}"
            )
            sys.stderr.flush()

        data = take_snapshot(conn, prefix=args.prefix, progress_cb=progress)
        sys.stderr.write("\r" + " " * 80 + "\r")
        sys.stderr.flush()

        path = save_snapshot(args.package, args.name, data, prefix=args.prefix)
        total_objs = sum(c for c, _ in data.values())
        total_bytes = sum(b for _, b in data.values())
        print(f"{C.GREEN}Saved {len(data)} classes / {total_objs} objects / "
              f"{fmt_bytes(total_bytes)} → {path}{C.RESET}")
    finally:
        conn.close()
        conn.cleanup_forward()


def cmd_snapshot_list(args: argparse.Namespace) -> None:
    base = _snapshot_dir(args.package) if args.package else \
        Path(os.environ.get(
            "HEAPSTREAM_HOME",
            Path.home() / ".cache" / "heapstream",
        )) / "snapshots"

    if not base.exists():
        print(f"{C.DIM}No snapshots in {base}{C.RESET}")
        return

    if args.package:
        files = sorted(base.glob("*.json"))
        if not files:
            print(f"{C.DIM}No snapshots for {args.package}{C.RESET}")
            return
        print(f"{C.BOLD}Snapshots for {args.package}:{C.RESET}")
        for f in files:
            try:
                payload = json.loads(f.read_text())
                ts = payload.get("captured_at", "?")
                cls = len(payload.get("classes", {}))
                pfx = payload.get("prefix") or "(full)"
                print(f"  {f.stem:<24}  {ts}  {cls} classes  {pfx}")
            except (OSError, json.JSONDecodeError) as e:
                print(f"  {f.stem:<24}  {C.RED}corrupt: {e}{C.RESET}")
    else:
        # List all packages
        packages = sorted(p.name for p in base.iterdir() if p.is_dir())
        if not packages:
            print(f"{C.DIM}No snapshots in {base}{C.RESET}")
            return
        for pkg in packages:
            count = len(list((base / pkg).glob("*.json")))
            print(f"  {pkg:<40}  {count} snapshot(s)")


def cmd_snapshot_diff(args: argparse.Namespace) -> None:
    before_payload = load_snapshot(args.package, args.before)
    after_payload = load_snapshot(args.package, args.after)

    def to_pairs(payload: Dict) -> Dict[str, Tuple[int, int]]:
        return {k: tuple(v) for k, v in payload["classes"].items()}

    before = to_pairs(before_payload)
    after = to_pairs(after_payload)
    rows = diff_snapshots(before, after)

    if args.filter:
        pat = re.compile(args.filter)
        rows = [r for r in rows if pat.search(r.fqcn)]

    rows = [r for r in rows if abs(r.delta_count) >= args.min_delta]

    if not rows:
        print(f"{C.GREEN}No changes between '{args.before}' and "
              f"'{args.after}'.{C.RESET}")
        return

    if args.by_bytes:
        rows.sort(key=lambda r: abs(r.delta_bytes), reverse=True)
    else:
        # Primary: |delta_count|, tiebreak: |delta_bytes|
        rows.sort(key=lambda r: (abs(r.delta_count), abs(r.delta_bytes)),
                  reverse=True)

    if args.format == "json":
        print(json.dumps([
            {
                "fqcn": r.fqcn,
                "before_count": r.before_count, "after_count": r.after_count,
                "before_bytes": r.before_bytes, "after_bytes": r.after_bytes,
                "delta_count": r.delta_count, "delta_bytes": r.delta_bytes,
            }
            for r in rows[:args.top]
        ], indent=2))
        return

    shown = rows[:args.top]
    fqcn_w = min(60, max(len(r.fqcn) for r in shown))

    def color_delta_int(n: int) -> str:
        if n > 0:
            return f"{C.RED}+{n}{C.RESET}"
        if n < 0:
            return f"{C.GREEN}{n}{C.RESET}"
        return f"{C.DIM}0{C.RESET}"

    def color_delta_bytes(n: int) -> str:
        s = fmt_bytes(n) if n != 0 else "0 B"
        if n > 0:
            return f"{C.RED}+{s}{C.RESET}"
        if n < 0:
            return f"{C.GREEN}{s}{C.RESET}"
        return f"{C.DIM}{s}{C.RESET}"

    print(f"{C.BOLD}{'FQCN':<{fqcn_w}}  {'Δcount':>10}  {'count':>14}  "
          f"{'Δbytes':>14}  {'bytes':>22}{C.RESET}")
    print("─" * fqcn_w + "  " + "─" * 10 + "  " + "─" * 14 + "  "
          + "─" * 14 + "  " + "─" * 22)
    for r in shown:
        fqcn = r.fqcn if len(r.fqcn) <= fqcn_w else "…" + r.fqcn[-(fqcn_w - 1):]
        count_pair = f"{r.before_count}→{r.after_count}"
        bytes_pair = f"{fmt_bytes(r.before_bytes)}→{fmt_bytes(r.after_bytes)}"
        # Pad with raw width since the colored deltas include ANSI codes.
        d_count = color_delta_int(r.delta_count)
        d_bytes = color_delta_bytes(r.delta_bytes)
        d_count_pad = " " * max(0, 10 - len(str(r.delta_count)) - (1 if r.delta_count > 0 else 0))
        d_bytes_pad = " " * max(0, 14 - len(fmt_bytes(r.delta_bytes)) - (1 if r.delta_bytes > 0 else 0))
        print(f"{fqcn:<{fqcn_w}}  {d_count_pad}{d_count}  {count_pair:>14}  "
              f"{d_bytes_pad}{d_bytes}  {bytes_pair:>22}")

    hidden = len(rows) - len(shown)
    summary = (f"{len(rows)} changed classes, showing top {len(shown)}"
               + (f" (use --top {len(rows)} for all)" if hidden else ""))
    print(f"\n{C.DIM}{summary}{C.RESET}")
    print(f"{C.DIM}before: {before_payload['captured_at']}  "
          f"after: {after_payload['captured_at']}{C.RESET}")


# ──────────────────────────────────────────────────────────────
# Main
# ──────────────────────────────────────────────────────────────
def _add_common_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("package", help="Android package name")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT,
                        help=f"Local TCP port for adb forward (default: {DEFAULT_PORT})")


def main():
    parser = argparse.ArgumentParser(
        description="heapstream — JVMTI agent for fast Android heap inspection",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    # build
    p_build = sub.add_parser("build", help="Build the JVMTI agent .so")
    p_build.add_argument("--abi", choices=["arm64-v8a", "armeabi-v7a", "x86_64"],
                         help="Build for a single ABI (default: arm64-v8a + x86_64)")

    # attach
    p_attach = sub.add_parser("attach", help="Attach and open interactive session")
    _add_common_args(p_attach)

    # ping
    p_ping = sub.add_parser("ping", help="Attach, ping agent, detach")
    _add_common_args(p_ping)

    # classes
    p_classes = sub.add_parser("classes", help="List loaded classes")
    _add_common_args(p_classes)
    p_classes.add_argument("--prefix", type=str, default=None,
                           help="Filter classes by FQCN prefix (e.g. com.example.app)")

    # instances
    p_instances = sub.add_parser("instances", help="List instances of a class")
    _add_common_args(p_instances)
    p_instances.add_argument("fqcn", help="Fully qualified class name")
    p_instances.add_argument("--limit", type=int, default=100,
                             help="Max instances to return (default: 100)")

    # fields
    p_fields = sub.add_parser("fields", help="Inspect fields of a tagged object")
    _add_common_args(p_fields)
    p_fields.add_argument("tag", type=int, help="Object tag from instances command")

    # string
    p_string = sub.add_parser("string", help="Resolve a String object's value")
    _add_common_args(p_string)
    p_string.add_argument("tag", type=int, help="String object tag")

    # methods
    p_methods = sub.add_parser("methods", help="List methods on a tagged object")
    _add_common_args(p_methods)
    p_methods.add_argument("tag", type=int, help="Object tag")

    # invoke
    p_invoke = sub.add_parser("invoke", help="Call a no-arg method on a tagged object")
    _add_common_args(p_invoke)
    p_invoke.add_argument("tag", type=int, help="Object tag")
    p_invoke.add_argument("method", help="Method name (no-arg only)")

    # class-of
    p_class_of = sub.add_parser("class-of", help="Print the FQCN of a tagged object")
    _add_common_args(p_class_of)
    p_class_of.add_argument("tag", type=int, help="Object tag")

    # statics
    p_statics = sub.add_parser(
        "statics",
        help="Read static fields of a tagged object's class",
        description=(
            "Read static fields of the class. The tag may refer to either an "
            "instance (statics of its runtime class) or a Class object. Use "
            "for Kotlin `object` singletons whose state lives on the class."
        ),
    )
    _add_common_args(p_statics)
    p_statics.add_argument("tag", type=int, help="Object tag (instance or Class)")

    # retainers
    p_retainers = sub.add_parser(
        "retainers",
        help="Find immediate (one-hop) retainers of a tagged object",
        description=(
            "Walks the reachable heap once and reports every inbound edge to "
            "the target. Output: <kind> <referrer_tag> <referrer_class>. "
            "Use iteratively to climb a leak chain to its GC root."
        ),
    )
    _add_common_args(p_retainers)
    p_retainers.add_argument("tag", type=int, help="Target object tag")
    p_retainers.add_argument(
        "--limit", type=int, default=100,
        help="Max retainers to return (default: 100)",
    )

    # allocs
    p_allocs = sub.add_parser(
        "allocs",
        help="Stream object allocations in realtime",
        description=(
            "Stream every (sampled) object allocation live from the running "
            "app via JVMTI VMObjectAlloc events. Ctrl-C (or --duration) "
            "stops the stream and prints a per-class aggregate. NOTE: while "
            "streaming, ART leaves its fast-path allocators, so expect the "
            "app to slow down — scope with --prefix and/or --sample."
        ),
    )
    _add_common_args(p_allocs)
    p_allocs.add_argument(
        "--prefix", type=str, action="append", default=None,
        help="Only stream classes from this package (FQCN prefix, filtered "
             "agent-side; e.g. 'com.example'). Repeat to allow several "
             "packages.",
    )
    p_allocs.add_argument(
        "--exclude", type=str, action="append", default=None,
        help="Drop classes from this package (FQCN prefix, filtered "
             "agent-side). Repeat for several; combines with --prefix.",
    )
    p_allocs.add_argument(
        "--sample", type=int, default=1,
        help="Record every Nth allocation (default: 1 = all). Use 10-100 "
             "on hot paths to cut overhead.",
    )
    p_allocs.add_argument(
        "--duration", type=float, default=None,
        help="Stop automatically after this many seconds (default: until Ctrl-C)",
    )
    p_allocs.add_argument(
        "--summary", action="store_true",
        help="Live-updating per-class table instead of one line per event. "
             "Uses a full TUI (memory gauge, q/s keys) when the optional "
             "'textual' package is installed; set HEAPSTREAM_PLAIN=1 to "
             "force the plain renderer.",
    )
    p_allocs.add_argument(
        "--interval", type=float, default=1.0,
        help="Refresh interval for --summary, in seconds (default: 1.0)",
    )
    p_allocs.add_argument(
        "--top", type=int, default=25,
        help="Rows in the aggregate table (default: 25)",
    )
    p_allocs.add_argument(
        "--stacks", nargs="?", const=12, type=int, default=0, metavar="DEPTH",
        help="Capture the allocating call stack (up to DEPTH frames, "
             "default 12) for every streamed event and report the top "
             "allocation sites — answers 'where do these objects come "
             "from'. Expensive per event: pair with a narrow --prefix.",
    )
    p_allocs.add_argument(
        "--sort", choices=["rate", "growth", "bytes", "count"], default=None,
        help="Table order. rate: current allocations/sec (default for "
             "--summary). growth: classes accelerating vs their own trailing "
             "rate — spots runaway allocation. bytes (default for the final "
             "table) / count: cumulative totals.",
    )
    p_allocs.add_argument(
        "--format", choices=["text", "jsonl"], default="text",
        help="jsonl: one JSON object per event plus a final summary object",
    )

    # hilt-tree
    p_hilt = sub.add_parser(
        "hilt-tree",
        help="Dump the live Hilt component/module/binding tree",
        description=(
            "Reconstruct the live Hilt dependency graph from the heap: which "
            "*CImpl components are alive, which @Module instances wire them, "
            "which bindings have been resolved vs deferred (DoubleCheck / "
            "SingleCheck / SwitchingProvider), and which Activity/Fragment "
            "owns each non-singleton scope. See core/recipes/hilt-component-tree.md."
        ),
    )
    _add_common_args(p_hilt)
    p_hilt.add_argument(
        "--prefix", type=str, default=None,
        help="Bound the class scan by FQCN prefix (e.g. 'com.example'). "
             "Strongly recommended on large apps.",
    )
    p_hilt.add_argument(
        "--top", type=int, default=20,
        help="Max bindings to list per (component, state) group (default: 20)",
    )
    p_hilt.add_argument(
        "--max-instances", type=int, default=10,
        help="Max live instances to dump per component class (default: 10)",
    )

    # snapshot
    p_snap = sub.add_parser(
        "snapshot",
        help="Capture/list/diff per-class heap snapshots",
        description=(
            "Snapshots record (count, bytes) per FQCN at a moment in time. "
            "Take one before a user flow, one after, then diff to see what grew."
        ),
    )
    snap_sub = p_snap.add_subparsers(dest="snapshot_command", required=True)

    p_snap_save = snap_sub.add_parser("save", help="Capture a heap snapshot")
    _add_common_args(p_snap_save)
    p_snap_save.add_argument("name", help="Snapshot name (e.g. 'before', 'after-login')")
    p_snap_save.add_argument(
        "--prefix", type=str, default=None,
        help="Only snapshot classes whose FQCN starts with this prefix "
             "(faster; e.g. 'com.example'). Default: full heap.",
    )

    p_snap_list = snap_sub.add_parser("list", help="List saved snapshots")
    p_snap_list.add_argument(
        "package", nargs="?", default=None,
        help="Show snapshots for a specific package (omit for all packages)",
    )

    p_snap_diff = snap_sub.add_parser(
        "diff", help="Compare two snapshots; show what grew/shrank/appeared"
    )
    p_snap_diff.add_argument("package", help="Android package name")
    p_snap_diff.add_argument("before", help="Earlier snapshot name")
    p_snap_diff.add_argument("after", help="Later snapshot name")
    p_snap_diff.add_argument(
        "--top", type=int, default=30,
        help="Show top N rows by absolute delta (default: 30)",
    )
    p_snap_diff.add_argument(
        "--by-bytes", action="store_true",
        help="Sort by byte delta instead of count delta",
    )
    p_snap_diff.add_argument(
        "--min-delta", type=int, default=1,
        help="Hide rows where |Δcount| is below this (default: 1)",
    )
    p_snap_diff.add_argument(
        "--filter", type=str, default=None,
        help="Regex; only show FQCNs that match",
    )
    p_snap_diff.add_argument(
        "--format", choices=["table", "json"], default="table",
        help="Output format (default: table)",
    )

    args = parser.parse_args()

    # Subcommands that don't need a device: build, snapshot list, snapshot diff.
    needs_device = True
    if args.command == "build":
        needs_device = False
    if args.command == "snapshot" and args.snapshot_command in ("list", "diff"):
        needs_device = False

    if needs_device:
        if not shutil.which("adb"):
            print(f"{C.RED}Error: adb not found in PATH{C.RESET}")
            sys.exit(1)
        try:
            adb("devices")
        except Exception:
            print(f"{C.RED}Error: no adb device connected{C.RESET}")
            sys.exit(1)

    if args.command == "snapshot":
        {
            "save": cmd_snapshot_save,
            "list": cmd_snapshot_list,
            "diff": cmd_snapshot_diff,
        }[args.snapshot_command](args)
        return

    {
        "build":     cmd_build,
        "attach":    cmd_attach,
        "ping":      cmd_ping,
        "classes":   cmd_classes,
        "instances": cmd_instances,
        "fields":    cmd_fields,
        "string":    cmd_string,
        "methods":   cmd_methods,
        "invoke":    cmd_invoke,
        "class-of":  cmd_class_of,
        "retainers": cmd_retainers,
        "statics":   cmd_statics,
        "allocs":    cmd_allocs,
        "hilt-tree": cmd_hilt_tree,
    }[args.command](args)


if __name__ == "__main__":
    main()
