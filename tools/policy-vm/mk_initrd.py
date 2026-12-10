"""Write an initramfs (newc cpio, gzip) whose /init is the guest binary.

Usage: mk_initrd.py GUEST_BINARY OUT.cpio.gz
"""

import gzip
import sys


def entry(name, mode, data=b"", ino=1):
    """One newc cpio entry."""
    name_b = name.encode() + b"\0"
    head = "070701" + "".join(
        f"{v:08x}"
        for v in (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name_b), 0)
    )
    out = head.encode() + name_b
    out += b"\0" * (-len(out) % 4)
    out += data
    out += b"\0" * (-len(out) % 4)
    return out


def main():
    """Pack the binary as /init, with /dev, /proc and /tmp."""
    guest, path = sys.argv[1], sys.argv[2]
    with open(guest, "rb") as f:
        data = f.read()
    body = entry("dev", 0o040755, ino=1)
    body += entry("proc", 0o040755, ino=2)
    body += entry("tmp", 0o041777, ino=3)
    body += entry("init", 0o100755, data, ino=4)
    body += entry("TRAILER!!!", 0, ino=0)
    with gzip.open(path, "wb", compresslevel=6) as f:
        f.write(body)


if __name__ == "__main__":
    main()
