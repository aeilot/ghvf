#!/usr/bin/env python3
"""Build a QEMU that has only HVF, the devices ghvf uses, and no Homebrew dylibs.

Prototype: it links the static libraries of the installed Homebrew packages.
A release must build those from pinned source too.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
BREW = Path("/opt/homebrew/opt")
SYSTEM = ("/usr/lib/", "/System/Library/")
GLIB_LIBS = "-lglib-2.0 -lintl -lpcre2-8 -liconv -lm -framework Foundation -framework CoreFoundation"
# Name -> include directories below BREW, and the archives it needs.
PACKAGES = {
    "glib-2.0": (["glib/include/glib-2.0", "glib/lib/glib-2.0/include"], GLIB_LIBS),
    "gmodule-no-export-2.0": (["glib/include/glib-2.0"], "-lgmodule-2.0 " + GLIB_LIBS),
    "slirp": (["libslirp/include/slirp"], "-lslirp -lresolv " + GLIB_LIBS),
}
ARCHIVES = [
    "glib/lib/libglib-2.0.a",
    "glib/lib/libgmodule-2.0.a",
    "gettext/lib/libintl.a",
    "pcre2/lib/libpcre2-8.a",
    "libslirp/lib/libslirp.a",
    "dtc/lib/libfdt.a",
]


def unpack(archive, lock, target):
    stamp = target / ".ghvf-source"
    if stamp.exists() and stamp.read_text() == lock["sha256"]:
        return
    with archive.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != lock["sha256"]:
            raise SystemExit(f"unexpected digest for {archive}")
    shutil.rmtree(target, ignore_errors=True)
    target.mkdir(parents=True)
    # Firmware sources and tests are most of the tree and are never built.
    subprocess.run(
        ["tar", "-xJf", archive, "-C", target, "--strip-components=1", "--exclude", "*/roms/*"],
        check=True,
    )
    # This group installs QEMU's own test tooling, which needs setuptools.
    deps = target / "pythondeps.toml"
    text = deps.read_text()
    text, count = re.subn(r'(?m)^("qemu"|"setuptools"|"wheel") = .*\n', "", text)
    if count != 3:
        raise SystemExit("pythondeps.toml changed")
    deps.write_text(text)
    stamp.write_text(lock["sha256"])


def dependencies(target):
    """Expose archives only, so the linker cannot pick a dylib of the same name."""
    shutil.rmtree(target, ignore_errors=True)
    (target / "lib/pkgconfig").mkdir(parents=True)
    (target / "include").mkdir()
    for archive in ARCHIVES:
        (target / "lib" / Path(archive).name).symlink_to((BREW / archive).resolve(strict=True))
    for header in (BREW / "dtc/include").resolve(strict=True).glob("*.h"):
        (target / "include" / header.name).symlink_to(header)
    for name, (includes, libs) in PACKAGES.items():
        package = BREW / ("libslirp" if name == "slirp" else "glib")
        version = package.resolve(strict=True).name.split("_")[0]
        flags = " ".join(f"-I{(BREW / i).resolve(strict=True)}" for i in includes)
        variables = f"bindir={BREW}/glib/bin\n"
        (target / f"lib/pkgconfig/{name}.pc").write_text(
            f"{variables}Name: {name}\nDescription: static\nVersion: {version}\n"
            f"Libs: -L{target}/lib {libs}\nCflags: {flags}\n"
        )
    (target / "lib/pkgconfig/zlib.pc").write_text(
        "Name: zlib\nDescription: macOS system library\nVersion: 1.2.12\nLibs: -lz\n"
    )


def configure(source, build, deps, slirp):
    shutil.rmtree(build, ignore_errors=True)
    build.mkdir(parents=True)
    devices = source / "configs/devices/aarch64-softmmu"
    shutil.copyfile(HERE / "ghvf.mak", devices / "ghvf.mak")
    env = {
        "PATH": "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": os.environ["HOME"],
        "LC_ALL": "C",
        "PKG_CONFIG_LIBDIR": str(deps / "lib/pkgconfig"),
    }
    subprocess.run(
        [
            source / "configure",
            "--python=/opt/homebrew/bin/python3.12",
            "--target-list=aarch64-softmmu",
            "--disable-download",
            "--without-default-features",
            "--without-default-devices",
            "--with-devices-aarch64=ghvf",
            "--enable-hvf",
            "--disable-tcg",
            "--enable-system",
            "--disable-user",
            "--enable-fdt=system",
            "--enable-slirp" if slirp else "--disable-slirp",
            "--disable-install-blobs",
            "--disable-debug-info",
            # Keep this machine's paths out of the program and its digest.
            f"--extra-cflags=-I{deps}/include -ffile-prefix-map={source}=qemu"
            f" -ffile-prefix-map={build}=build -ffile-prefix-map=../source=qemu",
            f"--extra-ldflags=-L{deps}/lib -Wl,-dead_strip -Wl,-dead_strip_dylibs",
        ],
        cwd=build,
        env=env,
        check=True,
    )
    return env


def libraries(binary):
    lines = subprocess.check_output(["otool", "-L", binary], text=True).splitlines()[1:]
    return [line.split(" (")[0].strip() for line in lines]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--slirp", action="store_true", help="add QEMU's in-process user network")
    parser.add_argument("--jobs", type=int, default=os.cpu_count())
    args = parser.parse_args()
    lock = json.loads((HERE / "build.lock.json").read_text())
    archive = ROOT / ".build/downloads" / lock["source"]
    if not archive.exists():
        raise SystemExit(f"download {lock['url']} to {archive} first")
    name = "qemu-slirp" if args.slirp else "qemu"
    output = ROOT / ".build" / name
    source, build, deps = (output / n for n in ("source", "build", "deps"))
    unpack(archive, lock, source)
    dependencies(deps)
    env = configure(source, build, deps, args.slirp)
    binary = build / "qemu-system-aarch64-unsigned"
    subprocess.run(["ninja", f"-j{args.jobs}", binary.name], cwd=build, env=env, check=True)
    target = output / "qemu-system-aarch64"
    shutil.copyfile(binary, target)
    target.chmod(0o755)
    subprocess.run(["strip", "-x", target], check=True, stderr=subprocess.DEVNULL)
    subprocess.run(
        ["codesign", "--force", "--sign", "-", "--options", "runtime"]
        + ["--entitlements", source / "accel/hvf/entitlements.plist", target],
        check=True,
    )
    foreign = [p for p in libraries(target) if not p.startswith(SYSTEM)]
    if foreign:
        raise SystemExit(f"non-system libraries: {foreign}")
    if str(Path.home()).encode() in target.read_bytes():
        raise SystemExit("the program contains a path from this machine")
    with target.open("rb") as f:
        print(hashlib.file_digest(f, "sha256").hexdigest(), target.stat().st_size, target)


if __name__ == "__main__":
    main()
