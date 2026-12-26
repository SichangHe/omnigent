#!/usr/bin/env python3
"""Move what is older than DAYS days in Omnigent's server logs to compressed files in ARCHIVE.

archive_server_log.py LOG_DIR ARCHIVE [DAYS]

The running server may keep writing: it appends, and the old part is cut off the front of the file (ext4 or XFS).
Nothing is cut before the archived copy was read back and compared.
"""
import datetime as dt
import hashlib
import os
import re
import subprocess
import sys
from pathlib import Path

BLOCK = 4096
MIN_BYTES = 50 << 20  # not worth a file of its own
LINE = re.compile(rb"^[A-Z]+ +(\d\d)-(\d\d) (\d\d):(\d\d):(\d\d)", re.M)


def time_after(file, offset: int, now: dt.datetime) -> dt.datetime | None:
    """Time of the first dated line from `offset` on. Lines name no year: one from the future is of last year."""
    file.seek(offset)
    if not (found := LINE.search(file.read(4 << 20))):
        return None
    month, day, *clock = map(int, found.groups())
    for year in (now.year, now.year - 1):
        try:
            time = dt.datetime(year, month, day, *clock)
        except ValueError:  # Feb 29
            continue
        if time <= now + dt.timedelta(days=1):
            return time
    return None


def old_bytes(path: Path, cutoff: dt.datetime, now: dt.datetime) -> int:
    """How many whole blocks at the front are older than `cutoff`."""
    low, high = 0, path.stat().st_size // BLOCK
    with path.open("rb") as file:
        while low < high:
            middle = (low + high + 1) // 2
            time = time_after(file, middle * BLOCK, now)
            low, high = (middle, high) if time and time < cutoff else (low, middle - 1)
    return low * BLOCK


def digest(stream, n_left: int | None = None, copy_to=None) -> str:
    total = hashlib.sha256()
    while n_left != 0 and (data := stream.read(1 << 20 if n_left is None else min(n_left, 1 << 20))):
        total.update(data)
        if copy_to:
            copy_to.write(data)
        n_left = None if n_left is None else n_left - len(data)
    return total.hexdigest()


def archive(path: Path, n_bytes: int, target: Path) -> None:
    part = target.with_suffix(".part")
    with path.open("rb") as log, part.open("wb") as out:
        packer = subprocess.Popen(["zstd", "-q", "-3"], stdin=subprocess.PIPE, stdout=out)
        wanted = digest(log, n_bytes, packer.stdin)
        packer.stdin.close()
        if packer.wait():
            sys.exit(f"zstd failed on {path}")
        os.fsync(out.fileno())
    reader = subprocess.Popen(["zstd", "-dc", part], stdout=subprocess.PIPE)
    if digest(reader.stdout) != wanted or reader.wait():
        sys.exit(f"{part} differs from {path}; nothing was cut")
    part.rename(target)


def main() -> None:
    logs, store = Path(sys.argv[1]), Path(sys.argv[2])
    now = dt.datetime.now()
    cutoff = now - dt.timedelta(days=float(sys.argv[3]) if len(sys.argv) > 3 else 2)
    os.umask(0o077)
    if not store.is_dir():
        sys.exit(f"{store} is missing")
    for path in sorted(logs.glob("server-*.log")):
        n_bytes = old_bytes(path, cutoff, now)
        if n_bytes < MIN_BYTES:
            print(f"{path.name}: {n_bytes >> 20} MB are old enough; left")
            continue
        target = store / f"{path.stem}.until-{cutoff:%Y%m%d-%H%M%S}.log.zst"
        archive(path, n_bytes, target)
        subprocess.run(["fallocate", "-c", "-o", "0", "-l", str(n_bytes), path], check=True)
        print(f"{path.name}: {n_bytes >> 20} MB moved to {target}")


main()
