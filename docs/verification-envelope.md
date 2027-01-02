# Verification envelope

This document separates implementation admission limits from measured scale
and provider qualification. A configured ceiling is not a claim that every
provider, mailbox shape, or host has been qualified at that size.

## Verification policy and claim boundaries

The product exposes evidence methods rather than three interchangeable
“verified” badges. This mapping clarifies Basic, Standard, and Forensic policy
tiers without overstating what each one proves:

| Policy tier | Current evidence method | Establishes | Does not establish |
| --- | --- | --- | --- |
| Basic | Aggregate/engine evidence | Observed folder, message, and byte totals within the engine's reported scope | Individual message identity, FLAGS fidelity, or message content equality |
| Standard | Per-message metadata reconciliation | Reconciled message identities and modeled metadata; FLAGS/keywords only where their evidence coverage is complete | RFC822 body or attachment equality |
| Forensic | Bounded body-hash verification, in addition to metadata pairing | SHA-256 equality of exact fetched RFC822 bytes for every message admitted to that run's complete bounded scope | A universal full-mailbox claim when any message is outside limits; provider qualification; unrelated mailbox state such as ACLs, subscriptions, or service behavior |

Forensic hashing does not normalize MIME or rewrite message content before
hashing: it compares the exact RFC822 byte sequence returned by each IMAP
server. Bodies are fetched only after metadata reconciliation establishes the
pairing. If a required body cannot be fetched, exceeds a configured limit, or
the total scope exceeds budget, the run fails closed or remains incomplete; it
must not be described as fully content-verified. “Forensic” is the UI policy
name, not a claim that every message in every mailbox was covered. Customer and
operator outputs must retain the explicit Level 3 “bounded content fingerprints”
label and coverage/exception counts.

**Before a run.** Testing the accounts counts each account's messages with one
`STATUS (MESSAGES)` per selectable folder (adding `SIZE` when the server
advertises RFC 8438 `STATUS=SIZE`), counting a message once per folder exactly
as verification does. The preflight “Verification capacity” row compares those
counts with the per-account message limit (3,000,000 when the run stages
verification in its ledger's private SQLite file, 1,000,000 otherwise) and,
for body-content
verification, the combined byte budget. Over a limit, the row is blocked and
says the mailbox will finish as “verification limit exceeded” rather than
verified; the transfer itself is not refused. Accounts with more than 5,000
selectable folders, a refused `STATUS`, or a census that runs past 30 seconds
show the capacity as not established, never as within limits. A passing row
also says what to plan for: the free disk the stage may need, at the observed
worst case of 808 bytes per staged record; the time to match records, at the
release-gated minimum of 20,000 per second; and, for body-content
verification, the bytes to read and how long that takes at 100 Mbit/s. Time
to fetch metadata depends on the servers and is not estimated.

A batch dry run shows the same row for every mailbox. After a mailbox passes
its dry run, each account is probed again and counted the same way. The row
is appended to the mailbox's dry-run result and recorded as a
`verification_capacity` event on its child run. A blocked row leaves the
mailbox `ready`, because the transfer itself is still allowed. An account
that cannot be probed, or a plan with plain IMAP on either side, gives an
unknown row. Dovecot rows pass, because Dovecot runs use engine evidence. The
`verification_capacity` counts in `status --summary` and the
`mailswiftsync_verification_capacity_mailboxes` gauge report the latest row
per mailbox.

| Mode | Enforced implementation envelope | Evidence currently available |
| --- | --- | --- |
| Metadata reconciliation | Up to 3,000,000 messages on each endpoint across all selectable folders on a durable stage, and 1,000,000 on an ephemeral one; up to 100,000 selectable folders and 32 MiB of folder inventory per endpoint. Fetch-page transient state has an estimated 256 MiB source/destination-pair budget. Durable runs stage mismatch rows and stream them into the ledger; ephemeral runs retain an estimated 64 MiB in-memory mismatch cap. Before scanning, every staged page, materialized reconciliation phase, and every 256 persisted mismatch rows, the stage filesystem must report at least 512 MiB free. | Release-mode durable SQLite reconciliation was measured at 100,000 messages per endpoint (200,000 staged records total) in 1.286 s on the synthetic benchmark, including about 2% changed-ID cases. This measures reconciliation, not IMAP fetching, report persistence, or provider qualification. No maximum aggregate metadata GiB value has been established; the 512 MiB floor is a last-resort high-watermark, not a full-workload disk estimate or reservation, and concurrent writers can race it. Operators still need target-host capacity planning and independent filesystem monitoring. |
| Body fingerprint proof | Durable SQLite-backed verification supports the general 3,000,000-message-per-endpoint durable limit; ephemeral in-memory verification retains a 100,000-message-per-endpoint ceiling. Each body is bounded by 8 MiB by default (configurable up to 2 GiB, within the total budget). Bodies are read without buffering them whole: each metadata page asks for the first 256 KiB of every body (`BODY.PEEK[]<0.262144>`), and a body that fills that prefix is continued with `BODY.PEEK[]<offset.4194304>` ranges into the same SHA-256, so memory holds at most one 4 MiB range per message, whatever its size. A range is accepted only for the requested message at the requested offset; a server that ignores ranges and returns the whole body is hashed from that body. Every tagged FETCH response remains capped at 64 MiB. Testing the accounts with body verification enabled counts, per account, the messages larger than the per-message bound (`EXAMINE` and `UID SEARCH LARGER` in every non-empty folder), and preflight blocks with that count before anything transfers, because those messages cannot be content-hashed and the mailbox would finish as "verification limit exceeded". The shared source-plus-destination hash-byte budget is 512 MiB by default and can be configured up to 8 GiB. Durable reconciliation uses staged indexes and bounded Rust batches, but its disk amplification and large-scale latency have not yet been qualified. | Bounded and fail-closed in code, but not production-scale or provider-qualified. The configured body-byte budget is independent of message count and does not establish a memory or disk-capacity guarantee. |

**Above 1,000,000 messages (2026-10-30).** One verification pass covers the
whole account, so wrong-folder detection and account-wide fingerprint
uniqueness mean exactly what they do below the old limit. The durable limit
is the largest size whose release benchmark (`scripts/benchmark-verification-scale.sh`,
typical shape, one workstation, nothing else running) met the 64 MiB
peak-RSS and 20,000 msg/s reconciliation budgets:

| Messages per side | Peak RSS | Reconcile rate | Peak stage bytes | Budget |
| ---: | ---: | ---: | ---: | --- |
| 1,000,000 | 20 MiB | 43,318/s | 1,092,691,152 | met |
| 2,000,000 | 21 MiB | 35,401/s | 2,222,212,072 | met |
| 3,000,000 | 17 MiB | 22,888/s | 3,355,203,296 | met |
| 5,000,000 | 17 MiB | 18,738/s | 5,631,878,752 | rate missed |
| 10,000,000 | 17 MiB | 16,863/s | 11,398,457,040 | rate missed |

Memory stays flat. The rate falls once the stage outgrows the page cache;
the 10M run still produced exact results (9,800,000 matched, all 200,000
seeded changes found). The opt-in test
`a_durable_stage_verifies_an_account_above_the_ephemeral_limit` drives
1,000,100 messages per side through the scripted IMAP server and the real
fetch path into a durable stage, reconciles them with 100% exact coverage,
and checks that an ephemeral stage still stops at 1,000,000. Real-provider
fetch time at this scale is not measured.

The free-space check runs before network scanning, each fetched-page commit,
major SQLite materialization phases, and every 256 persisted mismatch rows.
It runs between operations: an individual SQLite operation may consume space
before the next check. It does not reserve space or bound aggregate stage growth,
terminal evidence persistence, WAL/journal activity, or report export. Keep
monitoring the entire filesystem and leave capacity for those phases; the guard
reduces one failure mode but cannot guarantee that the disk will not fill.

The latest release-mode durable-stage benchmark on a local real-disk
workspace (100,000 synthetic messages per endpoint, typical distribution)
completed staging in 1.64 s and reconciliation in 1.87 s. It observed about
22 MiB peak RSS, a 102 MiB peak stage directory during reconciliation, a
9.3 MiB rollback-journal peak, and 14.4 MiB of reconciliation writes; the
restart reconciliation completed in 1.89 s. This is a repeatable engineering
measurement of SQLite reconciliation, not a provider qualification or a
10/50/100 GiB mailbox result. Hardware, filesystem, cache state, and message
distribution materially affect the numbers; run
`scripts/benchmark-verification-scale.sh` on the target storage before
setting a production mailbox envelope.

The scale script defaults to the typical distribution. To exercise adversarial
reconciliation shapes at a bounded size, set `MAILSWIFTSYNC_VERIFY_SIZES` and
`MAILSWIFTSYNC_VERIFY_SHAPES`, for example:

```sh
MAILSWIFTSYNC_VERIFY_SIZES="10000 100000" \
MAILSWIFTSYNC_VERIFY_SHAPES="duplicate_ids absent_ids mismatch_heavy" \
scripts/benchmark-verification-scale.sh
```

Each shape/size pair runs in a separate process and is reported and gated
independently. Available shapes are `typical`, `duplicate_ids`, `absent_ids`,
and `mismatch_heavy`. This broadens synthetic workload coverage; it does not
replace network/provider qualification or realistic end-to-end mailbox tests.

A second release-mode run on 2026-10-11 at commit
`061e8db9138edc7eac7957083cc7104f4d27dffd` used that script at 100,000 and
500,000 synthetic messages per endpoint. The host was Ubuntu 24.04 on an AMD
Ryzen 7 7735U (8 cores/16 threads), Rust 1.92.0, and a local ext4 filesystem on
NVMe. It was a shared interactive workstation, not an isolated benchmark
host, so these timings are illustrative rather than a hardware qualification.
At 100,000 per endpoint, staging took 1.707 s, reconciliation 1.874 s, peak
RSS was 22 MiB, and the stage directory peaked at 102,324,688 bytes. At
500,000 per endpoint, staging took 8.669 s, reconciliation 9.795 s (51,046
messages/s), peak RSS was 28 MiB, the stage directory peaked at 528,686,824
bytes, the rollback journal peaked at 50,224,872 bytes, and reconciliation
wrote 74,530,816 bytes. The 500,000 case compared flags for 490,000 messages
and recorded the fixture's intentional 10,000 changed-ID cases. This extends
the synthetic durable-reconciliation measurement to 500,000 records per side;
it still does not measure IMAP network fetching, a 50/100 GiB transfer,
provider behavior, or production-host performance. The current benchmark
does not estimate allocator-level allocation counts or establish a safe
aggregate stage-disk ceiling.

A follow-up run on the same host and commit exercised the configured
1,000,000-message-per-endpoint metadata ceiling. It staged in 20.145 s and
reconciled in 20.112 s (49,721 messages/s); flag comparison covered 980,000
unambiguous messages. Peak RSS was 34 MiB, the stage directory peaked at
1,061,770,424 bytes, the rollback journal peaked at 100,893,880 bytes, and
reconciliation wrote 157,138,944 bytes. The fixture recorded 20,000
intentional changed-ID cases. The test passed the script's 64 MiB RSS and
20,000 messages/s local thresholds. This demonstrates that this synthetic
workload reaches the software's 1M admission ceiling on the recorded host; it
does not establish capacity on other hosts, include network fetch or
report-commit costs, or justify relaxing any guard.

A fresh run of `scripts/benchmark-verification-scale.sh` at commit
`d15754a85b3c9e83dadcd1d165fe1e2b1a1d636e` on 2026-10-11 repeated the full
1,000 through 1,000,000 message-per-endpoint typical-shape matrix. All cases
passed the script's 64 MiB peak-RSS and 20,000 messages/s reconciliation
thresholds. On the 1M case, staging took 20.769 s; reconciliation took
22.120 s (45,207 messages/s); restart reconciliation took 22.328 s; and flag
comparison covered 980,000 unambiguous messages. Peak RSS was 35 MiB, peak
stage-directory size was 1,151,854,544 bytes, peak rollback journal was
100,894,672 bytes, and reconciliation wrote 157,106,176 bytes. The fixture
contained 20,000 intentional changed-ID cases. The shared host was an AMD
Ryzen 7 7735U workstation with Ubuntu 26.04.1 x86_64, Rust 1.92.0, and local
ext4 on NVMe. This remains synthetic durable SQLite reconciliation evidence:
it does not measure IMAP fetching, a complete migration, report-commit cost,
provider behavior, or a 10/50/100 GiB transfer, and does not establish a safe
aggregate disk ceiling or capacity on other hosts.

The benchmark implementation at that revision called the convenience
`detect_mismatches_from_stage` API, which materializes mismatch detail in
memory and has a separate 64 MiB evidence-detail cap. Live durable runs use
`reconcile_stage` and retain mismatch rows in SQLite. Therefore those recorded
timings/RSS are valid for the stated typical fixture (2% changed IDs), but are
not a measurement of the live durable mismatch-heavy path. The benchmark now
uses `reconcile_stage`; new results from that path must be used for capacity
claims about high-difference mailboxes.

At commit `bc72c8a93f9e27855b2a1a3d6533a6742023a45f`, the corrected benchmark
ran on the same shared Ryzen 7 7735U / Ubuntu 26.04.1 / Rust 1.92.0 / ext4-on-
NVMe workstation. Each case passed the harness's default 64 MiB peak-RSS and
20,000 messages/s reconciliation thresholds:

| Messages/endpoint | Shape | Reconcile rate | Peak RSS | Peak stage directory | Peak journal | Mismatch rows |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100,000 | duplicate IDs | 25,667/s | 21 MiB | 111,356,464 B | 9,779,760 B | 2,000 |
| 100,000 | absent IDs | 53,590/s | 22 MiB | 83,800,896 B | 7,107,392 B | 10,000 |
| 100,000 | mismatch-heavy | 23,424/s | 21 MiB | 105,626,136 B | 9,722,392 B | 60,000 |
| 500,000 | mismatch-heavy | 32,566/s | 21 MiB | 545,489,752 B | 50,234,200 B | 300,000 |
| 1,000,000 | typical | 46,225/s | 21 MiB | 1,151,854,544 B | 100,894,672 B | 20,000 |
| 1,000,000 | mismatch-heavy | 31,965/s | 21 MiB | 1,094,514,640 B | 100,894,672 B | 600,000 |

The 1M typical fixture compared flags for 980,000 unambiguous messages. The 1M
mismatch-heavy fixture classified 500,000 messages as matched and recorded
100,000 missing, 100,000 extra, and 400,000 changed messages. All reported
`outcome=ok`; mismatch detail remained staged in SQLite rather than being
materialized in a Rust vector. These results qualify only synthetic durable
SQLite reconciliation on this host. They do not measure remote IMAP fetching,
engine transfer, the final ledger evidence commit, real mailbox distributions,
or provider behavior, and do not establish capacity on other storage or a
10/50/100 GiB transfer.

A current-head repeat of the 1M typical case on 2026-10-12 at commit
`927f04b1cf4baa1519d8dab3a4430ad3bcfa4c3b` used the same shared Ryzen 7 7735U
workstation (Ubuntu 26.04.1 x86_64, Linux 7.0.0-38-generic, Rust 1.92.0,
ext4 on NVMe), with its SQLite stage explicitly placed under the ext4-backed
repository rather than the host's tmpfs `/tmp`. Staging took 27.250 s;
reconciliation took 23.822 s (41,978 messages/s); FLAGS comparison took
6.484 s; restart reconciliation took 23.266 s. Peak RSS was 21 MiB. The stage
directory was 730,079,232 B after staging and peaked at 1,151,854,544 B during
reconciliation; the peak rollback journal was 100,894,672 B. Filesystem
accounting reported 948,056,064 B written during staging and 709,632,000 B
during reconciliation. The fixture recorded 20,000 changed-ID mismatches and
compared flags for 980,000 messages. This confirms the synthetic durable-stage
measurement on the current revision only; it remains neither an IMAP
integration nor a provider, large-transfer, or production-host qualification.

A full current-head typical-shape repeat was run on 2026-10-17 from clean
commit `2498e069ba0e48a08dc0f1273bd1a14b747f516b` on the shared AMD Ryzen 7
7735U workstation (Ubuntu 26.04.1 x86_64, Linux 7.0.0-38-generic, Rust
1.92.0, ext4 on NVMe). The release test harness was built from that clean
checkout with `MAILSWIFTSYNC_GIT_SHA` set to the recorded commit; its SHA-256
was `276647ccba2cd29d9bdff8d11555f9979c64c4f7cd6047a45d2fc174753dea03`.
The separately built release application reported the full commit in
`--version` output (`MailSwiftSync 0.1.0-alpha.1 (git
2498e069ba0e48a08dc0f1273bd1a14b747f516b)`) and had SHA-256
`3aca4454989fe41a3d5bfb26c6b60d85f25a784c094b48d5d1c337de4848e08a`.
All matrix sizes passed the script's 64 MiB peak-RSS and 20,000 messages/s
reconciliation thresholds:

| Messages/endpoint | Staging | Reconciliation | Reconcile rate | Peak RSS | Peak stage directory | Peak journal |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 19 ms | 20 ms | 50,000/s | 13 MiB | 1,118,928 B | 107,216 B |
| 10,000 | 288 ms | 333 ms | 30,030/s | 17 MiB | 9,415,680 B | 949,248 B |
| 100,000 | 2.886 s | 2.446 s | 40,883/s | 22 MiB | 105,372,120 B | 9,722,328 B |
| 500,000 | 10.498 s | 11.604 s | 43,088/s | 21 MiB | 544,121,344 B | 50,225,664 B |
| 1,000,000 | 20.449 s | 26.152 s | 38,237/s | 20 MiB | 1,092,691,152 B | 100,893,904 B |

At 1M, restart reconciliation took 26.607 s, FLAGS comparison took 8.716 s
and covered 980,000 unambiguous messages, with 20,000 intentional changed-ID
mismatches. Phase I/O accounting reported 868,814,848 B written during
staging, then 359,477,248 B read and 742,207,488 B written during
reconciliation; peak staged database size after staging was 670,916,608 B.
The staging-plus-reconciliation peak was approximately 1.02 GiB, which is
important operationally even though process RSS remained low. This is a
synthetic durable SQLite benchmark, not an IMAP transfer or provider test; it
does not include final evidence commit, concurrent workers, report exports,
or establish a general disk-space reservation or capacity commitment.

A duplicate-heavy current-head run at commit `6f714fb07ea2bb708cc61b69882aef1e2a8ae22a`
on 2026-10-12 used the same shared Ryzen 7 7735U workstation (Ubuntu 26.04.1
x86_64, Linux 7.0.0-38-generic, Rust 1.92.0, ext4 on NVMe). The synthetic
`duplicate_ids` fixture assigns every 100th row to a hot Message-ID (1% of
rows); rows whose indices are 0 or 1 modulo 10 use an ID keyed by their
50-row block, except those hot-ID rows. Thus the block-keyed groups contain
nine or ten messages and cover about 19% of rows. The fixture also changes
2% of destination sizes. At 1,000,000 messages per endpoint, staging took
24.084 s and reconciliation took 26.625 s (37,558 messages/s); restart
reconciliation took 26.738 s. FLAGS comparison took 9.845 s and covered
980,000 unambiguous messages. Peak RSS was 21 MiB; the stage directory
measured 732,151,808 B after staging and peaked at 1,153,976,072 B during
reconciliation, with a 101,443,336 B peak rollback journal. Reconciliation
wrote 679,972,864 B, and the fixture produced 20,000 changed-size mismatches.
The case passed the script's 64 MiB RSS and 20,000 messages/s thresholds.
This is synthetic SQLite reconciliation evidence for one host and fixture
only; it does not establish mailbox/provider behavior, end-to-end network
performance, report-commit cost, or a safe disk ceiling.

A targeted 100,000-message-per-endpoint repeat at commit
`0a4a5ea50bce9001d29961f046575150fd2fb175` on 2026-10-13 exercised typical,
mismatch-heavy, and duplicate-ID fixtures with the stage on the workspace's
ext4/NVMe filesystem. The host was the shared AMD Ryzen 7 7735U workstation
(Ubuntu 26.04.1 x86_64, Linux 7.0.0-38-generic, Rust 1.92.0). All cases passed
the script's 64 MiB peak-RSS and 20,000 messages/s reconciliation thresholds:

| Shape | Stage / reconcile time | Reconcile rate | Peak RSS | Stage after staging | Peak stage / journal | FLAGS compared | Mismatch rows |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Typical | 2.196 s / 2.115 s | 47,281/s | 21 MiB | 70,328,320 B | 111,049,240 B / 9,722,392 B | 98,000 | 2,000 changed |
| Mismatch-heavy | 2.207 s / 3.221 s | 31,046/s | 22 MiB | 70,131,712 B | 105,626,136 B / 9,722,392 B | 50,000 | 60,000 (10,000 missing, 10,000 extra, 40,000 changed) |
| Duplicate IDs | 2.950 s / 2.499 s | 40,016/s | 21 MiB | 70,590,464 B | 111,356,464 B / 9,779,760 B | 98,000 | 2,000 changed |

These are fresh synthetic durable-SQLite measurements, not IMAP fetching,
engine transfer, final ledger evidence commit, real mailbox distributions, or
provider qualification. The shared workstation and filesystem make them
illustrative rather than a production capacity guarantee; in particular, they
do not establish a universal per-message disk multiplier or safe aggregate
stage-disk ceiling.

At current commit `f9f4501c5ed4894412c25d684d3c698122b3321a`, the same
benchmark was rerun on 2026-10-12 with its stage explicitly under the
repository's ext4-on-NVMe filesystem (not the host's tmpfs `/tmp`). The host
was Ubuntu 26.04.1 x86_64 / Linux 7.0.0-38-generic, Rust 1.92.0, on an AMD
Ryzen 7 7735U workstation. Each run used 1,000,000 messages per endpoint,
durable SQLite staging, reconciliation, flag comparison, and a restart
reconciliation. All three shapes passed the script's 64 MiB peak-RSS and
20,000 messages/s reconciliation gates:

| Shape | Stage write | Reconcile time / rate | Reconcile write | Peak RSS | Peak stage / journal | Flags compared | Mismatch rows |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Typical | 948,060,160 B | 22.323 s / 44,796/s | 683,937,792 B | 20 MiB | 1,151,854,544 B / 100,894,672 B | 980,000 | 20,000 changed |
| Mismatch-heavy | 1,021,054,976 B | 31.758 s / 31,488/s | 882,282,496 B | 20 MiB | 1,094,510,640 B / 100,894,672 B | 500,000 | 600,000 (100,000 missing, 100,000 extra, 400,000 changed) |
| Duplicate IDs | 1,017,860,096 B | 24.481 s / 40,848/s | 679,940,096 B | 20 MiB | 1,153,976,072 B / 101,443,336 B | 980,000 | 20,000 changed |

The stage directory after initial staging was 730,079,232 B (typical),
727,031,808 B (mismatch-heavy), and 732,151,808 B (duplicate IDs). Restart
reconciliation took 22.690 s, 32.748 s, and 24.682 s respectively. The
duplicate-ID shape uses block-keyed groups of nine or ten and a hot ID for 1%
of rows; it is not a single million-message duplicate group. These are
repeatable synthetic durable-SQLite measurements on one shared workstation,
not IMAP fetches, transfers, customer mailbox data, provider qualification,
full-process peak RSS, or a production disk-capacity guarantee. The measured
peak stage and journal sizes should be included in target-host free-space
planning; the benchmark does not establish a safe aggregate disk ceiling.

A maximum-envelope stress repeat at current commit
`930439da071f2d2dcf3d38a83ae727ac5175f8d6` on 2026-10-13 exercised the
1,000,000-message-per-endpoint mismatch-heavy and duplicate-ID shapes on the
same shared Ubuntu 26.04.1 / Ryzen 7 7735U / ext4-on-NVMe host. Both passed the
64 MiB peak-RSS and 20,000 messages/s reconciliation thresholds:

| Shape | Stage / reconcile time | Reconcile rate | Peak RSS | Stage after staging | Peak stage / journal | FLAGS compared | Mismatch rows |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Mismatch-heavy | 23.823 s / 31.887 s | 31,360/s | 21 MiB | 727,031,808 B | 1,094,514,640 B / 100,894,672 B | 500,000 | 600,000 (100,000 missing, 100,000 extra, 400,000 changed) |
| Duplicate IDs | 24.283 s / 24.846 s | 40,247/s | 20 MiB | 732,151,808 B | 1,153,976,072 B / 101,443,336 B | 980,000 | 20,000 changed |

The mismatch-heavy case wrote 1,021,054,976 B while staging and
801,488,896 B during reconciliation; the duplicate-ID case wrote
1,017,864,192 B while staging and 713,072,640 B during reconciliation. These
remain synthetic durable-SQLite figures on one shared host: they do not include
IMAP reads, transfer-engine costs, final ledger evidence commits, or realistic
provider distributions, and do not establish a safe disk ceiling or GA
capacity. Re-run the benchmark on the target filesystem and workload before
admission policy relies on these measurements.

A fresh three-shape repeat at current main commit
`293ee799059f8b081ce12e4fa4c06e6d1105aed7` on 2026-10-15 used the same
Ubuntu 26.04.1 x86_64 / AMD Ryzen 7 7735U workstation and ext4-on-NVMe stage
filesystem. Each one-million-message-per-endpoint shape passed the benchmark's
64 MiB peak-RSS and 20,000 messages/s reconciliation thresholds:

| Shape | Stage write | Reconcile time / rate | Reconcile write | Peak RSS | Stage after staging | Peak stage / journal | FLAGS compared | Mismatch rows |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Typical | 868,818,944 B | 22.053 s / 45,345/s | 682,254,336 B | 22 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 980,000 | 20,000 changed |
| Mismatch-heavy | 930,971,648 B | 38.035 s / 26,291/s | 955,047,936 B | 20 MiB | 668,516,352 B | 1,035,998,416 B / 100,893,904 B | 500,000 | 600,000 (100,000 missing, 100,000 extra, 400,000 changed) |
| Duplicate IDs | 938,643,456 B | 26.188 s / 38,185/s | 688,828,416 B | 20 MiB | 672,989,184 B | 1,094,813,856 B / 101,443,744 B | 980,000 | 20,000 changed |
| Missing IDs | 799,596,544 B | 23.610 s / 42,354/s | 587,673,600 B | 20 MiB | 567,128,064 B | 807,295,472 B / 73,832,944 B | 500,000 | 100,000 (50,000 missing, 50,000 extra); 450,000 probable |

Restart reconciliation took 22.783 s / 33.431 s / 26.068 s / 20.606 s and
wrote 702,701,568 B / 873,095,168 B / 693,465,088 B / 537,120,768 B,
respectively; flag comparison took 6.710 s / 6.595 s / 7.136 s / 3.698 s.
The missing-ID shape stages 500,000 messages per side without a real Message-ID;
450,000 source messages are classed probable rather than exact, so this is not
evidence that synthetic or absent identities can support exact certification.
The synthetic benchmark ran with Rust 1.92.0 and measured the controller
process's peak RSS. These are repeatability datapoints for four generated
message distributions and one workstation, not end-to-end IMAP migrations,
not full-process measurements, and not a universal disk-space estimate or
production capacity qualification.

A further current-branch repeat at `db4ea004671b5d07669a923636cf63b6739fafda`
on 2026-10-15 exercised the 500,000- and 1,000,000-message-per-endpoint
duplicate-ID and mismatch-heavy shapes with the checked-in
`scripts/benchmark-verification-scale.sh`. The host was the same shared Ryzen
7 7735U / Ubuntu 26.04.1 x86_64 / Linux 7.0.0-38-generic / Rust 1.92.0 system;
the stage lived on ext4 over NVMe. All cases passed the harness's 64 MiB RSS
and 20,000 messages/s gates:

| Messages/endpoint | Shape | Stage / reconcile | Reconcile rate | Stage / reconcile writes | Peak RSS | Peak stage / journal | FLAGS compared | Mismatch rows | Restart reconcile |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 500,000 | Duplicate IDs | 13.532 s / 13.111 s | 38,135/s | 463,572,992 B / 334,381,056 B | 22 MiB | 544,850,744 B / 50,438,968 B | 490,000 | 10,000 changed | 12.040 s |
| 500,000 | Mismatch-heavy | 10.239 s / 16.553 s | 30,206/s | 458,797,056 B / 351,039,488 B | 21 MiB | 515,990,016 B / 50,233,856 B | 250,000 | 300,000 (50,000 missing, 50,000 extra, 200,000 changed) | 15.856 s |
| 1,000,000 | Duplicate IDs | 25.240 s / 24.588 s | 40,670/s | 938,643,456 B / 679,956,480 B | 22 MiB | 1,094,813,856 B / 101,443,744 B | 980,000 | 20,000 changed | 26.146 s |
| 1,000,000 | Mismatch-heavy | 20.987 s / 32.020 s | 31,230/s | 926,822,400 B / 882,282,496 B | 22 MiB | 1,035,998,416 B / 100,893,904 B | 500,000 | 600,000 (100,000 missing, 100,000 extra, 400,000 changed) | 32.390 s |

Each reopened-stage reconciliation returned the same result as its first pass.
The largest single measured directory peak was 1,094,813,856 B (including a
101,443,744 B rollback journal). This repeat supports reproducibility of the
synthetic durable-stage path on this host only; it excludes remote IMAP fetch,
message transfer, terminal evidence commit, provider behavior, and real-world
mailbox distributions. It is not a target-host disk reservation or GA capacity
qualification.

## Report-export memory boundary

Project JSON and customer proof exports now traverse mailbox rows in pages of
up to 100 rows, adaptively reduced to keep staged plan snapshots at or below
4 MiB per page (one row is the minimum), and run/pass records in four-run
pages. Both passes used to calculate the canonical digest and write the
artifact share one consistent SQLite read snapshot, so a concurrent ledger
update cannot make the digest describe different rows from the file. The
complete project model is no longer retained in memory. Exports fail closed
above 100,000 mailboxes, runs,
transfer attempts, or pass-folder records, or above 16 MiB of recorded
transfer-command JSON; the final artifact remains capped at 32 MiB.

This bounds application-level report data to page-sized models subject to
those admission limits, but is not yet a measured peak-RSS guarantee. A
single run can have many associated folder rows up to the project-wide cap,
and a long read snapshot can delay WAL checkpointing while hashing and writing
the output. The synthetic reconciliation measurements above do not exercise
report export memory, WAL growth under concurrent writes, or report latency;
those still need dedicated scale and fault-injection measurements.

## Evidence dimensions

Verification results expose independent dimensions rather than treating one
exact-message outcome as complete mailbox fidelity:

| Dimension | Metadata reconciliation | Body proof |
| --- | --- | --- |
| Message presence, folder mapping, INTERNALDATE | PASS when reconciliation is exact | PASS when reconciliation is exact |
| Body integrity | NOT VERIFIED | PASS within the bounded hash scope |
| System flags (`\Seen`, `\Answered`, `\Flagged`, `\Draft`, `\Deleted`) | PASS when every source message's flags were compared without difference; WARNING for differences, provider exceptions, or partial coverage | Same as metadata reconciliation |
| Custom keywords | Same as system flags | Same as system flags |
| Subscriptions, ACLs, quotas, SPECIAL-USE, Gmail labels | NOT VERIFIED | NOT VERIFIED |

Flag verification is a separate fidelity pass over the private stage after
message reconciliation; it never forms or changes message pairings. When the
selected folder returns a tracked CONDSTORE `HIGHESTMODSEQ`, the live FETCH
requests `FLAGS` (custom keywords are FLAGS atoms; IMAP has no portable
`KEYWORDS` item), and the production parser stores a canonical flag
set per message: system flags in canonical case, keywords lowercased because
IMAP flags are case-insensitive, and `\Recent` dropped because it is session
state a client cannot store. Without tracked MODSEQ, FLAGS are omitted from
evidence.

| Rule | Behavior |
| --- | --- |
| Compared messages | Singleton pairs are compared when exactly one source and one destination message share the Message-ID, expected destination folder, INTERNALDATE, and RFC822.SIZE. Equal-sized duplicate groups with FLAGS on every message are compared as multisets of canonical flag sets; mismatched group sizes, probable pairings, unmatched messages, and messages whose FETCH carried no FLAGS are not compared. Duplicate flag frequencies are aggregated in SQLite and consumed as ordered rows, avoiding per-message flag-string collections in Rust; SQLite temporary aggregation cost remains workload-dependent. The compared count against all source messages is reported as flag coverage. |
| Documented exception | The destination lost flags, gained none, and every lost flag is one the destination folder's SELECT `PERMANENTFLAGS` cannot store (a keyword is storable when `\*` is listed; a system flag only when listed by name). This is counted as excepted, not as a failure. Without `PERMANENTFLAGS` every flag is assumed storable, as RFC 9051 requires. |
| Difference | Any other difference, including a flag the destination gained. The mailbox gets the `flags_changed` outcome (unless a message-level outcome is more severe) and cannot reach `verified`; an operator can accept it like any other verification difference. |
| Point in time | Each side is inventoried independently, not as one cross-server instant. FLAGS contribute to fidelity evidence only when the folder has a tracked CONDSTORE `HIGHESTMODSEQ`, which is checked at scan completion. Without that snapshot, FLAGS are not fetched into evidence and flag coverage is incomplete; a second read alone cannot prove stability. A user reading or flagging mail between the source and destination scans, or after cutover, can still be reported as a difference. On retry, a committed durable metadata prefix may resume only after a fresh SELECT exactly matches UIDVALIDITY, UIDNEXT, EXISTS, and tracked HIGHESTMODSEQ. The stored page/cursor pair is transaction-bound and the folder is reselected after the resumed scan. An unchanged complete folder is reusable under the same test. Untracked or changed snapshots restart from the first page; body-hash pages are always refetched. |

## Snapshot and cutover semantics

The source and destination scans are not one atomic cross-server snapshot.
At retry start, prior reconciliation artifacts are removed and body
fingerprints are not reloaded. After each endpoint's fresh LIST, rows,
cursors, fingerprints, and permanent-flag capabilities for folders no longer
selectable are pruned. Rows for currently listed folders can remain in SQLite
until that folder is reached, but they are inert: the folder's scan-start
transaction clears its old rows and capabilities before staging current
data. This avoids an additional account-wide deletion journal while ensuring
deleted or renamed folders cannot enter reconciliation.
Each selected folder is checked for message-inventory stability using its
`UIDVALIDITY`, `UIDNEXT`, and `EXISTS` values. When the server provides a
tracked CONDSTORE `HIGHESTMODSEQ`, FLAGS are fetched with message metadata and
the mod-sequence is checked again at completion; a change discards and retries
the folder. Without a tracked mod-sequence (including `NOMODSEQ`), FLAGS are
omitted from staged evidence. This leaves flag coverage incomplete and prevents
an all-dimensions exact certification; repeating a FLAGS read without a
mutation watermark would only narrow, not close, the race window. The two
endpoints are still observed at different times. Delivery, user actions,
server-side rules, and flag changes between those observations can therefore
appear as missing, extra, changed, or flag differences even when the transfer
itself was correct.
Transfer-pass and standalone CLI reverification provenance record each
folder's UTC scan-start and scan-completion times, UID snapshot, and
verification run identity. Legacy ledger rows have no folder timestamps and
are represented as unknown, not backfilled. Folder timestamps make the
observation window auditable; they are not a global cross-provider timestamp
or a claim that mail flow was quiescent.

For a cutover, operators must either pause inbound delivery and mailbox edits
for the verification window or use an explicit final-delta protocol: complete
the initial transfer, quiesce or narrowly watermark mail flow, run the final
delta, then run a fresh verification after the delta. If quiescence is not
possible, rerun verification after a documented quiet interval and triage
repeated differences against delivery and user-action logs. Do not treat a
single live-change mismatch as proof of transfer loss, and do not accept it
as harmless without recording the operator decision and evidence run.

The verifier re-LISTs and re-SELECTs every source folder after destination
scanning, then re-LISTs and re-SELECTs every destination folder, and finally
re-LISTs and re-SELECTs the source folders again. It rejects
exact verification if either selectable-folder inventory changes, or if a
tracked `UIDVALIDITY`, `UIDNEXT`, `EXISTS`, or `HIGHESTMODSEQ` differs from
that endpoint's scan. The consistency phase performs a bounded LIST/EXAMINE
traversal per endpoint, plus a second source traversal; these checks add
provider requests and scan time. The customer proof records the final
per-folder revalidation timestamps and whether the observed cursors remained
unchanged.
The presence or absence of a tracked `HIGHESTMODSEQ` must also match the scan
baseline; if watermark availability changes between scan and revalidation, the
pass is invalidated and must be repeated so a new watermark is never treated
as a scan-time stability proof.
These sequential checks narrow the stale-evidence window on both endpoints;
they are not an atomic cross-server snapshot, do not prove either mailbox was
unchanged throughout the interval, and do not prove delivery stayed paused
after the corresponding recheck. The final source pass detects cursor changes
that occur during destination revalidation, but the source can still change
immediately after that final observation.

Separately, the durable cutover workflow requires an operator
source-quiescence attestation before the Final Delta stage can be run or
advanced. On transition from Final Delta to Verification, the workflow clears
that stage's current attestation and requires a fresh reconfirmation before
any final-verification or standalone re-verification run can be admitted. The
`migration.cutover_verification_started` event is emitted only after that
reconfirmation. The ledger retains the earlier attestation in its audit event
history. Each attestation records the operator, timestamp, and evidence/change
reference; it is an auditable workflow gate, not a server-observed delivery
barrier. The operator must maintain the stated quiescence through final
verification. Even with unchanged source cursors at revalidation, customer
proof reports `cutover_readiness` as
`not_established`: the application cannot machine-prove continued quiescence
or an atomic global cutover boundary.

Evidence recorded before flag verification existed, aggregate evidence, and
native Dovecot evidence report flags as not verified. Reports and the GUI show
the verification tier, how many source messages were individually checked,
and the flag result with its coverage.

Transfer attempts also retain the last durable content-free progress snapshot:
copied messages, copied bytes, an estimated skipped count when the engine
reports enough totals, and unresolved work. This is attempt provenance, not a
per-message checkpoint; imapsync recovery still rediscovers already-present
messages on restart.

## Verification restart boundary

Message verification has its own durable restart path, separate from the
transfer process. While verification is incomplete, its private SQLite stage
retains one cursor per source and destination folder containing the folder
snapshot (`UIDVALIDITY`, `UIDNEXT`, `EXISTS`, and `HIGHESTMODSEQ` when
tracked), the last staged UID, and a completion flag. Each metadata or
body-fingerprint page is committed together with its cursor. On a new attempt,
a fresh LIST prunes folders no longer selectable. When each current folder is
reached, its saved pages are kept only if the server tracks mod-sequences and
the fresh snapshot is identical; otherwise the staging layer atomically clears
its prior rows, body fingerprints, cursor, and PERMANENTFLAGS and starts from
the first page. Without a tracked mod-sequence, mutable FLAGS could have
changed unnoticed. Body fingerprints are never reused. A controller
interruption during verification therefore does not require the transfer
engine to start over.

A connection lost in the middle of a folder follows the same rule within one
attempt: after reconnecting, a metadata-only scan in a durable stage continues
after its last committed page. Verification gives up on the session after three
consecutive reconnects that bring the folder no further; a reconnect that got
further than any before it restores that allowance.

The scanner negotiates `CONDSTORE` when advertised and requests
`SELECT (CONDSTORE)` for each folder. FLAGS are requested only when SELECT
returns a tracked `HIGHESTMODSEQ`; that value is compared at the end of the
scan, and a change discards and retries the folder. If CONDSTORE is not advertised, or the
selected folder returns `NOMODSEQ`, the scanner omits FLAGS from staged
records. Message metadata reconciliation continues, but flag/keyword coverage
is incomplete and cannot satisfy the all-dimensions exactness gate. Missing or
malformed CONDSTORE response codes fail closed.

The current product does not retain completed message metadata indefinitely.
The `reverify` command provides an operator-invokable mailbox-level
post-completion verification run without launching the transfer engine. A
successful verification commits a new evidence-history row and then removes
the private stage; an interrupted, failed, or ledger-write-failed verification
retains it for the next verification attempt. Batch-wide re-verification orchestration, persistent
customer-facing verification segments, and rolling digests remain future work;
the bounded manifest workflow below does not remove those limits.
For a bounded batch, `reverify-batch` accepts a CSV manifest with the exact
header `mailbox_id,source_secret_file,destination_secret_file` and runs the
same mailbox command serially. Secret files are referenced by path only and
are still validated by the single-mailbox command; the manifest is limited to
4 MiB and 1,000 rows. The batch acquires the exclusive ledger lock for the
whole manifest, so no controller can interleave transfer or verification work
while it runs, and the batch emits a versioned
`mailswiftsync.reverify_batch` JSON envelope. A failed row is retained in the
aggregate output and makes the process exit nonzero.
With `--progress FILE`, each completed mailbox is also saved to that file
before the next one starts. Running the same command again after an
interruption reuses those results, retries failed mailboxes, and verifies the
rest. Run `mailswiftsync recover` on the ledger first: the mailbox that was
being verified is refused until its interrupted run is closed. A saved result
is reused only while the ledger still holds that completed verification run
and the mailbox has no newer transfer; the output marks it `resumed` with the
time it was verified. The file belongs to one project, mode and manifest, and
is refused for any other. Use a new file for a new round of verification.
The batch is an
orchestration convenience, not a cross-mailbox point-in-time snapshot or a
single all-or-nothing certification. Source and destination state can still
change between mailbox scans.

Body-byte totals count bytes fetched and hashed from both endpoints together;
they are not the source mailbox's total stored size. The current implementation
does not sample body fingerprints and does not automatically fall back to a
metadata-only result when a body-proof limit is exceeded. An over-limit body
proof fails closed. Operators requiring verification above those body limits
must select metadata-only verification; complete metadata reconciliation then
remains subject to its own endpoint message-count and runtime/storage limits.

## Verification capacity planning

The readiness view exposes the selected verification envelope before a live
run. Current authenticated capability preflight does not enumerate every
message, total mailbox byte size, or complete folder inventory, so an
unobserved mailbox is deliberately shown as **verification capacity unknown**;
the application does not infer eligibility from an aggregate transfer plan.
After a transfer, the observed evidence changes this finding to established
only when verification completes within the configured envelope. Operators
should obtain message, size, and folder estimates from the provider before
selecting body-hash verification for large mailboxes. A transfer can complete
successfully while verification still stops at a safety limit, which remains
an operator-attention outcome.

## Transformation coverage

Independent message verification compares the observed destination with an
immutable expected-destination model. Identity migrations and explicit typed
source-to-destination folder rules are currently modeled; the latter are
captured in the plan and reused by reconciliation rather than rediscovered
from provider heuristics.

Typed imapsync source-to-destination mappings use the engine's `--f1f2`
`source=destination` argument. A source folder name containing `=` cannot
currently be represented unambiguously and is rejected during plan validation;
destination names may contain `=`, and typed exclusions can include `=` because
they use an escaped regex argument. This is a compatibility limitation of
source-to-destination mapping syntax, not a claim that the IMAP mailbox name
itself is invalid. Leave an affected folder unmapped until an alternate mapping
strategy has been qualified.

The following imapsync transformations remain outside that model and are
blocked from exact independent certification:

- automatic folder mapping (`automap`), because the engine's mapping decision
  is not captured as an immutable run artifact;
- folder-only migration, because the verified message scope is intentionally
  different from the complete source scope;
- header mutation, because the expected message identity/content transformation
  is not modeled;
- disabled INTERNALDATE synchronization; and
- permitted RFC822 size mismatches.

The readiness view names the specific limitation and marks the verification
gate blocked; it never presents one of these plans as Level 2 metadata or Level
3 body verification. Supporting another transformation requires an explicit
expected-destination adapter plus provider qualification and regression tests
for duplicates, reconnects, deletions, and partial failure. A preflight
success alone is not sufficient evidence to enable it.

## Independent post-migration verification

The transfer engine and verifier have separate lifecycles. A completed
imapsync mailbox can be audited again without launching imapsync. The command
uses the latest completed live transfer by default; `--baseline-run RUN_ID`
selects a specific completed transfer for a historical audit. The JSON result
records `based_on_transfer_run_id`; the selected baseline must belong to the
mailbox and have an eligible immutable live plan snapshot:

```text
mailswiftsync reverify STATE PROJECT_ID MAILBOX_ID SOURCE_SECRET_FILE DESTINATION_SECRET_FILE \
  --mode metadata --differences differences.csv

mailswiftsync reverify-batch STATE PROJECT_ID manifest.csv \
  --mode metadata --differences-dir verification-differences/ \
  --progress verification-progress.jsonl
```

The batch manifest is deliberately path-based and contains no passwords:

```text
mailbox_id,source_secret_file,destination_secret_file
mailbox-001,secrets/mailbox-001-source,secrets/mailbox-001-destination
mailbox-002,secrets/mailbox-002-source,secrets/mailbox-002-destination
```

Use `--mode content` for the bounded body-fingerprint path. Secret files must
be regular, owner-only files; credentials are never accepted in argv. The
command reuses the selected immutable plan snapshot, records a separate
verification-only run and `evidence_history` row, and stores differences under
that run for CSV export. The run is linked to the selected completed transfer
baseline (a dry-run preflight is never eligible), and the command holds the
same exclusive ledger lock as
the GUI/recovery controller for the entire provider scan and evidence commit.
Current organization policy is rechecked against the requested evidence mode;
a historical plan is not an exemption from a stronger current minimum. The
original migration evidence and mailbox state are not overwritten. A later
difference is an audit observation and may represent legitimate post-migration
delivery, deletion, or flag changes; it must not automatically be presented as
proof that the original transfer lost mail. SQLite history and finalization
errors are reported as storage failures rather than being collapsed into
"no prior run" or a generic scan failure.

A full current-head typical-shape rerun on 2026-10-15 at commit
`97d3876a042b950f55b2c9ba787048d4fa3d3b30` used the same shared AMD Ryzen 7
7735U workstation (Ubuntu 26.04.1 x86_64, Linux 7.0.0-38-generic, Rust
1.92.0, ext4 on NVMe), with each benchmark in a separate process and its
stage on the workspace filesystem. All five sizes passed the script's 64 MiB
peak-RSS and 20,000 messages/s reconciliation gates:

| Messages per endpoint | Stage / reconcile | Reconcile rate | FLAGS compared / time | Peak RSS | Stage after staging | Peak stage / journal | Reconciliation writes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 19 ms / 21 ms | 47,619/s | 980 / 9 ms | 13 MiB | 675,840 B | 1,118,928 B / 107,216 B | 557,056 B |
| 10,000 | 168 ms / 201 ms | 49,751/s | 9,800 / 55 ms | 18 MiB | 6,242,304 B | 9,415,680 B / 949,248 B | 5,337,088 B |
| 100,000 | 1.930 s / 2.123 s | 47,103/s | 98,000 / 634 ms | 22 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 64,884,736 B |
| 500,000 | 9.864 s / 11.721 s | 42,658/s | 490,000 / 5.537 s | 22 MiB | 334,123,008 B | 544,121,344 B / 50,225,664 B | 334,880,768 B |
| 1,000,000 | 20.380 s / 22.198 s | 45,049/s | 980,000 / 6.491 s | 22 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 741,371,904 B |

At 1M, restart reconciliation took 22.095 s and the fixture recorded 20,000
intentional changed-ID mismatches. Peak RSS and stage/journal measurements are
process-observed synthetic results; they do not include the full application's
IMAP fetch state, concurrent workers, final evidence commit, or report export.
This current-head repeat confirms the bounded reconciliation path on this
specific host; it is not an end-to-end or provider qualification, does not set
a safe aggregate disk ceiling, and must not be generalized to 10/50/100 GiB
mailboxes or other hardware.

A repeat full matrix on 2026-10-16 at commit
`ad24c1855fe53e778bbe6837c05d632e45f115a5` used the same shared Ryzen 7
7735U workstation, Ubuntu 26.04.1 x86_64 (Linux 7.0.0-38-generic), Rust
1.92.0, and ext4 on NVMe. All five sizes passed the script's 64 MiB peak-RSS
and 20,000 messages/s reconciliation gates:

| Messages per endpoint | Stage / reconcile | Reconcile rate | Restart reconcile | Peak RSS | Stage after staging | Peak stage / journal | Reconciliation writes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 20 ms / 20 ms | 50,000/s | 27 ms | 13 MiB | 675,840 B | 1,024,536 B / 12,824 B | 557,056 B |
| 10,000 | 165 ms / 197 ms | 50,761/s | 202 ms | 17 MiB | 6,242,304 B | 9,415,680 B / 949,248 B | 5,337,088 B |
| 100,000 | 1.847 s / 2.115 s | 47,281/s | 2.077 s | 21 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 64,884,736 B |
| 500,000 | 9.765 s / 11.038 s | 45,298/s | 10.856 s | 22 MiB | 334,123,008 B | 544,121,344 B / 50,225,664 B | 334,880,768 B |
| 1,000,000 | 27.786 s / 28.170 s | 35,498/s | 22.360 s | 21 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 680,095,744 B |

Each case contained the fixture's intentional 2% changed-ID mismatches; the
1M case compared FLAGS for 980,000 unambiguous messages and recorded 20,000
mismatches. These are per-process synthetic SQLite reconciliation results,
not a complete migration or evidence of IMAP/provider throughput. In
particular, the roughly 1.09 GB stage-directory peak at 1M remains important
for target-filesystem planning; the stage's 512 MiB free-space reserve is not a
total-workload reservation or a universal capacity guarantee.

A fresh full matrix on 2026-10-17 at commit
`a0342b00bd8eb1d85bd74ae0d93e8e0e7b8a0f12` ran on the shared AMD Ryzen 7
7735U workstation (Ubuntu 26.04.1 x86_64, Linux 7.0.0-38-generic, Rust
1.92.0, ext4 on NVMe), using a separate process and durable stage per case.
All five cases passed the script's 64 MiB peak-RSS and 20,000 messages/s
reconciliation gates:

| Messages per endpoint | Stage / reconcile | Reconcile rate | FLAGS compared / time | Restart reconcile | Peak RSS | Stage after staging | Peak stage / journal | Reconciliation writes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 18 ms / 20 ms | 50,000/s | 980 / 11 ms | 29 ms | 13 MiB | 675,840 B | 1,118,928 B / 107,216 B | 557,056 B |
| 10,000 | 176 ms / 206 ms | 48,543/s | 9,800 / 70 ms | 249 ms | 17 MiB | 6,242,304 B | 10,124,288 B / 949,248 B | 5,337,088 B |
| 100,000 | 2.856 s / 2.304 s | 43,402/s | 98,000 / 630 ms | 2.130 s | 22 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 64,884,736 B |
| 500,000 | 10.065 s / 11.079 s | 45,130/s | 490,000 / 3.182 s | 11.010 s | 21 MiB | 334,123,008 B | 544,121,344 B / 50,225,664 B | 334,880,768 B |
| 1,000,000 | 28.116 s / 22.498 s | 44,448/s | 980,000 / 6.486 s | 22.645 s | 21 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 680,132,608 B |

Each fixture contained 2% intentional changed-ID mismatches. At 1M, 20,000
messages were classified as changed; the other 980,000 unambiguous messages
were compared for FLAGS. The 1M case used 76.3 process CPU-seconds and wrote
about 869 MB during staging and 680 MB during reconciliation. These are
synthetic, single-process SQLite measurements on one shared workstation. They
exclude network inventory, engine transfer, concurrent workers, terminal
evidence persistence, and report export; they do not qualify provider behavior,
large-byte mailboxes, or other hardware, and do not establish a safe aggregate
disk-space envelope. In particular, the observed 1.09 GB stage peak is a
capacity-planning signal, not a guaranteed upper bound.

The same revision also ran duplicate-ID, missing-ID, and mismatch-heavy
reconciliation at 100,000, 500,000, and 1,000,000 records per endpoint. Each
case passed the same 64 MiB RSS and 20,000 messages/s gates:

| Shape | Records / endpoint | Stage | Reconcile | Restart reconcile | Reconcile rate | Peak RSS | Peak stage / journal | Mismatch rows | Reconciliation writes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Duplicate IDs | 100,000 | 3.209 s | 4.317 s | 2.281 s | 23,164/s | 21 MiB | 105,679,448 B / 9,779,800 B | 2,000 | 64,921,600 B |
| Duplicate IDs | 500,000 | 10.167 s | 12.207 s | 12.055 s | 40,960/s | 21 MiB | 544,850,744 B / 50,438,968 B | 10,000 | 334,381,056 B |
| Duplicate IDs | 1,000,000 | 20.725 s | 24.436 s | 24.352 s | 40,923/s | 21 MiB | 1,094,813,856 B / 101,443,744 B | 20,000 | 740,220,928 B |
| Missing IDs | 100,000 | 1.869 s | 1.946 s | 1.949 s | 51,387/s | 21 MiB | 78,127,928 B / 7,107,384 B | 10,000 | 42,541,056 B |
| Missing IDs | 500,000 | 9.478 s | 10.133 s | 10.042 s | 49,343/s | 21 MiB | 402,232,392 B / 36,754,504 B | 50,000 | 220,135,424 B |
| Missing IDs | 1,000,000 | 19.279 s | 20.885 s | 21.482 s | 47,881/s | 21 MiB | 807,295,472 B / 73,832,944 B | 100,000 | 479,731,712 B |
| Mismatch-heavy | 100,000 | 3.043 s | 4.258 s | 3.040 s | 23,485/s | 21 MiB | 99,940,824 B / 9,722,328 B | 60,000 | 67,743,744 B |
| Mismatch-heavy | 500,000 | 10.092 s | 15.633 s | 15.576 s | 31,983/s | 21 MiB | 515,990,016 B / 50,233,856 B | 300,000 | 351,039,488 B |
| Mismatch-heavy | 1,000,000 | 20.688 s | 31.787 s | 31.924 s | 31,459/s | 21 MiB | 1,035,998,416 B / 100,893,904 B | 600,000 | 887,103,488 B |

The `missing_ids` fixture has half its messages without RFC Message-IDs and
exercises probable metadata matching; `mismatch_heavy` produces 60% mismatch
rows at each size. All nine runs used the same single shared workstation and
current code revision as the typical-shape matrix above. These shape-specific
numbers expose materially different I/O and reconciliation costs; they are
not transferable provider SLAs, end-to-end migration measurements, or a
universal disk-sizing formula.

A provenance-tagged full typical-shape matrix was run on 2026-10-17 at commit
`478fe7bbdf37e8aa010b9f1ff36964cc9a2b3ebf`, using Rust 1.92.0 on the shared
AMD Ryzen 7 7735U workstation (Ubuntu 26.04.1 x86_64, Linux
7.0.0-38-generic, ext4 on NVMe). Each size used a separate process and durable
stage. The release CLI reported the full source revision. All cases passed
the benchmark's 64 MiB peak-RSS and 20,000 messages/s reconciliation gates:

| Messages per endpoint | Stage / reconcile | Reconcile rate | FLAGS compared / time | Restart reconcile | Peak RSS | Stage after staging | Peak stage / journal | Reconciliation writes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 23 ms / 37 ms | 43,478/s | 980 / 9 ms | 35 ms | 13 MiB | 675,840 B | 1,011,712 B / 107,216 B | 557,056 B |
| 10,000 | 270 ms / 359 ms | 27,855/s | 9,800 / 100 ms | 361 ms | 17 MiB | 6,242,304 B | 9,415,680 B / 949,248 B | 5,337,088 B |
| 100,000 | 3.104 s / 3.182 s | 31,426/s | 98,000 / 635 ms | 2.088 s | 22 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 64,884,736 B |
| 500,000 | 9.900 s / 11.671 s | 42,841/s | 490,000 / 5.499 s | 10.962 s | 21 MiB | 334,123,008 B | 544,121,344 B / 50,225,664 B | 334,880,768 B |
| 1,000,000 | 36.580 s / 24.328 s | 41,104/s | 980,000 / 6.402 s | 22.509 s | 21 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 680,017,920 B |

At 1M per endpoint, the fixture recorded 20,000 intentional changed-ID
mismatches and compared FLAGS for 980,000 messages. The process used 83.8
CPU-seconds; staging read/wrote 151,552 / 868,814,848 bytes and reconciliation
read/wrote 86,016 / 680,017,920 bytes. SHA-256: benchmark harness
`scripts/benchmark-verification-scale.sh`:
`37c383f6bd22c27cd9683ac54f79cbf5987d6d6fe440b3461372d04edd61bff4`;
release CLI binary:
`b4d1f710acb5f55c33bb658eb955b700b1911c6706d4bcdbe223fa77b8c0d1d0`;
release test harness:
`7f15d953a6c7c99c75731abd247151b693ac9868f91d1270839e1bd3ac693865`.
These are synthetic, single-process SQLite measurements on one shared host.
They exclude IMAP inventory/fetching, message transfer, concurrent workers,
terminal evidence commit, and report export. In particular, the approximately
1.09 GB peak stage size is a capacity-planning observation, not a safe disk
reservation or universal ceiling; none of these measurements qualifies
provider behavior, large-byte mailboxes, or other host classes.

A fresh typical-shape repeat was run on 2026-10-25 at code revision
`d0da235bfcaa596c644c2c9fce6eed431fe909cb`, using Rust 1.92.0 on the same
shared AMD Ryzen 7 7735U / Linux 7.0.0-38-generic / x86_64 workstation and
ext4 filesystem. All five sizes passed the 64 MiB peak-RSS and 20,000
messages/s gates. The 1M case staged in 26.871 s, reconciled in 23.313 s
(42,894 messages/s), resumed reconciliation in 22.431 s, compared FLAGS for
980,000 messages, and peaked at 20 MiB RSS. Its stage directory peaked at
1,092,691,152 B with a 100,893,904 B rollback journal; reconciliation wrote
680,185,856 B. The 500k case reconciled at 39,600 messages/s with 20 MiB peak
RSS and a 544,121,344 B stage high-water mark. This is a repeatable synthetic
SQLite result for that single host and typical fixture; it is not a transfer
benchmark, provider qualification, or safe disk reservation. It excludes
network fetching and final evidence/report commits.

A separate 1M-only rerun of the same code revision also passed both gates. It
staged in 30.982 s, reconciled in 28.146 s (35,529 messages/s), resumed in
22.590 s, and used 20 MiB peak RSS. Stage and journal high-water sizes were
unchanged; reconciliation wrote 757,796,864 B. The two successful runs' rate
spread is useful evidence of shared-host variability, not a basis for
promising a fixed throughput or lifting the resource limits.

A fresh full typical-shape matrix at current `main` was run on 2026-10-27 at
commit `fdb630df8a1c3021b4cea58a88f603e81adc12c3`, using Rust 1.92.0 on the
same shared AMD Ryzen 7 7735U workstation (Ubuntu 26.04.1 x86_64, Linux
7.0.0-38-generic, ext4 on NVMe). It used a durable stage on the workspace
filesystem and `CARGO_BUILD_JOBS=2`; all five sizes passed the harness's 64
MiB peak-RSS and 20,000 messages/s reconciliation gates:

| Messages per endpoint | Stage / reconcile | Reconcile rate | FLAGS compared / time | Restart reconcile | Peak RSS | Stage after staging | Peak stage / journal | Reconciliation writes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 18 ms / 22 ms | 45,454/s | 980 / 9 ms | 29 ms | 13 MiB | 675,840 B | 1,011,712 B / 107,216 B | 557,056 B |
| 10,000 | 173 ms / 196 ms | 51,020/s | 9,800 / 55 ms | 204 ms | 17 MiB | 6,242,304 B | 9,415,680 B / 949,248 B | 5,337,088 B |
| 100,000 | 2.149 s / 2.389 s | 41,858/s | 98,000 / 626 ms | 2.128 s | 22 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 64,884,736 B |
| 500,000 | 10.055 s / 10.992 s | 45,487/s | 490,000 / 3.191 s | 10.990 s | 20 MiB | 334,123,008 B | 544,121,344 B / 50,225,664 B | 334,880,768 B |
| 1,000,000 | 20.530 s / 22.385 s | 44,672/s | 980,000 / 6.551 s | 22.385 s | 21 MiB | 670,916,608 B | 1,092,691,152 B / 100,893,904 B | 688,721,920 B |

Every size contained 2% intentional changed-ID cases; the million-message
case recorded 20,000 changed messages. SHA-256 for the benchmark script is
`37c383f6bd22c27cd9683ac54f79cbf5987d6d6fe440b3461372d04edd61bff4`; the
release test harness binary is
`d10c52d2c8d68a4d16c5bc42a9a0dc1fccb5f823554a03583a66369f754011c7`. The
1M process reported 70.1 CPU-seconds, 868,814,848 B staging writes, and
688,721,920 B reconciliation writes. The full script, including its cold
release build and five cases, took 9m49s and peaked at 1,786,068 KiB resident
memory for the timed command tree. These results confirm synthetic durable
SQLite reconciliation on this host only; they exclude network inventory and
fetch, engine transfer, concurrent workers, terminal evidence commit, and
report export. The 1.09 GB stage high-water mark is a planning observation,
not a reservation or universal disk ceiling, and this matrix is not large-byte
mailbox or provider qualification.

A focused four-shape run at 100,000 messages per endpoint was completed on
2026-11-16 at commit `bcf6763817816efbed1fd0462a3c7cf19ce694c5`, using Rust
1.92.0 on the same shared AMD Ryzen 7 7735U workstation (Ubuntu 26.04.1,
Linux 7.0.0-43-generic, x86_64, ext4 on NVMe). Each shape ran as its own
process against a durable SQLite stage. The benchmark harness's RSS and
throughput gates were relaxed for measurement (`32,768 MiB` and no minimum
rate); this run is observational and does not qualify those thresholds.
The invocation was:

```sh
MAILSWIFTSYNC_VERIFY_SIZES=100000 \
MAILSWIFTSYNC_VERIFY_SHAPES='typical duplicate_ids absent_ids mismatch_heavy' \
MAILSWIFTSYNC_VERIFY_PEAK_RSS_BUDGET_MIB=32768 \
MAILSWIFTSYNC_VERIFY_MIN_RECONCILE_RATE=0 \
/usr/bin/time -v scripts/benchmark-verification-scale.sh
```

| Fixture shape | Stage / reconcile | Reconcile rate | Resume reconcile | FLAGS compared / time | Peak RSS | Stage after staging | Peak stage / journal | Staging / reconciliation writes | Mismatch rows |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Typical | 1.841 s / 1.948 s | 51,334/s | 1.976 s | 98,000 / 581 ms | 22 MiB | 64,651,264 B | 105,372,120 B / 9,722,328 B | 82,563,072 B / 64,884,736 B | 2,000 |
| Duplicate IDs | 1.877 s / 2.122 s | 47,125/s | 2.128 s | 98,000 / 628 ms | 22 MiB | 64,913,408 B | 105,679,448 B / 9,779,800 B | 88,297,472 B / 64,921,600 B | 2,000 |
| Absent IDs | 1.734 s / 1.800 s | 55,555/s | 1.808 s | 50,000 / 339 ms | 22 MiB | 55,058,432 B | 78,127,928 B / 7,107,384 B | 75,534,336 B / 42,541,056 B | 10,000 |
| Mismatch-heavy | 1.868 s / 4.542 s | 22,016/s | 4.595 s | 50,000 / 557 ms | 22 MiB | 64,446,464 B | 99,940,824 B / 9,722,328 B | 86,732,800 B / 67,743,744 B | 60,000 |

The mismatch-heavy fixture was the slowest and wrote the most reconciliation
data among these cases; its stage high-water was about 100 MB, with a separate
9.7 MB rollback-journal high-water.
These are synthetic reconciliation measurements, not end-to-end migration
results. They exclude IMAP fetching, transfer, concurrent workers, final
evidence/report commits, and large-byte messages. The 22 MiB per-process RSS
does not include the separate cold compilation in the outer timed command.
This four-shape run does not replace the typical-shape size matrix above or
establish a general disk budget, provider capacity, or production limit.

## When verification reaches a limit

Every bound above fails closed, but the transfer has usually finished by the
time verification runs. MailSwiftSync therefore keeps four outcomes apart and
never turns missing evidence into success:

| Outcome | Run status | Mailbox state | Attention reason |
| --- | --- | --- | --- |
| Transfer failed | `failed` (or `cancelled`) | `failed` / `attention` | Transfer class, for example `transport_failed` |
| Transfer completed, verification failed | `completed` (imapsync message verification) or `verification_failed` (Dovecot verification) | `attention` | `verification_incomplete` |
| Transfer completed, verification stopped at a safety limit | `completed` | `attention` | `verification_limit_exceeded` |
| Transfer completed and verification ran | `completed` | `verified`, or `verification_difference` for differences | none, or `verification_difference` |

A limit is tagged where it is enforced as `[verification_limit=<code>]` and
recorded in the run detail together with operator guidance. The operator
project report exposes it per run as `verification_limit` (`code`,
`resumable`, `guidance`). The codes are stable for automation:

| Code | Bound | Retry behavior | Guidance |
| --- | --- | --- | --- |
| `folder_inventory` | LIST inventory 32 MiB or 100,000 folders | No | Exclude folders or split the account |
| `response_size` | One IMAP response 64 MiB | No | Bodies are fetched in ranges, so this points to unusual headers or a misbehaving server; use metadata verification for the mailbox |
| `fetched_state` | Transient fetched state 256 MiB | Retryable; unfinished or changed folders rescan | Rerun; unchanged complete metadata folders may be reused only with tracked snapshot equality |
| `message_count` | 1,000,000 messages per endpoint | No | Split into smaller folder scopes or accept the difference explicitly |
| `body_hash_message_count` | 100,000 messages per endpoint in ephemeral body-hash mode | No | Use a durable verification run or disable body-hash verification to obtain metadata evidence |
| `body_hash_message_size` | Per-message body-hash bound | No | Raise the bound (up to 2 GiB, within the total bound) or disable body hashing |
| `body_hash_total_size` | Total body-hash bound | No | Raise the bound (up to 8 GiB) or disable body hashing |
| `reconciliation_state` | Reconciliation state, or 64 MiB in-memory mismatch detail (ephemeral runs) | No | Inspect the transfer and run another delta pass |
| `deadline` | Verification exceeded the migration timeout | Retryable; unfinished or changed folders rescan | Rerun for another attempt, or raise the migration timeout |

"Retryable" means the same plan may make progress on another attempt. On a
durable metadata retry, a committed partial prefix resumes at its next sequence
only when a fresh SELECT matches UIDVALIDITY, UIDNEXT, EXISTS, and a tracked
HIGHESTMODSEQ; row count, UID cursor, and absence of old body fingerprints are
validated before reuse. A fully completed folder can likewise be reused only
when its staged row count equals EXISTS. Changed or untracked snapshots restart
from the first page, and all body fingerprints are fetched again. This guards
mutable FLAGS and avoids treating saved-page presence alone as proof. Folders
absent from the fresh LIST are pruned before scanning begins; the source and
destination are still not one atomic snapshot.
A folder that stops at a limit tags the whole account result, even
when its own detail is truncated from the folder-failure summary. A single
IMAP command that stalls for 15 seconds is treated as a provider or transport
failure, not a limit, because retrying can succeed.

The 1,000,000-message endpoint ceiling, page-state estimate, folder limits, and
body-proof bounds are implementation limits, not a qualified enterprise
capacity commitment. Larger scale claims require repeatable end-to-end tests
on representative provider pairs, message distributions, storage, and
recovery scenarios. The current hosted Gmail/Workspace, Exchange Online, and
Fastmail routes remain unqualified; see the
[compatibility matrix](compatibility-matrix.md).

The durable-stage benchmark can be run at different per-endpoint sizes with:

```sh
MAILSWIFTSYNC_RECONCILIATION_BENCH_MESSAGES=100000 \
  cargo test --release durable_stage_reconciliation_benchmark -- --ignored --nocapture
```

For the scale script, the stage defaults to `target/verification-scale` and
the selected filesystem is printed before measurements begin. Set
`MAILSWIFTSYNC_RECONCILIATION_BENCH_DIR` to a path on the storage class being
qualified; do not treat a tmpfs or container overlay result as physical-disk
evidence.

This isolated synthetic benchmark must not be cited as end-to-end migration or
provider qualification evidence.
# Identity evidence qualification

RFC `Message-ID` values and generated `header-fingerprint` values are kept as
distinct identity provenance. Generated header fingerprints may support a
unique date/size candidate pairing, but never produce an exact metadata match;
content proof can strengthen evidence only through its separately bounded
body-hash path. RFC-ID exact matches and synthetic-identity candidates are
persisted as separate evidence-history counters and included in signed proof
digests and report JSON. Synthetic candidates do not imply body integrity.

## Current-head synthetic measurements (2026-11-19)

At commit `82e2f24bf11015e927d53e13596ebfeeeeffa93a`,
`scripts/benchmark-verification-scale.sh` was run with the typical fixture at
1,000, 10,000, and 100,000 messages per endpoint. The workspace was on an
AMD Ryzen 7 7735U system (16 logical CPUs, 14,734 MiB reported RAM), Linux
7.0.0-43-generic, Rust 1.92.0, and ext4 on NVMe. The host was not isolated;
these numbers are a reproducible local measurement, not a support commitment.

| Messages per endpoint | Staging | Reconciliation | Reconcile rate | Test-process peak RSS | Peak stage directory | Peak journal |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 20 ms | 24 ms | 41,666/s | 15 MiB | 1,011,712 B | 107,216 B |
| 10,000 | 256 ms | 327 ms | 30,581/s | 19 MiB | 10,124,288 B | 949,248 B |
| 100,000 | 2.904 s | 3.315 s | 30,165/s | 23 MiB | 105,372,120 B | 9,722,232 B |

All three cases met the script's 64 MiB test-process RSS and 20,000
messages/second reconciliation thresholds. The 100,000-message case recorded
98,000 matches and 2,000 intentional changed-ID mismatches; restart
reconciliation took 1.949 s. The outer `/usr/bin/time` reported 114,860 KiB
maximum RSS for the complete Cargo command, which includes the test harness and
is a different scope from the benchmark's per-test process measurement. These
synthetic results exclude IMAP fetching, transfer, final evidence persistence,
provider behavior, and the 1,000,000-message case.

The ledger workload was also measured on this commit with 2,000 and 10,000
mailboxes (20 write batches per mailbox) while two read-only connections
polled the ledger. That benchmark stored its database on `/run/user/1000`
(tmpfs), so its storage and latency numbers are not comparable to the ext4
verification-stage measurements above.

| Mailboxes | Writes | Write p99 | Read-only-open p95 | WAL high-water | Busy errors | Backup |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | 44,000 | 769 μs | 22.104 ms (101 opens) | 5,214 KiB | 0 | 81 ms |
| 10,000 | 220,000 | 2.450 ms | 114.864 ms (31 opens) | 11,305 KiB | 0 | 322 ms |

The rising read-only-open time supports reusing a validated read connection in
long-running polling paths instead of reopening and fully validating the
ledger on each poll. The unattended supervisor and the GUI mailbox queue
already retain their read-only connections. The measurements do not establish
a universal open-latency budget or a 100,000-mailbox fleet result.
