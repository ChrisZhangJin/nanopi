"""Linux TUI regression: python3 tests/markdown_pty.py path/to/nanopi.

Requires tmux. A local SSE server fragments Markdown across model deltas and
pauses mid-response. Verify ordinary replies render before completion, preserve
long output across width/height changes, and render the same way on resume.
Also cover responsive tables, unsent input and local Markdown previews.
"""

import http.server
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time


FIRST = (
    "# 自动渲染标题\n\n"
    "这里是 **粗体与 *嵌套斜体***，[文档](https://example.test/docs)。\n\n"
    "- [x] 自动任务\n- [ ] 待办任务\n\n"
    "组合字符：**e**\u0301 *👩\u200d*💻\n\n"
    "| 项目 | 状态 |\n| --- | --- |\n| 任务 | **完成** |\n\n"
    "````rust\nlet value = 42;\n"
)
CJK = "中文起点" + "中文宽度测试" * 250 + "中文终点"
URL = "https://example.test/" + "long_path_segment_" * 200 + "/URL_END"
TAIL = "```\nlet done = true;\n````\n\n" + CJK + "\n\n" + URL + "\n\n回复结束"
SECOND = "## 第二次回复\n\n**后续粗体**\n\n第二次结束"
TOOL_TEXT = "TOOL_BEGIN" + "工具长行_segment_" * 200 + "TOOL_END"
TOOL_COMMAND = "printf '%s\\n' '" + TOOL_TEXT + "'"
REFLOW_PARAGRAPH = "段落起点" + "自动适应窗口宽度" * 12 + "段落终点"
REFLOW_CODE = "CODE_BEGIN_" + "code_segment_" * 12 + "_CODE_END"
REFLOW = (
    "## 缩放检查\n\n" + REFLOW_PARAGRAPH + "\n\n"
    "| Name | Details |\n| --- | --- |\n"
    "| AlphaColumnValueVeryLong | BetaColumnValueVeryLong |\n"
    "| 窄窗中文单元格内容完整 | 中文第二列内容也要完整 |\n\n"
    "```text\n" + REFLOW_CODE + "\n```\n\n缩放检查结束"
)
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def packed(text):
    return re.sub(r"\s+", "", ANSI.sub("", text))


def run(binary):
    if not shutil.which("tmux"):
        raise SystemExit("This regression needs tmux on PATH.")
    root = Path(tempfile.mkdtemp(prefix="nanopi-markdown-pty-"))
    home = root / "home"
    home.mkdir()
    resume_stream = threading.Event()
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Connection", "close")
            self.end_headers()

            def emit(text, finish=None):
                frame = {"choices": [{"index": 0, "delta": {"content": text},
                                      "finish_reason": finish}]}
                self.wfile.write(("data: " + json.dumps(frame, ensure_ascii=False) + "\n\n").encode())
                self.wfile.flush()

            if len(requests) == 1:
                for offset in range(0, len(FIRST), 7):
                    emit(FIRST[offset:offset + 7])
                if not resume_stream.wait(20):
                    return
                for offset in range(0, len(TAIL), 13):
                    emit(TAIL[offset:offset + 13])
            elif len(requests) == 2:
                emit(SECOND)
            elif len(requests) == 3:
                call = {"index": 0, "id": "call_width_test", "type": "function",
                        "function": {"name": "bash", "arguments": json.dumps({"command": TOOL_COMMAND})}}
                frame = {"choices": [{"index": 0, "delta": {"tool_calls": [call]},
                                      "finish_reason": "tool_calls"}]}
                self.wfile.write(("data: " + json.dumps(frame, ensure_ascii=False) + "\n\n").encode())
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            elif len(requests) == 4:
                emit("工具检查结束")
            else:
                emit(REFLOW)
            emit("", "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = ["tmux", "-L", "nanopi-markdown-" + str(os.getpid()), "-f", "/dev/null"]

    def tm(*args):
        return subprocess.check_output(base + list(args), text=True, stderr=subprocess.PIPE)

    def capture(session, styles=False):
        args = ["capture-pane", "-p", "-S", "-", "-t", session + ":0.0"]
        if styles:
            args.append("-e")
        return tm(*args)

    def wait_for(session, predicate):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            output = capture(session)
            if predicate(output):
                return output
            time.sleep(0.05)
        (root / "failure.txt").write_text(capture(session))
        raise AssertionError("terminal assertion timed out; evidence: " + str(root))

    def send(session, message):
        tm("send-keys", "-t", session + ":0.0", "-l", message)
        tm("send-keys", "-t", session + ":0.0", "Enter")

    cmd = ["env", "-u", "NANOPI_AGENT_ID", "-u", "NANOPI_PARENT_PID", "-u", "NANOPI_RUN_ID",
           "NANOPI_HOME=" + str(home), "NO_PROXY=127.0.0.1", "no_proxy=127.0.0.1", binary,
           "--base-url", "http://127.0.0.1:" + str(server.server_port) + "/v1",
           "--model", "fake-markdown", "--api-key", "test-local", "--no-hooks", "--no-skills",
           "--no-context-files", "--approve"]

    def start(session, extra=()):
        tm("new-session", "-d", "-s", session, "-x", "70", "-y", "30", "-c", str(root),
           " ".join(map(shlex.quote, cmd + list(extra))))
        return wait_for(session, lambda text: "fake-markdown" in text)

    def check_markdown(output):
        compact = packed(output)
        for wanted in ("自动渲染标题", "粗体与嵌套斜体", "☑自动任务", "☐待办任务",
                       "组合字符：e\u0301👩\u200d💻", "项目│状态", "任务│完成", "letvalue=42;"):
            assert wanted in compact, "rendered content missing: " + wanted
        for raw in ("# 自动渲染标题", "**粗体", "| --- |", "````rust", "[x]"):
            assert raw not in output, "raw Markdown leaked into the default reply: " + raw

    try:
        start("live")
        send("live", "Show a Markdown reply")
        partial = wait_for("live", lambda text: "let value = 42;" in text)
        (root / "live-70cols.txt").write_text(partial)
        check_markdown(partial)
        assert "回复结束" not in partial, "the server must still be streaming"
        styled = capture("live", styles=True)
        assert ANSI.search(styled), "terminal styles were not emitted"
        (root / "live-70cols.txt").write_text(partial)
        (root / "live-styles.txt").write_text(styled)
        print("PASS: ordinary streamed reply renders headings, nested emphasis, tasks, table and code")

        tm("resize-window", "-t", "live:0", "-x", "44", "-y", "30")
        wait_for("live", lambda text: "fake-markdown" in text and "let value = 42;" in text)
        resume_stream.set()
        output = wait_for("live", lambda text: "回复结束" in text)
        assert CJK in packed(output), "Chinese text lost after resize"
        assert URL in packed(output), "long URL lost after resize"
        assert "let done = true;" in output, "short code fence ended the longer fence"
        assert output.count("回复结束") == 1, "final partial line was duplicated"
        assert len(requests) == 1, "displaying the response made extra model requests"
        (root / "live-44cols.txt").write_text(output)
        print("PASS: resize and final partial line preserve the full response without duplicates")

        send("live", "Second response")
        output = wait_for("live", lambda text: "第二次结束" in text)
        assert "## 第二次回复" not in output and "**后续粗体**" not in output
        assert "后续粗体" in output and len(requests) == 2
        print("PASS: the next response uses Markdown automatically")

        send("live", "Check a long tool command and its output")
        output = wait_for("live", lambda text: "工具检查结束" in text)
        assert packed(output).count(TOOL_TEXT) == 2, "long tool command or output was clipped"
        assert len(requests) == 4
        (root / "tools-44cols.txt").write_text(output)
        print("PASS: tool command and single-line output wrap past 64 rows without losing the tail")

        # Resume is another production entry point: it must share the default
        # renderer rather than replay raw Markdown into scrollback.
        send("live", "/quit")
        output = start("resumed", ["--continue"])
        output = wait_for("resumed", lambda text: "工具检查结束" in text)
        check_markdown(output)
        assert "**后续粗体**" not in output and len(requests) == 4
        assert CJK in packed(output) and URL in packed(output)
        assert packed(output).count(TOOL_TEXT) == 2
        (root / "resumed-70cols.txt").write_text(output)
        print("PASS: session resume renders Markdown without /preview or a model request")

        tm("resize-window", "-t", "resumed:0", "-x", "90", "-y", "70")
        send("resumed", "Check responsive layout")
        wait_for("resumed", lambda text: "缩放检查结束" in text)
        baseline = tm("capture-pane", "-p", "-t", "resumed:0.0")
        natural_table_width = len([line for line in baseline.splitlines() if '┼' in line][-1])
        for width in (32, 90, 44, 100):
            tm("resize-window", "-t", "resumed:0", "-x", str(width), "-y", "70")
            # Wait for the table's separator to be rebuilt for this width.
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                visible = tm("capture-pane", "-p", "-t", "resumed:0.0")
                separators = [line for line in visible.splitlines() if '┼' in line]
                expected = min(natural_table_width, ((width - 3) // 2) * 2 + 3)
                if separators and len(separators[-1]) == expected and "缩放检查结束" in visible:
                    compact = packed(visible)
                    borders = [line for line in visible.splitlines() if line and set(line) == {'─'}]
                    if REFLOW_PARAGRAPH in compact and "CODE_END" in compact and borders and len(borders[-1]) == width:
                        break
                time.sleep(0.05)
            else:
                (root / ("resize-failure-" + str(width) + ".txt")).write_text(visible)
                raise AssertionError("layout did not adapt at width " + str(width) + "; evidence: " + str(root))
            assert visible.count("缩放检查结束") == 1
            table_rows = [line.split('│') for line in visible.splitlines() if '│' in line]
            columns = [''.join(row[i].strip() for row in table_rows) for i in range(2)]
            assert "AlphaColumnValueVeryLong窄窗中文单元格内容完整" in columns[0], columns
            assert "BetaColumnValueVeryLong中文第二列内容也要完整" in columns[1], columns
            assert "**" not in visible and "```" not in visible
            assert len(requests) == 5, "resizing must not call the model"
            history = packed(capture("resumed"))
            assert CJK in history and URL in history, "resize lost older reply text"
            (root / ("history-" + str(width) + ".txt")).write_text(capture("resumed"))
            assert history.count(TOOL_TEXT) == 2, "resize lost or duplicated older tool text"
            assert history.count("工具检查结束") == 1, f"resize duplicated older reply; evidence: {root}"
            assert history.count(REFLOW_PARAGRAPH) == 1, "resize lost or duplicated the paragraph"
            assert history.count(REFLOW_CODE) == 1, "resize lost or duplicated code"
            assert history.count("缩放检查结束") == 1, "resize duplicated the reply"
            (root / ("resize-" + str(width) + ".txt")).write_text(visible)
        print("PASS: idle replies, code and table columns reflow on narrow/wide/narrow/wide resize")

        draft = "未发送输入_DRAFT_END"
        tm("send-keys", "-t", "resumed:0.0", "-l", draft)
        wait_for("resumed", lambda text: draft in text)
        for width, height in ((48, 24), (22, 12), (38, 8), (70, 30), (100, 70)):
            tm("resize-window", "-t", "resumed:0", "-x", str(width), "-y", str(height))
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                visible = tm("capture-pane", "-p", "-t", "resumed:0.0")
                borders = [line for line in visible.splitlines() if line and set(line) == {'─'}]
                if borders and len(borders[-1]) == width and draft in packed(visible) and "fake-markdown" in visible:
                    break
                time.sleep(0.05)
            else:
                raise AssertionError(f"dock did not adapt at {width}x{height}; evidence: {root}")
            output = capture("resumed")
            (root / ("resize-" + str(width) + "x" + str(height) + ".txt")).write_text(output)
            history = packed(output)
            assert CJK in history and URL in history, "height resize lost older reply text"
            assert history.count(TOOL_TEXT) == 2, "height resize lost or duplicated tool text"
            assert history.count(REFLOW_PARAGRAPH) == 1, "height resize changed the paragraph"
            assert history.count(REFLOW_CODE) == 1, "height resize changed code"
            assert history.count("缩放检查结束") == 1, f"height resize {width}x{height} lost or duplicated the reply; evidence: {root}"
            assert len(requests) == 5, "resizing or editing a draft called the model"
        visible = tm("capture-pane", "-p", "-t", "resumed:0.0")
        dock_top = int(tm("display-message", "-p", "-t", "resumed:0.0", "#{cursor_y}"))
        status_row = next(i for i, line in enumerate(visible.splitlines()) if line.startswith("fake-markdown"))
        assert status_row - dock_top == 9, f"the dock did not regain its full height: status={status_row} cursor={dock_top}; evidence: {root}"
        tm("send-keys", "-t", "resumed:0.0", "C-u")
        print("PASS: height changes preserve history and the unsent input, including a tiny terminal")

        (root / "preview.md").write_text(REFLOW)
        send("resumed", "/preview preview.md")
        wait_for("resumed", lambda text: "Markdown preview:" in text)
        tm("resize-window", "-t", "resumed:0", "-x", "38", "-y", "70")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            visible = tm("capture-pane", "-p", "-t", "resumed:0.0")
            separators = [line for line in visible.splitlines() if '┼' in line]
            if separators and len(separators[-1]) == 37 and "缩放检查结束" in visible:
                break
            time.sleep(0.05)
        else:
            raise AssertionError("local preview did not reflow")
        assert len(requests) == 5
        print("PASS: local Markdown preview reflows without a model request")
        print("Evidence:", root)
    except BaseException:
        for session in ("live", "resumed"):
            try:
                (root / ("failure-" + session + ".txt")).write_text(capture(session))
            except subprocess.CalledProcessError:
                pass
        print("Evidence:", root, flush=True)
        raise
    finally:
        resume_stream.set()
        subprocess.run(base + ["kill-server"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    run(str(Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/nanopi").resolve()))
