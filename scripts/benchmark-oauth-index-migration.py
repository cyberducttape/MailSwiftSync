#!/usr/bin/env python3
"""Measure the schema-41 upgrade that builds the OAuth snapshot index.

Synthetic v41 ledgers are generated in a private work directory and upgraded
with each given binary. Linux only. No real accounts or keyring are used.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid
from pathlib import Path

MIB = 2**20


def probe_command(binary: Path, ledger: Path) -> list[str]:
    # An unknown wave makes the command fail after the read-write open, so the
    # probe covers the automatic backup and the migration and nothing else.
    return [str(binary), "wave", str(ledger), "approve", "no-such-wave", "benchmark"]


def isolated_environment(work: Path) -> dict[str, str]:
    home = work / "home"
    return dict(
        os.environ,
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / "config"),
        XDG_DATA_HOME=str(home / "data"),
    )


def snapshot(index: int, mailbox: int, size: int) -> str:
    credential = uuid.UUID(int=(4 << 76) | (8 << 60) | mailbox)
    text = (
        "dry_run = false\n[profile]\n"
        f'source_user = "u{index}@a.test"\n'
        'source_credential_id = ""\ndestination_credential_id = ""\n'
        f'source_oauth_refresh_credential_id = "mailswiftsync-source-u{mailbox}-{credential}"\n'
    )
    while len(text) < size - 90:
        text += f'padding_{len(text)} = "{"v" * 60}"\n'
    return text


def generate(binary: Path, work: Path, mailboxes: int, runs: int, size: int) -> Path:
    directory = work / "source"
    directory.mkdir(mode=0o700)
    ledger = directory / "state.db"
    created = subprocess.run(
        probe_command(binary, ledger),
        env=isolated_environment(work),
        capture_output=True,
        text=True,
    )
    if not ledger.exists():
        raise SystemExit(f"could not create a ledger: {created.stderr}")
    connection = sqlite3.connect(ledger)
    # Schema 41 is the current layout without the derived OAuth index.
    connection.executescript(
        """PRAGMA synchronous=OFF;
        DROP TRIGGER run_oauth_snapshot_index_insert;
        DROP TRIGGER run_oauth_snapshot_index_update;
        DROP TABLE run_oauth_credential_refs;
        DROP TABLE run_oauth_snapshot_index;
        PRAGMA user_version=41;"""
    )
    connection.execute(
        "INSERT INTO projects(id,name,source_endpoint,destination_endpoint,phase)"
        " VALUES('p','benchmark','source','destination','migration')"
    )
    connection.executemany(
        "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,"
        "destination_identity,state) VALUES(?,'p',?,?,?,'completed')",
        (
            (f"j{i:07}", f"u{i}@a.test", f"u{i}@b.test", f"u{i}@b.test")
            for i in range(mailboxes)
        ),
    )
    # Run IDs are scattered like the random UUIDs used in production.
    connection.executemany(
        "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status)"
        " VALUES(?,'p',?,'imapsync','migration',?,'completed')",
        (
            (
                str(uuid.UUID(int=i * 0x9E3779B97F4A7C15F39CC0605CEDC835 % (1 << 128))),
                f"j{i % mailboxes:07}",
                snapshot(i, i % mailboxes, size),
            )
            for i in range(runs)
        ),
    )
    connection.commit()
    connection.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    connection.close()
    return ledger


def fresh_copy(source: Path, work: Path) -> Path:
    directory = work / "upgrade"
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir(mode=0o700)
    ledger = directory / "state.db"
    shutil.copyfile(source, ledger)
    ledger.chmod(0o600)
    os.sync()
    return ledger


def scalar(ledger: Path, query: str) -> object:
    connection = sqlite3.connect(ledger)
    try:
        return connection.execute(query).fetchone()[0]
    finally:
        connection.close()


def measure(binary: Path, source: Path, work: Path, runs: int) -> dict[str, object]:
    ledger = fresh_copy(source, work)
    stop = threading.Event()
    peak = {"wal": 0, "disk": 0}
    busy: list[float] = []

    def watch() -> None:
        connection = sqlite3.connect(ledger, timeout=0, isolation_level=None)
        while not stop.is_set():
            total = 0
            for path in ledger.parent.iterdir():
                try:
                    size = path.stat().st_size
                except FileNotFoundError:
                    continue
                total += size
                if path.name == "state.db-wal":
                    peak["wal"] = max(peak["wal"], size)
            peak["disk"] = max(peak["disk"], total)
            try:
                connection.execute("BEGIN IMMEDIATE")
                connection.execute("ROLLBACK")
            except sqlite3.OperationalError:
                busy.append(time.monotonic())
            time.sleep(0.02)
        connection.close()

    watcher = threading.Thread(target=watch)
    watcher.start()
    started = time.monotonic()
    process = subprocess.Popen(
        probe_command(binary, ledger),
        env=isolated_environment(work),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    _, status, usage = os.wait4(process.pid, 0)
    process.returncode = os.waitstatus_to_exitcode(status)
    elapsed = time.monotonic() - started
    stop.set()
    watcher.join()
    version = scalar(ledger, "PRAGMA user_version")
    if version == 41:
        raise SystemExit(f"{binary} did not upgrade the ledger")
    parsed = scalar(ledger, "SELECT count(*) FROM run_oauth_snapshot_index WHERE parse_status=1")
    references = scalar(ledger, "SELECT count(*) FROM run_oauth_credential_refs")
    if (parsed, references) != (runs, runs):
        raise SystemExit(f"incomplete index: {parsed} parsed, {references} references")
    return {
        "binary": str(binary),
        "schema": version,
        "ledger_mib": round(source.stat().st_size / MIB, 1),
        "elapsed_s": round(elapsed, 2),
        "write_lock_s": round(busy[-1] - busy[0], 2) if busy else 0,
        "peak_rss_mib": round(usage.ru_maxrss / 1024, 1),
        "peak_wal_mib": round(peak["wal"] / MIB, 1),
        "peak_disk_mib": round(peak["disk"] / MIB, 1),
    }


def interrupt(binary: Path, source: Path, work: Path, delay: float) -> dict[str, object]:
    ledger = fresh_copy(source, work)
    environment = isolated_environment(work)
    runs = scalar(ledger, "SELECT count(*) FROM runs")
    process = subprocess.Popen(
        probe_command(binary, ledger),
        env=environment,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(delay)
    interrupted = process.poll() is None
    process.send_signal(signal.SIGKILL)
    process.wait()
    after_kill = scalar(ledger, "PRAGMA user_version")
    integrity = scalar(ledger, "PRAGMA quick_check")
    subprocess.run(probe_command(binary, ledger), env=environment, capture_output=True)
    references = scalar(ledger, "SELECT count(*) FROM run_oauth_credential_refs")
    if integrity != "ok" or references != runs:
        raise SystemExit("the interrupted ledger did not recover")
    return {
        "killed_after_s": delay,
        "was_running": interrupted,
        "schema_after_kill": after_kill,
        "schema_after_reopen": scalar(ledger, "PRAGMA user_version"),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, action="append", required=True)
    parser.add_argument("--mailboxes", type=int, default=10_000)
    parser.add_argument("--runs", type=int, default=10_000)
    parser.add_argument("--snapshot-bytes", type=int, default=5120)
    parser.add_argument("--repetitions", type=int, default=1)
    parser.add_argument("--kill-after", type=float, action="append", default=[])
    parser.add_argument("--work-parent", type=Path, help="disk-backed parent directory")
    args = parser.parse_args()
    if min(args.mailboxes, args.runs, args.snapshot_bytes, args.repetitions) < 1:
        parser.error("sizes and repetitions must be positive")
    binaries = [binary.resolve(strict=True) for binary in args.binary]
    with tempfile.TemporaryDirectory(prefix="mss-oauth-index-", dir=args.work_parent) as name:
        work = Path(name)
        source = generate(binaries[0], work, args.mailboxes, args.runs, args.snapshot_bytes)
        for _ in range(args.repetitions):
            for binary in binaries:
                print(json.dumps(measure(binary, source, work, args.runs)), flush=True)
        for delay in args.kill_after:
            print(json.dumps(interrupt(binaries[-1], source, work, delay)), flush=True)


if __name__ == "__main__":
    main()
