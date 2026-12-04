# herdr-board v6 · 实机 dogfood 记录

2026-12-04 · macOS arm64 · `herdr-board 0.2.4` · Board `0.60.0`（`vb serve`，127.0.0.1:4200）· `hc 0.1.23`

本记录只覆盖已实际执行的路径。所有 Board 请求都由 `herdr-board` 自己的 HTTP 客户端发出；没有使用控制端转发，也没有向任何 TUI 输入文字。dogfood 的 scout、builder、critic 是三个独立子代理，各自使用独立的 agent/profile 和状态目录。

## 纯拉取与零输入探针

1. 用一个会读取 stdin 的探针程序作为受管 TUI 命令，执行 `herdr-board up`。
2. `hc get` 核对：`argv=["/tmp/.../probe.py"]`（单一路径、无参数）、`parent=null`、`notify=false`、`template=null`、`die_with_parent=false`、`created_ms` 为实例身份。
3. 6 秒后读取探针的 stdin 记录：只有程序自己写入的 `NO_INPUT_MARKER`，没有任何 Board 文本、模板开场白、按键或父通知字节。
4. `up` 重复执行返回 `reattached`；`down` 校验实例与标签后终止，`ps` 的 `terminals` 为空。
5. 同一探针在命令 `/bin/sleep`（立即退出）下，`up` 返回 `unsafe_terminal`，不会把已退出终端记录为 running；第二次 `up` 也不会错误 reattach。

## 真实任务闭环（dogfood 子代理）

- scout：`run --kind investigate --op df2-goal-a --acceptor ...+df2-critic` 创建 goal root 317、entry task 318、registration 320。`next` 发现 entry，`read`、`claim`（attempt `ab59692328932f7be`）、`delegate`（plan `df2-split`，分支 b=322、c=324）、`finish` 全部成功。
- builder：`next` 只发现自己的 implement 任务 322，未看到 waiting 的 324；`claim`、`progress`、`finish` 成功。
- critic：322 完成后 324 变为 ready；`next`、`read`、`claim`、`progress`、`finish` 成功，结果包含 `verdict: approve`。
- 三个角色都报告：没有轮询就不会出现内容；没有终端输入；`ps` 的 `terminals` 为空。
- entry 任务在父线程有 60 条无关回复时仍能被 `claim` 发现，证明线程从 root 开始完整分页，而不是只看最新一页。

## 验收与独立复核

- critic 在 goal root 317 发布 manifest 340，固定 branches 322/324 与 review task 324。
- `accept 317 --manifest 340 --digest ...` 返回：
  `independent_review_required: different profiles of the same principal are not independent`。
- accept 前后 `show 317` 的 `acceptances` 都是空，`cursor` 保持 340：拒绝是原子的，没有写入部分验收。
- 另一次单任务验收（task 164，无独立复核要求）成功并写入 receipt；重复 accept 返回 `duplicate:true`。
- 另一个 goal（root 175）的 manifest 181 被 183 取代后：`show` 将 181 标为 stale；accept 183 成功；再 accept 181 被拒绝为历史版本。旧 receipt 只证明其历史固定版本。

## 增量读取、修订与确认

- 120 条消息的频道在首次 `next` 后本地保存 120 条，`history:complete`；修复前只保存最新 100 条。
- 一条消息被编辑后，旧 revision 的 ack 不会覆盖新正文；`next` 返回新的 item/revision。
- 在未再次轮询时用消息 ID ack 只会确认最后一次已观察的 revision，不会确认客户端尚未看到的编辑。
- `next --wait 2s` 在来源完整且无匹配时返回 `timeout`，进程约 2.0 秒结束；`cancel <wait_id>` 返回 `canceled`，wait 记录被清除，没有遗留轮询进程。
- 跨状态目录传入 `--since wN` 被拒绝为 `scope_changed`。

## 发现并已修复的问题

1. 初始历史误用最新一页 `/messages`，把 100/120 条当作完整历史；改为从 `after=0` 分页事件历史，必要时回退线程扫描。
2. 线程分页从最新回复向后翻，导致早期 registration/manifest 不可见；改为从 root 开始。
3. 普通 run 根线程的验收找不到 executor；改为使用注册中的 entry task 计算执行主体。
4. 新 manifest 被旧 receipt 阻塞；改为允许授权 supersedes 链，并将旧 receipt 标为历史。
5. `hc get` 没有 `instance` 字段；改用 `created_ms` 作为不可变实例身份，`hc run` 只解析 address 再 `get`。
6. `hc machine ls --json` 是 `{machines:[...]}` 包装；`hc` 名称限制 32 字符；已修正。
7. `up` 把已退出终端记录为 running；现要求 live，finished 记录会清理并重新启动。
8. 任务根同时产生 message item 与 task item；任务 `for` 不再作为消息路由。
9. 未解析提及让所有观察者永久 `partial`；现在其他 actor 的规范提及视为已解析。
10. `read` 输出内部 `visible/route_reason` 字段；现在只输出 Board 形状消息与 `acked/own`。
11. 完成 attempt 仍显示 lease 剩余时间；已结算 attempt 不再显示。
12. `ack` 可作用在 task item 上但无法清除任务项；现在明确拒绝并提示 claim/finish/block。

## 未覆盖 / 明确限制

- 没有跑三种真实 TUI × 两台机器的 §10 全矩阵；没有把任何 TUI 组合标记为已支持。
- 本地 Board 服务生命周期由用户管理；`up/down` 只管理终端。
- hc 启动响应丢失时，持久化 intent 会阻止重复启动，但需要操作者按实例元数据对账；未自动完成失联启动的重关联。
- 远端 runtime descriptor 分发未实现；descriptor 写在执行 `up` 的机器上。
- 同一 principal 的不同 profile 不满足独立复核；本次 dogfood 因此只能验证拒绝路径，成功验收路径用无独立复核任务的场景单独验证。
- 跨机观察只报告本地能查到的记录；不可达来源显示 unknown/partial，不推断在线状态。

## v0.2.1：独立验证后的修复

v0.2.0 发布后，独立验证代理在真实 Board 契约与 mock/探针上确认了以下问题；v0.2.1 已修复并增加回归测试：

- 线程 fallback 在最后一页恰好满页时永不完成；501 `not_supported` 未触发线程扫描。
- 独立复核曾可被伪造的任务 `result.by` 绕过；现在只采用权威 `task.completed` 事件 actor。
- 多个 `delegate` 计划现在生成一个 consolidated handoff manifest，子任务按 `herdr.plan`/`herdr.digest` 采纳。
- 对已 Completed/Released/Failed 的 attempt 执行 fail/block/progress/delegate 不再把它改成 Frozen。
- 完成事件分页从任务根消息 ID 锚定，不再假设 cursor 可以为 `0`。
- `read`/`reply`/`show`/`manifest`/`accept` 拒绝配置频道之外的线程。
- `finish` 可在本地 Active、Board 已完成且持久化结果一致时恢复；release 的不确定结果返回 `released_or_unknown` 并重试一次。
- 验收扫描所有 actor 的 receipt，处理跨 acceptor 冲突和 supersedes 链；只在本 thread 的 gap/pending 上阻止签收；task 目标必须 completed；`publish_manifest` 正确报告 `current`。
- `inbox` 写入 `returned_at`，随后可按消息 ID 本地 ack。
- `next --reset` 保留 attempts、waits、terminals、handoffs、acceptances、operations、messages、acks。
- `down` 在 Board 不可达时仍登记停止代次、取消 waits、标记 attempts pending 并处理 owned terminals。
- 授权刷新轮转候选；run registration 校验 acceptor；普通父任务的替换清单回退到 `herdr.parent`。
- Compose 测试夹具写入后显式 sync/drop，修复 CI 的 `Text file busy` 波动。

v0.2.1 离线测试：herdr-board 129 项通过（1 项 live hc ignored）、herdr-compose 69 项通过；fmt/clippy 通过。

## v0.2.2：统一入口

- 新增 `herdr-compose board <herdr-board 子命令>` 薄分发入口。它只查找并 exec 同目录/PATH 下的 `herdr-board`，参数与退出码原样透传，不把 Board 代码链接进 Compose。
- `HERDR_BOARD_BIN` 可显式指定可执行文件；两者未同时安装时给出可操作的错误。
- 修复 `ps` 在 Board ready 结果为空但 cursor 非空时误报 `ready_truncated:true`；改为 21 条探针判断。
- 同一入口下继续完成两个 subagent 的 Board 联动：scout 创建/委派，builder 发现/认领/完成/回复，scout 读取并 ack。

## v0.2.3：项目 skill 与双机实测

- 新增 `.claude/skills/herdr-board/SKILL.md`，记录安装、每机配置、身份核对、跨机任务、已有 agent 窗口接入、验收、故障排查与纯拉取约束。
- `herdr-compose board -h` 直接嵌入该 skill 正文；`board`/`-h`/`--help` 不需要本机存在 `herdr-board`，普通子命令仍透传参数与退出码。
- 真实双机链路：本机 macOS 运行 Board；`kk`（macOS arm64）通过 `ssh -R 4488:127.0.0.1:4488` 访问同一 Board。两侧安装 0.2.2 二进制，本机 `run` 创建 goal root 2/entry 3，kk 的 `herdr-compose board` 主动 `next`、`claim`、`progress`、`finish`、`reply`，本机 `next`/`read`/`ack`/`show` 确认 entry completed。该链路使用 loopback + SSH 隧道，是双机数据面实测，不是生产直连拓扑。
- 本机已安装 `herdr-compose 0.2.2`（mise）和 `herdr-board 0.2.2`（`~/.local/bin`）；kk 已安装同版本二进制。0.2.3 发版后需同步升级以使用内嵌 skill help。

## v0.2.4：Compose 链接 Board 库

- 依赖方向改为 Compose → Board 库单向链接；`herdr-compose board` 进程内调用 Board CLI，Board 不依赖 Compose，独立 `herdr-board` 二进制继续发布。
- `herdr-compose board version` 输出 `herdr-compose board 0.2.4`；`herdr-compose board next --help` 使用合并程序名；`board -h` 继续输出内嵌 skill。
- 真实双机回归：本机以 0.2.4 linked 二进制创建 root 2/entry 3；kk 通过 SSH 反向隧道使用 0.2.4 linked `herdr-compose board` 主动 next/claim/progress/finish/reply；本机 show 确认 entry 3 completed，result 来自 kk attempt，reply 11 在 goal root 2。
- CI 检查改为单向依赖：Compose 必须包含 Board；Board 不得包含 Compose。
