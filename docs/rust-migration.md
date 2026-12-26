# Rust 迁移记录

> 迁移在 4.0.0 完成，`main` 从那时起就是 Rust 版。这里留着当时的计划、每个阶段做了什么、怎么验证的，写到 2026 年 12 月 26 日为止。文中的“现在”“暂不”“留待”都是当时的情况，命令和文件名也是当时的；链接都指向当时的提交。
>
> 装和升级看 [README](../README.md) 和[部署、升级和备份](../DEPLOYMENT.md)，改代码看 [CONTRIBUTING](../CONTRIBUTING.md)。

目标是在 `rust` 分支逐步替换 Bot 主程序，保留现有命令、提示词、对话历史和 NAS 部署方式。对照版本为 [`63a397f`](https://github.com/Longying-2403/Deepseek-X-Discord/commit/63a397fe17fabae21ba3b8d2d38c8b5725d224fb)，包含 `v3.0.6` 和 `main` 的 `3.1.0`，之后又合入了 `v3.0.7`。两边的版本号可能相同，复现时按提交号选代码。

## 迁移方式

Python 继续运行。Rust 先在仓库的 `rust/` 目录建立一个独立 Cargo 工程，按模块迁移。复用 [现有测试替身](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/helpers.py) 的输入和预期结果，固定时间、随机选择、模型和工具返回值。只用虚构用户和消息生成样例，不录制真实聊天。每一步都能单独测试和撤回。

[对话引擎](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/engine.py) 已经把发送消息、模型请求、搜索和读链接等操作拆成接口。先用替身跑通一轮对话，再接外部服务。对比两版时检查模型收到的内容、发送的消息与引用、记账和持久化结果。回放过程不联网，也不向生产库写入。

## 实施顺序

每一项都要通过对应的验收再接入下一层。阶段内按表中列出的顺序做小提交。

| 阶段 | 工作范围 | 验收条件 |
| --- | --- | --- |
| P1 | **本地已完成**。建立 Cargo 工程和离线对照测试，移植 [消息分段](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/textutil.py) 的 `split_for_discord` | 中文、表情、换行和跨段代码块逐段一致。Python 入口与 Docker 默认启动方式保持原样 |
| P2 | **本地已完成**。移植数据模型、文本清理、动作解析、滑动限速和费用计算。将 `memory.parse_memory_op` 的解析逻辑与数据库分开 | 区分解析失败和主动沉默。文字、图片和贴图合计最多 5 条，表情反应不占名额。限速窗口、峰谷计价和工具费用一致 |
| P3 | **本地已完成**。读取配置和环境变量，移植设置优先级、提示词、历史渲染及模型请求构造 | 群聊和私信各对照连续两轮的完整请求。时间等动态信息留在本轮。正常追加时旧历史原样保留，删改和隐私撤回按原规则处理 |
| P4 | **本地已完成**。实现三个 SQLite 库的只读查询、事务写入、旧库升级和中断恢复 | 已用临时库跑通 Python 建库 → Rust 读写 → Python 重开。覆盖服务器组、共享卡、连通频道、提醒和费用恢复。已在 Linux 验证数据库和 WAL 文件权限 |
| P5 | **本地已完成**。接通单频道和私信对话、编辑与删除、提醒、预算、主动接话和冒泡 | 禁用区域不处理。私信按需引用，换服隔离历史，个人提示词只叠加在私信人设上。普通主动接话没有新消息时不调用模型。取消或超时只结算一次 |
| P6 | **本地已完成**。接入人设卡、长期和私信记忆、摘要与复查、服务器组和频道连通 | 已离线验证私信撤回、共享来源、编辑删除、退组、在途权限变化和中断恢复。Discord 权限变化用网关事件回放验证 |
| P7 | **本地已完成**。接入 DeepSeek 客户端、搜索、X 帖子、网页、图片、表情包和受限文件解析 | 已离线验证逐跳公网校验、工具降级、预算、主动读链接和二次请求的隐私范围。已在 NAS 上验证 Linux 降权和 DeepSeek 短请求 |
| P8 | **独立测试 Bot 已联调**。接入 Discord 网关、REST 投递和命令 | 在 NAS 测试频道验证点名、编辑、删除和 `/dsadmin 状态`。回读四组全局命令及控制服的 `/dsowner`。成员资格、权限变化、批删、提醒和公告用离线事件回放验证 |
| P9 | **已完成桌面协议、语音连接和 B 站点歌**。Rust 管理授权、搜索次数和主网关，点歌的辅助进程沿用 Python 的点歌代码 | 已验证签名、拒绝重放、停止与切歌、重连和无人离场。NAS 已实测静音加入及退出，另在正式镜像里从 B 站下载、解码、放完删除。在真实语音频道里听歌、真实电脑的开关程序留待单独验收 |
| P10 | **独立 NAS 演练通过**。显式选择 [Rust 服务入口](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/RUST_DEPLOYMENT.md) | 保留 `.env`、只读 `config.toml`、`./data` 及可选桌面端口。关停时结束投递、退出语音、关闭数据库。生产切换需单独执行 |

## 第一批可复查的结果

在仓库根目录、已安装开发依赖的 Python 环境中运行以下命令。基准提交有 17 项相关测试，覆盖 P1 和 P2。

```sh
python -m unittest discover -s tests -p test_units.py -k test_units.TextUtil. -k test_units.Actions. -k test_units.Quota. -k test_units.PricingTest.
```

| 输入或场景 | Python 预期结果 |
| --- | --- |
| 1,999 个「甲」加一个 🐟 | 一条，共 2,000 个字符。不能按 UTF-8 字节数截断 |
| 2,000 个「甲」加一个 🐟 | 两条，第二条只含 🐟 |
| 1,900 个「甲」加 400 个「乙」 | 两条，长度分别为 2,000 和 300，拼接后和原文相同 |
| 跨段代码块 | 每段补齐代码围栏，下一段恢复原语言标记，每段不超过 2,000 字 |
| `parse_response` 收到 `{}` 或 `{"actions": []}` | 前者解析失败，后者表示沉默且保留原文 |
| 一个回复动作含六条短消息 | 只保留前五条，写入历史的回复同步裁剪。无需裁剪时保留原始 JSON 文本 |

## 已移植的模块与复测方法

[Rust 工程](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/Cargo.toml) 包含库和 `dsbot` 主程序。Python 仍可通过 `python -m dsbot` 启动。对话引擎通过请求和发送队列与外部服务分开，可以全程离线测试。

| 模块 | 已验证的行为 |
| --- | --- |
| [消息与附件](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/models.rs) | 点名、私信和频道的属性，附件延迟下载、文件解析结果、内嵌图片过滤和计费字段默认值 |
| [文本处理](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/textutil.rs) | 按字符和代码块分段，清理、截断、打字延迟、自定义表情及[人设卡原文保护](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/textutil/quotes.rs) |
| [动作解析](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/actions.rs) | 17 类动作。区分主动沉默和解析失败。最多读取前 8 个动作，文字分段、贴图、表情包和选中的图片合计最多 5 条。达到上限后仍保留表情反应和记忆操作 |
| [对话历史](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/actions/history.rs) | 未裁剪时沿用模型原文。裁剪后按保留的动作重建 JSON，核对字段顺序、空格、时间和引用目标 |
| [记忆操作](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/memory.rs) | 添加、编辑、删除与单独更新敏感标记。保留未指定、明确敏感和明确不敏感三种状态，不访问数据库 |
| [限速](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/quota.rs)与[计价](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/pricing.rs) | 按键独立的滑动窗口、过期清理、UTC 工作日峰谷时间、缓存命中与未命中、搜索与网页读取按次计费 |
| [配置](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/config.rs)与[运行时设置](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/settings.rs) | 读取 TOML 和进程环境变量。按频道、帖子所属频道、类别、服务器、全局、默认值依次查找设置。保存失败时保留原值 |
| [提示词](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/prompts.rs) | 系统提示词、记忆整理和辅助模板。私信沿用服务器人设并叠加个人偏好，群聊忽略私信偏好 |
| [消息渲染](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/render.rs) | 时间和时区、多模态消息、文件、工具结果与整理输入。编辑、删除、撤回记忆时保留无关记录和文件正文 |
| [模型请求与响应](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/llm.rs) | 保留历史前缀与原文，构造思考模式、输出上限、JSON 模式和服务器缓存标识。解析响应和用量，结果异常时优先采用返回的用量，无法读取时再估算 |

在仓库根目录运行以下检查。Rust 版本和 rustfmt、Clippy 由 [rust-toolchain.toml](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust-toolchain.toml) 固定，用 rustup 时会自动安装。升级时和 [Dockerfile](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/Dockerfile) 一起改。首次运行需要下载 [Cargo.lock](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/Cargo.lock) 中的依赖，缓存齐全后可离线运行。

```sh
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path rust/Cargo.toml
```

单独运行 Cargo 可验证固定样例和单元测试。要把两种实现逐项对比，请用 Python 3.11 或以上版本运行 `python -S tests/compare_rust.py`。[对照脚本](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/compare_rust.py) 用标准库在临时目录导出十六类输入和预期结果，创建独立的 SQLite 测试库，调用 Cargo 测试后再让 Python 重开三库。过程使用虚构数据，无需 Discord 或 DeepSeek 凭证。

下面的 PowerShell 命令会在当前会话中启用仓库旁的独立工具链。已在系统中安装 Rust 时可直接使用已配置的 Cargo。

```powershell
if (Test-Path -LiteralPath '..\.dsbot-rust\cargo\bin\cargo.exe') {
    $env:CARGO_HOME = (Resolve-Path '..\.dsbot-rust\cargo').Path
    $env:RUSTUP_HOME = (Resolve-Path '..\.dsbot-rust\rustup').Path
    $env:Path = "$env:CARGO_HOME\bin;$env:Path"
}
python -S tests/compare_rust.py
```

[持续集成](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/.github/workflows/tests.yml) 在推送到 `rust` 时分开跑四部分，互不影响。格式和静态检查，用 Python 3.12 生成参考输出的 Rust 测试，正式镜像的自检、放一段声音看对面听不听得到、建库、升级和备份还原，以及 Python 3.11、3.12、3.13 回归测试。P2 完成时的对照包括 122 组分段、31 组模型、42 组文本、49 组人设卡、304 组动作与历史、383 组限速和计价样例。动作样例包含当前系统提示词的 35 条输出示例。

P3 增加 1,030 组对照，包含 396 组配置和设置、169 组提示词、127 组消息和工具结果、272 组历史和隐私处理、66 组模型请求与响应。最后一组中的[两轮对话测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/llm.rs)从读取配置开始，经过设置覆盖、提示词拼接和消息渲染，逐项核对群聊和私信的请求体。

迁移期以 [Python 提示词](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/prompts.py) 为准。修改后运行 `python -S tests/test_rust_prompts.py --sync-templates` 更新 [Rust 常量](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/prompts/templates.rs)，再运行对照脚本。Python 单元测试会检查常量是否同步。

### P4 存储与恢复

[三个库](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store.rs) 使用 rusqlite 和随依赖编译的 SQLite。构建 Rust 工程需要本机 C 编译器。建表语句保存在 [聊天库](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/schema/chat.sql)、[卡库](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/schema/cards.sql) 和 [记忆库](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/schema/memory.sql)，Python 测试逐一核对它们与原版定义是否一致。

| 范围 | 行为与检查 |
| --- | --- |
| [连接和升级](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/schema.rs) | `open_read_only` 只查询已有文件。写入入口开启 WAL，在一个事务中完成补列、回填已整理位置、撤回索引清理、安装触发器和中断状态恢复 |
| [聊天历史](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/chat.rs)和[连通频道](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/sync.rs) | 追加、压缩、消息来源、作者、审核与撤回标记。断开后按来源取回记录，遇到旧版改过的独立记录时保留原记录 |
| [设置与私信](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/preferences.rs)和[频道活动](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/activity.rs) | 可向 `Settings::with_store` 传入 `&store`。个人提示词按用户和服务器隔离，保留人设撤销、主动私信、冒泡话题和公告记录 |
| [人设卡](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/cards.rs)、[记忆](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/memories.rs)与[服务器组](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/groups.rs) | 版本与删除时间、共享卡切换、长期记忆来源、私信敏感标记和共享授权。跨库操作暂用 FULL 同步，每步可重试，已解绑的服务器不会被重复复制覆盖 |
| [费用](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/usage.rs)与[提醒](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/reminders.rs) | 重启时保留 `uncertain` 模型费用估算。已有流水尚未处理完的 `pending` 记录保留金额并改为 `error`。发送中的提醒改为 `uncertain`，记录首次恢复时间，不自动重发 |

三库写入连接就绪后，在加载历史前调用 [`Store::recover_storage`](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/recovery.rs)。先按卡库原模式补完连组、退组并撤回失效的历史内容，再切换人设卡共享模式，最后复查连通频道。恢复失败时返回错误，调用方应中止加载历史。退组标记保留至清理成功，防止中途退出后漏查。遗留组数据和旧版写入过的连通频道随结果返回，供上层提示。

[Python 样例](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_store.py) 和 [Rust 往返测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/store_bridge.rs) 对当前结构的三库逐表比对，共 38 张业务表和 2 张 SQLite 编号表。另用旧版缺列的测试库核对升级，并由 Python 读取 Rust 新建的三个库。[故障注入](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/store.rs)覆盖启动事务回滚、重复恢复、退出期间隐私清理失败和费用跨日结算。Unix 的 0600 权限断言由 Linux 测试环境执行，Windows 本地未覆盖。

### P5 单频道与私信对话

[对话引擎](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine.rs)由上层传入时间、模型结果和发送结果。同一个实例管理所有频道，等待模型或模拟打字时仍能接收新事件。[完整示例](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_reference.rs)使用内存数据库和虚构消息。

1. 用 [`handle_message`、`handle_edit` 和 `handle_delete`](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/channel.rs) 投递消息。私信合并连发，通常等 3 秒，对方仍在输入时最多等到首条后的 15 秒。首次私信可建立绑定，换服用 `move_dm`，迟到的旧服消息不能改回绑定。
2. 调用 [`start`](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/round.rs)。返回 `Idle` 时无需操作，`WaitUntil` 时等到指定时间再检查。`Request` 持有[费用预留](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/budget.rs)，通过 `payload()` 取得请求体。未发出的请求可以直接丢弃。请求发出后，成功、超时、取消或拒绝都要走一次 `finish`。重试单独预留。请求期间换服或叫它的消息全被删除时，旧结果只结算费用。有人改消息、删别的消息时照常回答，见下文 R19。
3. 收到 `Send` 后按 [`delay`、`next_send`、`acknowledge`](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/delivery.rs) 依次等待、取出并确认每一项。发送前重新检查频道权限、归属和引用对象。平常私信直接发送，明确引用、回应较早消息或等待期间对方又发了消息时才引用。
4. [提醒](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/reminders.rs)需发起人确认，投递结果不明时不自动重发。[主动接话](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/proactive.rs)和冒泡由定时调用 `start` 驱动。普通接话需要新的人类发言。明确启用的冒泡和主动私信可以在安静时段结束后主动问候。

[对话样例](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_engine.py)覆盖 38 组对话、44 次模型请求，逐项核对请求体、发言、引用、反应、贴图、历史与账单。[提醒样例](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_reminders.py)另有 34 组对照。[引擎测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine.rs)覆盖发送前撤回、换服、超时、数据库写入失败，以及等待期间新来的点名。

### P6 记忆、整理与连通

使用 `Engine::new(&store, &cfg, owner)?.with_memory(&cards, &memory, at)?` 接入卡库和记忆库。引擎先完成三库恢复，再按当前授权检查历史中附加的私信记忆。独立的 `Engine::new` 仍可用于不接卡库和记忆库的测试。

| 范围 | 使用与约束 |
| --- | --- |
| [记忆](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/memory.rs) | 系统提示词列出当前范围的长期记忆，私信叠加本人的偏好和记忆。检查修改的编号、版本和来源。按名字查卡与翻记录可以发起第二次模型请求。点名回复照抄人设卡时只重说一次，仍照抄则不发送该段原文 |
| [私信撤回和服务器组](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/privacy.rs) | 上层通过 `edit_dm_memory`、`delete_dm_memory`、`clear_dm_memory` 和 `share_dm_memory` 管理授权。来源标记和聊天记录一起提交。用 `link_guilds` 和 `unlink_guild` 调整成员，退组清理完成前保留恢复标记 |
| [跨频道查询](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/sharing.rs) | 先用 `set_place` 提供已核实的位置及公开状态。私密频道需要单独授权，私信不能作为翻记录的来源。翻连通频道记录时只取该来源的发言，不取其他频道的发言或共用摘要 |
| [频道连通](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/sync.rs) | `link_channels` 和 `unlink_channel` 遇到未完成的会话返回 `Busy`，由上层等该轮结束后重试。连续编号和历史按会话共享，回复引用和投递留在本频道。频道转私密后对原共享消息的编辑按撤回处理，断开时也不补写私密正文 |
| [摘要与记忆复查](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/compact.rs) | 发送完毕或空闲时调用 `maintain(channel, info, Mode::Due, at)`，将每次请求的结果交回 `finish_maintenance`，直到没有后续任务。也可指定 `Review`、`Compact` 或 `Force`。普通复查可以与点名并行，压缩独占该会话。已提交的进度可恢复，已压缩但尚未复查的发言只在内存排队，进程退出后不会继续处理这批发言 |

[记忆对照](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_engine_memory.py)使用 14 组场景、30 次模型请求，核对用量之外的请求内容、发送动作、历史、来源和三库变更。[整理对照](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_compact.py)覆盖 46 组压缩计划、名字匹配和整理动作。另有[隐私集成](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_privacy.rs)、[连通](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_sync.rs)和[后台整理](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_compact.rs)测试，覆盖来源标记写入失败、记忆更新后中断、退组清理重试、跨服引用与权限失效。现有 Python 的 `test_chatsync*.py` 继续运行，Rust 选取相应场景验证。

### P7 模型、工具和附件

用 [HttpClient](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/net.rs) 和 [Parser](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/files.rs) 创建 [Services](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/tools.rs)，再用 `Engine::with_tools(&services)` 启用。未接入时仍可以回放纯对话。构造解析器时传入可信的 Python 解释器、包含 `dsbot` 的项目根目录和 `file_timeout_seconds`。不要让消息或模型指定这些路径。

1. `start` 和 `finish` 可能返回 `Step::Tools`。用 `task.run(&services, clock).await` 执行，结果交回 `finish_tools`。普通请求交给 [DeepSeekClient](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/llm/client.rs) 的 `complete`，对话超时倍率为 1，整理任务使用自己的 `timeout_scale()`。单线程回放也可用 `services.drive` 一直推进到等待、待发送或空闲。
2. [下载](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/net/policy.rs)逐跳校验协议、主机和地址，直接用筛选后的 DNS 结果建连。外部下载不带 API 密钥，不走系统代理。固定接口禁用自动跳转。模型请求可能已计费时不盲目重发。[工具账本](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/tools/meter.rs)共享服务器、全局及私信预算，先占当日次数，取消也保留已知收费。
3. [搜索和网页](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/web.rs)优先用 DeepSeek，配置了 Tavily 才有备用服务和联网找图。X 帖子通过 FxTwitter 读取正文、引用和照片，不展开评论或播放视频。冒泡可从本频道的聊天提取兴趣，再按话题搜索。没有合适结果时保留普通问候。
4. [读取计划](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/tools/media.rs)只解析当前频道的可见消息。点名时考虑被回复的消息和同一用户前两分钟发的内容。主动读链接每轮最多一个，不下载附带的文件或图片。转交工具结果前再次检查授权，丢弃过期请求。模型拒绝带图请求时可去图重试一次，不能发送模型没看过的候选图。
5. [解析子进程](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/files/worker.py)复用原有 Python 文件和图片解析器。超时会终止进程，启动失败时不在 Rust 主进程中解码。Linux 限制地址空间、CPU 时间和 core dump，若以 root 启动则清空附加组并切换到 UID/GID 65534。Windows 仅验证了启动、环境清理、超时、真实解析和异常处理。

[Python 参考](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_web.py)和 [Rust 对照](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/web.rs)覆盖 113 组链接、X、网页、搜索、图片与计费场景。另有[对话工具](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_tools.rs)、[附件发送](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_media.rs)及[解析进程](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/files_worker.rs)集成测试。运行真实解析用例前，将 `DSBOT_TEST_PYTHON` 设为装有 Pillow、pypdf 加密扩展和 charset-normalizer 的解释器绝对路径。未设置时跳过依赖真实解释器的分支。外部 API 使用模拟数据，网络层另用本机回环服务验证断流、超时与跳转行为。

### P8 独立 Discord 测试 Bot

[测试入口](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/main.rs)默认执行 `--check`。先配置好上面提到的 `DSBOT_TEST_PYTHON`，在仓库根目录运行 `cargo run --locked --manifest-path rust/Cargo.toml --bin dsbot -- --check`。该模式只用内存三库，不读取 Bot 凭据。也可使用[独立测试镜像](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/Dockerfile)。

```sh
docker build --target test -f rust/Dockerfile -t dsbot-rust-test .
docker run --rm --network none --read-only dsbot-rust-test --check
```

联网前先停用同一测试账号的旧进程。通过容器的环境变量传入独立测试应用的 `DISCORD_TOKEN`、`DEEPSEEK_API_KEY`、`OWNER_ID` 和可选的 `CONTROL_GUILD_ID`、`TAVILY_API_KEY`。另填 `DSBOT_TEST_APP_ID`、`DSBOT_TEST_GUILD_ID` 和 `DSBOT_TEST_CHANNEL_ID`。程序会核对 Bot 身份及频道所属服务器。只允许一个服务器内的一个文字频道。语音和主人私信默认关闭，按下文分别启用。该入口暂不支持 `DISCORD_PROXY`，配置了代理时会停止连接。

| 参数 | 行为 |
| --- | --- |
| `--sync` | **覆盖测试应用的全局命令清单**，再回读 `/dsadmin`、`/ds-rp`、`/ds-dm`、`/ds-music`。若目标服务器在控制服清单内，还会覆盖并回读该服的 `/dsowner`。全局命令可能显示在测试 Bot 加入的其他服务器，但不会在那里响应 |
| `--smoke` | 发起一次不含聊天记录的 DeepSeek 短请求。在指定频道发送一条临时测试消息，核对网关返回的同一消息 ID，再编辑和删除它 |
| `--run` | 持续处理指定频道的事件。不会自动同步命令。用专用卷挂载 `/app/test-data` 存放测试三库和表情包，不能挂载生产数据目录 |

以上命令只传输镜像需要的源码和默认配置。以下示例中的 `TEST_ENV` 指向项目目录外的独立测试环境文件。前两条联网命令各执行一次即可。

```sh
docker run --rm --env-file "$TEST_ENV" dsbot-rust-test --sync
docker run --rm --env-file "$TEST_ENV" dsbot-rust-test --smoke
docker run --name dsbot-rust-test --env-file "$TEST_ENV" --read-only --cap-drop ALL \
  --security-opt no-new-privileges -v dsbot-rust-test-data:/app/test-data dsbot-rust-test --run
```

**验收记录**　NAS 的独立 Bot 通过网关登录和消息收发测试。测试者确认点名回复和 `/dsadmin 状态` 均正常。测试容器退出后保留专用卷，原 Python 测试目录和数据库没有迁移。若要恢复旧测试 Bot，先确认 Rust 容器已停，再按原配置启动旧容器并用旧版清单同步命令。

[网关](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/discord/gateway.rs)处理心跳、序号去重、断线续接和补发。只保存 Bot 自身的成员资料。已启用的语音控制器在内存中记录测试频道里的听众 ID。[运行时测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime.rs)使用模拟 Discord 及模型服务，验证断线时的编辑和删除、私信归属、受限提及、旧交互重放、提醒和公告收件范围。[命令对照](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_commands.py)逐项核对 Python 生成的注册清单。私信、跨服连通、公告群发和提醒没有在真实服务器执行。`/dsadmin 状态` 与 Python 版一样完整。`/dsadmin` 始终要求本人有「管理服务器」权限，这一点比 Python 版严格。

#### R1–R3 外发前的授权检查

- **撤回与重试**　撤回这一轮用到的记忆或关闭相关功能会让旧请求失效，失效后重新回答，规则见 R19。模型调用、重试、整理和[工具请求](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_tools.rs)在外发前检查授权。已交给上游的请求无法撤回，收到的用量仍需结算，失效的结果不再用于后续回复。
- **私信归属**　[成员资格](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/membership.rs)缓存只用于后台调度预筛。绑定、依赖归属的个人命令、模型与工具派发及写回前会重新查询 Discord。明确退服后停用原归属，找到另一个允许私信的共同服务器时沿用原有换服流程。查询失败时保留原绑定和持久化历史。
- **逐段投递**　[私信投递](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/dm_delivery.rs)每段都先核对成员资格，查询返回后由事件循环检查会话、归属和设置。REST 限流排队结束后再次检查本轮授权。已提交的消息继续等待回执，撤回只阻止尚未提交的部分。

### P9 桌面操作与语音

**桌面端**　[Rust 服务端](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/desktop.rs)与原有 [Python 小程序](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/desktop_agent/agent.py) 通过 `/desktop` 互通。只有 `--run` 模式、`DSBOT_TEST_OWNER_DM=1`、`[bot].desktop_port` 大于零并提供至少 16 个字符的 `DESKTOP_TOKEN` 时才监听端口。只启用主人私信也可以不配置令牌。服务器还要允许私信及桌面操作。桌面端只连接可信的本地网络，端口映射指定可信网卡，避免公开到互联网。不要把令牌放入镜像。

[授权检查](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/tools/controls.rs)只接受主人在当前私信轮直接写出的明确操作。开关应用要命中小程序白名单，打开网页要逐字命中原文中的完整 HTTP 或 HTTPS 链接。转发、预览、旧记录和模型自行补充的目标没有授权效力。等待执行期间如果原消息被删改或设置被关闭，将不再下发。客户端更换、超时或失联后不会重发已提交的动作。[协议测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/desktop.rs)接入了本地 Python 客户端，执行动作使用回显替身。[引擎测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/desktop_engine.rs)覆盖权限、撤回和网址边界。本次 NAS 联调没有开放桌面端口或启用真实私信。

**静音语音测试**　保持 `[bot].music = true`，在独立环境文件中增加 `DSBOT_TEST_VOICE_ID`，指定同一测试服的普通语音频道。先停用同一账号的旧实例，再单独运行以下命令。

```sh
docker run --rm --env-file "$TEST_ENV" --read-only --cap-drop ALL \
  --security-opt no-new-privileges dsbot-rust-test --voice-check
```

[控制器](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/voice.rs)使用文字 Bot 的同一个 Gateway 收发语音状态。只有 Bot 自己的握手数据进入[辅助进程](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/voice/worker.py)，辅助进程不继承 Bot 或模型密钥。NAS 测试已确认加入、保持 5 秒、收到退出回执。此模式不发起模型请求、不处理聊天，也不播放或录制音频。

**点歌**　找歌、下载、排队和放歌直接用 [dsbot/music.py](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/music.py)，和 Python 版是同一份代码，在辅助进程里以 nobody 身份运行。Rust 负责其余部分。

- **权限**　Rust 告诉辅助进程谁在哪个语音频道，以及 Bot 能不能进、能不能说话。没有权限、满员或是舞台频道时说明原因，不去白等。
- **找歌**　按歌名找歌要用联网搜索，由 [Rust 代办](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/tools/songs.rs)，和搜索共用每日次数，按次记账。超了预算就只用免费的搜索。
- **结果**　`/ds-music` 的结果大家都看得到。换到下一首、下载失败或没人听了，会在点歌的频道说一声。外来的歌名在发出前转义。
- **下载**　音频放在 `data/music-cache`。辅助进程先进入这个目录再降权，之后只用相对路径，数据目录本身仍然只有 root 能进。
- **故障**　辅助进程意外退出时，正在等的人马上得到回话，过几秒自动重启。文字聊天不受影响。

[控制测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/voice/tests.rs)、[回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/music.rs)和[辅助进程测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_voice.py)使用替身，不连接 Discord 和 B 站。播放、切歌、删歌和离场的规则由 Python 版的 [test_music.py](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_music.py) 覆盖。

#### R4–R6 区域与操作权限

- **频道移动**　[位置回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/channel_move.rs)覆盖普通频道、子区和连通频道。频道或父频道移入禁用分类时，立即清除待处理输入并作废在途回复，移回后不重放。若新位置仍允许回应，待处理点名沿用新位置的设置，单独启用的频道仍优先于分类。
- **桌面操作**　这一点比 Python 版严格。仅接受主人在一条私信里明确指定的一项操作。程序名、程序键或别名须完整且唯一，网址须与本人原文相符。讨论、否定、多目标和动作不符的表达不执行。用两个别名重复请求同一个操作也只下发一次。[授权测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/desktop_engine.rs)使用模拟客户端。
- **点歌**　文字频道受服务器、分类、父频道和本频道设置约束。禁用后不接受点歌或队列查询，不列出队列，也不在那里说换歌。正在放的歌可由同一语音频道内的听众用 `/ds-music 停止` 结束。[回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/music.rs)使用模拟语音端，不播放音频。

#### R7–R9 私信提醒、跨服隔离和断线续发

- **私信提醒**　已确认的个人提醒跟随原用户和原私信频道。换服后按当前归属复核私信开关和成员身份，不能确认时保留到下一次调度，超过原有时限后按错过处理。旧服的确认、取消、送达和逾期提示不进入新服的模型请求。用户仍能在私信中查看和取消自己的提醒。[换服测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/reminder_home.rs)覆盖换服与成员检查、限流等待、提交回执交错的情况。
- **跨服隔离**　别的频道的消息改了字，不影响正在进行的回复。删掉以后，提到它的那一段不再发，模型还没答完就重新问。来源频道变成私密、关掉共享或清空记录时，读过它的整份回复作废，检查持续到发送前。连通频道、跨频道近况和翻记录都照这一条。修改个人提示词或主动私信偏好只影响本人的私信。涉及共享记忆撤回等跨会话权限变更时仍保留全局保护。见[来源测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_privacy.rs)和[个人命令测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_commands.rs)。
- **断线续发**　同一网关会话暂时断线时，在内存中保留尚未投递的回复。收到 `RESUMED` 后复核频道、撤回和设置，分段回复从尚未提交的部分继续。断线期间返回的私信模型结果要等成员资格复核通过才能写入历史和发送。已提交但回执不明的消息不自动重发。
- **过期清理**　断线满 120 秒或达到更短的 `pending_max_age_seconds` 时清理待发内容。过期的多轮查询不再触发原点名，网关补发的新点名仍可处理。新会话的 `READY`、进程关停或重启不会恢复旧投递。[断线回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/reconnect.rs)使用本地模型和 Discord 替身。

#### R10–R12 冷启动、费用核对和个人命令

- **冷启动**　已开启冒泡的频道和已开启主动联系的私信在首次调度前保留排程资格。成员查询尚未结束时，清理任务也不会移除这项排程。后台查询暂时失败时，两次探测至少间隔 60 秒。关闭主动联系或确认退服后停止主动发送。[启动回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/cold_start.rs)交换了服务器快照与首次定时任务的顺序。
- **费用核对**　聊天与后台整理共用[请求计费逻辑](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/budget.rs)。授权通过后，交给 HTTP 客户端前先写入估算。明确未发出或被拒绝时撤销本次估算，退避期间只保留内存预留。收到实际用量后立即校正原记录。关停时仍未取得回执的估算保留在预算内，不影响缓存命中率。见[关停回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/shutdown_usage.rs)和[工具测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_tools.rs)。
- **个人命令**　个人提示词只核验绑定服。指定服务器 ID 时直接核验该服。自动补全先按名称筛选并优先核验当前归属，最多查询 50 个候选，同时最多核验 4 个。总等待上限 1350 毫秒，保留已确认的选项。同名服务器未能完整核验时保留原归属和历史，用户可以从列表中明确选择。[命令回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/command_membership.rs)覆盖慢响应、绑定服排在第 51 位、同名服务器、退服和临时故障。

#### R13–R15 配置自检、表情包上传和启动故障

- **配置自检**　[配置加载](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/config/validate.rs)拒绝非法时间、非有限数值、超出上限的资源配置和倒置的打字等待区间。错误指出字段，不回显原值。`--check` 在替换测试路径前[检查路径布局](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/deployment.rs)，覆盖三库、SQLite 日志和两个表情包目录。它不打开磁盘库，实际挂载和完整性仍需在迁移时验证。
- **表情包上传**　[后台队列](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/discord/runtime/uploads.rs)先向管理员确认交互，同服的上传与删除按收到的顺序执行。全局最多接收 8 项，每服最多 4 项，同时最多处理 2 个服务器。下载和解析结束后重新查询成员并核对频道、服务器和管理权限。图片写完后再次确认操作有效，再发布到表情包库。关停时取消排队及下载任务，尝试更新已确认的交互。[离线回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/admin_upload.rs)覆盖慢下载期间另一服的状态命令、聊天与到期提醒，以及撤权、同名上传和停机。
- **启动故障**　正式入口在[命令同步](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/command_sync.rs)失败时仅接受可核验的兼容清单。显式 `--sync` 要求完整同步。桌面监听和语音初始化在重试后仍失败时仅停用对应组件。身份、权限范围和数据库完整性异常仍会阻止启动。见[命令回读测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/command_sync/tests.rs)和[可选组件测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/launch/tests.rs)。

#### R16–R18 按名提及、私信近况和空闲复查

- **按名提及**　[发送前解析](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/discord/mentions.rs)支持半角和全角的 `@名字`、`#频道名`。先找 24 小时内在当前频道发过言的真人，找不到再找以前在这里说过话或有人设卡的人，重启以后也认得。频道和帖子必须属于本服、公开、在允许范围内且 Bot 能查看。重名、纯数字、代码、网址或明确指向别服时保留原文。仅被点名时允许按名通知，每轮最多 3 人，同一服内每人 5 分钟最多一次，全服 10 分钟最多 10 次。原始 Discord ID 不授予提醒权限。替别人设提醒时用同一份名单找人。见[发送回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/named_mentions.rs)。
- **私信近况**　按[持久化的私信归属](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/sharing.rs)核对用户、私信频道和服务器。只有本人在绑定服或同组服点名时，才可在本轮看到本人近期说过的非敏感内容。两边都要启用私信及私信记忆，连通频道不带，普通跨服务器开关不能扩大范围。只检查完整原文后再生成短摘录，不附上 Bot 私信回复，不把摘录写入群聊历史。将 `[engine] share_recent_hours` 设为 0 可停用近况。见[隐私回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/dm_recent.rs)。
- **空闲复查**　先查新增用户轮次是否够用和最后一条记录时间，达到门槛才取出正文。每次定时检查对同一个连通会话只探测一次。新消息满足轮数和空闲时间要求后，下一次检查就能开始整理。压缩和主动发起的整理仍独立判断。

[性能回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_compact/idle.rs)使用内存 SQLite 和 100 个安静频道。每个频道有 20 轮历史，前 18 轮已整理，剩下 2 轮没达到默认门槛。一次检查执行的 SQL 从 600 条降至 500 条，返回行数从 4,300 行降至 200 行，其中完整历史从 4,000 行降至 0 行。运行 `cargo test --locked --manifest-path rust/Cargo.toml --test engine_compact quiet_channels_skip_history -- --nocapture` 可复测当前版本和 9 次扫描的耗时中位数。耗时只覆盖本机维护逻辑，未测 NAS 磁盘或真实网关延迟。

#### R19–R22 与 Python 版逐项核对后的修正

- **只有相关的变化才作废一轮**　以前任何改动都会让所有服务器正在进行的回复作废，叫它的人收不到回复。现在只看这一轮实际用到的内容，包括读过的频道还让不让看、附上的私信记忆和本频道实际生效的[设置](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/settings.rs)。等模型时有人改消息或删别的消息，照常回答，写进记录后再补改，连通的另一个频道也一样。要它办事的那句被改了，照旧话办不对，不办又和回话对不上，就拿改过的内容重新问，包括设提醒、记记忆、更新人设卡、改人设、点歌和操作电脑。真的失效时，点名留在队列里重新回答，最多重来 2 次，还不行就在消息上加 ⚠️。要说的话因为撤回全都不能发，也加 ⚠️。已经点了歌、操作了电脑或改了人设的那一轮不重来，免得办两次。第一次请求还没发出去时重做没有代价，频道换了分类、要带上的消息被删了，也重新整理后再问。见[连续性测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_continuity.rs)和[重试回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/interruptions.rs)。
- **聊天里改人设**　主人叫它改人设时才改，规则与 Python 版相同。只认本人在这一轮叫它的那条消息，支持改本频道或全服、撤销和恢复默认。见[人设测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_persona.rs)。
- **办不了就说原因**　搜索、找图、读文件、打开链接或点歌关着、次数用完时，把原因告诉模型再回话。多个搜索、链接和图片同时进行。
- **网络故障**　发送被限流时等到时间再发。没有收到回执时用同一个编号重发，Discord 会认出是同一条。重新登录网关或服务器暂时故障时，保留还没回答的点名和正在发的回复。查不到私信成员身份时，十分钟内确认过的照样算数，没确认过的隔几秒再查。原来的服务器已经用不了，就查到下一个能用的为止。重试四次还查不到，就请他过一会儿再发。见[成员回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/membership.rs)。
- **一处出错不退出**　某个频道的数据库或内部错误只跳过那一次，并在叫它的消息上加 ⚠️。定时检查连着 20 次都出错才退出重启，中间收到别的消息不清零。

- **命令的回复**　补上 Python 版有的数字和提醒，比如记了几条、上限几条、哪项关着、为什么发不了，以及连组和连通之前会怎样。[文字对照](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_rust_replies.py)逐句核对两边的说法，Python 改了而 Rust 没跟上时会报错。

见[中断回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/interruptions.rs)和[重连回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/reconnect.rs)。

#### 私信归属、跨频道撤回和编辑指令

- **排队私信**　原服离线、移除 Bot 或重连时，仍按私信频道及消息编号接受单条和批量撤回。自动换服时整批保留的消息可继续私聊，换服前的原文不得进入新服的近期摘录。首次绑定和留在原服不算换服。见[排队与撤回回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/dm_recent.rs)。
- **跨频道引用**　按来源频道及消息编号跟踪删除，近期摘录也继承回复引用的原消息。按相同的那一串字词[好不好认](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/textutil/quotes.rs)判断。常用字词分量轻，重复的只算一次，五位以上的号码单独就认得出，型号、年份、很短的消息和谁都会说的话不算。提问者在当前频道已提供的内容也不算。文字匹配认不出所有意译，也认不出三位数以内的数字。发送前逐段复查，保留无关回复。见[连通频道回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_sync.rs)。
- **回答前撤回**　要说的话、要搜的词、要记的事里用到了被删的内容，才拿现在的记录重新问。没用到的照常说、照常办，不多问一次模型。写入历史时照常登记来源，再只清掉被删的那一句，搜索结果和读过的文章留着。见[历史和记忆回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_privacy.rs)和[工具回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_tools.rs)。
- **编辑指令**　按作者原文、是否点名 Bot、提及的用户编号和附件编号判断指令有没有改变。显示名相同也要核对收件人，只补链接预览不会撤销操作。Discord 不保证提及名单的顺序，只看有哪些人。见[编辑回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_continuity.rs)和[提醒回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_reminders.rs)。

#### 私信选服、投递前撤回和摘要保护

- **按名称选服**　暂时不可用的服务器如果同名或尚无名称，手输名称不触发切换。明确选择列表项或输入服务器 ID 仍按原有成员资格检查处理。见[私信命令回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/command_membership.rs)。
- **引用来源**　两版打开可写聊天库时自动新增 `turn_sources` 和清理触发器。Rust 在写入记录的同一事务中登记源频道、消息编号及生成片段指纹，不另存原文。翻记录和重放历史时恢复引用关系，断开连通时随记录复制，记录被压缩或删除时自动清除。旧记录没有可供回填的来源。已生成的摘要、已投递到 Discord 的消息和未收到的删除事件不在此清理范围。见[来源存储](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/sources.rs)和[跨频道回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_sync.rs)。
- **投递前撤回**　取件时和提交给 Discord 前都检查本地消息。确定未提交的回复从历史中移除，未发的提醒确认卡只取消对应的待确认记录。已经提交但回执不明的请求不重发。见[投递回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/interruptions.rs)。
- **截断摘要**　写得太长、碰到输出上限的摘要照旧截到字数上限的两倍。没写满字数就断了的，先保留旧摘要和完整历史，等下次触发压缩。连着两次都这样就用它，否则之后每次回复都要重复付费，记录也越来越长。见 [Rust 测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_compact.rs)和 [Python 测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_budget_compaction.py)。

#### 提醒、资料编辑、断线恢复和预算

- **提醒**　两版都优先按发起消息里的唯一匹配提及选择收件人，明确的自称仍指向发起人，重名无法消歧时不创建提醒。创建时至少提前 30 秒，确认时仍检查所有者、确认窗口、到期时间和限额。见[提醒回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_reminders.rs)。
- **资料来源**　两版打开可写库时自动建立 `document_sources`。Rust 保存网页和附件时按文档顺序记录网址或附件编号等信息的指纹。编辑后移除失效的文档和配图，调整同轮翻记录的撤回位置。旧记录缺少来源指纹，只能核对原网址和文件名。多个旧链接无法区分时可能一并清除旧网页正文，同名旧附件也可能无法识别替换。原话已被压缩且没有索引的工具轮沿用原有删除规则。见[编辑测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_changes.rs)和[工具回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/engine_tools.rs)。
- **断线恢复**　网关断线和服务器暂停分别计时。单服超时仅清理该服的待发队列和在途授权。重新登录后还要等待各服快照，重复的故障事件不会重新计算等待窗口。见[交错离线回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/interruptions.rs)。
- **用量估算**　两版打开可写库时自动补上 `usage.estimated`。回执缺少用量时先用总数和已知分项补齐，仍缺失的部分按原有请求估算规则入账。明确返回的零保留，成功回复仍记为成功。估算计入预算，单独显示笔数，不用于计算缓存命中率。升级不会重算历史账单。见[用量回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/shutdown_usage.rs)和 [Python 计费测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_timeout_billing.py)。

#### 逐个模块复查后的修正

- **事件循环**　处理事件时等 Discord 回话，[后台的请求](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/discord/runtime/queue.rs)照样往前走。两边常常要排同一条路由的队列，只等其中一个就会互相卡死。交互回应和说明最多占住事件循环 3 秒，之后转到后台接着办，停机时照样等它的回执。见[等待回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/waiting.rs)。
- **单个频道出错**　定时检查、到点唤醒和恢复连接时，一个频道出错不影响其余频道。出错的频道冷却一分钟，这几条点名不再自动重试，并加 ⚠️。
- **办完就算数**　点了歌、操作了电脑、改了人设，或回复已经写进记录，这一轮就[走到底](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine/channel.rs)。停用频道、私信换服和断线太久才停下。停下时，要的事已经办了的那几条不留在队列里，下一轮不会看成还没办，别人说的话照样留着。读过的频道这时不再让看，要说的话就不发，只加 ⚠️。出队时的筛选和提交前的核对必须一致，不一致会取了又退、反复空转，所以同一条最多退回 20 次。清空记忆时还没回答的点名留着，照新的记录回答。
- **查过的要记住**　查资料、点歌之后没能答上来，[记录里写明已经办过](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/engine.rs)。内容被接口拒收时只写办过，不写结果。那一步读到的文件和人设卡不算给它看过，再叫它看时会重新读。请求被接口收下以后，前面带着的连通频道发言就算通过了审核，后来查到的内容被拒不会牵连它们。
- **没有可用回答**　空的、写坏的、连着两次被截断又没有完整一句的，加 ⚠️。明确写了不说话的不加。
- **提醒投递**　群里约好发私信的只看收件人，不要求原频道还在，也不要求 Bot 还在那个服务器。对方拒收才回到原频道。限流时退回待发，下一次检查再送。见[提醒回放](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime/waiting.rs)。
- **记录跟着改**　频道停用时本人改了消息，自己的记录改成新的，连通的共用记录只去掉旧话。平时很早的消息改了字，下一轮再告诉它。频道停用或断开连通时没有下一轮，直接改进记录。连通前后的两份记录各自编号，翻记录时按各自的编号认来源。撤回一句以后[保留它的缩进和括号](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/store/sources.rs)，整理记忆时才认得出整段是别处带来的。前面的行被删过、位置变了，也找得到要撤回的那一句。
- **等着整理的发言**　换设置、换分类、连组和连通只中断正在进行的整理，不丢弃已经从记录里压缩掉的原话。断开连通时，离开的每个频道带走自己的那部分。整理私信记忆时本人改了、删了其中的条目，旧结果整份作废，之后重新整理。清空记忆才丢弃。
- **看兴趣**　频道安静十分钟、攒够四条新消息时看一次，一小时内不重复，要开着冒泡和搜索，也受预算限制。结果记成冒泡的话题。
- **网关**　`RESUMED` 的序号不比已收到的新时也照样处理，否则会一直当作没连上。快照里保留频道的排序位置，并从成员表里认出语音频道里的其他机器人。
- **启动日志**　启动时接着做完的退组、人设卡共用方式的转换和清理掉的旧内容写进日志。`--migrate` 也会写出来。数据目录写不进去时，报错写明路径和要核对的权限。文件属于别的帐号、收不紧权限时只提醒一句，照常启动。

另外在本地做过随机回放，脚本没有放进仓库。按随机顺序穿插发言、改字、撤回、断线、服务器故障、改设置、清空记忆、连组和斜杠命令，再核对每次点名都有回应，没有重复回复、重复办事、说出已撤回的话或记错账。

### 兼容性与后续工作

- Rust 在编译时读取现有的[繁简字表](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/hanzi.py)，繁简转换无需启动 Python。人设卡检查在一轮中复用公开发言，暂未复用 Python 的 512 项跨轮缓存。
- 保持 Python 原有的分段行为。代码块正文刚好占满一段时，结束标记可能单独形成空代码块。自定义上限太小、容不下围栏和语言名时，分段可能超出该上限。后续修正应同步更新两版和对照用例。
- Rust 只读取进程环境变量。通过 Docker 传入配置。测试入口和正式部署分别校验应用身份，正式服务拒绝混用测试范围。

后续按场景扩充样例，优先复用 [长回复](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_reply_length.py)、[读链接后接话](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_reply_links.py)、[私信提示词](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_dm_prompt.py) 和 [历史只追加](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_engine.py) 的用例。

### P10 部署和回退实测

在独立 NAS 测试目录中，原 Python 3.1.0 已停服。通过[快照工具](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tools/rust_migration.py)只读备份三库和资源，包含尚未合并的 WAL。原 39 张表和备份逐表一致。使用 [Rust 部署入口](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/src/deployment.rs)在还原副本上连续执行两次升级，原表的列与记录均保留，新增个人提示词表 `dm_prompts`。用原 Python 镜像离线重开升级后副本和另一份从旧快照恢复的副本，分别核对 40 张表和 39 张表，均无差异。

通过 Compose 启动限定范围的 `--rehearse`，确认测试服网关就绪和重复写入实例被拒绝。独立的 `--smoke` 验证了模型短请求、发送、编辑和撤回。普通停机和语音连接期间停机分别约 1 秒，退出码均为 0。语音实测为静音连接。[关停测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_runtime.rs)另行模拟慢回执、未确认提醒、排队任务和分段发送。正式入口的[服务器权限](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/tests/discord_scope.rs)用离线测试验证，未在真实生产服启用。

## 数据和回退

- **先读副本。** 默认三库为 `dsbot.sqlite3`、`cards.sqlite3`、`memory.sqlite3`，路径以配置为准。用测试样例建库，再做只读对照。初始化会触发迁移和状态恢复，不能拿生产库做启动试验。
- **再验证写入。** 保留 SQLite 的事务、WAL、文件权限、触发器、消息来源和历史格式。服务器组和连通组用负数作为作用域 ID，全局共享人设卡用 0。个人提示词按用户和服务器隔离，私信记忆保留敏感与共享标记。
- **模拟中断。** 依照 [启动顺序](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/commands.py) 恢复未完成的组操作，再切换共享卡模式、清理跨服记录。核对未完成的用量和提醒状态，投递结果不明的提醒不能自动重发。参考 [存储](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/store.py)、[记忆](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/memory.py)、[组恢复](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/groups.py) 与 [隐私规则](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/CONTRIBUTING.md)。
- **切换时只运行一个生产实例。** 先停 Python，确认旧进程退出，备份同一时点的完整数据目录和原镜像，再启动 Rust。演练时验证可恢复。回退先停 Rust，优先让旧版读取已验证兼容的当前数据。恢复旧快照会丢失切换后的记录，需单独核对费用和已发提醒。

## 过渡期保留的组件

| 功能 | 过渡期环境和依赖 | 后续验收 |
| --- | --- | --- |
| Bot 主程序 | [Rust 镜像](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/rust/Dockerfile) 以 Rust 为入口，保留 Python 解析和语音依赖。原 [Python 镜像](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/Dockerfile) 继续使用原有挂载 | 加载 [Rust 覆盖配置](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/docker-compose.rust.yml) 切换，同一数据目录只运行一个实例 |
| 文件与图片 | [受限子进程](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/files.py) 使用 Python、charset-normalizer、Pillow 和 pypdf 的加密扩展。Linux 上保留降权、内存、CPU 和时间限制 | P7 验证受限用户可以读取解析代码，超时可终止，主进程不直接解析上传文件 |
| 点歌与语音 | 辅助进程沿用 [dsbot/music.py](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/dsbot/music.py)、yt-dlp、FFmpeg、discord.py 语音扩展、PyNaCl 和 davey | NAS 实测连接与退出，以及 B 站下载和解码。[声音测试](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/tests/test_voice_sound.py)在镜像里放一段声音，在对面解密了听。真实语音频道里进得去，声音待再次试听 |
| 桌面操作 | 主人电脑上的 [小程序](https://github.com/Longying-2403/Deepseek-X-Discord/blob/13f0c1a/desktop_agent/agent.py) 使用 Python 3.11 以上、aiohttp 和独立的 `agent.toml`，主动连回 Bot | P9 保留现有授权协议和可选端口 |

切换 Bot 主程序后，镜像中仍有依赖 Python 的辅助组件时，逐项替换并验收后再移除相应依赖。
