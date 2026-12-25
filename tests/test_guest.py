#!/usr/bin/env python3
"""Boot real VMs and check what a container process sees and may do."""

import base64
import hashlib
import http.server
import threading
import unittest

from vm import BUILD, VM

SLIRP = BUILD / "qemu-slirp/qemu-system-aarch64"


def run(*argv, vm=None, **options):
    with VM(**(vm or {})) as v:
        return v.run(*argv, **options)


def sh(script, **options):
    code, out, err = run("sh", "-c", script, **options)
    return code, out.decode(), err.decode()


class Process(unittest.TestCase):
    def test_streams_and_exit_codes(self):
        self.assertEqual(sh("echo out; echo err >&2; exit 7"), (7, "out\n", "err\n"))
        self.assertEqual(sh("kill -9 $$")[0], 0)  # PID 1 ignores its own SIGKILL.
        self.assertEqual(run("missing")[0], 127)
        self.assertEqual(run("/etc/passwd")[0], 126)
        self.assertEqual(run("true", user="ghost")[0], 125)

    def test_identity_environment_and_directory(self):
        script = "id -u; id -g; id -G; echo $HOME; pwd; echo $A; hostname; echo $$; touch f; ls -ln f"
        code, out, err = sh(script, user="app", cwd="/work/new", env=["A=b c"], hostname="web")
        self.assertEqual((code, err), (0, ""))
        lines = out.splitlines()
        self.assertEqual(
            lines[:8], ["1000", "1000", "1000 50", "/home/app", "/work/new", "b c", "web", "1"]
        )
        self.assertEqual(lines[8].split()[2:4], ["1000", "1000"])

    def test_generated_files_and_devices(self):
        code, out, err = sh(
            "cat /etc/hostname; grep c1 /etc/hosts; ls /dev; echo x >/dev/null;"
            "head -c 4 /dev/urandom | wc -c; grep -c . /proc/self/mounts; echo ok >/dev/stdout"
        )
        self.assertEqual((code, err, out.split()[-1]), (0, "", "ok"))
        self.assertTrue(out.startswith("c1\n"))
        names = set(out.split())
        self.assertLessEqual({"null", "zero", "full", "random", "urandom", "tty", "shm"}, names)
        self.assertFalse(names & {"vda", "hvc0", "vport0p1", "mem", "hwrng"})

    def test_large_input_and_output(self):
        data = bytes(range(256)) * 1600  # 400 KiB fits in the first credit.
        code, out, _ = run("sha256sum", input=data)
        self.assertEqual((code, out.split()[0].decode()), (0, hashlib.sha256(data).hexdigest()))
        code, out, _ = run("head", "-c", "20000000", "/dev/zero")
        self.assertEqual((code, len(out), out.count(0)), (0, 20000000, 20000000))

    def test_terminal(self):
        with VM() as v:
            script = "stty size; tty; read x; echo got $x; stty size"
            v.start("sh", "-c", script, terminal=(24, 80))
            first = base64.b64decode(v.receive()["data"])
            self.assertEqual(first, b"24 80\r\n")
            v.send(op="resize", rows=40, cols=100)
            v.stdin(b"hey\n")
            code, out, _ = v.wait()
        self.assertEqual(code, 0)
        self.assertIn(b"/dev/pts/0", out)
        self.assertIn(b"got hey\r\n40 100\r\n", out)

    def test_signals_reach_the_container(self):
        with VM() as v:
            v.start("sh", "-c", "trap 'echo bye; exit 3' TERM; echo up; while :; do sleep 0.05; done")
            self.assertEqual(v.receive()["event"], "stdout")
            v.send(op="signal", number=15)
            self.assertEqual(v.wait()[:2], (3, b"bye\n"))
        with VM() as v:
            v.start("sleep", "100")
            v.send(op="signal", number=9)
            self.assertEqual(v.wait()[0], -9)

    def test_exit_kills_everything_left(self):
        # The orphan holds stdout open. Its death is what ends the stream.
        with VM() as v:
            self.assertEqual(v.run("sh", "-c", "sleep 1000 & echo done")[:2], (0, b"done\n"))


class Boundary(unittest.TestCase):
    def test_root_is_confined(self):
        code, out, _ = sh(
            "grep CapEff /proc/self/status; echo 1 >/proc/sys/kernel/panic && echo BAD;"
            "mount -t tmpfs t /tmp 2>/dev/null && echo BAD;"
            "busybox mknod /tmp/d b 254 0 2>/dev/null && echo BAD;"
            "echo b >/proc/sysrq-trigger && echo BAD; echo 1 >/sys/kernel/x && echo BAD;"
            "hostname evil 2>/dev/null && echo BAD; ls /proc | grep -c '^[0-9]'"
        )
        self.assertNotIn("BAD", out)
        self.assertEqual(out.split()[1], "00000000a00425fb")

    def test_chroot_does_not_reach_the_boot_root(self):
        script = (
            "import os\nos.makedirs('/tmp/j')\nos.chroot('/tmp/j')\n"
            "for _ in range(64): os.chdir('..')\nos.chroot('.')\n"
            "print(sorted(os.listdir('/')))"
        )
        code, out, err = run("python3", "-c", script)
        self.assertEqual((code, err), (0, b""))
        self.assertIn(b"'home'", out)
        self.assertNotIn(b"newroot", out)

    def test_writes_stay_in_the_clone(self):
        def base():
            with (BUILD / "rootfs.ext4").open("rb") as f:
                return hashlib.sha256(f.read(64 << 20)).hexdigest()

        before = base()
        self.assertEqual(sh("echo x >/new && sync && cat /new")[:2], (0, "x\n"))
        self.assertEqual(sh("ls /new")[0], 1)
        self.assertEqual(before, base())

    def test_read_only_root(self):
        code, out, _ = sh("echo x >/new || echo refused; echo ok >/dev/shm/a; cat /dev/shm/a",
                          vm={"readonly": True})
        self.assertEqual((code, out), (0, "refused\nok\n"))

    def test_vm_ends_when_the_host_disconnects(self):
        with VM() as v:
            v.start("sleep", "1000")
            v.port.shutdown(2)
            v.port.close()
            self.assertEqual(v.process.wait(5), 0)

    def test_bad_requests_end_the_vm(self):
        for message in ({"op": "eof"}, {"op": "start", "nonce": "x"}):
            with VM() as v:
                v.send(**message)
                self.assertEqual(v.process.wait(5), 0)


class Offline(unittest.TestCase):
    def test_only_loopback_exists(self):
        self.assertEqual(sh("ls /sys/class/net")[1].split(), ["lo"])


@unittest.skipUnless(SLIRP.exists(), "needs qemu/build.py --slirp")
class Network(unittest.TestCase):
    def test_reaches_the_host_and_resolves(self):
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"from host")

            def log_message(self, *_):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            code, out, err = sh(
                f"cat /etc/resolv.conf; wget -qO- http://10.0.2.2:{server.server_port}/",
                vm={"network": True, "qemu": SLIRP},
            )
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual((code, out), (0, "nameserver 10.0.2.3\nfrom host"), err)


if __name__ == "__main__":
    unittest.main()
