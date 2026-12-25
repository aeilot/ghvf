#!/usr/bin/env python3
"""Prototype only: make an Alpine ext4 root from pinned, cached packages.

The importer VM replaces this. It needs mke2fs from Homebrew's e2fsprogs.
"""

import io
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MKE2FS = "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs"
NAMES = """busybox musl python3 gdbm libbz2 libcrypto3 libexpat libffi libgcc libncursesw
libpanelw libssl3 libstdc++ mpdecimal ncurses-terminfo-base readline sqlite-libs xz-libs
zlib""".split()


def main():
    target = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / ".build/rootfs.ext4")
    cache = ROOT / ".build/downloads"
    with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
        tree = Path(tmp)
        for name in NAMES:
            (apk, *_) = sorted(p for p in cache.glob(f"{name}-[0-9]*.apk"))
            with tarfile.open(fileobj=io.BytesIO(apk.read_bytes()), mode="r:gz") as archive:
                members = [m for m in archive if not m.name.startswith(".")]
                archive.extractall(tree, members, filter="tar")
        for name in "bin dev etc home/app proc root run sys tmp usr/bin usr/sbin var".split():
            (tree / name).mkdir(parents=True, exist_ok=True)
        (tree / "tmp").chmod(0o1777)
        (tree / "etc/passwd").write_text(
            "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000:app:/home/app:/bin/sh\n"
        )
        (tree / "etc/group").write_text("root:x:0:\napp:x:1000:\ndata:x:50:app\n")
        (tree / "etc/alpine-release").write_text("3.23-prototype\n")
        for tool in """sh ls cat echo id env pwd sleep true false dd wc head ps mount hostname ip
            ping wget nslookup stty tty touch rm mkdir kill grep df uname sha256sum nc sync""".split():
            link = tree / "bin" / tool
            if not link.exists():
                link.symlink_to("/bin/busybox")
        target.unlink(missing_ok=True)
        with target.open("xb") as disk:
            disk.truncate(64 << 30)
        subprocess.run(
            [MKE2FS, "-q", "-t", "ext4", "-m", "0", "-J", "size=64", "-d", tree]
            + ["-E", "lazy_itable_init=1,lazy_journal_init=1,nodiscard,root_owner=0:0", target],
            check=True,
        )
    print(target, target.stat().st_blocks * 512 // 1000000, "MB used")


if __name__ == "__main__":
    main()
