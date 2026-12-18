# Install and first launch

## What you need

- MailSwiftSync installed. Follow the [README quick start](../../README.md#quick-start)
  or [installation guide](../distribution/INSTALL.md).
- For most IMAP-to-IMAP migrations, let MailSwiftSync install the recommended
  `imapsync` engine when it offers. Some Linux package managers ask for an
  administrator password. For a local Dovecot destination, use the Dovecot
  engine and make sure `doveadm` is available on this computer.
- Login details for both IMAP accounts.
- A separate test mailbox is optional. Use one if you want to try a live copy
  before moving important mail; the sign-in tests and rehearsal do not copy
  messages.

## Start MailSwiftSync

Download the installer for your computer from the
[Releases page](https://github.com/cyberducttape/MailSwiftSync/releases). The
top of each release page lists which file to pick:

- **Windows:** `MailSwiftSync-Windows-Setup.exe`. Double-click it and follow
  the setup. Keep **Install the mail-copy engine** ticked and setup installs
  imapsync 2.314 for you; it can open MailSwiftSync when it finishes.
- **Mac:** `MailSwiftSync-Mac-AppleSilicon.dmg` (M1 or newer) or
  `MailSwiftSync-Mac-Intel.dmg`. Open it and drag **MailSwiftSync** into
  **Applications**.
- **Linux:** the `.deb` (Ubuntu, Debian, Mint) or `.rpm` (Fedora, RHEL)
  package. Double-click it to open your software installer.

Preview builds may not be signed yet. If Windows shows **Windows protected
your PC**, click **More info**, then **Run anyway**. If macOS says
MailSwiftSync was not opened, open **System Settings → Privacy & Security**
and click **Open Anyway**.

Portable archives, checksum and signature checks, and the command-line
installers are in the
[distribution installation guide](../distribution/INSTALL.md).

For a source checkout only, build and start with:

```bash
cargo run --release
```

Most users do not need to set an engine path: choose **Install imapsync 2.314**
in the setup banner, or open **Engine setup…**. Only if you installed imapsync
manually outside your PATH, enter its full path in **imapsync executable** on
the **Plan** page.

## Follow the safe first migration

![First launch — the Overview shows the four steps for a first mailbox migration](assets/first-run.png)

1. On **Overview**, click **Configure first mailbox**. On **Plan**, enter the
   source and destination. Saving a profile is optional; it lets you reuse
   server names and options later, but does not save passwords.
2. Click the primary button through **Assess configuration**, **Test both accounts**, and **Rehearse migration**. None of these write to the destination.
3. Read any warnings and check that the destination and folder plan are right.
4. If you are moving many accounts, migrate and verify one representative
   mailbox before adding the rest.
5. Click **Start live migration** and confirm the destination named in the
   dialog. After the copy finishes, open **Verification** and export the report.

## Fill in the two account cards

![Migration plan page — Default dark theme](assets/migration-plan.png)

The left card is **Source account**. This is the mailbox you are copying from.

The right card is **Destination account**. This is the mailbox that receives copied messages. With the Dovecot engine it becomes **Local Dovecot destination**: no destination password, port, or TLS setting applies, because Dovecot writes to local storage.

Each card starts with the **Provider**, then asks only for what that provider needs:

- **Provider** — Google Workspace, Microsoft 365, Fastmail, Zoho Mail, cPanel / Dovecot, or **Other IMAP server**. A hosted provider fills in its IMAP endpoint and preferred authentication.
- **Server** — shown only for **Other IMAP server** and cPanel / Dovecot, such as `imap.example.com`.
- **User** — usually the complete email address.
- **Sign-in** — for Google Workspace and Microsoft 365, click **Connect … account** to authorize in the browser with your registered OAuth app (see [OAUTH_SETUP.md](../../OAUTH_SETUP.md#authorize-with-mailswiftsync)); a temporary access token can be pasted instead. Password providers show a **Password** field for the account or app password.

**Advanced connection settings** below each card hold the server override for hosted providers, the **Authentication** method override, the port, an optional OS-keyring **Credential ID**, an enterprise **CA bundle**, an optional **Certificate pin (SHA-256)** (used for probe qualification but currently rejected for transfer plans), and **TLS**. The migration method (imapsync or local Dovecot) is under **Advanced migration settings**.

Do not reverse the cards. MailSwiftSync never treats the destination as a source unless you put it in the left card.

## Save a profile

Click **Save profile** to remember the plan name, server names, usernames, selected options, and executable path. Passwords are deliberately excluded. You must re-enter them after restarting MailSwiftSync, or store them in the OS keyring with **OS keyring credentials…** in the **Tools** row.
