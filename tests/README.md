# 验证命令

在发布包根目录运行。下例使用 Linux x86_64，其他平台可替换二进制路径。运行 Box 使用对应平台的 `herdr-box`、本机已有的 `hc` 和系统 OpenSSH。Python 与 Go 用于开发验证。

```sh
go test -buildvcs=false -mod=readonly ./...
python3 tests/cli_smoke.py ./bin/linux-amd64/herdr-box
```

`cli_smoke.py` 在临时主目录启动真实 Box 主控，用测试版 `hc` 和 `ssh` 检查命令、端口、编号以及多项目清理。它通过本机 HTTP 请求检查端口的绑定、变更和关闭。固定使用 18081、18082、18083 三个测试端口。

## 真实 OpenSSH 和 Core

如本机有 OpenSSH 客户端、可用的 `sshd` 和 Python 3，可以在本地使用两个临时 SSH 监听端口和独立的 Herdr Core 会话进行联调。脚本准备自己的测试密钥、配置和工作区，并在结束时清理。

```sh
python3 tests/real_ssh_smoke.py ./bin/linux-amd64/herdr-box "$(command -v hc)"
```

单独验证已有普通公钥及 SSH 证书的接入，可以运行下列 Go 测试。

```sh
HERDR_BOX_SSH_INTEGRATION=1 go test -buildvcs=false -mod=readonly -run TestSSHLoopbackIntegration ./internal/box
```

本次发布还在一台隔离的 Linux 虚拟机内验证了首次密码换钥、两套真实远端 Core、端口转发和进程恢复。该环境中的两套执行账户有不同的 Core ID。可核对 `verification/core.json` 和 `verification/core.log` 中的终端地址、PID、响应以及发布二进制摘要。
