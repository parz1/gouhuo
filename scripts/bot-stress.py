#!/usr/bin/env python3
"""Run release bots against a fresh local server; no microphone or speaker.

The portable counterpart of bot-stress.ps1 (Linux, macOS, Windows; Python
3.9+, standard library only). It writes the same files per case, so
summarize-bot-stress.py reads the results of either script.

    cargo build --release -p server -p test-bot
    python3 scripts/bot-stress.py --counts 8,32,64 --seconds 30
    python3 scripts/bot-stress.py --light --counts 100,200,400 --room-size 8

Full bots (the default) run the production client runtime and decode what
they hear. `--light` bots only count what they receive, which leaves the
CPU to the server: use them to find how much one server core forwards.

CPU is in percent of one core. On Linux the server's voice thread is read
by name; on macOS it is the busiest thread of the server process; on
Windows only whole-process figures are collected.
"""
import argparse
import datetime
import hashlib
import importlib.util
import json
import math
import os
import platform
import re
import secrets
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXE = ".exe" if os.name == "nt" else ""
INVITE = re.compile(r"gouhuo://j/[a-z0-9]+")
SCENARIOS = {
    "clean": [],
    "loss": ["--loss", "5", "--delay-ms", "30", "--jitter-ms", "10", "--seed", "42"],
    "outage": ["--outage-at", "5", "--outage-seconds", "12", "--outage-direction", "up"],
}
# One TCP socket and two threads per connected bot in the server; two UDP/TCP
# sockets per light bot. Defaults are 256 (macOS) and 1024 (Linux) files.
OPEN_FILES = 16384
CPU_TIME = re.compile(r"(\d+):(\d\d)\.(\d\d)")


def raise_open_files():
    """Runs in each child before exec (Unix only)."""
    import resource
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    for wanted in (OPEN_FILES, 4096):
        target = wanted if hard == resource.RLIM_INFINITY else min(wanted, hard)
        if soft >= target:
            return
        try:
            resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
            return
        except (ValueError, OSError):
            continue


def sysctl(name):
    try:
        return subprocess.run(["sysctl", "-n", name], capture_output=True, text=True, timeout=5).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return ""


def machine():
    """CPU model, logical CPUs and memory, without third-party modules."""
    cpu, memory = platform.processor() or platform.machine(), None
    system = platform.system()
    if system == "Darwin":
        cpu = sysctl("machdep.cpu.brand_string") or cpu
        memory = int(sysctl("hw.memsize") or 0) or None
        performance, efficiency = sysctl("hw.perflevel0.physicalcpu"), sysctl("hw.perflevel1.physicalcpu")
        if performance and efficiency:
            cpu += f" ({performance} performance + {efficiency} efficiency cores)"
        model = sysctl("hw.model")
        if model:
            cpu += f", {model}"
    elif system == "Linux":
        try:
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                if line.lower().startswith(("model name", "hardware")):
                    cpu = line.split(":", 1)[1].strip()
                    break
            for line in Path("/proc/meminfo").read_text().splitlines():
                if line.startswith("MemTotal"):
                    memory = int(line.split()[1]) * 1024
        except OSError:
            pass
    elif system == "Windows":
        cpu = os.environ.get("PROCESSOR_IDENTIFIER", cpu)
    return {"platform": platform.platform(), "cpu": cpu, "logical_cpus": os.cpu_count(),
            "memory_bytes": memory, "python": platform.python_version()}


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest().upper()


def git(*arguments):
    try:
        return subprocess.run(["git", "-C", str(ROOT), *arguments], capture_output=True, text=True, timeout=30).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def free_port():
    """A port free for both TCP and UDP: the invitation carries one number."""
    for _ in range(30):
        port = 21000 + secrets.randbelow(11000)
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp, \
                    socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
                tcp.bind(("0.0.0.0", port))
                udp.bind(("0.0.0.0", port))
                return port
        except OSError:
            continue
    raise RuntimeError("No free TCP/UDP test port found")


class Usage:
    """Cumulative CPU seconds, memory and threads of one child process."""

    def __init__(self, process):
        self.process = process
        self.system = platform.system()

    def read(self):
        """Returns cpu_s, {thread: cpu_s}, voice_thread_cpu_s, rss, private, threads."""
        try:
            if self.system == "Linux":
                return self.linux()
            if self.system == "Windows":
                return self.windows()
            return self.ps()
        except (OSError, ValueError, IndexError, subprocess.SubprocessError):
            return None

    def linux(self):
        pid = self.process.pid
        ticks = os.sysconf("SC_CLK_TCK")
        threads, voice = {}, None
        for task in Path(f"/proc/{pid}/task").iterdir():
            # The name is in parentheses and may contain spaces.
            text = (task / "stat").read_text()
            name = text[text.index("(") + 1:text.rindex(")")]
            fields = text[text.rindex(")") + 2:].split()
            seconds = (int(fields[11]) + int(fields[12])) / ticks
            threads[task.name] = seconds
            if name == "gouhuo-voice":
                voice = seconds
        rss = None
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS"):
                rss = int(line.split()[1]) * 1024
        return sum(threads.values()), threads, voice, rss, None, len(threads)

    def ps(self):
        """macOS and other BSDs: one row per thread, system then user time."""
        pid = str(self.process.pid)
        rows = subprocess.run(["ps", "-M", "-p", pid], capture_output=True, text=True, timeout=10).stdout.splitlines()[1:]
        threads = {}
        for number, row in enumerate(rows):
            times = CPU_TIME.findall(row)[:2]
            if len(times) == 2:
                # Threads keep their order between samples; exited ones only shift
                # the tail, which the caller tolerates by ignoring negative deltas.
                threads[number] = sum(int(m) * 60 + int(s) + int(c) / 100 for m, s, c in times)
        if not threads:
            raise ValueError("process is gone")
        # The process total also covers threads that have exited since the last
        # sample; summing the live threads would make it go backwards.
        total = subprocess.run(["ps", "-o", "cputime=,rss=", "-p", pid], capture_output=True, text=True, timeout=10).stdout.split()
        minutes, seconds, hundredths = CPU_TIME.search(total[0]).groups()
        cpu = int(minutes) * 60 + int(seconds) + int(hundredths) / 100
        return cpu, threads, None, int(total[1]) * 1024, None, len(threads)

    def windows(self):
        import ctypes
        from ctypes import wintypes

        class Counters(ctypes.Structure):
            _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [
                (name, ctypes.c_size_t) for name in (
                    "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
                    "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage", "PagefileUsage",
                    "PeakPagefileUsage", "PrivateUsage")]

        handle = wintypes.HANDLE(int(self.process._handle))
        times = [wintypes.FILETIME() for _ in range(4)]
        if not ctypes.windll.kernel32.GetProcessTimes(handle, *[ctypes.byref(t) for t in times]):
            raise OSError("GetProcessTimes failed")
        seconds = sum((t.dwHighDateTime << 32 | t.dwLowDateTime) / 1e7 for t in times[2:])
        counters = Counters()
        counters.cb = ctypes.sizeof(counters)
        ctypes.windll.psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]
        if not ctypes.windll.psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            raise OSError("GetProcessMemoryInfo failed")
        return seconds, {}, None, counters.WorkingSetSize, counters.PrivateUsage, None


def spawn(executable, arguments, environment, directory, name):
    """Starts a child with its output in files, and without inherited GOUHUO_* settings."""
    clean = {k: v for k, v in os.environ.items() if not k.startswith("GOUHUO_")}
    clean.update({k: str(v) for k, v in environment.items()})
    out = open(directory / f"{name}.stdout.log", "wb")
    err = open(directory / f"{name}.stderr.log", "wb")
    options = {"creationflags": subprocess.CREATE_NO_WINDOW} if os.name == "nt" else {"preexec_fn": raise_open_files}
    try:
        return subprocess.Popen([str(executable), *arguments], cwd=ROOT, env=clean, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=err, **options)
    finally:
        out.close()
        err.close()


def stop(process):
    """Only processes this script started are ever stopped."""
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def run_case(case, count, scenario, options, server_exe, bot_exe):
    case.mkdir()
    server = bots = None
    resources = []
    try:
        port = free_port()
        server = spawn(server_exe, [], {
            "GOUHUO_PORT": port, "GOUHUO_HOST": "127.0.0.1", "GOUHUO_DATA": case / "server-data",
            "GOUHUO_MAX_USERS": count + 8}, case, "server")
        deadline = time.monotonic() + 15
        invite = None
        while invite is None:
            found = INVITE.search((case / "server.stdout.log").read_text(encoding="utf-8", errors="replace"))
            if found:
                invite = found.group(0)
            elif server.poll() is not None:
                raise RuntimeError("Server exited before invitation was ready")
            elif time.monotonic() > deadline:
                raise RuntimeError("Server startup timed out")
            else:
                time.sleep(0.05)
        # The invitation stays out of command lines, which other users can list.
        invite_file = case / "invite.txt"
        invite_file.touch(mode=0o600)
        invite_file.write_text(invite + "\n", encoding="utf-8")
        arguments = ["--invite-file", str(invite_file), "--count", str(count), "--seconds", str(options.seconds),
                     "--log", str(case / "bots.jsonl"), *SCENARIOS[scenario]]
        speakers = options.speakers
        if options.light:
            arguments.append("--light")
            rooms = min(127, math.ceil(count / options.room_size)) if options.room_size else 1
            arguments += ["--room", "load"] + (["--rooms", str(rooms)] if rooms > 1 else [])
            if options.speakers_per_room:
                speakers = min(count, options.speakers_per_room * rooms)
            if options.workers:
                arguments += ["--workers", str(options.workers)]
        if options.ramp_ms is not None:
            arguments += ["--ramp-ms", str(options.ramp_ms)]
        if speakers:
            arguments += ["--speakers", str(speakers)]
        bots = spawn(bot_exe, arguments, {}, case, "bots")
        usage = {"server": Usage(server), "bots": Usage(bots)}
        started = previous_time = time.monotonic()
        previous = {name: reader.read() for name, reader in usage.items()}
        ramp_ms = options.ramp_ms if options.ramp_ms is not None else (20 if options.light else 100)
        allowance = options.seconds + count * ramp_ms / 1000 + 60
        while bots.poll() is None:
            time.sleep(options.sample_ms / 1000)
            if server.poll() is not None:
                raise RuntimeError("Server exited during load")
            now = time.monotonic()
            if now - started > allowance:
                raise RuntimeError("Bots exceeded duration plus startup/shutdown allowance")
            current = {name: reader.read() for name, reader in usage.items()}
            if bots.poll() is not None:
                break
            interval = now - previous_time
            sample = {"elapsed_s": now - started, "interval_s": interval}
            for name, column in (("server", "server"), ("bots", "bots")):
                before, after = previous[name], current[name]
                threads = "bot_threads" if name == "bots" else "server_threads"
                if before is None or after is None:
                    sample.update({f"{column}_cpu_core_pct": None, f"{column}_working_set_bytes": None,
                                   f"{column}_private_bytes": None, threads: None})
                    continue
                sample[f"{column}_cpu_core_pct"] = 100 * (after[0] - before[0]) / interval
                sample[f"{column}_working_set_bytes"] = after[3]
                sample[f"{column}_private_bytes"] = after[4]
                sample[threads] = after[5]
                if name == "server":
                    deltas = [after[1][t] - before[1][t] for t in after[1] if t in before[1]]
                    sample["server_top_thread_cpu_core_pct"] = 100 * max(deltas) / interval if deltas else None
                    voice = None if after[2] is None or before[2] is None else 100 * (after[2] - before[2]) / interval
                    sample["server_voice_thread_cpu_core_pct"] = voice
            resources.append(sample)
            previous, previous_time = current, now
        status = {"bot_exit_code": bots.wait(), "measured_s": time.monotonic() - started}
        (case / "status.json").write_text(json.dumps(status), encoding="utf-8")
        if status["bot_exit_code"]:
            raise RuntimeError(f"Bots exited with code {status['bot_exit_code']}")
        print(f"{count}-{scenario} completed", flush=True)
    finally:
        stop(bots)
        stop(server)
        (case / "resources.jsonl").write_text("".join(json.dumps(r) + "\n" for r in resources), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    numbers = lambda text: [int(n) for n in text.split(",")]
    parser.add_argument("--counts", type=numbers, default=[8, 32, 64], help="bot counts, comma separated")
    parser.add_argument("--seconds", type=int, default=30, help="run time per case (full bots: per bot; light: once all joined)")
    parser.add_argument("--speakers", type=int, default=0, help="only the first N bots transmit; 0 = all")
    parser.add_argument("--scenarios", type=lambda text: text.split(","), default=None,
                        help="clean,loss,outage (default: all three; clean only with --light)")
    parser.add_argument("--light", action="store_true", help="load-generator bots; see docs/test-bots.md")
    parser.add_argument("--room-size", type=int, default=8, help="light: bots per room; 0 = everybody in one room")
    parser.add_argument("--speakers-per-room", type=int, default=0, help="light: talkers per room; 0 = use --speakers")
    parser.add_argument("--workers", type=int, default=0, help="light: bot worker threads; 0 = automatic")
    parser.add_argument("--ramp-ms", type=int, default=None, help="delay between bot logins")
    parser.add_argument("--sample-ms", type=int, default=1000, help="resource sampling interval")
    parser.add_argument("--server", type=Path, default=ROOT / "target" / "release" / f"gouhuo-server{EXE}")
    parser.add_argument("--bot", type=Path, default=ROOT / "target" / "release" / f"gouhuo-bot{EXE}")
    options = parser.parse_args()
    limit = 2048 if options.light else 256
    scenarios = options.scenarios or (["clean"] if options.light else list(SCENARIOS))
    if not options.counts or any(not 1 <= n <= limit for n in options.counts):
        parser.error(f"counts must be within 1..{limit}")
    if any(s not in SCENARIOS for s in scenarios):
        parser.error("scenarios must be among clean, loss, outage")
    if not 2 <= options.seconds <= 3600 or ("outage" in scenarios and options.seconds < 25):
        parser.error("seconds must be within 2..3600, and at least 25 for the outage scenario")
    if options.speakers < 0 or any(n < options.speakers for n in options.counts):
        parser.error("speakers must not exceed any bot count")
    if not options.light and (options.speakers_per_room or options.workers):
        parser.error("--speakers-per-room and --workers need --light")
    if options.room_size < 0 or options.speakers_per_room < 0 or options.sample_ms < 100:
        parser.error("room size and speakers per room must not be negative; sample at most every 100 ms")
    for path in (options.server, options.bot):
        if not path.is_file():
            parser.error(f"Build release binaries first: {path}")
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    run = ROOT / "target" / "bot-stress" / f"{stamp}-{secrets.token_hex(4)}"
    run.mkdir(parents=True)
    metadata = {
        "timestamp": datetime.datetime.now().astimezone().isoformat(), **machine(),
        "seconds": options.seconds, "counts": options.counts, "scenarios": scenarios,
        "speakers": options.speakers, "ramp_ms": options.ramp_ms if options.ramp_ms is not None else (20 if options.light else 100),
        "mode": "light" if options.light else "full", "room_size": options.room_size if options.light else None,
        "speakers_per_room": options.speakers_per_room if options.light else None,
        "sample_ms": options.sample_ms,
        # Other work on the machine competes with the server for CPU.
        "load_average_before": list(os.getloadavg()) if hasattr(os, "getloadavg") else None,
        "revision": git("rev-parse", "HEAD").strip(), "working_tree_dirty": bool(git("status", "--porcelain").strip()),
        "server_sha256": sha256(options.server), "bot_sha256": sha256(options.bot),
        "topology": "loopback; server and all bots on same host; speakers=0 means all transmit continuously",
    }
    (run / "metadata.json").write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    failed = False
    for count in options.counts:
        for scenario in scenarios:
            try:
                run_case(run / f"{count}-{scenario}", count, scenario, options, options.server, options.bot)
            except RuntimeError as error:
                # Logs of the failed case stay for inspection; later cases still run.
                failed = True
                print(f"{count}-{scenario} failed: {error}", file=sys.stderr, flush=True)
    spec = importlib.util.spec_from_file_location("summary", Path(__file__).with_name("summarize-bot-stress.py"))
    summary = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(summary)
    summary.report(run)
    print(f"Results: {run}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
