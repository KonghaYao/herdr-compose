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

## Build and verify

```sh
cargo fmt --check
cargo test
cargo build --release
```

`HERDR_COMPOSE_STATE_DIR` selects the controller's local state directory. Historical verification records are in `verification/`, and the old Go implementation is in `legacy-go/`. GitHub Actions uploads the per-platform archive checksums to each Release.
