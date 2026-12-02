# herdr-compose 0.1.0

在主控写一份 `herdr-compose.yml`，运行 `herdr-compose up`。Compose 自动登记机器，按各节点的命令启动原生进程，在 Herdr 里为每个进程分配一个编号 tab，并把远端端口接回主控。

当前实现使用 Rust 构建为单一二进制。Go 版本保留在 `legacy-go/`，仅作对照和迁移参考。

## 支持平台

- Linux x86_64
- Linux arm64
- macOS arm64

macOS x86 不发布预编译二进制。其他平台可以从源码构建，但未做发布验收。

## 安装

### mise

```sh
mise use -g github:KonghaYao/herdr-compose
herdr-compose version
```

`mise.toml` 按平台选择 GitHub Release 资产：

| 平台 | 资产 |
| --- | --- |
| Linux x86_64 | `herdr-compose-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `herdr-compose-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS arm64 | `herdr-compose-<version>-aarch64-apple-darwin.tar.gz` |

仓库需要先发布一个带上述资产的 Release。

### 从源码构建

需要 Rust stable 工具链。

```sh
cargo build --release
./target/release/herdr-compose version
```

## 开始使用

**1. 准备主控。** 主控使用本机已有的 Herdr Core 和 OpenSSH，执行机需要开通 SSH。将 `hc` 加入 `PATH`，或用 `HERDR_COMPOSE_HC` 指定它的绝对路径。

**2. 编辑随包的 `herdr-compose.yml`。** 把 `ssh` 换成自己的登录地址，把 `command` 换成对应执行机上的可执行文件及参数。已有同名 SSH 别名或 Herdr 机器记录时可省略 `ssh`。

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

**3. 在清单目录启动。**

```sh
herdr-compose up
```

首次登录需要密码时，当前终端会提示确认主机并安装公钥。每个 `command` 交给相应执行机的 herdr-core 托管。目标机器的 Herdr 分组里会出现 `herdr-compose` Space，每个 tab 就是该远端进程的终端；主控的 Herdr App 会同步显示。

| Herdr tab（目标机器分组） | 远端服务 | 主控可访问的地址 |
| --- | --- | --- |
| `01 box-a` | box-a 的 `peri-sandbox` | `http://127.0.0.1:18081` |
| `02 box-b` | box-b 的 `peri-sandbox` | `http://127.0.0.1:18082` |

`ports` 的写法是 `"主控端口:远端端口"`，两端使用回环 TCP。对于上例，可在主控访问 `/healthz` 验证两个 sandbox。peri-swarm 连接这些本机端点，继续负责 Agent 调度与环境归属。

```sh
curl -fsS http://127.0.0.1:18081/healthz
curl -fsS http://127.0.0.1:18082/healthz
```

仓库里的 `demo/herdr-compose.yml` 是一个可直接在本机 Herdr 机器 `pclab2` 上运行的示例：用 Python 起一个返回 JSON 的 HTTP 服务，并把本机 `18081` 映射到远端 `19081`。

```sh
cd demo
herdr-compose up
curl -fsS http://127.0.0.1:18081/healthz
herdr-compose down
```

## 指定清单路径

默认读取当前目录的 `herdr-compose.yml`。也可以用 `-f/--file` 指定任意路径：

```sh
herdr-compose -f ~/herdr-compose.yml up
herdr-compose -f ~/herdr-compose.yml ps
herdr-compose -f ~/herdr-compose.yml down
```

`HERDR_COMPOSE_FILE` 可以设置默认清单路径。

## 日常操作

| 操作 | 命令和结果 |
| --- | --- |
| 增加机器 | 在 `nodes` 追加一项，再次 `herdr-compose up`。已有实例保留，新托管进程取得下一个编号。 |
| 恢复 | 重新运行 `herdr-compose up`。进程还在就接回原终端，补回本机端口。进程已退出就按原节点命令重启，沿用原编号和远端工作区。 |
| 查看 | `herdr-compose ps` 或 `herdr-compose ps --json` 显示当前项目的编号、机器、终端地址、状态和端口。`herdr-compose node list` 查看 Herdr 登记的机器。 |
| 停止 | `herdr-compose down` 停止当前项目托管的进程和映射。编号、机器登记和工作区文件保留。 |
| 单独配 SSH | `herdr-compose ssh kk@node-a.example --alias box-a`，完成后直接 `ssh box-a`。可选 `-p 2222` 和 `-k /path/to/private-key`。 |

一份清单通过 `name` 标识一个项目。每个项目在每个节点上可托管一条命令。工作负载在其 Herdr 终端中以前台进程运行。关闭主控桌面窗口后，执行机继续运行服务。

## 其他清单写法

- **只管理机器。** 清单提供 `version`、`nodes` 及可选的 SSH 目的地。`up` 会接入机器。
- **已有服务。** 只为节点声明 `ports` 时，Compose 发布其端口。服务的启停仍由原启动者负责。
- **独立环境。** `nodes.<节点>.env` 的键值传给该节点的进程，例如 `PERI_SWARM_SANDBOXES_ROOT`。自定义 SSH 端口可写成 `ssh: "ssh://kk@node-a.example:2222"`。
- **从主控分发程序。** 新裸机可由 `up` 安装 `hc` 并分发应用包。把原生程序放到 tar 或 tar.gz 中，保留可执行权限。示例使用 Linux x86_64，包位于主控的 `./dist/`，摘要替换为其完整 SHA-256。包支持普通文件和目录，执行入口必须是包内可执行文件。

```yaml
version: 1
name: peri-sandbox
artifacts:
  linux-amd64:
    file: ./dist/peri-sandbox-linux-amd64.tar.gz
    sha256: "<填写发行包的 SHA-256>"
nodes:
  box-a:
    ssh: kk@node-a.example
    command: ["bin/peri-sandbox"]
    ports: ["18081:8081"]
```

## 构建与验证

```sh
cargo fmt --check
cargo test
cargo build --release
```

`HERDR_COMPOSE_STATE_DIR` 可指定主控本地状态目录。发布验收记录在 `verification/`，历史 Go 实现位于 `legacy-go/`。各平台发布资产的摘要由 GitHub Actions 在 Release 中一并上传。
