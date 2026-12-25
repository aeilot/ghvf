#!/usr/bin/env python3
"""Time prototype boots, interleaving configurations so drift hits all alike.

Excludes the launcher: no digest checks and no Seatbelt.
"""

import http.server
import json
import statistics
import sys
import threading
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tests"))
from vm import BUILD, VM  # noqa: E402

BREW = "/opt/homebrew/bin/qemu-system-aarch64"
SLIRP = BUILD / "qemu-slirp/qemu-system-aarch64"
CASES = {
    "slim, 1 cpu 512M": {"cpus": 1, "memory": 512},
    "slim, 4 cpu 1G": {},
    "Homebrew, 4 cpu 1G": {"qemu": BREW},
    "slim + slirp network": {"network": True, "qemu": SLIRP},
    "Homebrew + slirp network": {"network": True, "qemu": BREW},
}
STAGES = [
    ("clone", "begin", "cloned"),
    ("qemu", "cloned", "qmp"),
    ("boot", "qmp", "ready"),
    ("start", "ready", "started"),
    ("total", "begin", "started"),
]
SIZE = 256 << 20


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        size = SIZE if self.path == "/big" else 2
        self.send_header("Content-Length", str(size))
        self.end_headers()
        block = bytes(1 << 20)
        while size > 0:
            size -= self.wfile.write(block[:size])

    def log_message(self, *_):
        pass


def main():
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 20
    samples = {name: [] for name in CASES}
    names = list(CASES)
    for i in range(rounds + 1):
        for name in names[i % len(names) :] + names[: i % len(names)]:
            with VM(**CASES[name]) as v:
                assert v.run("echo", "ok") == (0, b"ok\n", b"")
            if i:  # The first round only warms caches.
                samples[name].append({s: v.marks[b] - v.marks[a] for s, a, b in STAGES})
    print(f"median ms of {rounds}" + "".join(f"{s:>9}" for s, *_ in STAGES) + "  total min-max")
    for name, rows in samples.items():
        cells = "".join(f"{statistics.median(r[s] for r in rows):9.1f}" for s, *_ in STAGES)
        totals = [r["total"] for r in rows]
        print(f"{name:<28}{cells}  {min(totals):.1f}-{max(totals):.1f}")
    for label, first, second in (
        ("slim minus Homebrew, offline", names[1], names[2]),
        ("slim minus Homebrew, network", names[3], names[4]),
        ("network minus offline, slim", names[3], names[1]),
    ):
        pairs = zip(samples[first], samples[second], strict=True)
        delta = [a["total"] - b["total"] for a, b in pairs]
        wins = sum(d < 0 for d in delta)
        print(f"{label}: median {statistics.median(delta):+.1f} ms, lower in {wins}/{rounds}")

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://10.0.2.2:{server.server_port}"
    first, speed = [], []
    for _ in range(10):
        with VM(network=True, qemu=SLIRP) as v:
            assert v.run("wget", "-qO-", url + "/") == (0, bytes(2), b"")
            first.append(v.marks["output"] - v.marks["started"])
    for _ in range(3):
        with VM(network=True, qemu=SLIRP) as v:
            assert v.run("wget", "-qO", "/dev/null", url + "/big")[0] == 0
            speed.append(SIZE / (v.marks["exited"] - v.marks["started"]) / 1e6 * 8)
    print(f"process start to first HTTP response: median {statistics.median(first):.1f} ms")
    print(f"HTTP download, QEMU user network: median {statistics.median(speed):.1f} Gbit/s")
    (BUILD / "boot.json").write_text(json.dumps(samples, indent=1))


if __name__ == "__main__":
    main()
