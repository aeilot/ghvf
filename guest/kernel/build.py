#!/usr/bin/env python3
"""Build the guest kernel in a disposable, offline arm64 VM on this Mac.

Adapted from AgentBox (MIT, Copyright (c) 2026 aeilot and AgentBox contributors).
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE.parent))
from archive import Archive  # noqa: E402

SOURCE_URL = "https://cdn.kernel.org/pub/linux/kernel/v6.x/"
ALPINE_URL = "https://dl-cdn.alpinelinux.org/alpine"

REQUIRED = """
ARM64_4K_PAGES BLK_DEV_INITRD RD_GZIP DEVTMPFS TMPFS PROC_FS SYSFS UNIX UNIX98_PTYS SMP
VIRTIO_PCI PCI_HOST_GENERIC VIRTIO_CONSOLE HW_RANDOM_VIRTIO
BLOCK VIRTIO_BLK EXT4_FS EXT4_FS_POSIX_ACL EXT4_FS_SECURITY
MULTIUSER CGROUPS CGROUP_PIDS MEMCG CGROUP_SCHED NAMESPACES UTS_NS IPC_NS PID_NS
SECURITY SECURITY_YAMA SECURITY_LANDLOCK SECCOMP SECCOMP_FILTER CPU_MITIGATIONS
RANDOMIZE_BASE RANDOMIZE_KSTACK_OFFSET_DEFAULT STRICT_KERNEL_RWX UNMAP_KERNEL_AT_EL0
STACKPROTECTOR_STRONG VMAP_STACK GCC_PLUGIN_LATENT_ENTROPY ARM64_PTR_AUTH_KERNEL
ARM64_BTI INIT_STACK_ALL_ZERO INIT_ON_ALLOC_DEFAULT_ON ZERO_CALL_USED_REGS
FORTIFY_SOURCE HARDENED_USERCOPY_DEFAULT_ON SLAB_FREELIST_RANDOM SLAB_FREELIST_HARDENED
""".split()
FORBIDDEN = """
MODULES DEVMEM KEXEC COREDUMP VIRTUALIZATION BPF_SYSCALL
BLK_DEV_LOOP BLK_DEV_RAM OVERLAY_FS FUSE_FS SQUASHFS
""".split()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def fetch(cache, url, name, checksum, offline):
    cache.mkdir(parents=True, exist_ok=True)
    target = cache / name
    if not target.exists():
        if offline:
            raise SystemExit(f"missing cached input {target}")
        with tempfile.NamedTemporaryFile(dir=cache) as tmp:
            subprocess.run(
                ["curl", "-fsSL", "--proto", "=https", "--retry", "3", "-o", tmp.name, url],
                check=True,
            )
            data = Path(tmp.name).read_bytes()
        if digest(data) != checksum:
            raise SystemExit(f"unexpected digest for {name}")
        target.write_bytes(data)
    data = target.read_bytes()
    if digest(data) != checksum:
        raise SystemExit(f"cache verification failed for {target}")
    return data


def package(cache, release, name, checksum, offline):
    return fetch(cache, f"{ALPINE_URL}/{release}/main/aarch64/{name}", name, checksum, offline)


def verify_config(data, network):
    active = dict(
        line.split("=", 1) for line in data.decode().splitlines() if line.startswith("CONFIG_")
    )
    required = [*REQUIRED, *(["VIRTIO_NET", "INET"] if network else [])]
    forbidden = [*FORBIDDEN, *(["ETHERNET", "WLAN", "TUN"] if network else ["NETDEVICES"])]
    missing = [n for n in required if active.get("CONFIG_" + n) != "y"]
    unexpected = [n for n in forbidden if "CONFIG_" + n in active]
    if missing or unexpected:
        raise ValueError(f"missing {missing}, unexpected {unexpected}")
    if int(active["CONFIG_ARCH_MMAP_RND_BITS"]) < 28 or active["CONFIG_NR_CPUS"] != "32":
        raise ValueError("unexpected mmap randomization or CPU limit")


def raw_image(apk):
    with tarfile.open(fileobj=io.BytesIO(apk), mode="r:gz") as archive:
        image = archive.extractfile("boot/vmlinuz-virt").read()
    # Linux EFI zboot embeds the raw arm64 Image as a compressed payload.
    if image[4:8] == b"zimg" and image[24:28] == b"gzip":
        offset, length = struct.unpack_from("<II", image, 8)
        image = zlib.decompress(image[offset : offset + length], 31)
    if image[56:60] != b"ARM\x64":
        raise ValueError("unsupported bootstrap kernel")
    return image


def environment(cache, lock, offline, source_size, network):
    fs = Archive()
    for name, sha in lock["packages"].items():
        fs.add_apk(
            package(cache, lock["release"], name, sha, offline),
            lambda path: (
                path.startswith(("bin/", "usr/", "lib/", "etc/", "sbin/"))
                and not path.startswith(("usr/share/doc/", "usr/share/man/"))
            ),
        )
    for tool in "sh awk hostname which mktemp getopt ash hexdump modprobe".split():
        if not any(f"{base}/{tool}" in fs.entries for base in ("usr/bin", "bin")):
            fs.symlink("bin/" + tool, "busybox")
    for name in "tmp run root sys dev proc var src opt".split():
        fs.add(name, mode=stat.S_IFDIR | 0o755)
    fs.add("etc/passwd", b"root:x:0:0:root:/root:/bin/sh\n")
    fs.add("etc/group", b"root:x:0:root\n")
    fs.add("init", (HERE / "init").read_bytes(), stat.S_IFREG | 0o755)
    recipe = (HERE / "configure.sh").read_bytes()
    fs.add("configure.sh", (b"network=1\n" if network else b"") + recipe)
    fs.add("source-size", str(source_size).encode())

    ((name, sha),) = lock["bootstrap"].items()
    apk = package(cache, lock["release"], name, sha, offline)
    with tarfile.open(fileobj=io.BytesIO(apk), mode="r:gz") as archive:
        for item in archive:
            if item.name.startswith("boot/config-"):
                fs.add("kernel.config", archive.extractfile(item).read())
            elif item.name.endswith(("/rng-core.ko.gz", "/virtio-rng.ko.gz", "/virtio_blk.ko.gz")):
                fs.add(Path(item.name).stem, gzip.decompress(archive.extractfile(item).read()))
    return raw_image(apk), fs.pack(level=1)


def run_builder(work, jobs):
    with (work / "out.raw").open("xb") as output:
        output.truncate(64 << 20)
    subprocess.run(
        [
            *("qemu-system-aarch64", "-machine", "virt,accel=hvf,gic-version=3", "-cpu", "host"),
            *("-smp", str(jobs), "-m", "4096", "-nodefaults", "-no-reboot", "-nographic"),
            *("-serial", "stdio", "-monitor", "none", "-nic", "none"),
            *("-kernel", "bootstrap", "-initrd", "builder.gz"),
            *("-append", "console=ttyAMA0 quiet panic=-1"),
            *("-drive", "if=virtio,file=source.raw,format=raw,readonly=on"),
            *("-drive", "if=virtio,file=out.raw,format=raw"),
        ],
        cwd=work,
        check=True,
        timeout=1800,
        stdin=subprocess.DEVNULL,
    )


def read_output(work, name, limit):
    # Never extract guest-selected paths onto the host.
    with tarfile.open(work / "out.raw", mode="r:") as result:
        item = result.getmember(name)
        if not item.isfile() or not 0 < item.size <= limit:
            raise ValueError(f"bad builder output {name}")
        return result.extractfile(item).read()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".build/downloads")
    parser.add_argument("--output", type=Path, default=ROOT / ".build/kernel")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--network", action="store_true", help="add the virtio NIC driver")
    parser.add_argument("--jobs", type=int, default=6, choices=range(1, 17))
    args = parser.parse_args()
    lock = json.loads((HERE / "build.lock.json").read_text())
    name = lock["kernel"]
    source = fetch(args.cache, SOURCE_URL + name, name, lock["sha256"], args.offline)
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output) as tmp:
        work = Path(tmp)
        (work / "source.raw").write_bytes(source + bytes(-len(source) % 512))
        kernel, ramdisk = environment(args.cache, lock, args.offline, len(source), args.network)
        (work / "bootstrap").write_bytes(kernel)
        (work / "builder.gz").write_bytes(ramdisk)
        run_builder(work, args.jobs)
        config = read_output(work, ".config", 1 << 20)
        verify_config(config, args.network)
        image = read_output(work, "arch/arm64/boot/Image", 60 << 20)
        if image[56:60] != b"ARM\x64":
            raise ValueError("expected a raw arm64 Image")
        sha = digest(image)
        for target, data in (
            ("config", config),
            ("Image", image),
            ("Image.sha256", (sha + "\n").encode()),
        ):
            (work / target).write_bytes(data)
            os.replace(work / target, args.output / target)
    print(sha)


if __name__ == "__main__":
    main()
