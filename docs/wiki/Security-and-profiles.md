# Profiles, passwords, and security

## What MailSwiftSync saves

Saved profiles contain only non-secret configuration: profile name, hosts, usernames, OS-keyring IDs, imapsync path, checkboxes, and extra options. The profile is stored in the standard operating-system configuration directory under `mailswiftsync/profile.toml`. On Unix, profile and SQLite state files are restricted to owner read/write permissions (`0600`) where the platform permits it.

New profiles use a TOML envelope with `format = "mailswiftsync-profile"` and
`format_version = 1`. Older bare-profile TOML files are treated as the explicit
legacy format and remain readable. Unknown format identifiers and unsupported
future versions are rejected; they are never partially loaded using defaults.

Profile reads reject symlinks and special files, including FIFOs, instead of
following them or waiting for a writer. Profile saves run in a tracked
background operation. The save takes a lock shared with other MailSwiftSync
profile updates and compares the file revision captured when the application
loaded it; if another process changed the profile, reload and review the
current settings before retrying.

If the saved profile is malformed or uses an unsupported format, startup
blocks migration execution and offers an explicit **Repair and save profile**
confirmation. Confirming it first preserves the unreadable file as a private
backup, then writes the current form as the replacement. If the file cannot be
safely read and fingerprinted, has changed since the repair dialog opened, or
cannot be backed up, the replacement is refused and the original is left
untouched. Review the backup path shown after a successful repair.

## What it does not save

MailSwiftSync does not save passwords, sync output, or mailbox contents. Password fields are blank after a restart.

## Credential delivery and process visibility

The native verifier refreshes automatic OAuth credentials before the scan and again before any session reconnect. Standalone `reverify` refreshes both sides before its initial connections; without a configured refresh credential, a supplied access token is used as-is and may expire during a long scan.

Here, “owner-only” for an existing directory means owner-owned and not
writable by group or other users; readable mode bits may remain. Newly created
private directories use mode 0700, and credential files themselves are always
owner-only.

For imapsync runs, MailSwiftSync writes passwords to short-lived owner-only passfiles and OAuth access tokens to short-lived owner-only token files, then removes their private runtime directory after the child exits. The runtime base uses `XDG_RUNTIME_DIR` when available and otherwise a dedicated system temporary directory; it is owner-only on Unix. On Windows, short-lived files, locks, and the ledger receive protected ACLs granting access only to the current owner and LocalSystem, rather than relying on inherited permissions. Signing keys are different: the signer verifies that a selected key file has a protected DACL containing only the file owner and LocalSystem, and refuses to read a broad or inherited key ACL. Apply an owner/System-only ACL before using a Windows signing key; the signer does not silently repair an unsafe key. After acquiring the application workspace lock and completing startup recovery, MailSwiftSync removes abandoned, namespaced runtime directories older than seven days. If a recorded process identity cannot be verified, cleanup is deferred rather than risking an active credential file. This reduces exposure but cannot guarantee secure deletion on every filesystem. Passwords and OAuth tokens may be loaded from the OS keyring for the active session; only the keyring ID is saved in the profile. For local Dovecot runs, MailSwiftSync creates a private temporary config that includes the selected destination config and reads the source password from an owner-only file; the config and file remain until transfer and verification complete, and neither contains the password in process arguments. Remote Dovecot execution is currently unavailable until a secret broker can safely deliver credentials without destination-host process exposure. Use local doveadm or imapsync until then.

The command preview intentionally redacts passwords and OAuth tokens, but the preview is not a substitute for host-level process security. OS-keyring references improve operator-managed sessions. MailSwiftSync supports operator-supplied XOAUTH2 access tokens for imapsync, and — once a token endpoint, client ID/secret, and refresh token are stored under an OS-keyring ID (Settings → the keyring dialog's "Automatic OAuth refresh" section) — automatically exchanges them for a fresh access token before each live launch. The imapsync reconnect callback (`--oauthrefreshcmd1/2`) runs on Linux, macOS and Windows; on Windows a path containing `%` or `"` is refused rather than escaped. The independent native verifier refreshes before it connects and on supported reconnect paths. Rotated refresh tokens are persisted back to the configured keyring or refresh-config file. If a persistence attempt fails after rotation, a private recovery record is retained for the next refresh attempt; it contains credentials in plaintext protected only by owner-only filesystem permissions and the local OS account boundary. Keyring recovery uses a hashed keyring ID; file-backed recovery uses a sibling sidecar. Recovery refuses to overwrite a keyring entry or config file that no longer matches either the pre-rotation or rotated value. The initial refresh token comes from `mailswiftsync oauth-authorize` (a browser consent flow with PKCE against the operator's registered application) or from the provider's own tooling, and unattended secret brokering beyond the OS keyring is still required before describing unattended credential delivery as enterprise-grade.

The application holds an exclusive lock beside the SQLite database while it is open. This prevents a second MailSwiftSync instance from treating a live first instance as an abandoned owner during startup recovery. If the lock message appears, close the existing window; do not delete the lock file casually. imapsync is also started with `--nolog` so diagnostic output remains under MailSwiftSync’s journal and report policy rather than creating an unmanaged `LOG_imapsync/` file.

New OAuth keyring IDs can have durable lifecycle records while they are being
stored or attached to a profile. An unreferenced entry is not deleted
automatically: startup preserves it for review unless a readable profile
already proves it is attached. Before an operator-confirmed cleanup, MailSwiftSync
checks the saved profile, the active workspace's mailbox plans, and historical
run snapshots. If any check is unreadable or uncertain, cleanup stays blocked.
The active workspace cannot establish ownership across other workspaces or
backups that share the OS keyring; inspect those separately before approving
deletion. See the [credential lifecycle guide](../distribution/CREDENTIAL-LIFECYCLE.md)
for the scope and limits of that review.

## Recommended practice

- Use provider-issued app passwords where available, or select OAuth 2.0 / XOAUTH2 for imapsync and provide a currently valid token with IMAP scope (or, once a refresh token is stored, let MailSwiftSync refresh it before launch and in the independent verifier; imapsync transfer reconnect callbacks are Unix-only). Run `mailswiftsync oauth-authorize` once to obtain and store the initial refresh configuration, or obtain the refresh token through the provider's own tooling.
- Plain source IMAP requires an explicit acknowledgement before any authenticated operation, including preflight, because the check still transmits credentials and mailbox protocol traffic without transport encryption.
- Start against a test destination mailbox.
- Keep the source mailbox unchanged during the first migration.
- Export the verification report and project-health summary for the durable audit record; the visible journal is bounded diagnostic context.
- Restrict access to the computer while a live migration is running.
