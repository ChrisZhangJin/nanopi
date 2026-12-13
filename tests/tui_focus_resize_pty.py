"""Linux TUI regression: python3 tests/tui_focus_resize_pty.py target/debug/nanopi.

Uses tmux to reproduce terminals that alternate between 50 and 48 rows when
focus moves away and back. Checks that the reply stays above the input dock
after repeated viewport rebuilds.
"""

import http.server
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading
import time


def run(binary, expose_tmux):
    root = Path(tempfile.mkdtemp(prefix="nanopi-focus-resize-"))
    home = root / "home"
    home.mkdir()
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()
            content = "REPLY_START\n" + "\n".join(
                f"history line {index:03}" for index in range(80)
            ) + "\nREPLY_END"
            frame = {"choices": [{"index": 0, "delta": {"content": content}, "finish_reason": "stop"}]}
            self.wfile.write(("data: " + json.dumps(frame) + "\n\ndata: [DONE]\n\n").encode())
            self.wfile.flush()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    socket_name = "nanopi-focus-" + str(os.getpid()) + ("-tmux" if expose_tmux else "-plain")
    tmux = ["tmux", "-L", socket_name, "-f", "/dev/null"]

    def tm(*args):
        return subprocess.check_output(tmux + list(args), text=True, stderr=subprocess.PIPE)

    def capture(full_history=False):
        flags = ["-S", "-"] if full_history else []
        return tm("capture-pane", "-p", *flags, "-t", "test:0.0")

    def wait_for(predicate, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            output = capture(full_history=True)
            if predicate(output):
                return output
            time.sleep(0.05)
        raise AssertionError("terminal timed out; visible tail: " + capture()[-1000:])

    def wait_visible(predicate, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            output = capture()
            if predicate(output):
                return output
            time.sleep(0.05)
        raise AssertionError("visible screen did not recover: " + capture()[-1000:])

    unset = ["-u", "NANOPI_AGENT_ID", "-u", "NANOPI_PARENT_PID", "-u", "NANOPI_RUN_ID"]
    if not expose_tmux:
        unset.extend(["-u", "TMUX"])
    command = [
        "env", *unset,
        "NANOPI_HOME=" + str(home), "NO_PROXY=127.0.0.1", "no_proxy=127.0.0.1", binary,
        "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
        "--model", "fake-focus-resize", "--api-key", "local-test-key",
        "--no-hooks", "--no-skills", "--no-context-files", "--approve",
    ]

    try:
        tm("new-session", "-d", "-s", "test", "-x", "90", "-y", "50", "-c", str(root),
           " ".join(map(shlex.quote, command)))
        wait_for(lambda text: "fake-focus-resize" in text)
        tm("send-keys", "-t", "test:0.0", "-l", "Show a reply")
        tm("send-keys", "-t", "test:0.0", "Enter")
        wait_for(lambda text: "REPLY_END" in text)

        for width, height in ((90, 48), (90, 50), (80, 50), (90, 50), (90, 48), (90, 50)):
            tm("resize-window", "-t", "test:0", "-x", str(width), "-y", str(height))
            visible = wait_visible(
                lambda text: "fake-focus-resize" in text
                and "REPLY_END" in text
                and any(line.strip() == ">" for line in text.splitlines())
            )
            history = wait_for(
                lambda text: "REPLY_START" in text and "REPLY_END" in text
            )
            lines = visible.splitlines()
            reply_row = next(index for index, line in enumerate(lines) if "REPLY_END" in line)
            input_row = next(index for index, line in enumerate(lines) if line.strip() == ">")
            assert reply_row < input_row, f"resize to {width}x{height} moved reply into the input dock"
            # A resize must repaint the dock once, not stack old viewports.
            prompt_count = sum(1 for line in lines if line.strip() == ">")
            assert prompt_count == 1, (
                f"resize to {width}x{height} left {prompt_count} input docks on screen"
            )
            for marker in ("REPLY_START", "REPLY_END"):
                occurrences = visible.count(marker)
                assert occurrences == 1, (
                    f"resize to {width}x{height} duplicated {marker} {occurrences}x"
                )

        assert len(requests) == 1, f"resizing triggered another model request: {len(requests)}"
        mode = "tmux-aware" if expose_tmux else "TMUX-unset"
        print(f"PASS: output stays above the input dock across height/width changes ({mode})")
    finally:
        subprocess.run(tmux + ["kill-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/nanopi").resolve()
    run(str(binary), expose_tmux=True)
    run(str(binary), expose_tmux=False)
