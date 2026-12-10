# Move your mailbox

This guide is for one person moving their own email from one account to
another, for example from an old hosting provider to Gmail or Fastmail. You
do not need to know how IMAP works. If you have your sign-in details ready,
setup takes about ten minutes; provider or organization approval can take
longer. The copy itself can take minutes to hours, depending on how much mail
you have.

**Your old mailbox is never changed.** MailSwiftSync only reads from it and
only writes to the new account.

## Before you start

You need, for **both** accounts:

- the email address (or user name), and
- a sign-in method your provider allows for mail apps. Depending on the
  provider, this may be a password, an app password, or browser sign-in.

For password-based sign-in, many providers require an **app password** instead
of your normal password. Common examples:

| Provider | What to use |
|----------|-------------|
| Personal Gmail | A Google app password: turn on 2-Step Verification, then open <https://myaccount.google.com/apppasswords> |
| Google Workspace | Browser sign-in with a registered OAuth app, or an app password if your organization allows it; see [Provider setup](../../PROVIDER_SETUP.md#google-workspace) |
| iCloud Mail | An app-specific password from <https://account.apple.com> → Sign-In and Security |
| Yahoo Mail, AOL Mail | An app password from the account's security settings |
| Fastmail | An app password from Fastmail's security settings |
| Microsoft 365 / Outlook.com | Sign-in through a registered OAuth app is required; see [Provider setup](../../PROVIDER_SETUP.md#microsoft-365--outlook) |
| Your web host (cPanel and similar) | Usually the mailbox password you set in the hosting panel |

More detail for each provider: [Provider setup](../../PROVIDER_SETUP.md).

## 1. Install

Follow the one-line install in the [README](../../README.md#quick-start). When
the installer offers to install the **imapsync** engine, say yes for a
usual IMAP-to-IMAP move: it is the program that copies the mail. If the new
mailbox is a local Dovecot account on this computer, you can skip imapsync;
choose **Local Dovecot migration (doveadm)** in **Plan → Advanced migration
settings** and make sure `doveadm` is installed.

If you chose the IMAP-to-IMAP route and skipped installation, click the
**Install imapsync 2.314** button in MailSwiftSync.

## 2. Enter the two accounts

1. Open MailSwiftSync.
2. On **Overview**, click **Configure first mailbox**.
3. In **Source account** (the old mailbox), type the email address under
   **User**. For a listed provider, choose it under **Provider** and MailSwiftSync
   fills in its server. For your own domain, choose **Other IMAP server** and
   click **Look up settings for …** under the server field when it appears.
   The lookup asks the domain's mail-setup servers for an IMAP address; it sends the domain,
   not your full email address. If no settings are found, enter the server your
   provider documents. A suggested `imap.example.com` address is only a guess,
   and the card labels it as one. Each account looks up on its own, and
   **Cancel lookup** stops a slow lookup. Enter the password after the lookup
   finishes: a lookup that fills in a new server clears a password typed
   earlier, and the status bar asks you to enter it again.
4. Complete the sign-in method shown for that provider: connect in the browser
   when offered, or enter the password or app password for password-based
   sign-in. Click **Remember this password securely** to keep it in your
   computer's keychain; otherwise it is kept only until MailSwiftSync closes.
5. For an IMAP destination, repeat these steps in **Destination account** (the
   new mailbox). For a local Dovecot destination, the card says **Local
   Dovecot destination**; you do not enter a destination server, password, or
   port. The local `doveadm` command writes to the selected Dovecot user.

For the usual IMAP-to-IMAP move, you can leave the other **Advanced** settings
alone. If you chose the local Dovecot route, keep **Local Dovecot migration
(doveadm)** selected there.

## 3. Test, then try it without copying

The **Plan** page has one primary button. Click it each time it changes:

1. **Assess configuration** checks that the plan is complete. The status line
   says what is still missing, or "The plan is complete. Next: Test both
   accounts".
2. **Test both accounts** signs in to both accounts and
   lists their folders. Nothing is copied.
3. **Rehearse migration** is a rehearsal: the copy engine signs in and works out
   what it would copy, but writes nothing. Open **Activity** to watch it.

If a step fails, the message says what to fix, usually a wrong password or
server. See [Troubleshooting](Troubleshooting.md), or run
`mailswiftsync doctor` in a terminal for a checklist.

## 4. Copy your mail

When the rehearsal has passed, the button becomes **Start live migration**.
Click it, check that the destination named in the confirmation is your new
account, and confirm.

- Keep MailSwiftSync open until **Activity** says the migration has finished.
- If a run is interrupted, open **Recovery**, review the displayed resume
  behavior, and follow its suggested retry. The engine may check messages it
  already transferred again. If you reopened MailSwiftSync, re-enter passwords
  or temporary access tokens unless the credential is available from **OS
  keyring credentials…**. Profiles save credential references, not passwords
  or access tokens. After the retry, check **Verification** before treating
  the migration as complete.
- If you change anything in the plan, MailSwiftSync asks for a new rehearsal
  first.

## 5. Check the result

Open **Verification** and read the evidence level shown for the mailbox.
Metadata verification compares message identity and modeled details; it does
not compare message bodies. Body-hash verification compares content only for
the coverage shown in its report. If the result lists differences or
exceptions, follow the suggested review before treating the migration as
complete.

## 6. Catch up before you switch

If mail keeps arriving at the old address while you move, run the migration
again just before you switch over (for example, before you change your
domain's mail settings). The engine checks both mailboxes and transfers what
is missing at the destination; run **Verification** again afterward.

## Good to know

- MailSwiftSync does not keep your passwords in its files. You type them again
  next time, unless you save them in your computer's keyring.
- Moving many mailboxes for an organization? See
  [Bulk migrations](Bulk-migrations.md) and the
  [Production runbook](Production-runbook.md).
