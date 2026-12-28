# Version-controlled Linux headless image. The desktop controller remains available
# in the binary, but this image deliberately defaults to the CLI help instead
# of attempting to open a display server. Base images are pinned by OCI digest,
# and Debian packages resolve from a dated snapshot. Advance the snapshot
# deliberately after reviewing the resulting package manifest and security
# updates; the imapsync .deb remains independently SHA-256 pinned.
# The imapsync .deb is SHA-256 pinned.

FROM debian:bookworm-slim@sha256:3783cc01769c7b2b1b83a5c5ad96c815348e28ed7da68e2e3687004faa906251 AS debian-base

ARG DEBIAN_SNAPSHOT=20261219T210000Z
RUN rm -f /etc/apt/sources.list /etc/apt/sources.list.d/* \
    && printf '%s\n' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/" \
        'Suites: bookworm bookworm-updates' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        '' \
        'Types: deb' \
        "URIs: http://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}/" \
        'Suites: bookworm-security' \
        'Components: main' \
        'Signed-By: /usr/share/keyrings/debian-archive-keyring.gpg' \
        > /etc/apt/sources.list.d/debian.sources \
    && printf '%s\n' 'Acquire::Check-Valid-Until "false";' \
        > /etc/apt/apt.conf.d/99snapshot-validity

FROM debian-base AS imapsync-package

# Debian Bookworm does not ship imapsync in its configured repositories. Pin
# the upstream Debian artifact and verify it before it enters the runtime
# image; update both values deliberately when changing the engine version.
ARG IMAPSYNC_VERSION=2.314
ARG IMAPSYNC_SHA256=e8b9b410ac763749cd05568e51ab7a158c041b1ef78ca559f47dc1fa377d0870
RUN apt-get update \
    && apt-get install --no-install-recommends -y ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && curl --fail --location --proto '=https' --tlsv1.2 \
        --retry 4 --retry-all-errors --retry-delay 2 --retry-max-time 180 \
        --connect-timeout 30 --max-time 180 \
        "https://imapsync.lamiral.info/dist2/imapsync-${IMAPSYNC_VERSION}.deb" \
        --output /tmp/imapsync.deb \
    && echo "${IMAPSYNC_SHA256}  /tmp/imapsync.deb" | sha256sum --check

FROM rust:1.92-bookworm@sha256:e90e846de4124376164ddfbaab4b0774c7bdeef5e738866295e5a90a34a307a2 AS builder

WORKDIR /build
ARG MAILSWIFTSYNC_GIT_SHA=unknown
ENV MAILSWIFTSYNC_GIT_SHA=$MAILSWIFTSYNC_GIT_SHA
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY capabilities.toml ./capabilities.toml
COPY src ./src
COPY locales ./locales
# The desktop crate embeds the bundled Plex fonts at compile time. Keep the
# build context complete even for the headless runtime image; the binary still
# contains the shared UI code and `include_bytes!` resolves these paths while
# compiling.
COPY assets ./assets
RUN cargo build --locked --release

FROM debian-base

ARG DOVECOT_VERSION=1:2.3.19.1+dfsg1-2.1+deb12u7

RUN apt-get update \
    && apt-get install --no-install-recommends -y \
        ca-certificates \
        openssl \
        python3 \
        procps \
        "dovecot-core=${DOVECOT_VERSION}" \
        "dovecot-imapd=${DOVECOT_VERSION}" \
    && apt-mark hold dovecot-core dovecot-imapd \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 --shell /usr/sbin/nologin mailswiftsync \
    && install -d -o mailswiftsync -g mailswiftsync -m 0700 /var/lib/mailswiftsync /run/user/10001 \
    && install -d -m 0755 /usr/local/lib/mailswiftsync

COPY --from=imapsync-package /tmp/imapsync.deb /tmp/imapsync.deb
# Keep the qualified Dovecot release fixed while applying available security
# updates to inherited Debian packages and the Perl runtime.
RUN apt-get update \
    && apt-get install --no-install-recommends -y /tmp/imapsync.deb \
    && rm -f /tmp/imapsync.deb \
    && apt-get upgrade --no-install-recommends -y \
    && apt-mark unhold dovecot-core dovecot-imapd \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/mailswiftsync /usr/local/bin/mailswiftsync
COPY scripts/imap-integration-smoke.sh /usr/local/lib/mailswiftsync/imap-integration-smoke.sh
COPY scripts/imapsync-tls-floor-smoke.sh /usr/local/lib/mailswiftsync/imapsync-tls-floor-smoke.sh
COPY scripts/oauth-imapsync-refresh-smoke.py /usr/local/lib/mailswiftsync/oauth-imapsync-refresh-smoke.py
COPY scripts/maildir-fixture-scan.py /usr/local/lib/mailswiftsync/maildir-fixture-scan.py
COPY scripts/generate-scale-maildir.py /usr/local/lib/mailswiftsync/generate-scale-maildir.py
COPY scripts/process-memory-sampler.py /usr/local/lib/mailswiftsync/process-memory-sampler.py
COPY scripts/controller-recovery-smoke.sh /usr/local/lib/mailswiftsync/controller-recovery-smoke.sh
COPY scripts/controller-chaos-smoke.sh /usr/local/lib/mailswiftsync/controller-chaos-smoke.sh
COPY scripts/engine-storage-fault-smoke.sh /usr/local/lib/mailswiftsync/engine-storage-fault-smoke.sh
RUN chmod 0755 /usr/local/bin/mailswiftsync
RUN chmod 0755 /usr/local/lib/mailswiftsync/imap-integration-smoke.sh
RUN chmod 0755 /usr/local/lib/mailswiftsync/imapsync-tls-floor-smoke.sh
RUN chmod 0755 /usr/local/lib/mailswiftsync/oauth-imapsync-refresh-smoke.py
RUN chmod 0755 /usr/local/lib/mailswiftsync/controller-recovery-smoke.sh
RUN chmod 0755 /usr/local/lib/mailswiftsync/controller-chaos-smoke.sh
RUN chmod 0755 /usr/local/lib/mailswiftsync/engine-storage-fault-smoke.sh

ENV MAILSWIFTSYNC_STATE_PATH=/var/lib/mailswiftsync/state.db \
    XDG_RUNTIME_DIR=/run/user/10001

# Durable state is the only declared Docker volume. Runtime credentials and
# short-lived process files stay in the container's ephemeral filesystem; a
# deployment should mount /run/user/10001 as tmpfs when it needs an explicit
# volatile boundary.
# Container replacement therefore preserves the ledger but not runtime
# passfiles. Operators must reprovision keyring/secret-manager access and run
# authenticated preflight before resuming work that needs credentials.
VOLUME ["/var/lib/mailswiftsync"]
USER mailswiftsync
WORKDIR /var/lib/mailswiftsync
ENTRYPOINT ["/usr/local/bin/mailswiftsync"]
CMD ["--help"]
