#!/bin/sh
# Start a disposable Dovecot IMAPS server for the first-user journey test:
# one server, two accounts, a test CA whose leaf covers localhost and
# 127.0.0.1, three seeded messages in the source account and an empty
# destination. Prints the environment the ignored journey tests read.
#
# Runs on a disposable CI host with passwordless sudo; Dovecot runs as root
# and the mail belongs to the invoking user so the test can count it.
# LAB_DIRECTORY and every directory above it must be searchable by Dovecot's
# unprivileged auth user: not, for example, under a 0750 home directory.
set -eu

lab=${1:?usage: $0 LAB_DIRECTORY [PORT]}
port=${2:-10994}
user_uid=$(id -u)
user_gid=$(id -g)
password="journey-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"

mkdir -p "$lab/run" "$lab/log"
chmod 0755 "$lab"
if ! sudo -u dovecot test -x "$lab"; then
  echo "Dovecot's auth user cannot reach $lab; choose a directory outside private home folders" >&2
  exit 1
fi

openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
  -keyout "$lab/ca.key" -out "$lab/ca.crt" \
  -subj "/CN=MailSwiftSync journey CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes -keyout "$lab/tls.key" \
  -out "$lab/tls.csr" -subj "/CN=localhost" >/dev/null 2>&1
cat >"$lab/tls.ext" <<'EXT'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EXT
openssl x509 -req -days 2 -in "$lab/tls.csr" -CA "$lab/ca.crt" -CAkey "$lab/ca.key" \
  -CAcreateserial -out "$lab/tls.crt" -extfile "$lab/tls.ext" >/dev/null 2>&1
chmod 0600 "$lab/ca.key" "$lab/tls.key"

: >"$lab/passwd"
for account in ana bo; do
  home="$lab/mail/$account@example.test"
  mkdir -p "$home/Maildir/cur" "$home/Maildir/new" "$home/Maildir/tmp"
  printf '%s:{PLAIN}%s:%s:%s::%s::\n' "$account@example.test" "$password" \
    "$user_uid" "$user_gid" "$home" >>"$lab/passwd"
done
chmod -R u+rwX,go+rX "$lab/mail"
chmod 0644 "$lab/passwd"

i=1
while [ "$i" -le 3 ]; do
  cat >"$lab/mail/ana@example.test/Maildir/new/seed-$i.eml" <<MAIL
From: sender-$i@example.test
To: ana@example.test
Subject: Journey fixture message $i
Message-ID: <journey-seed-$i@example.test>
Date: Tue, 01 Jan 2030 00:0$i:00 +0000
Content-Type: text/plain; charset=utf-8

Seed message $i for the first-user journey.
MAIL
  i=$((i + 1))
done

cat >"$lab/dovecot.conf" <<CONF
ssl_min_protocol = TLSv1.2
base_dir = $lab/run/
state_dir = $lab/run/
protocols = imap
listen = 127.0.0.1
log_path = $lab/log/dovecot.log
info_log_path = $lab/log/dovecot-info.log
ssl = required
ssl_cert = <$lab/tls.crt
ssl_key = <$lab/tls.key
disable_plaintext_auth = no
auth_mechanisms = plain login
first_valid_uid = 1
mail_location = maildir:~/Maildir
namespace inbox {
  inbox = yes
  prefix =
  separator = /
}
passdb {
  driver = passwd-file
  args = $lab/passwd
}
userdb {
  driver = passwd-file
  args = $lab/passwd
}
service imap-login {
  inet_listener imap {
    port = 0
  }
  inet_listener imaps {
    port = $port
  }
}
CONF

sudo dovecot -c "$lab/dovecot.conf"
ready=0
for _ in $(seq 1 50); do
  if openssl s_client -connect "127.0.0.1:$port" -CAfile "$lab/ca.crt" \
    -verify_return_error </dev/null >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.2
done
if [ "$ready" != 1 ]; then
  sudo cat "$lab/log/dovecot.log" >&2 || true
  echo "Dovecot did not accept IMAPS on 127.0.0.1:$port" >&2
  exit 1
fi

cat <<ENV
MAILSWIFTSYNC_TEST_IMAPS_PORT=$port
MAILSWIFTSYNC_TEST_IMAPS_CA=$lab/ca.crt
MAILSWIFTSYNC_TEST_IMAPS_USER=ana@example.test
MAILSWIFTSYNC_TEST_IMAPS_DEST_USER=bo@example.test
MAILSWIFTSYNC_TEST_IMAPS_PASSWORD=$password
MAILSWIFTSYNC_TEST_SOURCE_MAILDIR=$lab/mail/ana@example.test/Maildir
MAILSWIFTSYNC_TEST_DEST_MAILDIR=$lab/mail/bo@example.test/Maildir
ENV
