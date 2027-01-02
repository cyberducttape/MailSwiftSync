#!/usr/bin/env python3
"""Compare SQLite ledgers before and after a program upgrade.

Usage:
  ledger-upgrade-check.py record OUT.json LEDGER...
  ledger-upgrade-check.py compare BEFORE.json

`record` works on private copies, so it never checkpoints or changes a ledger.
`compare` requires a newer schema, a healthy database, no lost row in any
table that existed before, and a healthy backup holding the old contents.
Running-process records are exempt: recovery clears those of dead processes.
"""

from __future__ import annotations

import json
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path

TRANSIENT_TABLES = {"active_processes"}


def inspect(ledger: Path) -> dict:
    with tempfile.TemporaryDirectory() as scratch:
        copy = Path(scratch) / "ledger.db"
        for suffix in ("", "-wal"):
            source = Path(f"{ledger}{suffix}")
            if source.exists():
                shutil.copyfile(source, f"{copy}{suffix}")
        connection = sqlite3.connect(copy)
        try:
            tables = [
                row[0]
                for row in connection.execute(
                    "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'"
                )
            ]
            return {
                "schema": connection.execute("PRAGMA user_version").fetchone()[0],
                "integrity": connection.execute("PRAGMA integrity_check").fetchone()[0],
                "foreign_keys": len(connection.execute("PRAGMA foreign_key_check").fetchall()),
                "rows": {
                    table: connection.execute(f'SELECT count(*) FROM "{table}"').fetchone()[0]
                    for table in tables
                },
            }
        finally:
            connection.close()


def problems(ledger: Path, before: dict) -> list[str]:
    found: list[str] = []
    after = inspect(ledger)
    if after["schema"] <= before["schema"]:
        found.append(f"schema is {after['schema']}, was {before['schema']}")
    if after["integrity"] != "ok" or after["foreign_keys"]:
        found.append(f"unhealthy: {after['integrity']}, {after['foreign_keys']} foreign key errors")
    for table, rows in before["rows"].items():
        kept = after["rows"].get(table)
        if kept is None:
            found.append(f"table {table} is gone ({rows} rows)")
        elif kept < rows and table not in TRANSIENT_TABLES:
            found.append(f"table {table} went from {rows} to {kept} rows")
    backups = sorted(ledger.parent.glob(f"{ledger.name}.pre-migrate-v*.db"))
    if len(backups) != 1:
        found.append(f"expected one pre-upgrade backup, found {len(backups)}")
    for backup in backups:
        if inspect(backup) != before:
            found.append(f"backup {backup.name} does not hold the old contents")
    print(
        f"{ledger.name}: schema {before['schema']} -> {after['schema']}, "
        f"{sum(before['rows'].values())} rows in {len(before['rows'])} tables before"
    )
    return found


def main(argv: list[str]) -> int:
    if len(argv) >= 4 and argv[1] == "record":
        report = {str(Path(name).resolve()): inspect(Path(name)) for name in argv[3:]}
        for name, state in report.items():
            if state["integrity"] != "ok" or state["foreign_keys"]:
                raise SystemExit(f"{name} is already damaged before the upgrade: {state}")
        Path(argv[2]).write_text(json.dumps(report, indent=2), encoding="utf-8")
        return 0
    if len(argv) == 3 and argv[1] == "compare":
        failed = False
        for name, before in json.loads(Path(argv[2]).read_text(encoding="utf-8")).items():
            for problem in problems(Path(name), before):
                failed = True
                print(f"FAIL: {name}: {problem}", file=sys.stderr)
        return 1 if failed else 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
