# herdr-compose 0.2.4

Write a `herdr-compose.yml` on the controller and run `herdr-compose up`. Compose registers machines automatically, starts the native process described by each node, gives every process a numbered terminal tab in Herdr, and forwards remote ports back to the controller.

This workspace ships a Compose binary with the Board CLI linked in, plus a standalone Board
binary for Board-only hosts:

- `herdr-compose` manages ordinary services. Its behavior and manifest are unchanged and it
  includes the `herdr-compose board` entrypoint.
- `herdr-board` is a pure-pull collaboration library and CLI for
  [vercel/board](https://github.com/vercel/board). Compose depends on the Board library; Board
  never depends on Compose. See [herdr-board](#herdr-board).

The previous Go implementation is kept in `legacy-go/` for reference and migration only.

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

`mise` installs `herdr-compose`, which already contains the linked `herdr-compose board` command.
The same release also ships standalone `herdr-board` archives for machines that only need Board or
that want the direct `herdr-board` command:

```sh
# from this checkout
cargo install --path crates/herdr-board

# or download the release archive for your platform
# herdr-board-<version>-<target>.tar.gz
```

| Platform | Board asset |
| --- | --- |
| Linux x86_64 | `herdr-board-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `herdr-board-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS arm64 | `herdr-board-<version>-aarch64-apple-darwin.tar.gz` |

### From source

Rust stable is required.

```sh
cargo build --release --workspace
./target/release/herdr-compose version
./target/release/herdr-board version
```

## Getting started

**1. Prepare the controller.** The controller uses an existing Herdr Core and OpenSSH; each target machine must accept SSH. Put `hc` on `PATH`, or set `HERDR_COMPOSE_HC` to its absolute path.

**2. Edit `herdr-compose.yml`.** Replace `ssh` with your login address and `command` with the executable and arguments on the target machine. If a matching SSH alias or Herdr machine record already exists, `ssh` can be omitted.

```yaml
version: 1
name: peri-sandbox
nodes:
  box-a:
    ssh: kk@node-a.example
    command: ["/opt/peri/bin/peri-sandbox"]
    ports: ["18081:8081"]
  box-b:
    ssh: ops@node-b.example
    command: ["/srv/peri/bin/peri-sandbox"]
    ports: ["18082:8081"]
```

**3. Start from the manifest directory.**

```sh
herdr-compose up
```

On the first login, the current terminal may prompt for a password, confirm the host key, and install a public key. Each `command` is hosted by the target machine's Herdr Core. The target machine's Herdr group shows a `herdr-compose` Space; each tab is that remote process terminal. The controller's Herdr App displays the same Space under the target machine.

| Herdr tab (target machine group) | Remote service | Controller URL |
| --- | --- | --- |
| `01 box-a` | `peri-sandbox` on box-a | `http://127.0.0.1:18081` |
| `02 box-b` | `peri-sandbox` on box-b | `http://127.0.0.1:18082` |

`ports` uses the form `"controller-port:remote-port"`, with loopback TCP on both ends. For the example above, check `/healthz` from the controller:

```sh
curl -fsS http://127.0.0.1:18081/healthz
curl -fsS http://127.0.0.1:18082/healthz
```

The `demo/herdr-compose.yml` manifest runs a Python HTTP server that returns JSON on a Herdr machine named `pclab2`, and maps controller port `18081` to remote port `19081`. Replace the machine name with one of your own machines.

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
    command: ["bin/peri-sandbox"]
    ports: ["18081:8081"]
```

## herdr-board

`herdr-board` is a pure-pull collaboration library and CLI for a shared Board. Compose links the
library for `herdr-compose board`; the standalone binary remains available and does not manage
services.

The rule is absolute: **no Board message, task, reminder, or reply is ever pushed into a terminal or session.** An agent sees work only when it runs `herdr-board next` (or `inbox`) itself. An agent sitting at its prompt stays quiet. If nobody polls, work waits.

- Manifest: `herdr-board.yml` on each participating machine, selected with `-f` or `HERDR_BOARD_FILE`. The agent is selected with `--agent` or `HERDR_BOARD_AGENT`; it is never guessed from the working directory or product name.
- Connection: a machine-local `connections.yml` (see `demo/compose-with-board/connections.example.yml`) naming the Board URL and a token source. Tokens stay on that machine.
- State: one file per team, Board, and agent, under `~/.local/state/herdr-board` by default. Use `--state-dir` to isolate test or demo state.

```sh
# build the workspace; herdr-compose already contains the linked board entrypoint
cargo build --release --workspace

# one entrypoint: everything after "board" is passed to herdr-board
herdr-compose board whoami --json
herdr-compose board doctor --json
herdr-compose board next --json
herdr-compose board read 42 --json
herdr-compose board ack n17 --json

# explicit manifest/agent/connection, useful outside the project directory
herdr-compose board -f /abs/herdr-board.yml --agent scout \
  --connections /abs/connections.yml next --json
```

`herdr-compose board` invokes the Board library in-process, using the merged
program name in usage and version output. Compose depends on Board; Board never
depends on Compose. The standalone `herdr-board` binary remains available for
Board-only machines.

The CLI follows the v6 protocol: `run`, `next`, `inbox`, `read`, `ack`, `reply`, `claim`, `progress`, `delegate`, `finish`, `block`, `release`, `fail`, `accept`, `manifest`, `cancel`, `ps`, `show`, `doctor`, and `guide`. `guide` prints the English operating rules an agent should read before using the Board.

Managed terminals (`herdr-board up`) start only through the restricted `hc` interface: one absolute executable path, no template, no shell line, no parent, no notifications, and no Board text in argv or environment. `down` stops only terminals this module recorded and verified by ownership labels and immutable instance metadata. Data commands have no terminal-input capability at all.

Start with `demo/compose-with-board/` for a pair of manifests and a machine-local connection example. The crate README has the full command and manifest reference.

Limitations of this first release:

- A real TUI in each product still needs the v6 cross-machine acceptance run recorded per combination; no combination is claimed as supported without it.
- A local Board service is user-managed in this release; `up`/`down` manage terminals, not the Board process.
- The local lock prevents two processes on one machine from fighting over state. It is not a global mutual-exclusion mechanism; run one stable agent per state location and verify unfinished claims before moving a state file to another machine.
- Independence is checked at the principal level. Two profiles of the same principal do not satisfy an independent review.

## Build and verify

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --workspace
```

`HERDR_COMPOSE_STATE_DIR` selects the controller's local state directory. Historical verification records are in `verification/`, and the old Go implementation is in `legacy-go/`. GitHub Actions uploads both per-platform archives and checksums to each Release.
