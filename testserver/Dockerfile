# OpenSSH, vsftpd, ProFTPD and MinIO test servers for ferge's integration tests
# and benchmarks (WebDAV has dav.Dockerfile). Start them with
# ./testserver/up.sh; see CLAUDE.md.

# MinIO publishes no images any more; Chainguard builds it from the sources.
# Its binary is static and runs on Alpine as well.
FROM chainguard/minio@sha256:bd92a45b821c0d85772c607ed7b49693efe78b3ffffae301b5d1b0981660de22 AS minio

FROM alpine:3.24

# Working as root: ferge may use sudo with its password, ferge-nopasswd without
# one, ferge-sftponly without one for sftp-server only (with it for anything
# else), and ferge-nosudo not at all. sftp-server is the program sudo runs. The
# SSH client lets two test servers copy between each other directly. Host keys
# are created when a container starts, so two containers differ.
RUN apk add --no-cache openssh-server openssh-sftp-server openssh-client-default python3 sudo \
        vsftpd proftpd proftpd-mod_tls openssl \
    && for user in ferge ferge-nopasswd ferge-sftponly ferge-nosudo; do \
           adduser -D -s /bin/sh "$user" && echo "$user:ferge" | chpasswd; \
       done \
    && echo 'ferge ALL=(ALL) ALL' > /etc/sudoers.d/ferge \
    && echo 'ferge-nopasswd ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/ferge-nopasswd \
    && printf '%s\n' 'ferge-sftponly ALL=(ALL) ALL' \
           'ferge-sftponly ALL=(root) NOPASSWD: /usr/lib/ssh/sftp-server' \
           > /etc/sudoers.d/ferge-sftponly \
    && chmod 0440 /etc/sudoers.d/ferge /etc/sudoers.d/ferge-nopasswd /etc/sudoers.d/ferge-sftponly \
    && install -d -m 0700 /root/private \
    && echo 'only root can read this' > /root/private/secret.txt

COPY sshd_config /etc/ssh/sshd_config
COPY vsftpd.conf /etc/ferge-ftp/vsftpd.conf
COPY proftpd.conf /etc/ferge-ftp/proftpd.conf
COPY --from=minio /usr/bin/minio /usr/local/bin/minio
COPY generate_fixtures.py /usr/local/bin/generate_fixtures.py
COPY load_s3.py /usr/local/bin/load_s3.py
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod 0755 /usr/local/bin/entrypoint.sh /usr/local/bin/generate_fixtures.py \
        /usr/local/bin/load_s3.py

EXPOSE 22 21 990 2100 2101 9000 9001
HEALTHCHECK --interval=1s --timeout=2s --start-period=120s --retries=3 \
    CMD test -f /run/ferge-fixtures-ready && nc -z 127.0.0.1 22
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
