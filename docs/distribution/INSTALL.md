# MailSwiftSync installation

MailSwiftSync is the migration control plane. It does not bundle an IMAP
engine or configure a mail server.

## One-line install (recommended)

```bash
# Linux and macOS: installs to ~/.local/bin, no sudo
curl -fsSL https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.sh | sh
```

```powershell
# Windows: installs to %LOCALAPPDATA%\Programs\MailSwiftSync, no administrator rights
irm https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.ps1 | iex
```

The installer picks the newest published build for the host, refuses it
unless its SHA-256 matches the release's `.sha256` file, installs it for the
current user, adds a menu or Start menu entry and a PATH entry (asking first),
and offers to run `mailswiftsync install-engine` for the qualified imapsync.
Where no build is published for the host it builds from source with Cargo.
Options: `--dir`, `--version TAG`, `--no-engine`, `--no-desktop`,
`--from-source`, and `--yes` to answer installer questions automatically
(`sh -s -- --yes` when piping). Engine package installation can still require
administrator authorization. The Windows script takes `-InstallDir`, `-Version`, `-NoEngine`,
`-NoShortcut`, and `-Yes`. Rerun it to update.

The checksum protects against a corrupted or truncated download, not against
a compromised release. When you need signer verification, use the manual
steps below.

## Install a release archive

1. Download the archive and its adjacent `.sha256` file from the same GitHub
   release. Keep both files in the same directory and use the archive matching
   the host (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
   `x86_64-pc-windows-msvc`, `aarch64-apple-darwin`, or `x86_64-apple-darwin`).
2. Verify the archive before extracting it.

On Linux:

```bash
sha256sum -c mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256

# After obtaining the organization's GPG public key and checking its
# fingerprint through a separate trusted channel:
gpg --verify mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256.asc \
  mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256
```

On macOS:

```bash
shasum -a 256 -c mailswiftsync-aarch64-apple-darwin.zip.sha256
```

On Windows PowerShell, compare the displayed digest with the value in the
adjacent `.sha256` file:

```powershell
Get-FileHash .\mailswiftsync-x86_64-pc-windows-msvc.zip -Algorithm SHA256
Get-Content .\mailswiftsync-x86_64-pc-windows-msvc.zip.sha256
```

3. For a stronger release check, download the release manifest and its
   checksum, then verify both before extracting:

```bash
sha256sum -c mailswiftsync-release-manifest.txt.sha256
sha256sum -c mailswiftsync-rust-sbom.cdx.json.sha256
```

Releases also include `mailswiftsync-image-sbom.spdx.json`, which inventories
the Debian packages in the final headless runtime image. The Rust SBOM covers
Cargo dependencies; the image SBOM covers operating-system packages and their
installed versions. Neither artifact claims source/file provenance for Debian
packages beyond what the package database exposes.

The manifest contains the digest of every release artifact. If the GitHub CLI
is installed, also verify the build provenance attached to the manifest:

```bash
gh attestation verify mailswiftsync-release-manifest.txt \
  --repo cyberducttape/MailSwiftSync
```

Run the attestation command from the directory containing the downloaded
manifest. It verifies provenance; it does not replace the adjacent checksum
checks.

4. Extract the verified archive. The release archive contains the
  MailSwiftSync binary, README, license, and operator installation guides.

## Install the Debian package

Linux release artifacts also include a host-architecture `.deb` package. Keep
the package and adjacent checksum together, then verify and install it:

```bash
sha256sum -c mailswiftsync_*.deb.sha256
gpg --verify mailswiftsync_*.deb.sha256.asc mailswiftsync_*.deb.sha256
sudo dpkg -i mailswiftsync_*.deb
```

The package installs the MailSwiftSync binary, documentation, and man page.
It does not bundle imapsync or Dovecot; follow the engine steps below.

## Install the RPM package

Linux release artifacts also include a host-architecture `.rpm` package
(x86_64 and aarch64) with the same contents as the Debian package. Verify and
install it with:

```bash
sha256sum -c mailswiftsync-*.rpm.sha256
gpg --verify mailswiftsync-*.rpm.sha256.asc mailswiftsync-*.rpm.sha256
sudo dnf install ./mailswiftsync-*.rpm
```

imapsync and Dovecot are weak dependencies (`Suggests`), never installed
implicitly. Signed APT and RPM repository metadata remain release work; until
then, install the verified package files directly.

## Configure the migration engine

5. Install the engine required by the migration:
   - arbitrary IMAP-to-IMAP on Debian/Ubuntu, Fedora/RHEL, Arch, macOS
     (with Homebrew) or Windows: run `mailswiftsync install-engine` (or
     **Install qualified imapsync 2.314** in **Choose migration engine**). It
     asks for confirmation first; pass `--yes` for a non-interactive install.
     Then, per platform:
     - Debian/Ubuntu: downloads the official 2.314 `.deb` over HTTPS, refuses
       it unless its SHA-256 matches the digest pinned in MailSwiftSync, and
       installs it with `apt-get` (via `sudo`, or `pkexec` from the desktop).
     - Fedora/RHEL and Arch: installs imapsync's Perl modules from the
       distribution with `dnf` or `pacman` (same elevation), then takes the
       `imapsync` script from the official 2.314 tarball, verified against its
       pinned SHA-256, into MailSwiftSync's private per-user `engines`
       directory. The distribution's own imapsync package is never installed.
       RHEL, CentOS Stream, Rocky and AlmaLinux need EPEL and CRB enabled;
       Arch should be up to date (`sudo pacman -Syu`).
     - macOS: runs `brew install imapsync` (Homebrew builds it from the same
       official tarball; no password needed).
     - Windows: unpacks the verified portable engine into the private
       `engines` directory.

     Every route then runs the engine and accepts it only if it reports 2.314.
   - arbitrary IMAP-to-IMAP on other platforms, or macOS without Homebrew:
     install imapsync 2.314 manually from the official distribution
     (<https://imapsync.lamiral.info/dist2/>) following its `INSTALL.d`
     instructions, or use the pinned container image. `install-engine` prints
     this guidance on these platforms and changes nothing.
   - Dovecot destination: install `doveadm` on the destination host.
     MailSwiftSync never installs, updates, or configures Dovecot.

6. Verify the engine in a terminal (`imapsync --version` or
   `doveadm --version`), or run `mailswiftsync doctor`. MailSwiftSync never
   updates an installed engine on its own; trusted verification evidence is
   qualified only for imapsync 2.314.

7. Run the extracted `mailswiftsync` binary. On Windows, run
   `mailswiftsync-x86_64-pc-windows-msvc.exe`.

8. If the engine is not on `PATH`, enter its absolute path in **imapsync executable**
   on the **Plan** page. Rehearse the migration against a representative destination
   mailbox first; **Start live migration** is offered only after it passes.

## Operational suitability

The current release is intended for attended technical-operator pilots on
known endpoints. Keep the dry preflight, live confirmation, and evidence
review gates in place; a service-manager deployment is not equivalent to
unattended production approval. Encrypted imapsync runs include independent
message-level reconciliation (metadata by default, optional bounded body
hashing); it has not yet been qualified against live providers. Browser OAuth
consent with PKCE for Google Workspace and Microsoft 365 is included (desktop
and `mailswiftsync oauth-authorize`) but not yet qualified against live
tenants; secret-safe remote Dovecot execution is not included. Portable release archives are signed when the release signing
environment is configured; Linux releases include signed-checksum Debian and RPM
packages for x86_64 and aarch64, while native Windows/macOS installer packages
are not currently published.

On macOS, process identity checks are deliberately conservative. If the
native process query cannot prove that a recorded child is the expected
process, MailSwiftSync refuses to signal it and leaves the work for operator
review. Use a Linux/Unix administration host for high-stakes migration
windows when stronger process supervision is required.

Release artifacts also carry GitHub build provenance and are published with a
release manifest. Windows archives contain Authenticode-signed binaries and
macOS archives contain Developer ID-signed binaries submitted to Apple
notarization; Linux archives have detached GPG signatures for their checksums.
The release signing key fingerprint must be obtained from the organization's
separate trusted channel before `gpg --verify` is meaningful. If `gh
attestation` is unavailable, retain the manifest, signatures, and checksum
files with the installed archive for later independent review.

For Linux headless deployments, see the [container deployment guide](../container.md)
and the [service-manager deployment guide](SERVICE.md).
