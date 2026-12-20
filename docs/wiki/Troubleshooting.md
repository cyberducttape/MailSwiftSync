# Troubleshooting

Start with a setup check. In a terminal, run:

```text
mailswiftsync doctor
```

It prints a checklist of the engine, keyring, saved plan, and database, with
what to do for anything that is not ready. Add `--connect` to also test the
TLS connection to the saved plan's servers (it does not sign in).

## “Windows protected your PC” or “MailSwiftSync Not Opened”

Preview builds may not be signed yet, so Windows and macOS warn the first time
you open them. On Windows, click **More info**, then **Run anyway**. On a Mac,
open **System Settings → Privacy & Security**, scroll down and click
**Open Anyway** next to MailSwiftSync. You only need to do this once.

## “Apple's Rosetta could not be installed”

On a Mac with Apple silicon and no Homebrew, MailSwiftSync's engine is an
Intel program that runs through Apple's Rosetta. Installing the engine
installs Rosetta first and asks for your password. If that was cancelled or
failed, open Terminal, run
`sudo softwareupdate --install-rosetta --agree-to-license`, then click
**Install imapsync 2.314** again.

## “imapsync … is installed, but not the qualified version”

Mail would still be copied, but MailSwiftSync could not verify the result.
Click **Install imapsync 2.314** in the banner, or run
`mailswiftsync install-engine`.

## “Could not start imapsync”

MailSwiftSync could not find or execute the configured program. Run
`mailswiftsync install-engine`, or install imapsync yourself and either add it
to PATH or enter its complete file path in **imapsync executable**.

## Login failure (“authentication failed”, “invalid credentials”)

The server refused the user name or password. The message after **Test both
accounts** says what that provider needs. Most often:

- **Gmail, iCloud, Yahoo, AOL, Fastmail:** use an **app password**, not your
  normal password. See [Move your mailbox](Move-your-mailbox.md#before-you-start)
  for where to create one.
- **Gmail says “web login required”:** sign in to the account in a browser,
  approve the security prompt, then try again.
- **Microsoft 365 / Outlook.com:** passwords are not accepted over IMAP; use
  **Connect Microsoft 365 account**.
- **Hosting providers:** check the full email address as the user name and
  that IMAP is enabled for the mailbox in the hosting panel.

After fixing the sign-in, click **Test both accounts** again. When both accounts
pass, click **Rehearse migration** before going live.

## Cannot connect (“timed out”, “connection refused”, “DNS resolution”)

- Check the server name for typos. For your own domain, ask your host for the
  IMAP server name; `imap.yourdomain` is only a guess.
- The usual port is 993 (implicit TLS). Some servers use 143 with STARTTLS;
  change both under **Advanced connection settings**.
- A firewall, VPN, or company network may block port 993. Try another network.

## Certificate errors

The server's certificate could not be verified, for example because it was
issued for a different name. Use the server name your provider documents (for
shared hosting this is often the host's own name, not `mail.yourdomain`). If
your organization uses its own certificate authority, add its PEM bundle as
**CA bundle** under **Advanced connection settings**. Never turn off
certificate checks to get past this.

## Folder mapping is wrong

Do not start the live copy while folders are going to the wrong places.

1. Click **Rehearse migration** and inspect the folder list in **Activity**.
2. On **Plan**, open **Advanced migration settings** and click **Suggest
   mappings from server folder roles**. Review the proposed destinations; you
   can edit them under **Typed folder mappings**.
3. Rehearse again and check the folder list before starting the live copy.

**Map standard folders automatically** is for exploring a mapping; live runs
cannot use it because MailSwiftSync cannot independently verify its resolved
rules. Keep mapping rules out of **Extra imapsync options**; use the typed
controls so the same rules are applied during transfer and verification. If
the proposed mapping is unclear, stop and include the sanitized support
summary when asking for help.

## The destination has unexpected mail

Stop live runs and preserve the journal. Do not add deletion options as a quick fix. Check that the right-side account is the intended destination, then test again with a separate mailbox.

## The journal stops changing

Large mailboxes can take time. Check network connectivity and leave the application open. When imapsync exits, MailSwiftSync reports whether the transfer was engine-confirmed, needs a final delta, or requires verification review; a zero exit status alone is not treated as proof of completion.

## Still stuck?

On **Activity**, click **Copy support summary** and include it when you ask
for help. It leaves out passwords and message content. For a fuller,
sanitized bundle run `mailswiftsync support-bundle <state.db> <out>`.
