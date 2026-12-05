#!/usr/bin/env python3
"""Report nanopi's locally recorded SystemOne decision outcomes to the decision service.

Standalone, Python 3 standard library only. Reads the ratings database described in
docs/systemone.md (schema v3+), POSTs one outcome per reportable event to
`<base-url>/v1/outcome`, and keeps its own ledger table `systemone_outbox_sent` in the
same database so re-runs never resend. nanopi's own tables are never modified.

Exit codes: 0 ok, 1 some rows failed/rejected, 2 config/DB/schema error,
3 auth error (401/403), 4 service unreachable.
"""
from __future__ import annotations

import argparse
import datetime as dt
import http.client
import json
import os
import sqlite3
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

EXIT_OK, EXIT_FAILED, EXIT_CONFIG, EXIT_AUTH, EXIT_DOWN = 0, 1, 2, 3, 4
MIN_SCHEMA = 3
REQUIRED_TABLES = ("decisions", "decision_attempts", "ratings")
MAX_CONSECUTIVE_TRANSPORT_FAILURES = 3
BUSY_TIMEOUT_MS = 5000
MAX_BACKOFF = 8.0

LEDGER_DDL = (
    "CREATE TABLE IF NOT EXISTS systemone_outbox_sent ("
    "key TEXT PRIMARY KEY, sent_at TEXT NOT NULL, http_status INTEGER, result TEXT)"
)

VERDICT_SUCCESS = {
    "solved": True,
    "not_solved": False,
    "solved_with_regressions": False,
    "unsure": None,
}
FINAL_BY_VERIFY = {
    ("done", "merged"): ("tests_passed", True),
    ("done", "removed"): ("tests_passed", True),
    ("done", "verify_failed"): ("tests_passed", False),
    ("done", "conflict"): ("tests_passed", False),
}
FINAL_BY_STATE = {
    "failed": ("retry", False),
    "limit_reached": ("retry", False),
    "interrupted": ("retry", False),
}


class ConfigError(Exception):
    pass


# --------------------------------------------------------------------------- DB


def default_db_path() -> str:
    home = os.environ.get("NANOPI_HOME") or os.path.join(os.path.expanduser("~"), ".nanopi")
    return os.path.join(home, "feedback", "ratings.db")


def open_db(path: str, read_only: bool) -> sqlite3.Connection:
    if not os.path.isfile(path):
        raise ConfigError(f"database not found: {path}")
    uri = "file:" + urllib.parse.quote(os.path.abspath(path)) + ("?mode=ro" if read_only else "?mode=rw")
    try:
        conn = sqlite3.connect(uri, uri=True, timeout=BUSY_TIMEOUT_MS / 1000)
        conn.execute(f"PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}")
        conn.row_factory = sqlite3.Row
        check_schema(conn)
    except sqlite3.Error as e:
        raise ConfigError(f"cannot open database {path}: {e}")
    except ConfigError:
        conn.close()
        raise
    return conn


def check_schema(conn: sqlite3.Connection) -> None:
    version = conn.execute("PRAGMA user_version").fetchone()[0]
    if version < MIN_SCHEMA:
        raise ConfigError(
            f"database schema v{version} is too old: need user_version >= {MIN_SCHEMA} "
            "(run a current nanopi once so it migrates the database)"
        )
    have = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    missing = [t for t in REQUIRED_TABLES if t not in have]
    if missing:
        raise ConfigError("database is missing required table(s): " + ", ".join(missing))


def table_columns(conn: sqlite3.Connection, table: str) -> set[str]:
    return {r[1] for r in conn.execute(f"PRAGMA table_info({table})")}


def ledger_exists(conn: sqlite3.Connection) -> bool:
    return conn.execute(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='systemone_outbox_sent'"
    ).fetchone() is not None


def load_sent_keys(conn: sqlite3.Connection) -> set[str]:
    if not ledger_exists(conn):
        return set()
    return {r[0] for r in conn.execute("SELECT key FROM systemone_outbox_sent")}


def load_ratings(conn: sqlite3.Connection) -> dict[str, dict]:
    """Latest rating per archive_dir."""
    cols = table_columns(conn, "ratings")
    for need in ("archive_dir", "verdict", "rater"):
        if need not in cols:
            raise ConfigError(f"ratings table lacks column {need}")
    sel = ["archive_dir", "verdict", "rater"]
    sel.append("revised_count" if "revised_count" in cols else "0 AS revised_count")
    order = []
    if "updated_at" in cols:
        order.append("updated_at")
    order.append("id" if "id" in cols else "rowid")
    sql = f"SELECT {', '.join(sel)} FROM ratings WHERE archive_dir IS NOT NULL ORDER BY {', '.join(order)}"
    out: dict[str, dict] = {}
    for r in conn.execute(sql):  # ascending, so the latest row wins
        out[r["archive_dir"]] = {
            "verdict": r["verdict"],
            "rater": r["rater"] or "",
            "revised_count": r["revised_count"] or 0,
        }
    return out


# ------------------------------------------------------------- payload building


def build_for_decision(dec, attempts, rating):
    """Return (items, not_final) where items = [(key, payload)]; not_final counts skipped final outcomes."""
    items: list[tuple[str, dict]] = []
    not_final = 0
    did = dec["decision_id"]

    def make(idx, signal, success, model, latency, escalated_from, suffix=""):
        p = {"decision_id": did, "model_used": model, "success": success, "signal": signal}
        if latency is not None:
            p["latency_ms"] = latency
        if escalated_from:
            p["escalated_from"] = escalated_from
        return f"{did}:{idx}:{signal}{suffix}", p

    attempts = sorted(attempts, key=lambda a: a["attempt_index"])
    last = attempts[-1] if attempts else None
    for a in attempts:
        idx = a["attempt_index"]
        if a["failure_kind"]:
            # Failed failover attempt: reported as an escalation failure. No further
            # outcome is derived from this attempt (it never produced a result).
            items.append(make(idx, "escalation", False, a["model_used"], a["latency_ms"], a["escalated_from"]))
            continue
        if a is not last:
            continue  # earlier attempt without failure_kind: nothing to say about it
        state, verify = a["end_state"], a["verify_outcome"]
        mapped = FINAL_BY_VERIFY.get((state, verify)) or FINAL_BY_STATE.get(state)
        if mapped is None:
            not_final += 1  # queued/running/NULL/stopped/done without verify outcome
        else:
            sig, ok = mapped
            items.append(make(idx, sig, ok, a["model_used"], a["latency_ms"], a["escalated_from"]))

    if rating is not None and rating["verdict"] in VERDICT_SUCCESS:
        rater = rating["rater"]
        signal = None
        if rater == "user":
            signal = "user_feedback"
        elif rater == "orchestrator" or rater.startswith("reviewer"):
            signal = "llm_judge"
        if signal:
            if last is not None:
                model, idx, lat, esc = last["model_used"], last["attempt_index"], last["latency_ms"], last["escalated_from"]
            else:
                model, idx, lat, esc = dec["chosen_model"], 0, None, None
            if model:
                rev = rating["revised_count"]
                suffix = f":r{rev}" if rev and rev > 0 else ""
                items.append(make(idx, signal, VERDICT_SUCCESS[rating["verdict"]], model, lat, esc, suffix))
    return items, not_final


def collect(conn, since: str | None):
    sql = (
        "SELECT decision_id, created_at, archive_dir, chosen_model FROM decisions"
        + (" WHERE created_at >= ?" if since else "")
        + " ORDER BY created_at, decision_id"
    )
    decs = conn.execute(sql, (since,) if since else ()).fetchall()
    ratings = load_ratings(conn)
    att_by: dict[str, list] = {}
    for a in conn.execute(
        "SELECT decision_id, attempt_index, model_used, escalated_from, failure_kind, latency_ms, "
        "end_state, verify_outcome FROM decision_attempts ORDER BY decision_id, attempt_index"
    ):
        att_by.setdefault(a["decision_id"], []).append(a)
    for d in decs:
        rating = ratings.get(d["archive_dir"]) if d["archive_dir"] else None
        yield build_for_decision(d, att_by.get(d["decision_id"], []), rating)


# ---------------------------------------------------------------------- network


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):  # never follow: would leak the token to another host
        return None


class Sender:
    def __init__(self, base_url, token, timeout, retries, backoff, log):
        self.url = base_url.rstrip("/") + "/v1/outcome"
        self.token = token
        self.timeout = timeout
        self.retries = max(0, retries)
        self.backoff = backoff
        self.log = log
        self.opener = urllib.request.build_opener(_NoRedirect)

    def _once(self, payload):
        """-> (status, body_json_or_None); raises OSError-like on transport failure."""
        data = json.dumps(payload).encode()
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if self.token:
            headers["Authorization"] = "Bearer " + self.token
        req = urllib.request.Request(self.url, data=data, headers=headers, method="POST")
        try:
            with self.opener.open(req, timeout=self.timeout) as r:
                status, raw = r.status, r.read()
        except urllib.error.HTTPError as e:
            status = e.code
            try:
                raw = e.read()
            except Exception:
                raw = b""
        try:
            body = json.loads(raw.decode("utf-8", "replace")) if raw else None
        except ValueError:
            body = None
        return status, body

    def send(self, payload):
        """-> ('ok'|'rejected'|'auth'|'unexpected'|'transport', status)"""
        attempt = 0
        while True:
            try:
                status, body = self._once(payload)
            except (urllib.error.URLError, OSError, TimeoutError, http.client.HTTPException) as e:
                status, body = None, None
                self.log(f"transport error: {type(e).__name__}")
            if status is not None:
                if 200 <= status < 300:
                    if isinstance(body, dict) and body.get("recorded") is True:
                        return "ok", status
                    self.log(f"HTTP {status} without recorded=true")
                    return "unexpected", status
                if status in (401, 403):
                    return "auth", status
                if 400 <= status < 500:
                    return "rejected", status
                if status < 500:
                    self.log(f"unexpected HTTP {status}")
                    return "unexpected", status
                self.log(f"HTTP {status}")
            if attempt >= self.retries:
                return "transport", status
            delay = min(MAX_BACKOFF, self.backoff * (2 ** attempt))
            attempt += 1
            self.log(f"retry {attempt}/{self.retries} in {delay:.1f}s")
            time.sleep(delay)


# ------------------------------------------------------------------------- main


def parse_args(argv):
    p = argparse.ArgumentParser(description="Report nanopi SystemOne outcomes to the decision service.")
    p.add_argument("--db", default=None, help="ratings.db path (default: $NANOPI_HOME/feedback/ratings.db or ~/.nanopi/feedback/ratings.db)")
    p.add_argument("--base-url", default=os.environ.get("SYSTEMONE_URL"), help="service base URL (default: $SYSTEMONE_URL)")
    p.add_argument("--token-env", default="SYSTEMONE_TOKEN", help="name of the env var holding the bearer token (default: SYSTEMONE_TOKEN)")
    p.add_argument("--dry-run", action="store_true", help="print payloads as JSON lines; send and write nothing")
    p.add_argument("--since", default=None, metavar="YYYY-MM-DD", help="only decisions created on/after this date")
    p.add_argument("--limit", type=int, default=None, metavar="N", help="process at most N unsent payloads")
    p.add_argument("--timeout", type=float, default=10.0, help="per-request timeout in seconds (default 10)")
    p.add_argument("--retries", type=int, default=2, help="retries for 5xx/timeout/connection errors (default 2)")
    p.add_argument("--backoff", type=float, default=0.5, help="initial retry backoff in seconds, doubled each retry, max 8 (default 0.5)")
    p.add_argument("--verbose", "-v", action="store_true", help="log progress to stderr")
    return p.parse_args(argv)


def safe_host(url: str) -> str:
    u = urllib.parse.urlsplit(url)
    return u.hostname + (f":{u.port}" if u.port else "") if u.hostname else "?"


def run(argv) -> int:
    conns: list[sqlite3.Connection] = []
    try:
        return _run(argv, conns)
    finally:
        for c in conns:
            c.close()


def _run(argv, conns) -> int:
    args = parse_args(argv)

    def err(msg):
        print(msg, file=sys.stderr)

    def vlog(msg):
        if args.verbose:
            print(msg, file=sys.stderr)

    since = None
    if args.since:
        try:
            since = dt.date.fromisoformat(args.since).isoformat()
        except ValueError:
            err(f"error: --since must be YYYY-MM-DD, got {args.since!r}")
            return EXIT_CONFIG
    if args.limit is not None and args.limit < 0:
        err("error: --limit must be >= 0")
        return EXIT_CONFIG
    if not args.dry_run:
        if not args.base_url:
            err("error: --base-url (or $SYSTEMONE_URL) is required")
            return EXIT_CONFIG
        u = urllib.parse.urlsplit(args.base_url)
        if u.scheme not in ("http", "https") or not u.hostname:
            err("error: --base-url must be an http(s) URL")
            return EXIT_CONFIG
    token = os.environ.get(args.token_env) or None
    if not args.dry_run and token is None:
        err(f"warning: ${args.token_env} is not set; sending without Authorization")

    db_path = args.db or default_db_path()
    try:
        conn = open_db(db_path, read_only=args.dry_run)
        conns.append(conn)
        if not args.dry_run:
            conn.execute(LEDGER_DDL)
            conn.commit()
        sent_keys = load_sent_keys(conn)
        decisions = list(collect(conn, since))
    except ConfigError as e:
        err(f"error: {e}")
        return EXIT_CONFIG
    except sqlite3.Error as e:
        err(f"error: database error: {e}")
        return EXIT_CONFIG

    sender = None
    if not args.dry_run:
        sender = Sender(args.base_url, token, args.timeout, args.retries, args.backoff, vlog)
        vlog(f"target: {safe_host(args.base_url)}")

    sent = skipped = failed = would = 0
    transport_streak = 0
    code = EXIT_OK
    processed = 0
    done = False
    for items, not_final in decisions:
        if done:
            break
        skipped += not_final
        for key, payload in items:
            if key in sent_keys:
                skipped += 1
                continue
            if args.limit is not None and processed >= args.limit:
                done = True
                break
            processed += 1
            if args.dry_run:
                print(json.dumps(payload, sort_keys=True))
                vlog(f"key {key}")
                would += 1
                continue
            outcome, status = sender.send(payload)
            vlog(f"{key} -> {outcome} ({status})")
            if outcome in ("ok", "rejected"):
                transport_streak = 0
                result = "recorded" if outcome == "ok" else "rejected"
                try:
                    conn.execute(
                        "INSERT OR IGNORE INTO systemone_outbox_sent(key, sent_at, http_status, result) VALUES (?,?,?,?)",
                        (key, dt.datetime.now().astimezone().isoformat(timespec="seconds"), status, result),
                    )
                    conn.commit()
                except sqlite3.Error as e:
                    err(f"error: cannot write ledger: {e}")
                    print(f"sent {sent}, skipped {skipped} (already sent or not final), failed {failed}")
                    return EXIT_CONFIG
                sent_keys.add(key)
                if outcome == "ok":
                    sent += 1
                else:
                    failed += 1
                    err(f"rejected by service (HTTP {status}): {key}")
            elif outcome == "auth":
                err(f"error: service refused credentials (HTTP {status}); check ${args.token_env}. Stopping.")
                print(f"sent {sent}, skipped {skipped} (already sent or not final), failed {failed}")
                return EXIT_AUTH
            elif outcome == "unexpected":
                transport_streak = 0
                failed += 1
                err(f"unexpected response (HTTP {status}): {key}")
            else:  # transport
                failed += 1
                transport_streak += 1
                if transport_streak >= MAX_CONSECUTIVE_TRANSPORT_FAILURES:
                    err(f"error: service unreachable or failing ({transport_streak} consecutive failures). Stopping.")
                    print(f"sent {sent}, skipped {skipped} (already sent or not final), failed {failed}")
                    return EXIT_DOWN
    if failed:
        code = EXIT_FAILED
    line = f"sent {sent}, skipped {skipped} (already sent or not final), failed {failed}"
    if args.dry_run:
        print(line + f" [dry-run: {would} payload(s) not sent]", file=sys.stderr)
    else:
        print(line)
    return code


def main() -> None:
    try:
        sys.exit(run(sys.argv[1:]))
    except KeyboardInterrupt:
        sys.exit(130)


if __name__ == "__main__":
    main()
