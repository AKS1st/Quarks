# Quark 研发版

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
