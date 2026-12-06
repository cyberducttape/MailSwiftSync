#!/usr/bin/env python3
"""Fail when a cargo-deny advisory exception has no active review deadline."""

from __future__ import annotations

import datetime as dt
import pathlib
import re
import sys
import tomllib


POLICY = pathlib.Path(__file__).resolve().parents[1] / "deny.toml"
DEADLINE = re.compile(r"\breview by (\d{4}-\d{2}-\d{2})\b")


def main() -> int:
    advisories = tomllib.loads(POLICY.read_text(encoding="utf-8"))["advisories"]
    today = dt.datetime.now(dt.timezone.utc).date()
    failures = []
    for exception in advisories.get("ignore", []):
        advisory_id = exception.get("id", "unknown advisory")
        match = DEADLINE.search(exception.get("reason", ""))
        if match is None:
            failures.append(f"{advisory_id}: add a 'review by YYYY-MM-DD' deadline")
            continue
        deadline = dt.date.fromisoformat(match.group(1))
        if deadline <= today:
            failures.append(f"{advisory_id}: review deadline {deadline} has passed")
    if failures:
        print("Advisory exception review is due:", file=sys.stderr)
        print("\n".join(f"- {failure}" for failure in failures), file=sys.stderr)
        return 1
    print(f"All {len(advisories.get('ignore', []))} advisory exceptions have future review deadlines.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
