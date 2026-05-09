#!/usr/bin/env python3
"""
heapstream — JVMTI agent driver for fast, targeted Android heap inspection.

Builds, pushes, and attaches a JVMTI agent to a running Android app process,
then communicates over a socket for heap queries.

Usage:
    # Build the native agent (requires Android NDK)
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

Requirements:
    - adb in PATH with a connected device
    - Android NDK (for build only)
    - Target app must be debuggable OR device must be rooted
    - Android 8.0+ (API 26) for JVMTI support
"""

import argparse
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional, Tuple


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

    # -- lifecycle --

    def _device_agent_path(self) -> str:
        return f"/data/data/{self.package}/code_cache/{AGENT_SO_NAME}"

    def ensure_agent_pushed(self) -> str:
        abi = get_device_abi()
        so_path = find_agent_so(abi)
        if so_path is None:
            print(f"{C.YELLOW}No pre-built agent for {abi}, building...{C.RESET}")
            so_path = build_agent(abi)

        tmp_path = f"{DEVICE_TMP_DIR}/{AGENT_SO_NAME}"
        dest_path = self._device_agent_path()

        print(f"{C.DIM}Pushing {so_path.name} to device...{C.RESET}")
        adb("push", str(so_path), tmp_path)
        adb("shell", "run-as", self.package,
            "cp", tmp_path, dest_path, check=True)
        adb("shell", "run-as", self.package,
            "chmod", "755", dest_path, check=True)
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

        print(f"{C.DIM}Forwarding tcp:{self.port} -> localabstract:{SOCKET_NAME}{C.RESET}")
        adb("forward", f"tcp:{self.port}", f"localabstract:{SOCKET_NAME}")

        # Check if already reachable
        try:
            self.connect(retries=1, delay=0.2)
            if self.ping():
                print(f"{C.GREEN}Agent already attached (pid {pid}){C.RESET}")
                self._sock.close()
                self._sock = None
                return
            self._sock.close()
            self._sock = None
        except (RuntimeError, OSError):
            pass

        device_path = self.ensure_agent_pushed()

        print(f"{C.CYAN}Attaching agent to {self.package} (pid {pid})...{C.RESET}")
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
        buf = b""
        while True:
            chunk = self._sock.recv(1)
            if not chunk:
                raise RuntimeError("Connection closed by agent")
            if chunk == b"\n":
                break
            buf += chunk
        return buf.decode("utf-8", errors="replace").rstrip("\r")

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
    p_build.add_argument("--abi", choices=["arm64-v8a", "x86_64"],
                         help="Build for a single ABI (default: both)")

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

    args = parser.parse_args()

    if args.command != "build":
        if not shutil.which("adb"):
            print(f"{C.RED}Error: adb not found in PATH{C.RESET}")
            sys.exit(1)
        try:
            adb("devices")
        except Exception:
            print(f"{C.RED}Error: no adb device connected{C.RESET}")
            sys.exit(1)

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
    }[args.command](args)


if __name__ == "__main__":
    main()
