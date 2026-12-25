"""Assemble deterministic newc initramfs archives in memory.

Adapted from AgentBox (MIT, Copyright (c) 2026 aeilot and AgentBox contributors).
"""

import gzip
import io
import stat
import tarfile
from pathlib import PurePosixPath


class Archive:
    """Symlinks are recorded as entries and never followed on the host."""

    def __init__(self):
        self.entries = {}
        self.devices = {}

    def add(self, path, data=b"", mode=stat.S_IFREG | 0o644):
        name = PurePosixPath(path)
        if name.is_absolute() or ".." in name.parts or not name.parts:
            raise ValueError(f"invalid archive name {path}")
        for parent in name.parents:
            if parent.parts:
                self.entries.setdefault(str(parent), (stat.S_IFDIR | 0o755, b""))
        self.entries[str(name)] = (mode, data)

    def symlink(self, path, dest):
        self.add(path, dest.encode(), stat.S_IFLNK | 0o777)

    def device(self, path, major, minor):
        self.add(path, mode=stat.S_IFCHR | 0o600)
        self.devices[path] = (major, minor)

    def add_apk(self, data, include):
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            for item in archive:
                if not include(item.name):
                    continue
                if item.issym():
                    self.symlink(item.name, item.linkname)
                elif item.isfile() or item.islnk():
                    mode = stat.S_IFREG | (item.mode & 0o755)
                    self.add(item.name, archive.extractfile(item).read(), mode)

    def newc(self):
        output = io.BytesIO()
        items = sorted(self.entries.items()) + [("TRAILER!!!", (0, b""))]
        for ino, (name, (mode, data)) in enumerate(items, 1):
            major, minor = self.devices.get(name, (0, 0))
            name = name.encode() + b"\0"
            fields = (ino, mode, 0, 0, 1, 0, len(data), 0, 0, major, minor, len(name), 0)
            output.write(b"070701" + b"".join(f"{n:08x}".encode() for n in fields))
            for part in (name, data):
                output.write(part)
                output.write(bytes(-output.tell() % 4))
        return output.getvalue()

    def pack(self, *, level=9):
        compressed = io.BytesIO()
        with gzip.GzipFile(fileobj=compressed, mode="wb", mtime=0, compresslevel=level) as gz:
            gz.write(self.newc())
        return compressed.getvalue()
