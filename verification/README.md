# 发布验收

Linux x86_64 验收使用与本包摘要一致的 `herdr-box`，搭配测试机上的 `hc`。`core.json` 中的 `core_binary` 记录当时的测试路径。测试环境为隔离的 Linux 虚拟机，执行端是两个独立的 SSH 账户，各有自己的 Herdr Core ID 和数据目录。验证使用真实 OpenSSH、Herdr Core 0.1.22 和 Herdr App 0.1.18。macOS 两种架构和 Linux arm64 已完成交叉编译与二进制格式校验。

| 使用场景 | 实际结果 |
| --- | --- |
| 裸机首次接入 | 两个执行端起初都找不到 `hc`。一次 `up` 登记两台节点，并为两端安装了与主控摘要一致的 Core。 |
| 密码换密钥 | 首次用一次性测试密码安装公钥，之后用普通 SSH 别名完成仅公钥登录。重复执行配置后，授权密钥只有一条。 |
| 运行和访问 | 两条不同的远端命令分别返回 `ALPHA`、`BETA`。从主控的 18081、18082 端口实际读取到对应响应。 |
| 重启 Box | 单独终止 Box 主控，再执行 `up`。两个原进程的 PID、终端地址和编号均相同，本地端口恢复可用。 |
| 重启单个服务 | 结束 A 的远端进程后再次 `up`。只有 A 的 PID 及终端地址变化，编号仍为 01。B 继续以原 PID 运行。 |
| 分发和停止 | 从主控把 tar 包传至空缓存，在执行机通过相对入口启动并读取服务响应。`down` 关闭托管进程和映射，工作区文件及发行包仍可读取。 |
| 桌面后打开 | 先 `up`，再启动真正的 Herdr App。桌面和公开 `herdr-app ls` 都显示一个主控 `herdr-box` Space，包含 `01 node-a` 和 `02 node-b`。 |

`core.json` 与 `core.log` 记录服务进程和 SSH 实验。`desktop.json`、`herdr-app-ls.json` 与下图记录实际桌面。首次运行的 Herdr 欢迎弹窗位于中间，顶部可直接看到两个编号 tab。

![Herdr 桌面的两个编号 tab](desktop.png)

发布源码也通过了 `go test -race`（含真实 SSH 密钥及证书用例）、`go vet` 和命令行集成测试。解包后运行 `go mod vendor` 取得锁定的模块，再用 `-mod=vendor` 和下列发行参数构建，Linux x86_64 的产物与包内二进制逐字节一致。构建使用 Go 1.27.4、`CGO_ENABLED=0`、`-trimpath` 与 `-ldflags='-s -w -buildid='`。
