#!/usr/bin/env python3
"""Dry-run / local simulation of herdr-compose port-forward mapping semantics.

No Herdr Core, SSH, or peri-sandbox binary required.

Modes:
  plan   Print controller→remote mappings and the NODES_FILE that follows.
  serve  Bind fake /healthz workers on stand-in remote ports, forward
         controller ports with pure-Python TCP proxies (same shape as
         ssh -L 127.0.0.1:LOCAL:127.0.0.1:REMOTE), then curl healthz.

Why stand-in remotes: both sample nodes use remote :8081 on different hosts.
On one localhost those collide, so the sim binds 28081/28082 as "remote 8081"
and still proves LOCAL→REMOTE mapping + controller loopback healthz.

Live Herdr/SSH still required for: machine register, remote process start,
real ssh -L to a remote host's 127.0.0.1:8081, Herdr tabs.

Usage:
  python3 simulate-port-map.py plan [-f herdr-compose.yml]
  python3 simulate-port-map.py serve [-f herdr-compose.yml] [--seconds N]
"""
from __future__ import annotations

import argparse
import json
import select
import socket
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

# Same directory import (script name uses hyphens → load via runpy-style path).
_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

import importlib.util

_spec = importlib.util.spec_from_file_location(
    "generate_nodes_file", _HERE / "generate-nodes-file.py"
)
_mod = importlib.util.module_from_spec(_spec)
assert _spec and _spec.loader
_spec.loader.exec_module(_mod)
load_nodes = _mod.load_nodes
token_env_for = _mod.token_env_for


def plan_mappings(path: Path) -> list[dict]:
    rows = []
    for index, (node_id, ports) in enumerate(load_nodes(path)):
        if not ports:
            continue
        local_s, _, remote_s = str(ports[0]).partition(":")
        if not local_s.isdigit() or not remote_s.isdigit():
            raise SystemExit(f"{node_id}: expected controller:remote, got {ports[0]!r}")
        local, remote = int(local_s), int(remote_s)
        # Distinct stand-in when remotes collide on one host.
        stand_in = 20000 + remote + index * 1000
        if remote == 8081:
            stand_in = 28081 + index
        rows.append(
            {
                "node": node_id,
                "controller": local,
                "remote": remote,
                "stand_in": stand_in,
                "token_env": token_env_for(node_id),
                "endpoint": f"http://127.0.0.1:{local}",
            }
        )
    if not rows:
        raise SystemExit("no nodes with ports in manifest")
    return rows


def print_plan(rows: list[dict], path: Path) -> None:
    print(f"manifest: {path}")
    print("port map (compose semantics: controller-port:remote-port, both loopback):")
    for row in rows:
        print(
            f"  {row['node']}: 127.0.0.1:{row['controller']} → "
            f"<remote-host> 127.0.0.1:{row['remote']}"
        )
        print(
            f"    local sim stand-in remote: 127.0.0.1:{row['stand_in']} "
            f"(proxy proves LOCAL→REMOTE)"
        )
    print("generated NODES_FILE (peri controller inventory, no SSH):")
    print("nodes:")
    for row in rows:
        print(f"  - id: {row['node']}")
        print(f"    endpoint: {row['endpoint']}")
        print(f"    token_env: {row['token_env']}")
    print(
        "\nRequires live Herdr/SSH: herdr-compose up/ps/down, machine register, "
        "remote peri-sandbox serve, real ssh LocalForward to remote :8081."
    )
    print(
        "Controller façade + peri-swarm (after forwards exist):\n"
        "  export BOX_A_TOKEN=... BOX_B_TOKEN=...\n"
        "  export PERI_SANDBOX_NODES_FILE=./nodes.generated.yml\n"
        "  export PERI_SWARM_BUN_TOKEN='<controller-shared>'\n"
        "  peri-sandbox serve   # :8081\n"
        "  export PERI_SWARM_SANDBOX_BASE_URL=http://127.0.0.1:8081"
    )


class HealthHandler(BaseHTTPRequestHandler):
    node_id = "unknown"
    remote_port = 0

    def do_GET(self):  # noqa: N802
        body = json.dumps(
            {
                "ok": True,
                "service": "peri-sandbox-sim",
                "node": self.node_id,
                "path": self.path,
                "remote_port": self.remote_port,
            }
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        return


def start_worker(node_id: str, port: int, remote_label: int) -> ThreadingHTTPServer:
    handler = type(
        f"Handler_{node_id}",
        (HealthHandler,),
        {"node_id": node_id, "remote_port": remote_label},
    )
    server = ThreadingHTTPServer(("127.0.0.1", port), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


def proxy_loop(listen: int, target: int, stop: threading.Event) -> None:
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(("127.0.0.1", listen))
    listener.listen(32)
    listener.settimeout(0.2)
    while not stop.is_set():
        try:
            client, _ = listener.accept()
        except socket.timeout:
            continue
        threading.Thread(target=_bridge, args=(client, target), daemon=True).start()
    listener.close()


def _bridge(client: socket.socket, target_port: int) -> None:
    try:
        upstream = socket.create_connection(("127.0.0.1", target_port), timeout=2)
    except OSError:
        client.close()
        return
    sockets = [client, upstream]
    try:
        while True:
            readable, _, errored = select.select(sockets, [], sockets, 0.5)
            if errored:
                break
            for sock in readable:
                other = upstream if sock is client else client
                data = sock.recv(65536)
                if not data:
                    return
                other.sendall(data)
    except OSError:
        return
    finally:
        client.close()
        upstream.close()


def serve(rows: list[dict], seconds: float) -> int:
    stop = threading.Event()
    workers = []
    try:
        for row in rows:
            workers.append(start_worker(row["node"], row["stand_in"], row["remote"]))
            thread = threading.Thread(
                target=proxy_loop,
                args=(row["controller"], row["stand_in"], stop),
                daemon=True,
            )
            thread.start()
        time.sleep(0.15)
        failed = 0
        for row in rows:
            url = f"http://127.0.0.1:{row['controller']}/healthz"
            try:
                with urllib.request.urlopen(url, timeout=2) as response:
                    payload = json.load(response)
            except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as err:
                print(f"FAIL {url}: {err}", file=sys.stderr)
                failed += 1
                continue
            ok = (
                payload.get("ok") is True
                and payload.get("node") == row["node"]
                and payload.get("remote_port") == row["remote"]
            )
            status = "PASS" if ok else "FAIL"
            print(f"{status} {url} → {payload}")
            if not ok:
                failed += 1
        if seconds > 0:
            print(f"holding proxies for {seconds}s (Ctrl-C to stop early)...")
            time.sleep(seconds)
        return 1 if failed else 0
    finally:
        stop.set()
        for server in workers:
            server.shutdown()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("plan", "serve"))
    parser.add_argument(
        "-f",
        "--file",
        default=str(Path(__file__).resolve().parent / "herdr-compose.yml"),
        help="herdr-compose.yml path",
    )
    parser.add_argument(
        "--seconds",
        type=float,
        default=0,
        help="keep serve proxies up for N seconds after health checks",
    )
    args = parser.parse_args()
    path = Path(args.file)
    if not path.is_file():
        print(f"missing manifest: {path}", file=sys.stderr)
        return 1
    rows = plan_mappings(path)
    if args.mode == "plan":
        print_plan(rows, path)
        return 0
    print_plan(rows, path)
    print("---")
    return serve(rows, args.seconds)


if __name__ == "__main__":
    raise SystemExit(main())
