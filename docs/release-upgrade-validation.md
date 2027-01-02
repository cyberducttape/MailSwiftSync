# Release upgrade and provider-failure validation

## Persisted schema upgrade matrix

The unit suite exercises migration mechanics, including legacy schema shapes,
current-schema repair, readonly migration copies, backup creation, and
rollback-preserving upgrades. Those tests are not a substitute for opening
databases written by each released binary.

For upgrade memory, time and write-lock measurements on large synthetic
ledgers, see the
[OAuth snapshot index upgrade benchmark](oauth-index-migration-benchmark.md).

Before an RC, create owner-only SQLite fixtures with the exact binaries below.
Each fixture must contain real persisted states, not an empty database:

| Source fixture | Target binary | Required states |
|---|---|---|
| 0.8 release | 0.9 release | queued, running, cancelled, verification difference, verified, recovery guidance, webhook outbox |
| 0.9 release | RC release | the same states plus active wave/batch rows and transfer-pass provenance |
| RC release | 1.0 release | the same states plus signed customer certificate, backup, and partially staged verification |

For every upgrade, verify schema version, SQLite integrity, migration backup,
row counts, foreign-key/index invariants, durable state transitions, evidence
history, recovery output, and customer-proof verification. Then resume one
interrupted mailbox and one interrupted batch from each fixture, and compare
the final state with a clean control run. Preserve the fixture digest and
upgrade logs with the release evidence.

Until these binary-produced fixtures exist, the project should claim
backward-compatible migration coverage from the automated legacy-schema tests,
not proven 0.8→0.9→RC→1.0 persistence compatibility.

## Package qualification for 0.1.0-alpha.5

The **Package qualification** workflow builds the Linux x86_64 packages from
one commit, the way a release does, and runs two labs on them. In a release it
tests the packages about to be published, which waits for it to pass.

- `scripts/candidate-package-lab.sh` installs a package on a clean system,
  checks that the program reports the expected commit, requires
  `doctor --strict` to refuse a host without an engine, installs the engine
  with the product's own command, and then runs the full Dovecot fixture:
  copy, verification, evidence, and every crash drill.
- `scripts/package-upgrade-lab.sh` lets the published 0.1.0-alpha.4 package
  create real ledgers with that release's own fixture, kills a copy midway,
  upgrades the package, and checks the ledgers, backups, rollback, evidence,
  the interrupted copy, and a further incremental copy.

Local runs on 2027-01-02, x86_64, in containers, with imapsync 2.314 and
disposable Dovecot servers:

| Check | Commit | Package SHA-256 | Result |
|---|---|---|---|
| Clean install and fixture, Ubuntu 24.04 | `eb6ce04a` | `.deb` `e55b0c7a…` | Passed |
| Clean install and fixture, Debian 12 | `eb6ce04a` | `.deb` `e55b0c7a…` | Passed |
| Clean install and fixture, Fedora 42 | `f76279e5` | `.rpm` `d9a418db…` | Passed |
| Upgrade from published 0.1.0-alpha.4, Ubuntu 24.04 | `f76279e5` | `.deb` `f112f930…` | Passed: 10 ledgers went from schema 40 to 43 with every row kept (except the process records that recovery clears) and a backup each; alpha.4 refused the upgraded ledgers and reopened all its backups; the killed copy finished with every Message-ID once |
| Linux ARM64 packages | | | **Pending** |
| Windows installer: install, copy, upgrade, uninstall | | | **Pending** |
| macOS disk images, Apple silicon and Intel | | | **Pending** |
| Desktop window after an upgrade, screen readers | | | **Pending** (needs a person) |
| Google Workspace, Microsoft 365, cPanel | | | **Pending** (needs test accounts) |

`eb6ce04a` differs from `f76279e5` in product code only in how `install-engine`
behaves when it is run as root. These are candidate builds, not published
release files; the workflow repeats the checks on the commit being released.

## Provider failure matrix

Provider qualification must inject or observe each failure class on every
provider pair and record the exact engine output, classified failure, retry
decision, durable state, operator guidance, and final verification result:

- throttling and HTTP/IMAP 429-style responses;
- destination quota exhaustion and APPEND limits;
- access-token expiry and refresh-token rotation during a long run;
- temporary IMAP disconnects and reconnect exhaustion;
- server-side folder-count/name/size limits;
- messages exceeding provider or engine size limits; and
- suspended, disabled, or policy-blocked accounts.

These cases are release evidence only when exercised against the real provider
or a faithful provider-controlled test tenant. Unit signatures and generic
IMAP fixtures validate classification plumbing, not provider behavior.
