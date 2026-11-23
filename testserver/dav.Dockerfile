# Apache with mod_dav for ferge's WebDAV tests, serving the same fixtures as
# the other test servers. Debian rather than Alpine: Alpine's apr-util keeps
# mod_dav's lock database in gdbm, which refuses a second request while one
# has it open, so parallel writes fail with 500. Started by
# ./testserver/up.sh; see CLAUDE.md.
FROM debian@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

RUN apt-get update \
    && apt-get install -y --no-install-recommends apache2 python3 openssl netcat-openbsd \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --shell /bin/sh ferge

COPY httpd.conf /etc/ferge-dav/httpd.conf
COPY generate_fixtures.py /usr/local/bin/generate_fixtures.py
COPY dav-entrypoint.sh /usr/local/bin/dav-entrypoint.sh
RUN chmod 0755 /usr/local/bin/generate_fixtures.py /usr/local/bin/dav-entrypoint.sh

EXPOSE 443 80
ENTRYPOINT ["/usr/local/bin/dav-entrypoint.sh"]
