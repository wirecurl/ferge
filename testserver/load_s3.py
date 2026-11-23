#!/usr/bin/env python3
"""Fills an S3 server (the test MinIO) with ferge's fixtures.

  bucket ferge         many/ (100,000 objects: the names and modification
                       times of the files of many/, sizes capped at 4 KiB so
                       the server holds about 300 MB) and tree/ (without its
                       symlinks; empty/ as an empty folder object)
  bucket ferge-empty   nothing

Modification times go into x-amz-meta-mtime, as ferge and rclone write
them. Only the standard library: requests are signed (AWS Signature
Version 4) by hand.

  load_s3.py URL REGION ACCESS_KEY SECRET_KEY [--empty-only]
"""

import concurrent.futures
import datetime
import hashlib
import hmac
import http.client
import os
import ssl
import sys
import threading
import time
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import generate_fixtures  # noqa: E402

SIZE_CAP = 4096
WORKERS = 32
EMPTY_SHA256 = hashlib.sha256(b"").hexdigest()


class Server:
    def __init__(self, url: str, region: str, access: str, secret: str) -> None:
        parsed = urllib.parse.urlsplit(url)
        self.https = parsed.scheme == "https"
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or (443 if self.https else 80)
        self.region = region
        self.access = access
        self.secret = secret
        self.local = threading.local()

    def connection(self) -> http.client.HTTPConnection:
        connection = getattr(self.local, "connection", None)
        if connection is None:
            if self.https:
                # The test server's own certificate, made when it started.
                context = ssl._create_unverified_context()  # noqa: S323
                connection = http.client.HTTPSConnection(self.host, self.port, context=context, timeout=60)
            else:
                connection = http.client.HTTPConnection(self.host, self.port, timeout=60)
            self.local.connection = connection
        return connection

    def request(self, method: str, path: str, body: bytes = b"", headers=None) -> tuple[int, bytes]:
        headers = dict(headers or {})
        for attempt in range(5):
            signed = self.sign(method, path, body, headers)
            connection = self.connection()
            try:
                connection.request(method, urllib.parse.quote(path), body=body, headers=signed)
                response = connection.getresponse()
                data = response.read()
            except (OSError, http.client.HTTPException):
                connection.close()
                self.local.connection = None
                time.sleep(0.2 * (attempt + 1))
                continue
            if response.status in (500, 503) and attempt < 4:
                time.sleep(0.2 * (attempt + 1))
                continue
            return response.status, data
        raise RuntimeError(f"{method} {path}: the server does not answer")

    def sign(self, method: str, path: str, body: bytes, headers: dict) -> dict:
        now = datetime.datetime.now(datetime.timezone.utc)
        stamp = now.strftime("%Y%m%dT%H%M%SZ")
        day = now.strftime("%Y%m%d")
        payload = hashlib.sha256(body).hexdigest() if body else EMPTY_SHA256
        default_port = 443 if self.https else 80
        host = self.host if self.port == default_port else f"{self.host}:{self.port}"
        signed = {
            **{name.lower(): value for name, value in headers.items()},
            "host": host,
            "x-amz-content-sha256": payload,
            "x-amz-date": stamp,
        }
        names = sorted(signed)
        canonical = "\n".join(
            [
                method,
                urllib.parse.quote(path),
                "",
                "".join(f"{name}:{str(signed[name]).strip()}\n" for name in names),
                ";".join(names),
                payload,
            ]
        )
        scope = f"{day}/{self.region}/s3/aws4_request"
        to_sign = "\n".join(
            ["AWS4-HMAC-SHA256", stamp, scope, hashlib.sha256(canonical.encode()).hexdigest()]
        )
        key = ("AWS4" + self.secret).encode()
        for part in (day, self.region, "s3", "aws4_request"):
            key = hmac.new(key, part.encode(), hashlib.sha256).digest()
        signature = hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()
        signed["authorization"] = (
            f"AWS4-HMAC-SHA256 Credential={self.access}/{scope}, "
            f"SignedHeaders={';'.join(names)}, Signature={signature}"
        )
        return signed

    def make_bucket(self, name: str) -> None:
        body = b""
        if self.region != "us-east-1":
            body = (
                "<CreateBucketConfiguration><LocationConstraint>"
                f"{self.region}</LocationConstraint></CreateBucketConfiguration>"
            ).encode()
        status, data = self.request("PUT", f"/{name}", body)
        if status not in (200, 409):
            raise RuntimeError(f"making bucket {name}: {status} {data[:300]!r}")

    def put(self, path: str, body: bytes, mtime: int | None = None) -> None:
        headers = {"content-type": "application/octet-stream"}
        if mtime is not None:
            headers["x-amz-meta-mtime"] = f"{mtime}.000000000"
        status, data = self.request("PUT", path, body, headers)
        if status != 200:
            raise RuntimeError(f"PUT {path}: {status} {data[:300]!r}")


def wait_until_up(server: Server) -> None:
    for _ in range(600):
        try:
            status, _ = server.request("GET", "/minio/health/live")
            if status == 200:
                return
        except RuntimeError:
            pass
        time.sleep(0.1)
    raise RuntimeError("the S3 server did not start")


def main() -> None:
    url, region, access, secret = sys.argv[1:5]
    empty_only = "--empty-only" in sys.argv[5:]
    server = Server(url, region, access, secret)
    wait_until_up(server)
    server.make_bucket("ferge-empty")
    if empty_only:
        return
    server.make_bucket("ferge")
    started = time.monotonic()
    for relative, content in generate_fixtures.TREE_FILES.items():
        server.put(f"/ferge/tree/{relative}", content)
    for directory in generate_fixtures.TREE_EMPTY_DIRS:
        server.put(f"/ferge/tree/{directory}/", b"")
    zeros = bytes(SIZE_CAP)
    with concurrent.futures.ThreadPoolExecutor(WORKERS) as pool:
        work = [
            pool.submit(server.put, f"/ferge/many/{name}", zeros[: min(size, SIZE_CAP)], mtime)
            for name, size, mtime in generate_fixtures.many_entries()
        ]
        for done in concurrent.futures.as_completed(work):
            done.result()
    print(f"S3 fixtures loaded in {time.monotonic() - started:.0f} s", flush=True)


if __name__ == "__main__":
    main()
