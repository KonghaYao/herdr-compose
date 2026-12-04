# herdr-compose 0.1.2

Write a `herdr-compose.yml` on the controller and run `herdr-compose up`. Compose registers machines automatically, starts the native process described by each node, gives every process a numbered terminal tab in Herdr, and forwards remote ports back to the controller.

The current implementation is a single Rust binary. The previous Go implementation is kept in `legacy-go/` for reference and migration only.

## Supported platforms

- Linux x86_64
- Linux arm64
- macOS arm64

Prebuilt binaries are not published for macOS x86. Other Unix-like platforms can be built from source, but they are not part of the release verification.

## Install

### mise

```sh
mise use -g github:KonghaYao/herdr-compose
herdr-compose version
```

`mise.toml` selects the GitHub Release asset for each platform:

| Platform | Asset |
| --- | --- |
| Linux x86_64 | `herdr-compose-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `herdr-compose-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS arm64 | `herdr-compose-<version>-aarch64-apple-darwin.tar.gz` |

A GitHub Release with these assets must exist first. The repository is [KonghaYao/herdr-compose](https://github.com/KonghaYao/herdr-compose).

### From source

Rust stable is required.

```sh
cargo build --release
./target/release/herdr-compose version
```

## Getting started

**1. Prepare the controller.** The controller uses an existing Herdr Core and OpenSSH; each target machine must accept SSH. Put `hc` on `PATH`, or set `HERDR_COMPOSE_HC` to its absolute path.

**2. Edit `herdr-compose.yml`.** The repo root sample (and `demo/peri-sandbox/`) is a two-node `peri-sandbox` layout. Replace `ssh` hosts and token placeholders. `command` must be an absolute remote path (or an executable inside a declared artifact). If a matching SSH alias or Herdr machine record already exists, `ssh` can be omitted.

```yaml
version: 1
name: peri-sandbox
nodes:
  box-a:
    ssh: user@host-a.example
    command: ["/opt/peri/bin/peri-sandbox", "serve"]
    env:
      PERI_SANDBOX_NODE_ID: box-a
      PERI_SWARM_BUN_TOKEN: "replace-worker-a-token"
      PERI_SWARM_SANDBOXES_ROOT: "/var/lib/peri/sandboxes-box-a"
    ports: ["18081:8081"]
  box-b:
    ssh: user@host-b.example
    command: ["/opt/peri/bin/peri-sandbox", "serve"]
    env:
      PERI_SANDBOX_NODE_ID: box-b
      PERI_SWARM_BUN_TOKEN: "replace-worker-b-token"
      PERI_SWARM_SANDBOXES_ROOT: "/var/lib/peri/sandboxes-box-b"
    ports: ["18082:8081"]
```

**3. Start from the manifest directory.**

```sh
herdr-compose up
herdr-compose ps
```

On the first login, the current terminal may prompt for a password, confirm the host key, and install a public key. Each `command` is hosted by the target machine's Herdr Core. The target machine's Herdr group shows a `herdr-compose` Space; each tab is that remote process terminal. The controller's Herdr App displays the same Space under the target machine.

| Herdr tab (target machine group) | Remote service | Controller URL |
| --- | --- | --- |
| `01 box-a` | `peri-sandbox serve` on box-a | `http://127.0.0.1:18081` |
| `02 box-b` | `peri-sandbox serve` on box-b | `http://127.0.0.1:18082` |

`ports` uses the form `"controller-port:remote-port"`, with loopback TCP on both ends. Check worker `/healthz` from the controller, then point the peri-sandbox **controller façade** (and peri-swarm) at those loopbacks only:

```sh
curl -fsS http://127.0.0.1:18081/healthz
curl -fsS http://127.0.0.1:18082/healthz

# Build NODES_FILE from compose ports (no SSH fields):
python3 demo/peri-sandbox/generate-nodes-file.py herdr-compose.yml > nodes.generated.yml

export BOX_A_TOKEN=replace-worker-a-token
export BOX_B_TOKEN=replace-worker-b-token
export PERI_SWARM_BUN_TOKEN='<controller-shared>'
export PERI_SANDBOX_NODES_FILE="$PWD/nodes.generated.yml"
peri-sandbox serve   # façade on :8081

export PERI_SWARM_SANDBOX_BASE_URL=http://127.0.0.1:8081
# peri-swarm talks only to the façade — never to 18081/18082 directly

herdr-compose down
```

### Demos without rewriting the root sample

- **`demo/peri-sandbox/`** — same peri-sandbox manifest, plus `generate-nodes-file.py` and a no-Herdr port-map simulation (`simulate-port-map.py plan|serve`). See that directory's README for what still needs live Herdr/SSH.
- **`demo/herdr-compose.yml`** — Python HTTP server on a Herdr machine named `pclab2`, mapping controller `18081` → remote `19081`:

```sh
cd demo
herdr-compose up
curl -fsS http://127.0.0.1:18081/healthz
herdr-compose down
```

## Manifest path

The default manifest is `./herdr-compose.yml`. Use `-f/--file` to point at another path:

```sh
herdr-compose -f ~/herdr-compose.yml up
herdr-compose -f ~/herdr-compose.yml ps
herdr-compose -f ~/herdr-compose.yml down
```

`HERDR_COMPOSE_FILE` sets the default manifest path.

## Daily operations

| Operation | Command and result |
| --- | --- |
| Add a machine | Add another entry under `nodes` and run `herdr-compose up` again. Existing instances are kept; new managed processes take the next number. |
| Recover | Run `herdr-compose up` again. A live process is reattached to its original terminal and its controller port is restored. A stopped process is restarted with the node command, keeping its number and remote workspace. |
| Inspect | `herdr-compose ps` or `herdr-compose ps --json` shows the current project's numbers, machines, terminal addresses, states, and ports. `herdr-compose node list` shows machines registered with Herdr. |
| Stop | `herdr-compose down` stops the current project's managed processes and forwards. Numbers, machine registrations, and workspace files are kept. |
| Set up SSH separately | `herdr-compose ssh kk@node-a.example --alias box-a`, then use `ssh box-a`. `-p 2222` and `-k /path/to/private-key` are optional. |

A manifest identifies a project by `name`. Each project can manage one command per node. Workloads run as foreground processes inside their Herdr terminals. Closing the controller's Herdr App window does not stop services on the target machines.

## Other manifest forms

- **Machines only.** Provide `version`, `nodes`, and optional SSH destinations. `up` only joins the machines.
- **Existing service.** Declare only `ports` for a node in a named project, and Compose publishes those ports. Starting and stopping the service remains the original owner's responsibility.
- **Per-node environment.** Values in `nodes.<node>.env` are passed to that node's process, for example `PERI_SWARM_SANDBOXES_ROOT`. A custom SSH port can be written as `ssh: "ssh://kk@node-a.example:2222"`.
- **Distribute a program from the controller.** `up` can install `hc` on a new bare machine and ship an application archive. Put the native program in a tar or tar.gz archive and preserve the executable bit. The example uses Linux x86_64, with the archive in `./dist/` next to the manifest and a full SHA-256 digest. Archives support regular files and directories, and the executable entrypoint must be inside the archive.

```yaml
version: 1
name: peri-sandbox
artifacts:
  linux-amd64:
    file: ./dist/peri-sandbox-linux-amd64.tar.gz
    sha256: "<full SHA-256 of the release archive>"
nodes:
  box-a:
    ssh: kk@node-a.example
    command: ["bin/peri-sandbox", "serve"]
    ports: ["18081:8081"]
```

## Build and verify

```sh
cargo fmt --check
cargo test
cargo build --release
```

`HERDR_COMPOSE_STATE_DIR` selects the controller's local state directory. Historical verification records are in `verification/`, and the old Go implementation is in `legacy-go/`. GitHub Actions uploads the per-platform archive checksums to each Release.
