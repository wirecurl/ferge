#!/bin/sh
# Starts the SFTP test servers on 127.0.0.1:2222 (with fixtures) and
# 127.0.0.1:2223 (empty, for direct transfers between servers) and the FTP
# servers on 127.0.0.1:2121 (vsftpd, explicit TLS or none), :2990 (implicit
# TLS), :2122 (no TLS) and :2124 (ProFTPD with MLSD, explicit TLS), passive
# ports 30000-30039, and the S3 servers (MinIO) on 127.0.0.1:2900 (HTTPS,
# with the fixtures) and :2901 (plain HTTP), and the WebDAV servers (Apache) on
# 127.0.0.1:2443 (HTTPS, Basic login) and :2480 (plain HTTP, Digest login),
# and waits until they are ready.
# FERGE_TEST_PORT, FERGE_TEST_PORT2, FERGE_TEST_FTP_PORT, FERGE_TEST_FTPS_PORT,
# FERGE_TEST_FTP_PLAIN_PORT, FERGE_TEST_FTP_MLSD_PORT,
# FERGE_TEST_FTP_PASV_MIN/_MAX, FERGE_TEST_S3_PORT, FERGE_TEST_S3_PLAIN_PORT,
# FERGE_TEST_DAV_PORT, FERGE_TEST_DAV_PLAIN_PORT and FERGE_TESTSERVER_NAME move them, e.g. to run a second set next to the first.
#
#   user ferge, password ferge (sudo with password; ferge-nopasswd,
#   ferge-sftponly and ferge-nosudo for the other cases)
#   keys .testserver/id_ed25519 (no passphrase) and
#        .testserver/id_ed25519_encrypted (passphrase "ferge")
#   client config .testserver/ssh_config (host aliases "ferge-test" and
#   "ferge-test2"); the FTP server's certificate in .testserver/ftp-cert.pem
#   S3: access key ferge, secret key ferge-secret; the certificate in
#   .testserver/s3-cert.pem
#   WebDAV: user ferge, password ferge; the certificate in .testserver/dav-cert.pem
set -eu

repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
state="$repo/.testserver"
port=${FERGE_TEST_PORT:-2222}
port2=${FERGE_TEST_PORT2:-2223}
mkdir -p "$state"

if [ ! -f "$state/id_ed25519" ]; then
    ssh-keygen -q -t ed25519 -N '' -C ferge-testserver -f "$state/id_ed25519"
fi
if [ ! -f "$state/id_ed25519_encrypted" ]; then
    ssh-keygen -q -t ed25519 -N 'ferge' -C ferge-testserver-encrypted -f "$state/id_ed25519_encrypted"
fi
cat "$state/id_ed25519.pub" "$state/id_ed25519_encrypted.pub" > "$state/authorized_keys"

docker compose -f "$repo/testserver/compose.yaml" up --detach --build --wait
docker compose -f "$repo/testserver/compose.yaml" exec -T ftp cat /etc/ferge-ftp/cert.pem \
    > "$state/ftp-cert.pem"
docker compose -f "$repo/testserver/compose.yaml" exec -T s3 cat /var/lib/ferge-s3/certs/public.crt \
    > "$state/s3-cert.pem"
docker compose -f "$repo/testserver/compose.yaml" exec -T dav cat /etc/ferge-dav/cert.pem \
    > "$state/dav-cert.pem"

# Client configuration for `ferge -F .testserver/ssh_config sftp://ferge-test`
# and for the benchmarks. The host keys change whenever the image is rebuilt.
{
    ssh-keyscan -p "$port" -t ed25519,ecdsa,rsa 127.0.0.1 2>/dev/null
    ssh-keyscan -p "$port2" -t ed25519,ecdsa,rsa 127.0.0.1 2>/dev/null
} > "$state/known_hosts"
cat > "$state/ssh_config" <<CONFIG
Host ferge-test
  HostName 127.0.0.1
  Port $port
  User ferge
  IdentityFile $state/id_ed25519
  UserKnownHostsFile $state/known_hosts

Host ferge-test2
  HostName 127.0.0.1
  Port $port2
  User ferge
  IdentityFile $state/id_ed25519
  UserKnownHostsFile $state/known_hosts
CONFIG

echo "ferge test servers ready: cargo run -- -F .testserver/ssh_config sftp://ferge-test/home/ferge/many"
echo "FTP: cargo run -- ftp://ferge@127.0.0.1:${FERGE_TEST_FTP_PORT:-2121}/home/ferge/many (password ferge), with MLSD on port ${FERGE_TEST_FTP_MLSD_PORT:-2124}"
echo "S3: cargo run -- s3://ferge@127.0.0.1:${FERGE_TEST_S3_PORT:-2900}/ferge/many (secret key ferge-secret)"
echo "WebDAV: cargo run -- davs://ferge@127.0.0.1:${FERGE_TEST_DAV_PORT:-2443}/many (password ferge), Digest over plain HTTP on port ${FERGE_TEST_DAV_PLAIN_PORT:-2480}"
echo "direct transfers between them: FERGE_DIRECT_ADDRESS=127.0.0.1:$port=sshd:22,127.0.0.1:$port2=sshd2:22"
