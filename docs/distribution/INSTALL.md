# MailSwiftSync installation

MailSwiftSync is the migration control plane. It does not bundle an IMAP
engine or configure a mail server.

## Desktop installation (recommended)

The currently published preview includes portable ZIP archives for Windows and macOS, Linux `.tar.gz` archives, Debian packages, and RPM packages. It does **not** include a Windows graphical setup executable or a macOS DMG. Download from the [GitHub Releases page](https://github.com/cyberducttape/MailSwiftSync/releases) and select an artifact listed for your platform below. The inventory was checked against `v0.1.0-alpha.4`; the accompanying [release manifest snapshot](release-manifest-v0.1.0-alpha.4.txt) records that release's artifact names and SHA-256 digests. There is not yet a stable release.

| Platform | Published artifact |
|---|---|
| Windows x86_64 | `mailswiftsync-x86_64-pc-windows-msvc.zip` |
| macOS Apple Silicon | `mailswiftsync-aarch64-apple-darwin.zip` |
| macOS Intel | `mailswiftsync-x86_64-apple-darwin.zip` |
| Linux x86_64 | `mailswiftsync-x86_64-unknown-linux-gnu.tar.gz`, `mailswiftsync_0.1.0.alpha.4_amd64.deb`, or `mailswiftsync-0.1.0.alpha.4-1.x86_64.rpm` |
| Linux aarch64 | `mailswiftsync-aarch64-unknown-linux-gnu.tar.gz`, `mailswiftsync_0.1.0.alpha.4_arm64.deb`, or `mailswiftsync-0.1.0.alpha.4-1.aarch64.rpm` |

Windows setup executables and macOS DMG bundles are planned formats; they are
not available in the published preview inventory yet.

**Windows provider limitation:** Microsoft 365 requires OAuth, but automatic
saved-token refresh is not yet supported by the Windows migration engine
command path. Windows users can supply a current access token for a short
migration; long-running Microsoft 365 migrations should be run from Linux or
macOS. The app shows this limitation on the Microsoft 365 account card before
sign-in.

## Command-line install (administrators and headless hosts)

```bash
# Linux and macOS: installs to ~/.local/bin, no sudo
curl -fsSL https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.sh | sh -s -- --prerelease
```

```powershell
# Windows: installs to %LOCALAPPDATA%\Programs\MailSwiftSync, no administrator rights
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/cyberducttape/MailSwiftSync/main/install.ps1))) -Prerelease
```

The installer picks the newest published build for the host, refuses it
unless its SHA-256 matches the release's `.sha256` file, installs it for the
current user, adds a menu or Start menu entry and a PATH entry (asking first),
and offers to run `mailswiftsync install-engine` for the qualified imapsync.
It reports network, release metadata, authentication and unsupported-platform
errors distinctly. It only compiles from source when explicitly passed
`--from-source`.
The Unix installer requires Perl with its core `JSON::PP` module to select
release assets from GitHub's JSON metadata.
Options: `--dir`, `--version TAG`, `--prerelease` (prefer previews even when
stable releases exist; if no stable release has been published, the default
automatically selects the newest preview), `--no-engine`, `--no-desktop`, `--from-source`, and
`--yes` to answer installer questions automatically
(`sh -s -- --yes` when piping). Engine package installation can still require
administrator authorization. The Windows script takes `-InstallDir`, `-Version`, `-NoEngine`,
`-NoShortcut`, and `-Yes`. Rerun it to update.

The release checksum detects download corruption. Stable CLI installations
require a pinned publisher signature and are blocked until the installer
trust anchor is configured. Preview builds may be unsigned. For manual signer verification,
use the steps below.

## Install a release archive

1. Download the archive and its adjacent `.sha256` file from the same GitHub
   release. Keep both files in the same directory and use the archive matching
   the host (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
   `x86_64-pc-windows-msvc`, `aarch64-apple-darwin`, or `x86_64-apple-darwin`).
2. Verify the archive before extracting it.

On Linux:

```bash
sha256sum -c mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256

# Preview releases may not publish detached signatures. If this file is
# present, verify it only after checking the key fingerprint separately.
if [ -f mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256.asc ]; then
  gpg --verify mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256.asc \
    mailswiftsync-x86_64-unknown-linux-gnu.tar.gz.sha256
fi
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
# Verify a detached signature only if this release published one and its key
# fingerprint has been checked through a separate trusted channel.
if compgen -G 'mailswiftsync_*.deb.sha256.asc' >/dev/null; then
  gpg --verify mailswiftsync_*.deb.sha256.asc mailswiftsync_*.deb.sha256
fi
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
# Verify a detached signature only if this release published one and its key
# fingerprint has been checked through a separate trusted channel.
if compgen -G 'mailswiftsync-*.rpm.sha256.asc' >/dev/null; then
  gpg --verify mailswiftsync-*.rpm.sha256.asc mailswiftsync-*.rpm.sha256
fi
sudo dnf install ./mailswiftsync-*.rpm
```

imapsync and Dovecot are weak dependencies (`Suggests`), never installed
implicitly. Signed APT and RPM repository metadata remain release work; until
then, install the verified package files directly.

## Configure the migration engine

5. Install the engine required by the migration:
   - arbitrary IMAP-to-IMAP on Debian/Ubuntu, Fedora/RHEL, Arch, macOS
     (with Homebrew) or Windows: run `mailswiftsync install-engine` (or
     **Install imapsync 2.314** in **Choose migration engine**). It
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
     - macOS: Homebrew provides the Perl dependencies; the installer runs the
       SHA-256-pinned imapsync 2.314 script from MailSwiftSync's private engine
       directory.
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
tenants; secret-safe remote Dovecot execution is not included. Future release
work may add Windows setup executables and macOS DMGs; do not assume those
formats are published until they appear in that release's asset list.
Publisher signatures are included only when the
release signing environment is configured; stable CLI installer use remains
blocked until its publisher trust anchors are pinned. Do not treat a checksum
alone as independent publisher authentication.

On macOS, process identity checks are deliberately conservative. If the
native process query cannot prove that a recorded child is the expected
process, MailSwiftSync refuses to signal it and leaves the work for operator
review. Use a Linux/Unix administration host for high-stakes migration
windows when stronger process supervision is required.

Release artifacts are intended to carry GitHub build provenance and a release
manifest. When signing is configured, Windows binaries use Authenticode,
macOS apps use Developer ID signing and Apple notarization, and Linux checksums
use detached GPG signatures. Verify that the specific release actually
contains those artifacts before relying on them. Obtain the release signing
key fingerprint from the organization's separate trusted channel before
`gpg --verify` is meaningful. If `gh attestation` is unavailable, retain the
manifest, signatures, and checksum files with the installed archive for later
independent review.

For Linux headless deployments, see the [container deployment guide](../container.md)
and the [service-manager deployment guide](SERVICE.md).
