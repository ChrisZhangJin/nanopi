"""Linux regressions: python3 tests/hang_pty.py target/debug/nanopi.

Uses isolated homes, tmux and a loopback model server. Covers a full steer
queue, event backpressure, Esc/SIGTERM, and large tool outputs. Memory metrics
are recorded for inspection; unit tests separately assert bounded buffers.
"""

import http.server
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, tool=None):
        self.tool = tool
        self.requests = 0
        self.lengths = []
        self.ready = threading.Event()
        self.release = threading.Event()
        self.close_streams = threading.Event()
        super().__init__(("127.0.0.1", 0), Handler)
        self.worker = threading.Thread(target=self.serve_forever, daemon=True)
        self.worker.start()

    def close(self):
        self.release.set()
        self.close_streams.set()
        self.shutdown()
        self.server_close()
        self.worker.join()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        srv = self.server
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        srv.requests += 1
        number = srv.requests
        for message in body.get("messages", []):
            if message.get("role") == "tool":
                srv.lengths.append(len(message.get("content", "").encode()))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()

        def emit(text="", finish=None, call=None):
            delta = {"content": text} if call is None else {"tool_calls": [call]}
            event = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            self.wfile.flush()

        try:
            if srv.tool is None:
                if number == 1:
                    emit("STREAM_OPEN\n\n")
                    srv.ready.set()
                    if not srv.release.wait(15):
                        return
                    for index in range(256):
                        emit("resumed%03d\n\n" % index)
                    emit("RELEASE_END\n\n")
                else:
                    emit("FOLLOW_UP_STARTED\n\n")
                srv.close_streams.wait(15)
                return
            if number == 1:
                name, args = srv.tool
                emit(finish="tool_calls", call={
                    "index": 0, "id": "bounded-tool", "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)},
                })
            else:
                emit("TOOL_DONE\n", "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


def wait_for(predicate, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.02)
    raise AssertionError("observable condition did not arrive before its deadline")


def environment(home):
    home.mkdir()
    env = dict(os.environ, NANOPI_HOME=str(home), NO_PROXY="*")
    for key in ("NANOPI_AGENT_ID", "NANOPI_PARENT_PID", "NANOPI_RUN_ID", "NANOPI_PROFILE"):
        env.pop(key, None)
    env["NANOPI_STREAM_IDLE_TIMEOUT_SECS"] = "120"
    return env


def arguments(binary, port):
    return [binary, "--base-url", "http://127.0.0.1:%s/v1" % port,
            "--model", "hang-fixture", "--api-key", "local-test", "--no-hooks",
            "--no-skills", "--no-context-files", "--approve"]


def check_diagnostics(binary, work, required):
    directory = work / "diagnostics"
    runs = list(directory.glob("run-*"))
    assert len(runs) == 1, runs
    records = []
    for file in runs[0].glob("events*.jsonl"):
        text = file.read_text()
        for secret in ("local-test", "hang-fixture", "STEER_", "STREAM_OPEN", "TOOL_DONE", str(work)):
            assert secret not in text, "diagnostics leaked " + secret
        records += [json.loads(line) for line in text.splitlines()]
    for operation in required:
        assert any(r["operation"] == operation for r in records), (operation, records)
    assert not (runs[0] / "active").exists()
    assert (runs[0] / "completed").is_file()
    summary = json.loads(subprocess.check_output([binary, "--diagnostics-summary", str(directory)], text=True))
    assert not summary["incomplete"], summary
    return records


def tool_probe(binary, root, name, tool):
    work = root / name
    work.mkdir()
    srv = Server(tool)
    try:
        with (work / "stdout.txt").open("wb") as out, (work / "stderr.txt").open("wb") as err:
            child = subprocess.Popen(arguments(binary, srv.server_port) +
                                     ["-p", "--tools", tool[0], "--max-turns", "2", "-m", "audit",
                                      "--diagnostics", str(work / "diagnostics")],
                                     cwd=work, env=environment(work / "home"),
                                     stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                     start_new_session=True)
            peak = 0
            deadline = time.monotonic() + 30
            try:
                while child.poll() is None:
                    status = Path("/proc/%s/status" % child.pid)
                    try:
                        for line in status.read_text().splitlines():
                            if line.startswith("VmHWM:"):
                                peak = max(peak, int(line.split()[1]))
                    except FileNotFoundError:
                        pass
                    assert time.monotonic() < deadline, name + " did not finish"
                    time.sleep(0.005)
                assert child.returncode == 0, (work / "stderr.txt").read_text()
            finally:
                if child.poll() is None:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
        assert srv.lengths, name + " never reached the next model request"
        assert max(srv.lengths) <= (30_000 if tool[0] == "bash" else 50 * 1024) + 512, srv.lengths
        records = check_diagnostics(binary, work, ["turn", "provider_request", "tool_call", "tool_execute",
                                                  "bash_output" if tool[0] == "bash" else "read_input"])
        call = next(r for r in records if r["operation"] == "tool_call")
        execute = next(r for r in records if r["operation"] == "tool_execute")
        assert call["outcome"] == execute["outcome"] == "ok"
        assert execute["parent_span_id"] == call["span_id"]
        assert call["numbers"]["bytes"] == srv.lengths[0]
        return {"peak_rss_kib": peak, "tool_content_bytes": srv.lengths}
    finally:
        srv.close()


def steer_probe(binary, root):
    work = root / "steer"
    work.mkdir()
    srv = Server()
    base = ["tmux", "-L", "nanopi-hang-" + str(os.getpid()), "-f", "/dev/null"]

    def tm(*args):
        return subprocess.check_output(base + list(args), text=True, stderr=subprocess.PIPE)

    def capture():
        return tm("capture-pane", "-p", "-S", "-", "-t", "check:0.0")

    def send(text):
        tm("send-keys", "-t", "check:0.0", "-l", text)
        tm("send-keys", "-t", "check:0.0", "Enter")

    env = environment(work / "home")
    cmd = ["env"]
    for key in ("NANOPI_AGENT_ID", "NANOPI_PARENT_PID", "NANOPI_RUN_ID", "NANOPI_PROFILE"):
        cmd += ["-u", key]
    cmd += ["NANOPI_HOME=" + env["NANOPI_HOME"], "NO_PROXY=*", "NANOPI_STREAM_IDLE_TIMEOUT_SECS=120"]
    cmd += arguments(binary, srv.server_port) + ["--diagnostics", str(work / "diagnostics")]
    pid = None
    try:
        tm("new-session", "-d", "-s", "check", "-x", "100", "-y", "30", "-c", str(work),
           "exec " + " ".join(map(shlex.quote, cmd)))
        pid = int(tm("display-message", "-p", "-t", "check:0.0", "#{pane_pid}"))
        wait_for(lambda: "hang-fixture" in capture())
        # The diagnostics OS thread survives a stopped TUI/runtime process
        # only after resume. For a true independent stall, SIGSTOP would stop
        # every thread; the unit fixture freezes only heartbeat instead.
        send("hello")
        assert srv.ready.wait(8)
        for index in range(33):
            send("STEER_%02d" % index)
        wait_for(lambda: "[queued] STEER_32" in capture())
        tm("send-keys", "-t", "check:0.0", "-l", "KEY_WHILE_FULL")
        wait_for(lambda: "KEY_WHILE_FULL" in capture())
        (work / "full-queue.txt").write_text(capture())
        tm("send-keys", "-t", "check:0.0", "C-u")
        srv.release.set()
        wait_for(lambda: "RELEASE_END" in capture())
        tm("send-keys", "-t", "check:0.0", "Escape")
        wait_for(lambda: "Operation aborted" in capture())
        (work / "after-escape.txt").write_text(capture())
        os.kill(pid, signal.SIGTERM)
        wait_for(lambda: not Path("/proc/%s" % pid).exists())
        pid = None
        records = check_diagnostics(binary, work, ["steer_queued", "cancel_requested", "redraw", "tick_gap"])
        assert any(r["operation"] == "provider_request" and r["outcome"] == "incomplete" for r in records)
        assert not any(r["operation"] == "event_loop_stalled" for r in records)
        return {"queued_overflow": True, "input_responsive": True,
                "stream_resumed": True, "escape_cancelled": True, "sigterm_exited": True}
    finally:
        if pid is not None:
            try:
                (work / "failure.txt").write_text(capture())
                os.kill(pid, signal.SIGKILL)
            except (ProcessLookupError, subprocess.CalledProcessError):
                pass
        subprocess.run(base + ["kill-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        srv.close()


def run(binary):
    if not shutil.which("tmux") or not Path("/proc/self/status").exists():
        raise SystemExit("This regression requires Linux /proc and tmux.")
    root = Path(tempfile.mkdtemp(prefix="nanopi-hang-fixed-"))
    binary = str(Path(binary).resolve())
    results = {}
    try:
        results["steer"] = steer_probe(binary, root)
        command = shlex.quote(sys.executable) + " -c " + shlex.quote(
            "import sys;sys.stdout.write(('x'*1023+'\\n')*32768)")
        results["bash"] = tool_probe(binary, root, "bash", ("bash", {"command": command}))
        single = root / "single.txt"
        single.write_bytes(b"x" * (8 * 1024 * 1024) + b"\n")
        results["read"] = tool_probe(binary, root, "read", ("read", {"path": str(single), "limit": 1}))
        paged = root / "paged.txt"
        with paged.open("wb") as file:
            block = (b"x" * 1023 + b"\n") * 1024
            for _ in range(64):
                file.write(block)
        results["read_page"] = tool_probe(binary, root, "read_page", ("read", {"path": str(paged), "limit": 1}))
        assert results["read_page"]["tool_content_bytes"] == [1024]
        print(json.dumps(results, indent=2))
        print("PASS; evidence:", root)
    finally:
        (root / "results.json").write_text(json.dumps(results, indent=2))
        print("Evidence:", root, flush=True)


if __name__ == "__main__":
    run(sys.argv[1] if len(sys.argv) > 1 else "target/debug/nanopi")
