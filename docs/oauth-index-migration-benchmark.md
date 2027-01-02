# OAuth snapshot index upgrade benchmark

`scripts/benchmark-oauth-index-migration.py` measures the first open of a
schema-41 ledger, which creates the automatic backup and builds the index of
OAuth credential references held by historical run snapshots. It reports
elapsed time, peak process RSS, peak WAL and workspace disk usage, and how long
other writers were locked out (sampled every 20 ms). It also fails if any
snapshot is not indexed. This is an engineering measurement on synthetic data,
not a capacity guarantee.

```sh
cargo +1.92.0 build --locked --release --bin mailswiftsync
python3 scripts/benchmark-oauth-index-migration.py \
  --binary target/release/mailswiftsync \
  --mailboxes 100000 --runs 100000 --snapshot-bytes 5120 \
  --kill-after 8 --work-parent "$HOME/.cache"
```

Repeat `--binary` to compare builds. Use a disk-backed `--work-parent` with free
space of at least four times the ledger size.

## Memory target

Upgrade memory must not depend on the total size of historical snapshots. The
target is a peak RSS below 64 MiB for ledgers whose snapshots are each a few
kilobytes. Snapshots are read one at a time, and one larger than the 1 MiB
admission limit is marked uncertain without being loaded.

## Local measurement, 2027-01-01

| Field | Observed value |
|---|---|
| Before | `ffe941ca` (collected every pending snapshot in memory) |
| After | `8fa95651` (reads one snapshot at a time) |
| Host | Linux 7.3.11, Intel Core i7-7820HQ, 8 logical CPUs, 15,821 MiB RAM, btrfs on NVMe |
| Toolchain | Rust 1.92.0, release profile |
| Workload | One OAuth reference per run; random-order run IDs; 300k runs cover 100k mailboxes |

| Runs x snapshot | Ledger | Peak RSS before | Peak RSS after | Elapsed before | Elapsed after | Write lock before | Write lock after |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10k x 5 KiB | 55 MiB | 64 MiB | 19 MiB | 1.2 s | 1.1 s | 1.0 s | 1.0 s |
| 100k x 400 B | 77 MiB | not run | 27 MiB | not run | 5.4 s | not run | 4.6 s |
| 100k x 5 KiB | 549 MiB | 509 MiB | 27 MiB | 13.8 s | 14.0 s | 11.7 s | 11.9 s |
| 100k x 15 KiB | 1,591 MiB | not run | 27 MiB | not run | 84.5 s | not run | 70.4 s |
| 300k x 5 KiB | 1,616 MiB | 1,500 MiB | 25 MiB | 88.1 s | 119.3 s | 64.9 s | 54.4 s |

Peak WAL was 58 MiB at 100k runs and 158 MiB at 300k runs. Peak workspace disk
usage was a little over twice the ledger size, or 3.4 times for the smallest
snapshots, mostly because of the automatic backup.

The process was killed 4, 8 and 12 seconds into the 100k x 5 KiB upgrade. Each
time the ledger was still a valid schema-41 ledger with every run. The ledger
killed at 8 seconds was reopened and upgraded completely, and both of its
schema-41 backups passed `integrity_check`.

These figures came from a prototype of the script with the same workload and
probe.

## Parallel parsing, 2027-01-02

With the ledger in the page cache the upgrade is bound by CPU, not storage:
60k runs x 5 KiB took 6.8 s, of which 6.7 s was CPU time. Parsing each TOML
snapshot is most of the cost that grows with snapshot size. Snapshots are still
read in batches of at most 8 MiB, and each batch is now parsed on up to four
threads; all ledger access stays on one thread in one transaction.

Same host and workload as above, otherwise idle, alternating builds. Ranges
cover three repetitions at 100k runs and two at 300k.

| Runs x snapshot | Elapsed before | Elapsed after | Write lock before | Write lock after | Peak RSS after |
|---|---:|---:|---:|---:|---:|
| 100k x 5 KiB | 11.0-11.5 s | 7.6-7.9 s | 9.2-9.6 s | 5.8-6.1 s | 28 MiB |
| 300k x 5 KiB | 39.6-41.9 s | 27.8-30.8 s | 31.9-33.6 s | 20.6-23.0 s | 26 MiB |

Reading snapshots in storage order instead of run-ID order was also tried and
made no measurable difference on this host.

## Limitations

- The 100k and 300k cases ran once per build on a laptop with other work
  running. Elapsed differences between builds are not reliable at that size.
- Elapsed time grows faster than ledger size once the ledger is large. Other
  writers can be locked out for about a minute on a 1.6 GiB ledger.
- Each interrupted attempt can leave another full-size backup.
- Credential cleanup uses the same indexing code but was not timed separately.
- These are synthetic run histories, not provider or mailbox-copy evidence.
