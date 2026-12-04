# Troubleshooting

Start with a setup check. In a terminal, run:

```text
mailswiftsync doctor
```

It prints a checklist of the engine, keyring, saved plan, and database, with
what to do for anything that is not ready. Add `--connect` to also test the
TLS connection to the saved plan's servers (it does not sign in).

## “imapsync … is installed, but not the qualified version”

Mail would still be copied, but MailSwiftSync could not verify the result.
Click **Install qualified imapsync 2.314** in the banner, or run
`mailswiftsync install-engine`.

## “Could not start imapsync”

MailSwiftSync could not find or execute the configured program. Run
`mailswiftsync install-engine`, or install imapsync yourself and either add it
to PATH or enter its complete file path in **imapsync executable**.

## Login failure (“authentication failed”, “invalid credentials”)

The server refused the user name or password. The message after **Test
accounts and inspect namespaces** says what that provider needs. Most often:

- **Gmail, iCloud, Yahoo, AOL, Fastmail:** use an **app password**, not your
  normal password. See [Move your mailbox](Move-your-mailbox.md#before-you-start)
  for where to create one.
- **Gmail says “web login required”:** sign in to the account in a browser,
  approve the security prompt, then try again.
- **Microsoft 365 / Outlook.com:** passwords are not accepted over IMAP; use
  **Connect Microsoft 365 account**.
- **Hosting providers:** check the full email address as the user name and
  that IMAP is enabled for the mailbox in the hosting panel.

Fixing the password needs no other changes: test the accounts again and run
the preflight again before going live.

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

Click **Run preflight** and examine the **Activity** log. Express the intended mapping as **Typed folder mappings** under **Advanced migration settings**: exact source-to-destination rules and exclusions are part of the immutable plan and are reused by independent verification. **Map standard folders automatically** can help you explore the mapping during preflight, but live runs with automap are rejected because its resolved mapping cannot be verified. **Suggest mappings from server folder roles** proposes typed mappings for the standard special folders from both servers' advertised roles. The Extra imapsync options field is intentionally limited to MailSwiftSync’s documented tuning options; unsupported mapping flags must be handled through a typed product control or a reviewed engine-specific workflow.

## The destination has unexpected mail

Stop live runs and preserve the journal. Do not add deletion options as a quick fix. Check that the right-side account is the intended destination, then test again with a separate mailbox.

## The journal stops changing

Large mailboxes can take time. Check network connectivity and leave the application open. When imapsync exits, MailSwiftSync reports whether the transfer was engine-confirmed, needs a final delta, or requires verification review; a zero exit status alone is not treated as proof of completion.

## Still stuck?

On **Activity**, click **Copy support summary** and include it when you ask
for help. It leaves out passwords and message content. For a fuller,
sanitized bundle run `mailswiftsync support-bundle <state.db> <out>`.
