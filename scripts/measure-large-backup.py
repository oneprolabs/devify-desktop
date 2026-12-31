#!/usr/bin/env python3
"""Reproducible SQL microbenchmark, not a native/client or server throughput test."""
import json
import resource
import sqlite3
import statistics
import tempfile
import time
from pathlib import Path


def measure(run):
    wall, cpu = [], []
    for _ in range(7):
        start, process = time.perf_counter_ns(), time.process_time_ns()
        value = run()
        wall.append((time.perf_counter_ns() - start) / 1e6)
        cpu.append((time.process_time_ns() - process) / 1e6)
    return value, {
        "wall_p50_ms": round(statistics.median(wall), 2),
        "wall_p95_ms": round(max(wall), 2),  # Nearest rank, 7 samples.
        "cpu_p50_ms": round(statistics.median(cpu), 2),
    }


def sample(db, count, active):
    db.executescript("DELETE FROM head; DELETE FROM msg;")
    rows = range(1, count + 1)
    db.executemany("INSERT INTO head VALUES(?,?,100)", ((i, i) for i in rows))
    db.executemany("INSERT INTO msg VALUES(?,?,100,'synthetic')", ((i, i) for i in rows))
    db.executemany("INSERT INTO msg VALUES(?,?,100,'same second')", ((count + i, i) for i in rows if i > count - active))
    db.execute("UPDATE head SET last_pk=last_pk+? WHERE id>?", (count, count - active))
    db.commit()

    def deep(ids):
        result = []
        for i in ids:
            db.execute("SELECT at,id FROM msg WHERE chat=? ORDER BY at DESC,id DESC LIMIT 1", (i,)).fetchone()
            result.extend(db.execute("SELECT id,text FROM msg WHERE chat=? AND at>=100 ORDER BY at,id LIMIT 26", (i,)).fetchall())
        return {row for row in result if row[0] > count}  # Confirmed boundary rows deduplicate.

    def priority():
        changed = [i for i, marker in db.execute("SELECT id,last_pk FROM head") if marker != i]
        return deep(changed)

    prior, before = measure(lambda: deep(rows))
    result, after = measure(priority)
    assert prior == result and len(result) == active
    db.execute("UPDATE head SET last_pk=id")
    idle, idle_stats = measure(priority)
    assert not idle
    return {"selected": count, "active": active, "deep_before": count, "deep_after": active,
            "before": before, "priority": after, "unchanged": idle_stats,
            "process_peak_rss_raw": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="aimychats-208-sql-") as tmp:
        connection = sqlite3.connect(Path(tmp) / "synthetic.sqlite")
        connection.executescript("""
            CREATE TABLE head(id INTEGER PRIMARY KEY,last_pk INTEGER,at INTEGER);
            CREATE TABLE msg(id INTEGER PRIMARY KEY,chat INTEGER,at INTEGER,text TEXT);
            CREATE INDEX chat_time ON msg(chat,at,id);
        """)
        for size, changed_count in [(1000, 100), (10000, 100), (30000, 300)]:
            print(json.dumps(sample(connection, size, changed_count)))
