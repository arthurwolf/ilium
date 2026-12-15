"""Bounded Codex goal queries, executed only inside a read-only sandbox.

The parent must pin the database and WAL files, close inherited descriptors,
verify session ownership and validate every response before using it. No
provider path, request, database error or objective is written to stderr.

Without arguments the program answers one request read from stdin and exits.
With `--serve` it answers one request line per query until stdin closes:
each reply is one line, either the JSON result or `null` when that request has
no valid answer. A fresh read-only connection is opened per request, so no
snapshot or lock is held between queries. The worker exits by itself between
queries once it has used half of its CPU limit or served many requests, and
the parent then starts a new one.
"""

import json
import resource
import sqlite3
import sys

MAX_REQUEST = 1024
MAX_RESPONSE = 8388608
MAX_SERVED = 512
CPU_RECYCLE_SECONDS = 2.5


def answer(request):
    """Return the encoded result for one request, or None when it is invalid."""
    if len(request) > MAX_REQUEST:
        return None
    thread_id = json.loads(request)["thread_id"]
    if not isinstance(thread_id, str) or not 1 <= len(thread_id) <= 128:
        return None
    # The sandbox exposes only pinned, read-only files at this fixed path.
    database = sqlite3.connect("file:/goal/goals_1.sqlite?mode=ro", uri=True, timeout=0.1)
    try:
        database.execute("PRAGMA query_only=ON")
        database.execute("BEGIN")
        version = database.execute("PRAGMA user_version").fetchone()[0]
        migrations = database.execute(
            "SELECT version, success, hex(checksum) FROM _sqlx_migrations ORDER BY version LIMIT 3"
        ).fetchall()
        columns = database.execute("PRAGMA table_info(thread_goals)").fetchall()
        if len(columns) > 32:
            return None
        rows = database.execute(
            "SELECT thread_id, status, objective FROM thread_goals WHERE thread_id = ? LIMIT 2",
            (thread_id,),
        ).fetchall()
        if len(rows) > 1:
            return None
        if rows and (not isinstance(rows[0][2], str) or len(rows[0][2].encode("utf-8")) > 1048576):
            return None
        result = {"user_version": version, "migrations": migrations, "columns": columns, "rows": rows}
        # ensure_ascii and compact separators never emit a raw newline, so one
        # result is always exactly one line in serve mode.
        encoded = json.dumps(result, ensure_ascii=True, separators=(",", ":")).encode("ascii")
        if len(encoded) > MAX_RESPONSE:
            return None
        return encoded
    finally:
        database.close()


def answer_once():
    encoded = answer(sys.stdin.buffer.read(MAX_REQUEST + 1))
    if encoded is None:
        return 1
    sys.stdout.buffer.write(encoded)
    return 0


def serve():
    served = 0
    while True:
        line = sys.stdin.buffer.readline(MAX_REQUEST + 2)
        if not line:
            return 0
        if not line.endswith(b"\n") or len(line) > MAX_REQUEST + 1:
            return 1
        try:
            encoded = answer(line[:-1])
        except (OSError, ValueError, KeyError, TypeError, sqlite3.Error):
            encoded = None
        sys.stdout.buffer.write((b"null" if encoded is None else encoded) + b"\n")
        sys.stdout.buffer.flush()
        served += 1
        usage = resource.getrusage(resource.RUSAGE_SELF)
        if served >= MAX_SERVED or usage.ru_utime + usage.ru_stime >= CPU_RECYCLE_SECONDS:
            return 0


if __name__ == "__main__":
    try:
        sys.exit(serve() if sys.argv[1:] == ["--serve"] else answer_once())
    except (OSError, ValueError, KeyError, TypeError, sqlite3.Error):
        sys.exit(1)
