# MailSwiftSync Wiki

MailSwiftSync is a local mailbox migration control plane. It uses Dovecot's native `doveadm`/dsync workflow when the destination is Dovecot, and `imapsync` for arbitrary IMAP-to-IMAP work. It helps you plan a migration, test it safely, keep a durable project record, and verify the result.

![MailSwiftSync Overview with a loaded batch queue — Default dark theme](assets/overview.png)

*Overview page of the current release with placeholder `.example` data: queue status, the recommended next step, and progress through the migration workflow and project lifecycle.*

**Moving your own mailbox?** Start with [Move your mailbox](Move-your-mailbox.md), a short guide that needs no IMAP knowledge.

## Start here

1. Install local `doveadm` on the Dovecot destination controller, or install `imapsync` for the fallback path. Remote Dovecot execution is unavailable until a secret-safe broker exists.
2. Open MailSwiftSync and select a migration project under **Projects**, or start a new plan.
3. On **Plan**, choose the engine (the default suits most IMAP-to-IMAP moves).
4. Enter the source and destination account details.
5. Click **Preview command** and check the servers and usernames in the redacted command.
6. Click the primary button through **Assess configuration** and **Test accounts and inspect namespaces**, then **Run preflight** against a test destination mailbox. The engine runs without changing the destination.
7. Confirm the mailbox is **Ready** and the preflight plan still matches the current fields. Only then does the primary button become **Start live migration**, which asks for confirmation. Changing endpoints, users, engine, TLS, ports, or controlled options requires another preflight.

![Migration plan page — Default dark theme](assets/migration-plan.png)

## Choose the right engine

- **Dovecot native** is the recommended path when the destination is Dovecot and you have destination-side administrative access. MailSwiftSync plans `doveadm`/dsync with an `imapc` source.
- **imapsync fallback** is for arbitrary IMAP-to-IMAP migrations where destination-native tooling is unavailable.

MailSwiftSync is the planning, execution, verification, and audit layer around those engines. It does not replace their server-side semantics or bundle a hosted migration service.

## Recovery and evidence

Projects, mailbox states, run IDs, redacted events, and verification evidence are stored in a local SQLite ledger. Interrupted jobs reopen in **Attention** for review rather than being treated as successful. Imported batch queues restore their secret-free configuration after restart, but passwords are never persisted and must be entered again.

Verification currently uses live TLS-imapsync metadata reconciliation to detect missing/extra/changed messages at the metadata level, supplemented by aggregate Dovecot folder/message/size totals. Metadata-level reconciliation is useful evidence but is not message-body proof; unresolved or incomplete evidence remains pending review.

## Guides

- [Install and first launch](Install-and-first-launch.md)
- [Run a safe migration](Run-a-safe-migration.md)
- [Provider runbooks](Provider-runbooks.md)
- [Production migration runbook](Production-runbook.md)
- [Bulk migrations from CSV or Excel](Bulk-migrations.md)
- [Scaling large migrations](Scaling-large-migrations.md)
- [Fleet visibility](Fleet-visibility.md)
- [PSA and ticketing notifications](PSA-notifications.md)
- [Profiles, passwords, and security](Security-and-profiles.md)
- [Troubleshooting](Troubleshooting.md)
