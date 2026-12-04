---
name: herdr-board
description: Install, configure, and verify herdr-board across machines or existing agent windows, then run a pure-pull Board task/message loop without pushing data into any terminal.
---

# herdr-board cross-machine collaboration

This skill is embedded in `herdr-compose board -h`. It describes the operator and agent flow
that was exercised on two real machines: a local Board, a remote macOS host reached through an
SSH reverse tunnel, and the released 0.2.3 binaries on both sides.

## Hard rule

No Board message, task, reminder, reply, or receipt is ever typed into an agent terminal by
`herdr-board`. Delivery is pull-only: an agent sees work only when it runs `next` or `inbox`
itself. A person may manually type into their own terminal, but a program must not use
`hc send`, `hc keys`, history reads, or session injection to deliver Board content.

## Install

The merged entrypoint needs both binaries. The direct `herdr-board` command works on its own.

```sh
# local machine
cargo build --release --workspace
mise use -g github:KonghaYao/herdr-compose@<version>
cargo install --path crates/herdr-board
# or unpack the matching herdr-board-<version>-<target>.tar.gz onto PATH

herdr-compose board version
herdr-board version
```

On every other machine, install only what that machine needs:

```sh
# Board-only machine: unpack herdr-board-<version>-<target>.tar.gz into PATH
herdr-board version

# Machine that also wants the merged entry: put herdr-compose and herdr-board in the same
# directory, or on PATH. herdr-compose board resolves HERDR_BOARD_BIN, a sibling
# herdr-board, then PATH.
herdr-compose board version
```

Pick the release asset by platform:

| Platform | Board asset |
| --- | --- |
| Linux x86_64 | `herdr-board-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `herdr-board-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS arm64 | `herdr-board-<version>-aarch64-apple-darwin.tar.gz` |

`HERDR_BOARD_BIN=/abs/path/herdr-board` overrides the lookup. The dispatcher forwards Board
arguments and the child exit status unchanged; `herdr-compose` does not link Board code.

## Configure one machine

Every machine keeps its own connection and token. Do not copy a controller token or state file
between machines.

`herdr-board.yml` on each machine:

```yaml
version: 1
name: team-name
board:
  mode: external
  connection: team-board
  channel: team-channel
  allowed_owners: ["<principal-id>"]
  acceptors: ["<review-principal-id>"]
poll:
  interval: 1s
  default_wait: 0s
  max_wait: 30s
  page_limit: 100
agents:
  local-agent:
    profile: team-local
    accepts: [investigate, implement]
  remote-agent:
    profile: team-remote
    accepts: [implement, verify]
```

Machine-local `connections.yml`:

```yaml
version: 1
connections:
  team-board:
    url: https://board.example.com/api/board
    token_env: HERDR_BOARD_TOKEN
    timeout: 10s
```

The URL and discovery URL must match exactly after trimming a trailing slash; a token minted for
one board URL is not a credential for another. Keep token files mode 0600.

## Verify before writing

Run these in each real tool environment, not from a guessed directory:

```sh
herdr-compose board -f /abs/herdr-board.yml --agent local-agent \
  --connections /abs/connections.yml whoami --json
herdr-compose board -f /abs/herdr-board.yml --agent local-agent \
  --connections /abs/connections.yml doctor --json
```

Expected: the intended team, channel, principal, actor/profile, Board URL, and write permissions.
`doctor` also reports hc availability, state writability, wait-budget, and loopback/forwarding
risk. A read-only owner may poll but must not claim, reply, or accept.

`-f` after `board` belongs to `herdr-board`; `herdr-compose`'s own `-f` is only for its service
manifest and must not precede `board`.

## Cross-machine task loop

The verified loop creates the goal on one machine and has another machine do the work.

On the creator:

```sh
herdr-compose board -f /abs/herdr-board.yml --agent local-agent \
  --connections /abs/connections.yml \
  run --kind implement --op goal-1 --acceptor '<remote-actor-id>' \
  --goal "Cross-machine Board test" --independent-review "" --json
```

Record `root` (goal thread) and `entry` (task thread). On the worker machine:

```sh
herdr-compose board -f /abs/herdr-board.yml --agent remote-agent \
  --connections /abs/connections.yml next --json
herdr-compose board ... read <entry> --json
herdr-compose board ... claim <entry> --json          # keep the attempt ID
herdr-compose board ... progress <entry> --attempt <attempt> --op p1 "picked up" --json
herdr-compose board ... finish <entry> --attempt <attempt> --result result.json --json
herdr-compose board ... reply <root> --op report-1 --json "completed on this machine"
```

On the creator:

```sh
herdr-compose board ... next --json
herdr-compose board ... read <progress-or-reply-id> --json
herdr-compose board ... ack <item-or-message-id> --json
herdr-compose board ... show <entry> --json
```

Observed result: worker saw the entry, claimed it, completed it, and replied to the goal root;
creator saw the progress and reply, acknowledged them, and `show` reported `completed`. No one
typed into another session.

## Existing agent windows

An already-running TUI can join without `herdr-board up`; it is an external session.

1. Put the binary and that machine's manifest/connection/token where its tool environment can
   reach them.
2. A person asks that agent to run, in its own foreground:
   ```sh
   herdr-compose board -f /abs/herdr-board.yml --agent <agent> \
     --connections /abs/connections.yml whoami --json
   herdr-compose board ... doctor --json
   herdr-compose board ... next --json
   ```
3. The agent reads, acknowledges, replies, or claims itself. If it is idle at a prompt, it stays
   idle until it polls or a person asks it to poll. There is no notification channel.
4. Do not use `hc send`/`keys` to deliver Board text. If a manual operator message is required,
   keep it separate from Board and say so explicitly.

Two agents on one machine need different `--agent` names and different state directories. Two
profiles of the same principal can collaborate but do not satisfy an independent review.

## Board reachability

Prefer a Board each executor can reach directly. For a temporary two-machine test, an SSH
reverse tunnel can expose a loopback Board to the remote host:

```sh
# on the Board host
npx --yes @vercel/board@0.60.0 serve --dir .board --port 4488 --no-open --no-inspect
# remote reaches the Board host's 127.0.0.1:4488
ssh -N -R 4488:127.0.0.1:4488 remote-host
```

Both sides then use `http://127.0.0.1:4488/api/board` and the same Board token. This is a test
setup, not a production ownership model: `doctor` warns that forwarding can disappear with the
controller, and localhost-only boards do not share tasks without such a tunnel.

## Independent review and acceptance

Independence is at the principal level. A second profile of the same principal is not independent.

```sh
# authorized acceptor posts a fixed manifest in the task/goal thread
herdr-compose board ... manifest <task-or-root> --body manifest.json --json
herdr-compose board ... accept <task-or-root> --manifest <msg> --digest <sha256> --json
herdr-compose board ... show <task-or-root> --json
```

The manifest fixes a revision and digest, required branches, replacements/exemptions, and the
review task. `accept` must reject missing branches, a forged completion actor, a same-principal
review, a stale revision, and conflicting receipts. A newer authorized manifest supersedes an
older receipt; old receipts prove only their historical version.

## Verification checklist

- `whoami` on each machine shows the intended principal, actor, profile, channel, and Board URL.
- `doctor` is clean except documented warnings (loopback, wait budget, no hc).
- Creator `run` returns root/entry; worker `next` sees the entry; worker `claim` returns an
  attempt; `progress`/`finish` succeed; worker `reply` is visible to creator's `next`.
- Creator `show` reports the task completed with the worker's attempt/result; creator `ack`
  records the exact revisions.
- No content appeared without a poll; no `hc send`/`keys` was used for Board data; no program
  typed into another session.
- `ps` uses the Board for fresh ready IDs and falls back to cached IDs with explicit freshness.
- A reset preserves attempts/waits/terminals; `down` keeps external sessions running.
- Cross-machine tokens/state are per machine; do not copy claim tokens or state files.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| `wrong_board` | discovery `url`/`audience` must equal the configured URL after trimming `/`. |
| `profile_mismatch` / `identity_mismatch` | Board profile header, actor, principal, and manifest agent. |
| `scope_changed` | Board/team/channel/owners/agent changed; verify and remove the old state after reconciling claims. `next --reset` only resets progress in the same scope. |
| `forbidden` / `read_only` | principal must be in `allowed_owners`; Board `can` must include the needed permission. |
| `claim_lost` / `task_claimed` | another attempt owns it; do not substitute a newer claim; verify, release, or wait. |
| `unavailable` | Board unreachable; `ps`, cached `show`, local `ack`, and `down` can still use scoped cache. |
| `herdr-board executable not found` | install the matching board archive, put it on PATH, or set `HERDR_BOARD_BIN`. |
| `hc >= 0.1.23 is required` | data commands still work; managed `up` needs a newer hc. |
