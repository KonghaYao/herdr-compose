# herdr-board

A pure-pull collaboration CLI for Board. Independent of `herdr-compose`.
Version 0.2.4 implements the v6 protocol: strict configuration, HTTP client,
scoped private state, identity diagnostics, active polling, inbox/read/ack/reply,
foreground wait/cancel, task claims and leases, delegation and parent adoption,
run registration, fixed-version acceptance, and restricted `hc` terminal management.
Nothing is delivered into another session.

The same CLI is available through `herdr-compose board ...`; Compose links
this crate as a library for that entrypoint. Board never depends on Compose.
The standalone `herdr-board` binary remains available for Board-only hosts.

```sh
cargo build -p herdr-board
herdr-board guide
herdr-board -f /absolute/team.yml --agent scout --connections /absolute/connections.yml whoami --json
herdr-board doctor --json
```

Team manifest (unknown keys are rejected):

```yaml
version: 1
name: example
board:
  mode: external
  connection: shared
  channel: example
  allowed_owners: []
agents:
  scout:
    profile: example-scout
```

Machine-local connections:

```yaml
version: 1
connections:
  shared:
    url: https://board.example.com/api/board
    token_env: HERDR_BOARD_TOKEN
```

Set credentials in the named environment variable, or configure an absolute
`token_file` instead (raw token or JSON object with a `token` string). Never put
tokens in a manifest or command argument. Use mode 0600 for token files.
Connections default to `$XDG_CONFIG_HOME/herdr-board/connections.yml` or
`~/.config/herdr-board/connections.yml`; override with `--connections` or
`HERDR_BOARD_CONNECTIONS`.

Global `--file`, `--agent`, `--connections`, `--state-dir`, `--json` work before
or after the subcommand. Environment counterparts are `HERDR_BOARD_FILE`,
`HERDR_BOARD_AGENT`, `HERDR_BOARD_CONNECTIONS`, `HERDR_BOARD_STATE_DIR`.
When omitted, the manifest is `./herdr-board.yml`; an agent is selected implicitly
only if exactly one is configured. No identity is inferred from the directory.

State defaults to `$XDG_STATE_HOME/herdr-board` or `~/.local/state/herdr-board`.
State writes use exclusive flock, atomic rename, directory fsync and mode 0600.
`whoami`, `doctor` and `ps` do not create state or advance cursors. A changed identity
or scope refuses to reuse state; verify the connection and identity, then remove
the state file or explicitly use `next --reset` after checking identity.
Reset preserves same-actor, same-Board/channel acknowledgments and records a
historical gap; it never silently reuses the old event cursor.

```sh
herdr-board next --json
herdr-board inbox --limit 25 --json
herdr-board read n1 --json
herdr-board ack n1 --revision 1 --json
herdr-board reply MESSAGE_ID --op stable-operation-id "Reply text"
herdr-board next --thread ROOT_ID --since w1 --wait 5s --json
herdr-board ps --json
herdr-board cancel WAIT_ID --json

# goal registration and task work
herdr-board run --kind investigate --op goal-17 --acceptor ACTOR_ID \
  --goal "Explain the startup delay" --independent-review "Seek independent verification" --json
herdr-board claim TASK_ID --json
herdr-board progress TASK_ID --attempt ATTEMPT --op p1 "checked the cache metrics" --json
herdr-board delegate TASK_ID --attempt ATTEMPT --op split9 --plan plan.json --json
herdr-board finish TASK_ID --attempt ATTEMPT --result result.json --json
herdr-board block TASK_ID --attempt ATTEMPT "waiting for credentials" --json
herdr-board release TASK_ID --attempt ATTEMPT --json
herdr-board fail TASK_ID --attempt ATTEMPT "cannot reproduce" --json

# fixed-version acceptance
herdr-board manifest TASK_OR_ROOT --body manifest.json --json
herdr-board accept TASK_OR_ROOT --manifest MSG --digest SHA256 --json
herdr-board show TASK_OR_ROOT --json

# managed terminals (restricted hc; never typed into)
herdr-board up --dry-run --json
herdr-board up --json
herdr-board down --json
```

`claim` prints a local attempt reference; the Board claim token is stored only in
the 0600 state file and is never printed. `progress`, `finish`, `block`, `release`
and `fail` require that attempt. Reusing a task with a new claim creates a new
attempt and epoch; old attempts cannot affect it.

Delegation plans are a JSON array or `{"tasks":[...]}`. Each task has `key`,
`text`, optional `labels`, `needs` (plan keys) and `for`. The parent task is added
to every branch's needs. Chunks are created in dependency order with stable
content-derived idempotency keys; a lost response is reconciled by batch id.

A manifest is a JSON object with `version:1`, `kind:"manifest"`, `task`, `branches`,
`review`, `evidence`, and optional `supersedes`; `digest` is the SHA-256 of the
canonical body without `digest`. Branch tasks must be completed and adopted by the
registered executor (or replaced/exempted). Independent review is checked at the
principal level: two profiles of one principal do not satisfy it. A newer
authorized manifest supersedes an older receipt; old receipts prove only their
historical version.

`ps` reads local state, may query Board read-only for the current ready task
list and hc metadata for owned terminals, and falls back to cached values with
explicit freshness. It never advances cursors. `cancel` is local. `show` is
read-only and never advances cursors. `up` writes a versioned runtime descriptor
per agent (no token, no Board content); `down` sets a stopped generation, cancels
local waits, releases active attempts where possible, and stops only terminals it
recorded with matching ownership labels and immutable `created_ms` identity.

An empty owner list or an unlisted principal is read-only, including for own
tasks. `doctor` fails on unlisted owners or unavailable Board and reports hc
availability without starting anything. In local mode the Board service is
user-managed; `up/down` manage terminals only.

Use waits only inside a verified foreground tool budget. Default wait is zero.
A wait is one foreground process; SIGINT or a local cancel marker stops it, and
no background poller remains. Empty results require complete source coverage;
partial/unavailable sources and historical gaps are explicit. Items and
watermarks bind the actor and thread/filter scope. Acknowledgments bind exact
message revisions; reading is not acknowledgment. Explicit `ack --receipt`
requires posting permission and writes an idempotent receipt.

JSON mode emits one object on stdout, including errors. Human errors go to
stderr. Exit codes: 0 result, 1 action/Board failure, 2 usage/config/identity error.

```sh
cargo fmt --all
cargo clippy -p herdr-board --all-targets -- -D warnings
cargo test -p herdr-board
cargo test -p herdr-compose
```

Tests use only local fake TCP HTTP servers and temporary state. No npm, hc,
real Board service or external network is needed.

## Limitations

- A single parent finish can consolidate only one `delegate` operation. Multiple
  plans for the same parent/epoch are refused rather than merged into one
  adoption manifest; finish them separately or use a future consolidated
  handoff format.
- Offline operation is limited to `ps`, `cancel`, cached `show`, `down`, and
  local `ack` (without `--receipt`) from cached, scope-checked state. `next`,
  `inbox`, `read`, and receipt posting still require a reachable Board to verify
  identity.
- The scoped state records the configured machine name but does not prove the
  actual host/core identity. Do not copy a state file to another machine while
  claims or managed terminals are open; verify and release them first.
- Runtime descriptors are written locally per agent; remote descriptor
  distribution is not implemented.
- Cross-machine managed TUI acceptance and remote runtime-descriptor delivery
  remain unverified; only local restricted-hc lifecycle tests are offline.

