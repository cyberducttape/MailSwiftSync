# First-run acceptance gates

The three gates below are recorded independently. Passing a migration fixture
does not substitute for a clean install or an account setup test.

## Gate 1: Clean installation

Download the published preview, install it on a clean supported OS, launch the
installed executable, install the qualified engine, and confirm the engine
reports the qualified version. The [`Installer smoke`](../.github/workflows/installer-smoke.yml)
workflow covers fresh Linux, macOS, and Windows user directories, opts into
the preview channel, and launches the installed application's desktop window:
on Linux through the installed desktop entry under Xvfb with OpenGL and
Vulkan, on Windows through the Start menu shortcut (closed through its window,
clean exit required), and on macOS as an on-screen window of the installed
binary (quit with SIGTERM, because a bare executable has no bundle for
AppleScript to address). Wayland-native launch is not covered. The
[`Engine install smoke`](../.github/workflows/engine-install-smoke.yml)
workflow checks engine installation and launch compatibility on its supported
OS and Linux distribution matrix.

For release acceptance, run these workflows on the exact release artifacts
and retain OS/version, artifact digest, application launch result, engine
version, and dependency output. A source build or a developer machine with
preinstalled dependencies does not satisfy this gate.

## Gate 2: First account setup

The account-only test enters account details through the real UI controls,
uses the provider suggestion, tests an intentionally wrong sign-in, corrects
it in the UI, and retests both accounts. Run it against a disposable IMAPS
fixture with a trusted test CA:

```sh
MAILSWIFTSYNC_TEST_IMAPS_PORT=10993 \
MAILSWIFTSYNC_TEST_IMAPS_CA=ca.pem \
MAILSWIFTSYNC_TEST_IMAPS_USER=ana@example.test \
MAILSWIFTSYNC_TEST_IMAPS_PASSWORD=correct-app-password \
  cargo test --bin mailswiftsync live_account_test_explains_a_refused_sign_in -- --ignored
```

`first_account_provider_discovery_uses_the_real_setup_controls` is a
credential-free UI regression test that follows the Overview action, types an
email address, and accepts the suggested provider settings. The live test is
ignored in ordinary CI because it requires disposable mailbox credentials.

## Gate 3: Migration and recovery

Run the disposable mailbox integration separately from the account-only
gate. It must cover rehearsal, live copy, independent verification,
interruption/restart recovery, and an incremental second pass. The primary
fixtures are [`IMAP integration lab`](../.github/workflows/integration.yml)
and [`Live provider smoke`](../.github/workflows/provider-smoke.yml); record the
fixture image, engine version, run IDs, recovery result, verification result,
and incremental delta.

The ignored `live_first_migration_runs_from_the_plan_button_to_a_verified_copy`
test currently seeds its account configuration directly. Treat it as a
workflow execution check, not as evidence for Gate 2.

## Release record

Record one result per gate and target OS/provider fixture. Missing evidence is
reported as **not run**, never inferred from another gate's success.
