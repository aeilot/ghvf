"""Prototype host controller: one QEMU process per container, no sandbox yet."""

import base64
import ctypes
import json
import os
import secrets
import select
import socket
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / ".build"
QEMU = os.environ.get("GHVF_QEMU", BUILD / "qemu/qemu-system-aarch64")
NETWORK = {"address": "10.0.2.15", "prefix": 24, "gateway": "10.0.2.2", "dns": "10.0.2.3"}
libc = ctypes.CDLL(None, use_errno=True)


def clone(source, target):
    if libc.clonefile(os.fsencode(source), os.fsencode(target), 0):
        raise OSError(ctypes.get_errno(), "clonefile")


class VM:
    """Boot to `ready`. `marks` holds perf_counter milliseconds per stage."""

    def __init__(
        self, cpus=4, memory=1024, network=False, kernel=None, readonly=False, netdev="user",
        qemu=QEMU,
    ):
        self.marks = {"begin": self.now()}
        self.network = NETWORK if network is True else network
        self.dir = tempfile.TemporaryDirectory()
        work = Path(self.dir.name)
        clone(BUILD / "rootfs.ext4", work / "root.ext4")
        self.marks["cloned"] = self.now()
        self.port, guest = socket.socketpair()
        self.qmp, monitor = socket.socketpair()
        kernel = kernel or BUILD / ("kernel-net" if network else "kernel") / "Image"
        disk = f"driver=raw,node-name=root,read-only={'on' if readonly else 'off'}"
        args = [
            *(qemu, "-nodefaults", "-no-user-config", "-display", "none", "-monitor", "none"),
            *("-no-reboot", "-serial", "null", "-m", str(memory), "-smp", str(cpus)),
            *("-machine", "virt,gic-version=3", "-accel", "hvf", "-cpu", "host", "-S"),
            *("-kernel", kernel, "-initrd", BUILD / "guest/initrd.gz"),
            *("-append", "console=hvc0 panic=-1 quiet"),
            *("-chardev", f"socket,id=qmp,fd={monitor.fileno()}"),
            *("-mon", "chardev=qmp,mode=control"),
            *("-chardev", f"socket,id=rpc,fd={guest.fileno()}"),
            *("-device", "virtio-serial-pci"),
            *("-chardev", f"file,id=console,path={work / 'console'}"),
            *("-device", "virtconsole,nr=0,chardev=console"),
            *("-device", "virtserialport,nr=1,chardev=rpc,name=ghvf"),
            *("-device", "virtio-rng-pci"),
            "-blockdev",
            f"{disk},cache.no-flush=on,file.driver=file,file.filename={work / 'root.ext4'}",
            *("-device", "virtio-blk-pci,drive=root"),
        ]
        if network:
            args += ["-netdev", f"{netdev},id=net", "-device", "virtio-net-pci,netdev=net,romfile="]
        else:
            args += ["-nic", "none"]
        self.log = (work / "qemu.log").open("w+b")
        self.process = subprocess.Popen(
            args,
            pass_fds=(guest.fileno(), monitor.fileno()),
            stdin=subprocess.DEVNULL,
            stdout=self.log,
            stderr=self.log,
        )
        guest.close()
        monitor.close()
        self.buffer = b""
        self.qmp.settimeout(20)
        self.port.settimeout(20)
        self.monitor = self.qmp.makefile("rwb", buffering=0)
        try:
            assert "QMP" in json.loads(self.monitor.readline())
            self.call("qmp_capabilities")
            self.marks["qmp"] = self.now()
            self.call("cont")
            event = self.receive()
            assert event == {"event": "ready", "protocol": 1}, event
            self.marks["ready"] = self.now()
        except BaseException:
            print(self.console())
            self.close()
            raise

    @staticmethod
    def now():
        return time.perf_counter() * 1e3

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def call(self, name):
        self.monitor.write(json.dumps({"execute": name}).encode() + b"\n")
        while "return" not in (reply := json.loads(self.monitor.readline())):
            assert "error" not in reply, reply

    def send(self, **message):
        self.port.sendall(json.dumps(message).encode() + b"\n")

    def receive(self):
        while b"\n" not in self.buffer:
            data = self.port.recv(1 << 18)
            if not data:
                raise EOFError(self.console())
            self.buffer += data
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line)

    def start(self, *argv, env=(), cwd="", user="", terminal=None, hostname="c1"):
        process = {"argv": argv, "env": env, "cwd": cwd, "user": user}
        if terminal:
            process["terminal"] = dict(zip(("rows", "cols"), terminal, strict=True))
        nonce = secrets.token_hex(16)
        message = {
            "nonce": nonce,
            "seed": base64.b64encode(os.urandom(64)).decode(),
            "hostname": hostname,
            "process": process,
        }
        if self.network:
            message["network"] = self.network
        self.send(op="start", **message)
        event = self.receive()
        self.marks["started"] = self.now()
        if event["event"] == "started":
            assert event["nonce"] == nonce
        return event

    def stdin(self, data):
        for i in range(0, len(data), 1 << 16):
            chunk = data[i : i + (1 << 16)]
            self.send(op="stdin", data=base64.b64encode(chunk).decode())

    def wait(self):
        """Collect output until the container is gone."""
        out = {"stdout": b"", "stderr": b""}
        while True:
            event = self.receive()
            kind = event["event"]
            if kind in out:
                self.marks.setdefault("output", self.now())
                out[kind] += base64.b64decode(event["data"])
            elif kind != "consumed":
                self.marks["exited"] = self.now()
                return event.get("code", -event.get("signal", 0)), out["stdout"], out["stderr"]

    def run(self, *argv, input=None, **options):
        event = self.start(*argv, **options)
        if event["event"] != "started":
            return event["code"], b"", event["message"].encode()
        if input is not None:
            self.stdin(input)
        self.send(op="eof")
        return self.wait()

    def quiet(self, seconds):
        return not self.buffer and not select.select([self.port], [], [], seconds)[0]

    def console(self):
        work = Path(self.dir.name)
        return "".join(
            (work / n).read_text(errors="replace")
            for n in ("qemu.log", "console")
            if (work / n).exists()
        )

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait(5)
        self.port.close()
        self.monitor.close()
        self.qmp.close()
        self.log.close()
        self.dir.cleanup()
