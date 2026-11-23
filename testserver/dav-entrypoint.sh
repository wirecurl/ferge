#!/bin/sh
# Creates the fixture tree once, a self-signed certificate and the password
# files, and runs Apache with WebDAV: HTTPS with a Basic login on port 443,
# plain HTTP with a Digest login on port 80 (user ferge, password ferge).
set -eu

if [ ! -f /home/ferge/.fixtures-complete ]; then
    su ferge -s /bin/sh -c "python3 /usr/local/bin/generate_fixtures.py /home/ferge"
    touch /home/ferge/.fixtures-complete
fi

dav=/etc/ferge-dav
# A new self-signed certificate for every container, kept when it restarts,
# since up.sh saved it for the tests.
if [ ! -f "$dav/cert.pem" ]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
        -subj /CN=ferge-test -addext subjectAltName=DNS:localhost,IP:127.0.0.1 \
        -keyout "$dav/key.pem" -out "$dav/cert.pem" 2>/dev/null
    chmod 0600 "$dav/key.pem"
fi
# User ferge, password ferge, realm ferge.
printf 'ferge:%s\n' "$(openssl passwd -apr1 ferge)" > "$dav/basic"
printf 'ferge:ferge:%s\n' "$(printf 'ferge:ferge:ferge' | md5sum | cut -d ' ' -f 1)" \
    > "$dav/digest"
install -d -o ferge -g ferge /run/ferge-dav
touch /run/ferge-fixtures-ready
exec /usr/sbin/apache2 -f "$dav/httpd.conf" -DFOREGROUND
