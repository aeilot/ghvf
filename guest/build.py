#!/usr/bin/env python3
"""Build ghvf-init and pack it as the only program of the boot archive."""

import argparse
import os
import stat
import subprocess
from pathlib import Path

from archive import Archive

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TARGET = "aarch64-unknown-linux-musl"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / ".build/guest")
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    prefix = "CARGO_TARGET_" + TARGET.upper().replace("-", "_")
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--target", TARGET]
        + (["--offline"] if args.offline else []),
        cwd=HERE / "init",
        env=os.environ
        | {prefix + "_LINKER": "rust-lld", prefix + "_RUSTFLAGS": "-C target-feature=+crt-static"},
        check=True,
    )
    fs = Archive()
    for name in ("dev", "proc", "sys", "newroot"):
        fs.add(name, mode=stat.S_IFDIR | 0o755)
    # Rust aborts at startup when it has no standard streams to fall back on.
    fs.device("dev/console", 5, 1)
    fs.device("dev/null", 1, 3)
    init = HERE / "init/target" / TARGET / "release/ghvf-init"
    fs.add("init", init.read_bytes(), stat.S_IFREG | 0o755)
    args.output.mkdir(parents=True, exist_ok=True)
    data = fs.pack()
    (args.output / "initrd.gz").write_bytes(data)
    print(f"{args.output / 'initrd.gz'} {len(data)} bytes")


if __name__ == "__main__":
    main()
