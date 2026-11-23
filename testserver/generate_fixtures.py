#!/usr/bin/env python3
"""Creates the deterministic fixture tree served by the test server.

Layout below the target directory:
  many/      100,000 files with realistic names, sizes (sparse) and dates
  tree/      a small nested tree with unicode, hidden and special entries
"""

import os
import random
import sys

MANY_COUNT = 100_000
SEED = 20261120
WORDS = [
    "report", "invoice", "IMG", "photo", "backup", "draft", "Notes", "data",
    "log", "video", "scan", "Budget", "export", "archive", "readme", "song",
    "Präsentation", "résumé", "chart", "dump",
]
EXTENSIONS = ["txt", "pdf", "jpg", "png", "mp4", "tar.gz", "csv", "json", "md", "log", ""]
OLDEST = 1_546_300_800  # 2019-01-01
NEWEST = 1_793_491_200  # 2026-11-01


def many_entries():
    """Yields (name, size, mtime) for every file of many/, in order."""
    rng = random.Random(SEED)
    for index in range(MANY_COUNT):
        word = rng.choice(WORDS)
        ext = rng.choice(EXTENSIONS)
        name = f"{word}-{index:06d}" + (f".{ext}" if ext else "")
        # Log-normal sizes from a few bytes to ~100 MB.
        size = min(int(rng.lognormvariate(9, 3)), 100 * 1024 * 1024)
        mtime = rng.randint(OLDEST, NEWEST)
        yield name, size, mtime


def many(root: str) -> None:
    os.makedirs(root, exist_ok=True)
    for name, size, mtime in many_entries():
        path = os.path.join(root, name)
        # Sparse, so they cost no disk.
        with open(path, "wb") as handle:
            handle.truncate(size)
        os.utime(path, (mtime, mtime))


# The files of tree/, relative to it.
TREE_FILES = {
    "hello.txt": b"Hello from the ferge test server.\n",
    "Ünïcödé ✓.txt": "Unicode name\n".encode(),
    "with space.txt": b"spaces\n",
    ".hidden": b"hidden\n",
    "nested/deeper/deepest/bottom.txt": b"bottom\n",
}
# Its folders without files, and its symlinks (name, target).
TREE_EMPTY_DIRS = ["empty"]
TREE_LINKS = [
    ("link-to-nested", "nested"),
    ("link-to-hello", "hello.txt"),
    ("dangling-link", "does-not-exist"),
]


def tree(root: str) -> None:
    os.makedirs(os.path.join(root, "nested", "deeper", "deepest"), exist_ok=True)
    for directory in TREE_EMPTY_DIRS:
        os.makedirs(os.path.join(root, directory), exist_ok=True)
    for relative, content in TREE_FILES.items():
        with open(os.path.join(root, relative), "wb") as handle:
            handle.write(content)
    for name, target in TREE_LINKS:
        os.symlink(target, os.path.join(root, name))


def main() -> None:
    home = sys.argv[1]
    many(os.path.join(home, "many"))
    tree(os.path.join(home, "tree"))


if __name__ == "__main__":
    main()
