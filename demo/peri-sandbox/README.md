# peri-sandbox sample + port-map simulation

Controller-side multi-machine layout for `peri-sandbox` workers via
[KonghaYao/herdr-compose](https://github.com/KonghaYao/herdr-compose).

## Manifest

`herdr-compose.yml` declares two workers:

| Node | Env highlights | Controller URL | Remote |
| --- | --- | --- | --- |
| `box-a` | `PERI_SANDBOX_NODE_ID=box-a`, worker token, sandboxes root | `http://127.0.0.1:18081` | `:8081` |
| `box-b` | `PERI_SANDBOX_NODE_ID=box-b`, worker token, sandboxes root | `http://127.0.0.1:18082` | `:8081` |

`command` must be an absolute path on the remote (or an artifact-relative entry).
Replace `ssh` hosts and token placeholders before a real `up`.

## Live path (needs Herdr Core + SSH + `hc`)

```sh
# 1. Edit ssh / tokens in herdr-compose.yml, then:
herdr-compose up
herdr-compose ps

# 2. Worker health through compose forwards:
curl -fsS http://127.0.0.1:18081/healthz
curl -fsS http://127.0.0.1:18082/healthz

# 3. Inventory for the peri-sandbox controller façade (no SSH fields):
python3 generate-nodes-file.py herdr-compose.yml > nodes.generated.yml

# 4. Controller on :8081, then peri-swarm single exit:
export BOX_A_TOKEN=replace-worker-a-token
export BOX_B_TOKEN=replace-worker-b-token
export PERI_SWARM_BUN_TOKEN='<controller-shared>'
export PERI_SANDBOX_NODES_FILE="$PWD/nodes.generated.yml"
export PERI_SWARM_SANDBOXES_ROOT="$HOME/.peri-swarm/sandboxes-controller"
peri-sandbox serve
# elsewhere:
export PERI_SWARM_SANDBOX_BASE_URL=http://127.0.0.1:8081

herdr-compose down   # stops remotes + forwards; keeps numbers/registrations
```

## No-Herdr simulation

Proves `controller:remote` mapping and NODES_FILE generation without Herdr:

```sh
python3 simulate-port-map.py plan
python3 simulate-port-map.py serve
```

`serve` binds stand-in remotes on `28081`/`28082` (both sample remotes are `:8081`
and cannot share one localhost), proxies `18081→28081` and `18082→28082`, then
checks `/healthz` on the controller ports.

Still requires live Herdr/SSH for: machine register, starting real
`peri-sandbox serve` on remotes, and real `ssh -L` to a remote host's
`127.0.0.1:8081`.
