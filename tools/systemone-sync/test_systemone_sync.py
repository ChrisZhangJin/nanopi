"""Tests for systemone_sync. Run: python3 -m unittest -v (from this directory)."""
import contextlib
import io
import json
import os
import sqlite3
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer

import systemone_sync as ss

TOKEN = "s3cr3t-token-XYZ-123"

SCHEMA = """
CREATE TABLE decisions (
  decision_id TEXT PRIMARY KEY, created_at TEXT NOT NULL, session_id TEXT, agent_id TEXT,
  archive_dir TEXT, service_host TEXT, chosen_model TEXT, explore INTEGER, needs_review INTEGER, tier TEXT);
CREATE TABLE decision_attempts (
  id INTEGER PRIMARY KEY AUTOINCREMENT, decision_id TEXT NOT NULL, attempt_index INTEGER NOT NULL,
  model_used TEXT NOT NULL, escalated_from TEXT, failure_kind TEXT, latency_ms INTEGER,
  end_state TEXT, verify_outcome TEXT, created_at TEXT NOT NULL, UNIQUE(decision_id, attempt_index));
CREATE TABLE ratings (
  id INTEGER PRIMARY KEY AUTOINCREMENT, updated_at TEXT NOT NULL DEFAULT '', archive_dir TEXT,
  verdict TEXT NOT NULL, rater TEXT NOT NULL, checklist TEXT, revised_count INTEGER NOT NULL DEFAULT 0);
PRAGMA user_version = 3;
"""


class Mock:
    """Local HTTP server; `script` is a list of statuses consumed per request (last repeats)."""

    def __init__(self, statuses=(200,)):
        self.statuses = list(statuses)
        self.requests = []  # (path, headers, json body)
        outer = self

        class H(BaseHTTPRequestHandler):
            def do_POST(self):
                n = int(self.headers.get("Content-Length", 0))
                body = json.loads(self.rfile.read(n) or b"{}")
                outer.requests.append((self.path, dict(self.headers), body))
                i = len(outer.requests) - 1
                st = outer.statuses[min(i, len(outer.statuses) - 1)]
                out = json.dumps({"recorded": True, "decision_id": body.get("decision_id")}
                                 if st == 200 else {"detail": "nope"}).encode()
                self.send_response(st)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

            def log_message(self, *a):
                pass

        self.srv = HTTPServer(("127.0.0.1", 0), H)
        self.url = f"http://127.0.0.1:{self.srv.server_port}"
        self.t = threading.Thread(target=lambda: self.srv.serve_forever(poll_interval=0.02), daemon=True)
        self.t.start()

    def close(self):
        self.srv.shutdown()
        self.srv.server_close()


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.tmp.name, "ratings.db")
        c = sqlite3.connect(self.db)
        c.executescript(SCHEMA)
        c.commit()
        c.close()
        self.mocks = []
        self._env = dict(os.environ)
        os.environ["SYSTEMONE_TOKEN"] = TOKEN
        os.environ.pop("SYSTEMONE_URL", None)

    def tearDown(self):
        for m in self.mocks:
            m.close()
        os.environ.clear()
        os.environ.update(self._env)
        self.tmp.cleanup()

    def read_db(self):
        with open(self.db, "rb") as f:
            return f.read()

    def reset(self):
        self.tearDown()
        self.setUp()

    def mock(self, statuses=(200,)):
        m = Mock(statuses)
        self.mocks.append(m)
        return m

    def sql(self, q, args=()):
        c = sqlite3.connect(self.db)
        try:
            cur = c.execute(q, args)
            c.commit()
            return cur.fetchall()
        finally:
            c.close()

    def decision(self, did, created="2026-12-05T10:00:00+08:00", archive=None, chosen="acc/m0"):
        self.sql("INSERT INTO decisions(decision_id, created_at, archive_dir, chosen_model) VALUES (?,?,?,?)",
                 (did, created, archive, chosen))

    def attempt(self, did, idx, model, **kw):
        cols = {"escalated_from": None, "failure_kind": None, "latency_ms": None,
                "end_state": None, "verify_outcome": None}
        cols.update(kw)
        self.sql("INSERT INTO decision_attempts(decision_id, attempt_index, model_used, escalated_from,"
                 " failure_kind, latency_ms, end_state, verify_outcome, created_at) VALUES (?,?,?,?,?,?,?,?,?)",
                 (did, idx, model, cols["escalated_from"], cols["failure_kind"], cols["latency_ms"],
                  cols["end_state"], cols["verify_outcome"], "2026-12-05T10:00:01+08:00"))

    def rating(self, archive, verdict, rater, revised=0, updated="2026-12-05T11:00:00+08:00"):
        self.sql("INSERT INTO ratings(updated_at, archive_dir, verdict, rater, checklist, revised_count)"
                 " VALUES (?,?,?,?,?,?)", (updated, archive, verdict, rater, None, revised))

    def run_tool(self, *extra, url=None, base=True):
        argv = ["--db", self.db, "--backoff", "0.01"]
        if base:
            argv += ["--base-url", url or "http://127.0.0.1:1"]
        argv += list(extra)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = ss.run(argv)
        return code, out.getvalue(), err.getvalue()

    def dry(self, *extra):
        code, out, err = self.run_tool("--dry-run", *extra, base=False)
        self.assertEqual(code, 0, err)
        return [json.loads(l) for l in out.splitlines() if l.strip()]


class MappingTests(Base):
    def one(self, end_state, verify, **kw):
        self.decision("d1")
        self.attempt("d1", 1, "acc/m1", end_state=end_state, verify_outcome=verify, latency_ms=900)
        return self.dry()

    def test_done_merged_and_removed(self):
        for v in ("merged", "removed"):
            self.reset()
            p = self.one("done", v)
            self.assertEqual(p, [{"decision_id": "d1", "model_used": "acc/m1", "success": True,
                                  "signal": "tests_passed", "latency_ms": 900}])

    def test_done_verify_failed_and_conflict(self):
        for v in ("verify_failed", "conflict"):
            self.reset()
            p = self.one("done", v)
            self.assertEqual((p[0]["signal"], p[0]["success"]), ("tests_passed", False))

    def test_failed_limit_interrupted_are_retry_false(self):
        for s in ("failed", "limit_reached", "interrupted"):
            self.reset()
            p = self.one(s, None)
            self.assertEqual((p[0]["signal"], p[0]["success"]), ("retry", False), s)

    def test_not_reported(self):
        for s, v in (("stopped", None), ("done", None), ("done", "pending"), ("done", "error"),
                     ("queued", None), ("running", None), (None, None)):
            self.reset()
            self.assertEqual(self.one(s, v), [], (s, v))

    def test_escalation_chain(self):
        self.decision("d1")
        self.attempt("d1", 1, "acc/m1", failure_kind="rate_limit", latency_ms=120, end_state="failed")
        self.attempt("d1", 2, "acc/m2", escalated_from="acc/m1", failure_kind="blocked_budget")
        self.attempt("d1", 3, "acc/m3", escalated_from="acc/m2", end_state="done",
                     verify_outcome="merged", latency_ms=5000)
        p = self.dry()
        self.assertEqual(p[0], {"decision_id": "d1", "model_used": "acc/m1", "success": False,
                                "signal": "escalation", "latency_ms": 120})
        self.assertEqual(p[1], {"decision_id": "d1", "model_used": "acc/m2", "success": False,
                                "signal": "escalation", "escalated_from": "acc/m1"})
        self.assertNotIn("latency_ms", p[1])  # never invented
        self.assertEqual(p[2], {"decision_id": "d1", "model_used": "acc/m3", "success": True,
                                "signal": "tests_passed", "latency_ms": 5000, "escalated_from": "acc/m2"})

    def test_ratings_mapping(self):
        cases = [("solved", "user", "user_feedback", True),
                 ("not_solved", "user", "user_feedback", False),
                 ("solved_with_regressions", "orchestrator", "llm_judge", False),
                 ("unsure", "reviewer:x/y", "llm_judge", None),
                 ("solved", "reviewer", "llm_judge", True)]
        for verdict, rater, sig, ok in cases:
            self.reset()
            self.decision("d1", archive="/arch/a1")
            self.attempt("d1", 1, "acc/m1", end_state="stopped", latency_ms=77)
            self.rating("/arch/a1", verdict, rater)
            p = self.dry()
            self.assertEqual(len(p), 1, (verdict, rater))
            self.assertEqual((p[0]["signal"], p[0]["success"], p[0]["model_used"]), (sig, ok, "acc/m1"))

    def test_unknown_rater_ignored(self):
        self.decision("d1", archive="/arch/a1")
        self.rating("/arch/a1", "solved", "somebody")
        self.assertEqual(self.dry(), [])

    def test_rating_without_attempts_uses_chosen_model(self):
        self.decision("d1", archive="/arch/a1", chosen="acc/chosen")
        self.rating("/arch/a1", "solved", "user")
        p = self.dry()
        self.assertEqual(p, [{"decision_id": "d1", "model_used": "acc/chosen", "success": True,
                              "signal": "user_feedback"}])

    def test_null_success_is_json_null(self):
        self.decision("d1", archive="/arch/a1")
        self.rating("/arch/a1", "unsure", "user")
        code, out, _ = self.run_tool("--dry-run", base=False)
        self.assertIn('"success": null', out)

    def test_latest_rating_wins(self):
        self.decision("d1", archive="/arch/a1")
        self.rating("/arch/a1", "not_solved", "orchestrator", updated="2026-12-05T10:00:00+08:00")
        self.rating("/arch/a1", "solved", "user", updated="2026-12-05T12:00:00+08:00")
        p = self.dry()
        self.assertEqual([(x["signal"], x["success"]) for x in p], [("user_feedback", True)])

    def test_no_privacy_leak_in_payload(self):
        self.decision("d1", archive="/secret/path/a1")
        self.attempt("d1", 1, "acc/m1", end_state="done", verify_outcome="merged")
        self.rating("/secret/path/a1", "solved", "user")
        for p in self.dry():
            self.assertLessEqual(set(p), {"decision_id", "model_used", "success", "signal",
                                          "latency_ms", "escalated_from"})
        code, out, err = self.run_tool("--dry-run", "--verbose", base=False)
        self.assertNotIn("/secret/path", out)


class DryRunTests(Base):
    def test_dry_run_sends_nothing_and_writes_nothing(self):
        m = self.mock()
        self.decision("d1")
        self.attempt("d1", 1, "acc/m1", end_state="done", verify_outcome="merged")
        before = self.read_db()
        code, out, err = self.run_tool("--dry-run", url=m.url)
        self.assertEqual(code, 0)
        self.assertEqual(len(m.requests), 0)
        self.assertEqual(len(out.strip().splitlines()), 1)
        self.assertEqual(self.sql("SELECT name FROM sqlite_master WHERE name='systemone_outbox_sent'"), [])
        self.assertEqual(self.read_db(), before)

    def test_dry_run_on_read_only_file(self):
        self.decision("d1")
        self.attempt("d1", 1, "acc/m1", end_state="failed")
        os.chmod(self.db, 0o444)
        os.chmod(self.tmp.name, 0o555)
        try:
            self.assertEqual(len(self.dry()), 1)
        finally:
            os.chmod(self.tmp.name, 0o755)
            os.chmod(self.db, 0o644)

    def test_dry_run_needs_no_base_url(self):
        self.assertEqual(self.dry(), [])


class SendTests(Base):
    def seed(self, n=1):
        for i in range(n):
            did = f"d{i + 1}"
            self.decision(did, created=f"2026-12-0{i + 1}T10:00:00+08:00")
            self.attempt(did, 1, "acc/m1", end_state="done", verify_outcome="merged", latency_ms=10)

    def test_send_and_ledger_and_idempotent(self):
        m = self.mock()
        self.seed(2)
        code, out, err = self.run_tool(url=m.url)
        self.assertEqual(code, 0, err)
        self.assertIn("sent 2, skipped 0 (already sent or not final), failed 0", out)
        self.assertEqual(len(m.requests), 2)
        path, headers, body = m.requests[0]
        self.assertEqual(path, "/v1/outcome")
        self.assertEqual(headers["Authorization"], "Bearer " + TOKEN)
        self.assertEqual(body["signal"], "tests_passed")
        rows = self.sql("SELECT key, http_status, result FROM systemone_outbox_sent ORDER BY key")
        self.assertEqual(rows, [("d1:1:tests_passed", 200, "recorded"), ("d2:1:tests_passed", 200, "recorded")])
        code, out, _ = self.run_tool(url=m.url)  # re-run
        self.assertEqual(code, 0)
        self.assertEqual(len(m.requests), 2)
        self.assertIn("sent 0, skipped 2", out)

    def test_dry_run_skips_already_sent(self):
        m = self.mock()
        self.seed(1)
        self.run_tool(url=m.url)
        self.assertEqual(self.dry(), [])

    def test_not_final_retried_later(self):
        m = self.mock()
        self.decision("d1")
        self.attempt("d1", 1, "acc/m1", end_state="running")
        code, out, _ = self.run_tool(url=m.url)
        self.assertEqual(code, 0)
        self.assertEqual(len(m.requests), 0)
        self.assertIn("sent 0, skipped 1", out)
        self.sql("UPDATE decision_attempts SET end_state='done', verify_outcome='merged'")
        self.run_tool(url=m.url)
        self.assertEqual(len(m.requests), 1)

    def test_401_stops_immediately(self):
        m = self.mock([401])
        self.seed(3)
        code, out, err = self.run_tool(url=m.url)
        self.assertEqual(code, 3)
        self.assertEqual(len(m.requests), 1)
        self.assertEqual(self.sql("SELECT count(*) FROM systemone_outbox_sent"), [(0,)])
        self.assertNotIn(TOKEN, out + err)

    def test_403_stops_immediately(self):
        m = self.mock([403])
        self.seed(2)
        code, _, _ = self.run_tool(url=m.url)
        self.assertEqual((code, len(m.requests)), (3, 1))

    def test_5xx_bounded_retry_then_success(self):
        m = self.mock([503, 500, 200])
        self.seed(1)
        code, out, _ = self.run_tool("--retries", "2", url=m.url)
        self.assertEqual((code, len(m.requests)), (0, 3))
        self.assertIn("sent 1,", out)

    def test_5xx_exhausted_no_ledger_exit4_after_three(self):
        m = self.mock([500])
        self.seed(5)
        code, out, err = self.run_tool("--retries", "1", url=m.url)
        self.assertEqual(code, 4)
        self.assertEqual(len(m.requests), 3 * 2)  # 3 consecutive failures x (1 + 1 retry)
        self.assertEqual(self.sql("SELECT count(*) FROM systemone_outbox_sent"), [(0,)])
        self.assertIn("failed 3", out)

    def test_5xx_single_failure_exit1_continue(self):
        m = self.mock([500, 200])  # first request fails (retries=0), the rest succeed
        self.seed(3)
        code, out, _ = self.run_tool("--retries", "0", url=m.url)
        self.assertEqual(code, 1)
        self.assertIn("sent 2, skipped 0 (already sent or not final), failed 1", out)
        self.assertEqual(self.sql("SELECT count(*) FROM systemone_outbox_sent"), [(2,)])
        # next run resends only the one that failed
        m.statuses = [200]
        code, out, _ = self.run_tool(url=m.url)
        self.assertEqual(code, 0)
        self.assertIn("sent 1, skipped 2", out)

    def test_connection_refused_exit4(self):
        self.seed(4)
        code, out, err = self.run_tool("--retries", "0", "--timeout", "1", url="http://127.0.0.1:1")
        self.assertEqual(code, 4)
        self.assertEqual(self.sql("SELECT count(*) FROM systemone_outbox_sent"), [(0,)])

    def test_422_recorded_rejected_not_resent(self):
        m = self.mock([422, 200])
        self.seed(2)
        code, out, err = self.run_tool(url=m.url)
        self.assertEqual(code, 1)
        self.assertEqual(len(m.requests), 2)  # no retry of the 422, continued with next
        self.assertIn("sent 1, skipped 0 (already sent or not final), failed 1", out)
        rows = self.sql("SELECT key, http_status, result FROM systemone_outbox_sent ORDER BY key")
        self.assertEqual(rows[0], ("d1:1:tests_passed", 422, "rejected"))
        code, out, _ = self.run_tool(url=m.url)
        self.assertEqual((code, len(m.requests)), (0, 2))
        self.assertIn("sent 0, skipped 2", out)

    def test_token_never_leaks(self):
        m = self.mock([200, 422, 500])
        self.seed(3)
        code, out, err = self.run_tool("--verbose", "--retries", "0", url=m.url)
        self.assertNotIn(TOKEN, out + err)
        self.assertEqual(self.sql("SELECT * FROM systemone_outbox_sent WHERE key||sent_at||ifnull(result,'') LIKE ?",
                                  ("%" + TOKEN + "%",)), [])
        c = sqlite3.connect(self.db)
        dump = "\n".join(c.iterdump())
        c.close()
        self.assertNotIn(TOKEN, dump)

    def test_token_env_name(self):
        m = self.mock()
        self.seed(1)
        os.environ["MY_TOK"] = "other-token"
        self.run_tool("--token-env", "MY_TOK", url=m.url)
        self.assertEqual(m.requests[0][1]["Authorization"], "Bearer other-token")

    def test_base_url_from_env_and_required(self):
        self.seed(1)
        code, _, err = self.run_tool(base=False)
        self.assertEqual(code, 2)
        self.assertIn("--base-url", err)
        m = self.mock()
        os.environ["SYSTEMONE_URL"] = m.url
        code, _, _ = self.run_tool(base=False)
        self.assertEqual((code, len(m.requests)), (0, 1))

    def test_nanopi_tables_untouched(self):
        m = self.mock()
        self.seed(1)
        self.decision("d9", archive="/a")
        self.rating("/a", "solved", "user")
        tables = ("decisions", "decision_attempts", "ratings")
        before = [self.sql(f"SELECT * FROM {t}") for t in tables]
        self.run_tool(url=m.url)
        self.assertEqual(before, [self.sql(f"SELECT * FROM {t}") for t in tables])


class RevisionTests(Base):
    def test_revision_reported_again(self):
        m = self.mock()
        self.decision("d1", archive="/a")
        self.attempt("d1", 1, "acc/m1", end_state="stopped")
        self.rating("/a", "not_solved", "user", revised=0)
        self.run_tool(url=m.url)
        self.assertEqual(len(m.requests), 1)
        self.assertFalse(m.requests[0][2]["success"])
        self.run_tool(url=m.url)
        self.assertEqual(len(m.requests), 1)
        # revise the rating in place, as nanopi does
        self.sql("UPDATE ratings SET verdict='solved', updated_at='2026-12-06T09:00:00+08:00', revised_count=1")
        code, out, _ = self.run_tool(url=m.url)
        self.assertEqual(len(m.requests), 2)
        self.assertTrue(m.requests[1][2]["success"])
        keys = [r[0] for r in self.sql("SELECT key FROM systemone_outbox_sent ORDER BY key")]
        self.assertEqual(keys, ["d1:1:user_feedback", "d1:1:user_feedback:r1"])
        self.run_tool(url=m.url)
        self.assertEqual(len(m.requests), 2)


class FilterTests(Base):
    def seed3(self):
        for i, day in enumerate(("2026-11-30", "2026-12-02", "2026-12-04"), 1):
            self.decision(f"d{i}", created=f"{day}T10:00:00+08:00")
            self.attempt(f"d{i}", 1, "acc/m1", end_state="done", verify_outcome="merged")

    def test_since(self):
        self.seed3()
        self.assertEqual([p["decision_id"] for p in self.dry("--since", "2026-12-02")], ["d2", "d3"])
        self.assertEqual([p["decision_id"] for p in self.dry("--since", "2026-12-03")], ["d3"])

    def test_bad_since(self):
        code, _, err = self.run_tool("--since", "12/02/2026", "--dry-run", base=False)
        self.assertEqual(code, 2)

    def test_limit(self):
        self.seed3()
        self.assertEqual(len(self.dry("--limit", "2")), 2)
        m = self.mock()
        code, out, _ = self.run_tool("--limit", "1", url=m.url)
        self.assertEqual((code, len(m.requests)), (0, 1))
        self.run_tool("--limit", "1", url=m.url)  # next run takes the next unsent one
        self.assertEqual({r[2]["decision_id"] for r in m.requests}, {"d1", "d2"})


class SchemaTests(Base):
    def test_old_version_refused(self):
        self.sql("PRAGMA user_version = 2")
        code, out, err = self.run_tool(url="http://127.0.0.1:1")
        self.assertEqual(code, 2)
        self.assertIn("too old", err)
        self.assertEqual(self.sql("SELECT name FROM sqlite_master WHERE name='systemone_outbox_sent'"), [])

    def test_missing_table_refused(self):
        self.sql("DROP TABLE decision_attempts")
        code, _, err = self.run_tool(url="http://127.0.0.1:1")
        self.assertEqual(code, 2)
        self.assertIn("decision_attempts", err)

    def test_missing_db(self):
        os.remove(self.db)
        code, _, err = self.run_tool("--dry-run", base=False)
        self.assertEqual(code, 2)
        self.assertIn("not found", err)
        self.assertFalse(os.path.exists(self.db))

    def test_default_db_honors_nanopi_home(self):
        os.environ["NANOPI_HOME"] = "/x/y"
        self.assertEqual(ss.default_db_path(), "/x/y/feedback/ratings.db")


if __name__ == "__main__":
    unittest.main()
