#!/usr/bin/env python3
"""Generate peri-sandbox NODES_FILE YAML from a herdr-compose.yml ports map.

Usage:
  python3 generate-nodes-file.py herdr-compose.yml > nodes.generated.yml

Rules:
  - endpoint is always http://127.0.0.1:<controller-port>
  - token_env is <ID>_TOKEN (id uppercased; non-alnum → _), e.g. box-a → BOX_A_TOKEN
  - no SSH fields (herdr-compose owns machine control)
"""
from __future__ import annotations

import re
import sys
from pathlib import Path


def token_env_for(node_id: str) -> str:
    # box-a → BOX_A_TOKEN (matches peri NODES_FILE samples / contract)
    slug = re.sub(r"[^A-Za-z0-9]+", "_", node_id).strip("_").upper()
    return f"{slug}_TOKEN"


def parse_ports_line(line: str) -> list[str]:
    """Parse a YAML ports list item or inline list fragment without PyYAML."""
    line = line.strip()
    if not line or line.startswith("#"):
        return []
    if line.startswith("-"):
        value = line[1:].strip().strip('"').strip("'")
        return [value] if value else []
    return []


def load_nodes(path: Path) -> list[tuple[str, list[str]]]:
    """Minimal YAML scrape: nodes.<id>.ports entries in document order."""
    text = path.read_text()
    nodes: list[tuple[str, list[str]]] = []
    current: str | None = None
    ports: list[str] = []
    in_nodes = False
    in_ports = False
    for raw in text.splitlines():
        line = raw.rstrip()
        stripped = line.lstrip()
        indent = len(line) - len(stripped)
        if stripped.startswith("#") or not stripped:
            continue
        if stripped == "nodes:" or stripped.startswith("nodes:"):
            in_nodes = True
            in_ports = False
            continue
        if not in_nodes:
            continue
        if indent == 0 and stripped and not stripped.startswith("-"):
            # left top-level field
            if current is not None:
                nodes.append((current, ports))
            break
        if indent == 2 and stripped.endswith(":") and not stripped.startswith("-"):
            if current is not None:
                nodes.append((current, ports))
            current = stripped[:-1].strip()
            ports = []
            in_ports = False
            continue
        if current is None:
            continue
        if indent == 4 and stripped.startswith("ports:"):
            rest = stripped[len("ports:") :].strip()
            in_ports = True
            if rest.startswith("[") and rest.endswith("]"):
                inner = rest[1:-1].strip()
                if inner:
                    for part in inner.split(","):
                        ports.append(part.strip().strip('"').strip("'"))
                in_ports = False
            continue
        if in_ports and indent >= 6:
            ports.extend(parse_ports_line(stripped))
            continue
        if in_ports and indent <= 4:
            in_ports = False
    if current is not None:
        nodes.append((current, ports))
    return nodes


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    if not path.is_file():
        print(f"missing manifest: {path}", file=sys.stderr)
        return 1
    out_nodes = []
    for node_id, ports in load_nodes(path):
        if not ports:
            print(f"skip {node_id}: no ports", file=sys.stderr)
            continue
        left = str(ports[0]).split(":", 1)[0]
        if not left.isdigit():
            print(f"skip {node_id}: bad port {ports[0]!r}", file=sys.stderr)
            continue
        out_nodes.append(
            {
                "id": node_id,
                "endpoint": f"http://127.0.0.1:{left}",
                "token_env": token_env_for(node_id),
            }
        )
    if not out_nodes:
        print("no nodes with ports", file=sys.stderr)
        return 1
    # Emit YAML without requiring PyYAML.
    print("nodes:")
    for node in out_nodes:
        print(f"  - id: {node['id']}")
        print(f"    endpoint: {node['endpoint']}")
        print(f"    token_env: {node['token_env']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
