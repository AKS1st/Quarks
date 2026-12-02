# Quarks 研发版

## Rust 原生入口

执行引擎在 Quarks 后台进程内加载。执行线程和需求路由默认使用 `gpt-5.6-luna`、低推理强度。可通过 `serve --model <模型 ID>` 选择当前账户和模型提供方目录中的任意可见模型。需要单独指定执行引擎配置和登录目录时，可给 `serve` 传 `--engine-home`。

在普通 Windows PowerShell 中，从仓库根目录运行构建脚本。Cargo 将编译缓存、Quarks 和沙箱辅助程序直接写到 `%LOCALAPPDATA%\Quarks\target`，后续构建会更新同一运行路径。这个目录和仓库目录的 Windows 完整性标签分别由各自的上级目录决定。使用 MXC 时，从脚本生成的应用路径启动。[Windows 构建脚本](../scripts/build-quarks-windows.ps1) · [CI 的 V8 构建依赖配置](../.github/actions/setup-rusty-v8/action.yml)

```powershell
.\scripts\build-quarks-windows.ps1
```

```powershell
$quarks = Join-Path $env:LOCALAPPDATA 'Quarks\target\debug\quarks.exe'
& $quarks --repo E:/projects/expense-app serve --windows-sandbox mxc
& $quarks --repo E:/projects/expense-app submit "给报销清单加 CSV 导出"
& $quarks --repo E:/projects/expense-app status
```

在两个终端分别运行后台与客户端命令，也可以从目标仓库所在目录使用已加入 PATH 的 `quarks`。原生客户端通过项目 SQLite 保存请求，即使后台暂时关闭，也可以收下需求。原生状态在同一项目目录下使用独立的 `native.sqlite`，首次运行使用空任务库。验收和反馈使用 `quarks accept T1 2 <NEW-SHA>` 与 `quarks submit --task T1 --candidate <SHA> "中文文件名仍然乱码"`。使用 `serve --worktree-root <目录>` 可将候选工作区放在单独的目录。可用 `cargo quarks-dev --help` 运行开发入口。

## 研发与研究协作

一个项目有一个 Manager 收件箱，以及研发和研究两个执行位。Manager 可以在任一团队工作期间归属新消息，单次最多创建 32 个任务。任务可以引用同批新建的前置任务。Manager 会话 ID、计划、任务归属、运行会话和候选均保存在 SQLite。团队以持久队列保持连续性，每次执行会话绑定自己的 worktree、基线和前置交付版本。

```powershell
& $quarks --repo E:/projects/alpha-quant serve --windows-sandbox mxc --stable-ref v1.0 --auto-review true --max-turns 48
& $quarks --repo E:/projects/alpha-quant submit "用固定的数据快照研究 BTC 对其他币种的信息传播时差"
& $quarks --repo E:/projects/alpha-quant submit "独立研究 S 型非线性因子"
& $quarks --repo E:/projects/alpha-quant status --json
```

首次启动时，`--stable-ref` 固定到指定 Git 提交，省略时采用当时的 HEAD。研究发现工具缺口可以交付基线结果并提交结构化工具请求。Quarks 将请求、研发任务、等待该工具和基线的续跑任务一起持久化。研发候选通过验收后，续跑固定该候选提交。独立实验依旧使用自己的基线。通过 `quarks promote T2 <SHA>` 可以为之后创建的任务更换项目基线。既有实验的报告和执行记录应保留原来使用的版本。

`--auto-review true` 持久启用独立的只读 Luna 验收。验收针对候选提交检出干净的 worktree，记录结论和证据。明确失败时自动返工，单任务最多两次自动返工。结论不确定时由操作者验收。`--auto-review false` 切换回人工验收。验收、路由和执行均计入 `--max-turns` 的项目累计上限。

可将小型固定数据集放进基线提交。大型共享数据需要提供版本化的只读位置，并在研究输入和报告中登记快照标识。虚拟环境、实验输出和可写数据库放在各自的工作区内。资源配额、外部数据快照目录和移动入口目前由部署环境管理。

在 `codex-rs` 中运行 `cargo test --locked -p quarks` 验证状态与工作区回归。构建后可以运行下列六 turn 的真实 Luna 验收。脚本创建独立项目，记录候选、服务日志和进程树。在 Windows 上，`serve --windows-sandbox unelevated` 可为本次启动选择受限令牌沙箱，载入的托管策略仍然生效。验收脚本也接受同名参数。

```powershell
$quarks = Join-Path $env:LOCALAPPDATA 'Quarks\target\debug\quarks.exe'
python quarks/tests/live_acceptance.py --binary $quarks --windows-sandbox mxc --artifacts target
```

## ChatGPT Remote 实验入口

用独立的 Quarks engine home 登录 ChatGPT，随后从普通 PowerShell 运行以下命令。项目的配对注册使用 Codex App Server 的 Remote Control。Quarks 在自己的进程中运行 App Server，并使用其本地私有控制 socket 请求配对。

```powershell
& $quarks --repo E:/projects/alpha-quant serve --engine-home C:/path/to/quarks-profile --windows-sandbox mxc --mobile
& $quarks --repo E:/projects/alpha-quant pair
```

`pair` 返回 OpenAI 发出的短期手动配对码。配对端与主机需要使用同一 ChatGPT 账户和工作区。打开已连接主机的 `Quarks Inbox` 会话后发送纯文本，Quarks 会按消息 ID 将输入写入项目收件箱，由 Manager 路由。手机端能否接受手动码取决于该客户端提供的配对入口。账户验证、二维码入口和设备授权由 ChatGPT 处理。

Windows 实测已验证 Quarks 向 OpenAI 注册、远程 WebSocket 上线，以及独立 App Server 客户端发送的文字写入项目 SQLite。手机设备认领需要在用户的 ChatGPT App 中完成。

手机的模型菜单由已连接的 App Server 提供。Quarks 源码构建使用与上游 Codex 兼容的模型目录版本；可见模型仍由账号、工作区和服务端决定。Manager 和执行团队采用启动时的 `--model`。

Quarks 主机在手机连接列表中显示为 `Quarks`。源码构建同时使用上游兼容版本登记远程主机。旧版会用机器名登记，升级时会使用原安装身份向 OpenAI 更新登记。

## Python 原型

Quark 为单个 Git 仓库提供项目收件箱。后台服务管理一个执行位，以 Codex App Server 执行需求。使用 Python 3.10+、Git 和已登录且可用 `gpt-6-luna` 的 Codex。Python 部分只用标准库。

从本仓库根目录启动，`--repo` 指向要开发的 Git 仓库，仓库须有初始提交。

```powershell
python -m quarks serve --repo E:/projects/expense-app
```

服务默认调用 PATH 中的 `codex app-server`。要使用本仓库的 Codex 源码构建，可在本仓库的 `codex-rs` 目录运行 `cargo build -p codex-cli --bin codex`，然后将绝对二进制路径和 `app-server` 放在 serve 参数的 `--` 后。语义路由和工作线程均显式选择 Luna，执行 turn 使用 `low`。研发预算默认累计 24 个已预留的模型 turn，通过 `--max-turns` 调整。

在另一个终端输入需求，运行 `status` 查看执行状态和待验收候选。提交命令返回时原话已经写入数据库。可以关闭提交命令所在终端，保留服务继续运行。

```powershell
python -m quarks submit "给报销清单加 CSV 导出"
python -m quarks submit "让设置页记住上次选择的主题"
python -m quarks status
```

候选位于独立 worktree。检查候选后，可以明确反馈给该版本，或用任务 ID、修订号及提交哈希通过验收。

```powershell
python -m quarks submit "中文文件名仍然乱码" --task T1 --candidate <SHA>
python -m quarks accept T1 2 <NEW-SHA>
```

PowerShell 示例中的 `<SHA>` 与 `<NEW-SHA>` 请替换为实际值。服务在下一执行边界处理补充或返工。项目入口也接受自然语言的返工和优先级调整，能唯一定位任务时会自动归属。客户端重投同一请求可复用 `--id`。任务和输入如果有可重试的错误，`status` 会显示原因，`python -m quarks retry <ID>` 可再次排队。用 `status --json` 可检查历史反馈、派工版本、候选、检查结果和用量。

候选提交留在 Quark 工作区，验收在项目库中登记。研发版由用户决定何时将候选集成到自己的分支。创建任务时可识别对已有任务的显式验收依赖。前置任务重新打开后，依赖它的交付会重新排队。执行者使用 workspace-write 沙箱。仓库自己的命令审批、测试或环境依赖可能使任务需要人工处理。可用 `--check` 配置在候选 worktree 中运行的固定验证命令，参数格式为 JSON 数组。

如果 Codex 报告 Windows sandbox provisioning service 不可用，执行工具需要先在所用的 Codex 安装中恢复。任务没有产生修改且未配置验证命令时，Quark 会显示阻塞及模型返回的说明。

服务只监听 IPv4 本机地址。状态目录默认位于目标仓库的 Git 目录下，可通过 `--state` 指定。重启时使用同一目录，服务会读回已派工的线程和 Git 状态。无法确定已发出的请求是否生效时，保留记录供排查，避免重复启动同一执行。

在仓库根目录用 `python -m unittest quarks.test_acceptance -v` 运行本地验收。它使用 App Server 协议夹具和真实 Git worktree，不消耗模型调用。[分级验收方案](../docs/quarks-acceptance.md)
