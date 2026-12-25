# DeepSeek 群友 · Rust 版

[![Rust 分支测试](https://github.com/Longying-2403/Deepseek-X-Discord/actions/workflows/tests.yml/badge.svg?branch=rust)](https://github.com/Longying-2403/Deepseek-X-Discord/actions/workflows/tests.yml?query=branch%3Arust)

[第一次部署](#第一次部署) · [群聊与私信](#把它调成你们喜欢的样子) · [隐私和费用](#记忆隐私和费用) · [部署与回退](RUST_DEPLOYMENT.md) · [Python 版](https://github.com/Longying-2403/Deepseek-X-Discord/tree/main) · [English · Python](https://github.com/Longying-2403/Deepseek-X-Discord/tree/english)

这是一个用 DeepSeek 在 Discord 里陪大家聊天的 Bot，默认模型是 `deepseek-flash`。

你可以 @ 它、回复它的消息，或者叫它的别名。你说「晚安」，它可能只回一个表情。你发来一份 PDF，问「这次比赛改了哪些规则」，它也可以读完再分几条讲清楚。

群聊和私信每轮最多发 5 条。私信里它通常直接接着聊，需要指明在回哪句话时才引用原消息。

我建议先让它在一个频道里待几天。等大家习惯了，再决定要不要让它主动接话、记住其他频道的事，或者偶尔自己找个话题。

> [!IMPORTANT]
> **已有 Python 版和聊天记录？** 请直接看[备份、迁移和回退](RUST_DEPLOYMENT.md)。下面的初始化步骤只适用于空目录。不要让两版同时使用同一个 Bot 账号或数据目录。

<details>
<summary>English overview</summary>

This branch runs a Rust Discord bot with DeepSeek, opt-in conversation starters, per-user DM instructions, and persistent memory. Use both Compose files to run Rust. The default Compose file starts Python. If you already have a database, follow the [migration guide](RUST_DEPLOYMENT.md) before switching.

</details>

## 先看看 Rust 版适不适合你

群聊、私信、个人提示词、人设卡、长期记忆、提醒、搜索、读链接和 B 站点歌都已接入，命令和说话方式与 Python 版相同。切换前有三处差别要先看。

| 你在用的功能 | Rust 版的做法 |
| --- | --- |
| 通过代理连接 Discord | 暂不支持 `DISCORD_PROXY`。填了代理地址会停止启动 |
| 在 Discord 的「整合」页面把 `/dsadmin` 开放给别的身份组 | 不生效。使用者本人必须有「管理服务器」权限 |
| 私信里叫它操作你的电脑 | 一条消息只办一件事，要说得直接，比如「帮我打开 Steam」。「打开记事本和 Steam」它不会办，会请你说清楚 |

Rust 负责 Discord 连接、对话、工具调度和数据存储。镜像里仍然带有 Python 和 FFmpeg，供文件解析、图片处理和点歌使用。

## 第一次部署

以下命令适用于装有 Git 和 Docker Compose v2 的 Linux 或 NAS 终端。请准备一个 Discord 应用和一个可用的 DeepSeek API Key。

### 1. 把 Bot 邀到服务器

1. 在 [Discord 开发者后台](https://discord.com/developers/applications) 创建应用，记下 **Application ID**。
2. 打开 **Bot** 页面，获取 Bot Token，并启用 **Message Content Intent**，这样它才能读到普通群聊内容。
3. 用 **OAuth2 → URL Generator** 选择 `bot` 和 `applications.commands` 生成邀请链接。给它查看频道、发送消息、读取消息历史、添加反应、嵌入链接和附加文件的权限。需要在帖子里发言时再加帖子发送权限。
4. 在 [DeepSeek 开放平台](https://platform.deepseek.com/) 准备 API Key。模型请求和部分联网工具会产生费用。

### 2. 下载代码，填写配置

```sh
git clone --branch rust --single-branch https://github.com/Longying-2403/Deepseek-X-Discord.git dsbot-rust
cd dsbot-rust
cp .env.example .env
```

打开 `.env`，填写下面四项。[模板](.env.example)里的 `DSBOT_APP_ID` 前面有一个 `#`，**记得去掉**。

| 变量 | 填什么 |
| --- | --- |
| `DISCORD_TOKEN` | Discord 应用的 Bot Token |
| `DSBOT_APP_ID` | 同一个应用的 Application ID |
| `OWNER_ID` | 你本人的 Discord 用户 ID。开启 Discord 开发者模式后，右键自己的头像复制 |
| `DEEPSEEK_API_KEY` | DeepSeek API Key |

想用主人命令，就把控制服务器的 ID 填进 `CONTROL_GUILD_ID`，多个 ID 用逗号隔开。其余可选项先留空。正式服务不要混入 `DSBOT_TEST_APP_ID` 等测试范围变量。

**先决定它能在哪儿聊天。** 默认情况下，Bot 可以在它看得到的频道回应点名，主动发言和冒泡都关闭。

- 只想开放一个频道时，启动前把 [config.toml](config.toml) 里 `[defaults]` 下的 `enabled` 改成 `false`，上线后再到目标频道执行 `/dsadmin 区域 允许`。
- 私信有独立开关。需要一起关闭时，把同一节的 `dm` 也改成 `false`。

### 3. 构建、自检、启动

在仓库根目录执行下面这段命令。函数 `rust_bot` 会同时加载两份 Compose 文件。**只用默认的 `docker compose up` 会启动 Python 版。**

```sh
rust_bot() {
  docker compose -f docker-compose.yml -f docker-compose.rust.yml "$@"
}

rust_bot build dsbot &&
rust_bot run --rm --no-deps dsbot --check &&
rust_bot run --rm --no-deps dsbot --init-data &&
rust_bot up -d --no-build dsbot
```

`--check` 离线检查配置、解析器和命令，不验证密钥。第一次运行时 Compose 会挂载 `./data`，`--init-data` 在这里创建三个 SQLite 数据库。**只初始化一次。** 如果提示数据库已存在，先核对挂载目录，保留原文件。

### 4. 确认它真的上线了

```sh
rust_bot logs --tail 50 -f dsbot
```

看到 `已登录：…，在 N 个服务器里` 后，按 Ctrl+C 退出日志查看，容器会继续运行。到目标频道执行 `/dsadmin 状态` 检查设置。最后 @ 它问一句「今天想聊点什么？」这会实际调用模型。

想确认搜索、读链接和找图的密钥真的能用，可以各试一次，会花一点点钱。

```sh
rust_bot exec dsbot python -m dsbot --test-search "台北 今天 天气"
rust_bot exec dsbot python -m dsbot --test-link https://example.com/
rust_bot exec dsbot python -m dsbot --test-image "水豚"
```

重新打开终端后，进入仓库目录，重新定义上面的 `rust_bot` 函数即可。改完 `.env` 或 `config.toml` 后用 `rust_bot up -d --force-recreate dsbot` 让配置生效。停服用 `rust_bot stop -t 45 dsbot`。

## 把它调成你们喜欢的样子

### 群聊里，谁来开第一句？

有「管理服务器」权限的成员可以用 `/dsadmin`。比如你想让它在游戏频道多聊两句，又不想打扰公告频道，可以只在游戏频道开主动发言。

| 想做什么 | 在 Discord 里选 |
| --- | --- |
| 给整个服务器设定说话风格 | `/dsadmin 人设` |
| 只给当前频道换一种风格 | `/dsadmin 人设 范围:本频道` |
| 让它在这个频道偶尔接话 | `/dsadmin 设置 参数:主动发言 值:开` |
| 想让它少说几句 | `/dsadmin 档位 档位:安静` |
| 频道冷清时偶尔发起话题 | `/dsadmin 设置 参数:冒泡 值:低` |
| 看看哪些频道对它开放 | `/dsadmin 区域 查看` |
| 给服务器加一张常用的梗图 | `/dsadmin 表情包 上传` |

**主动发言**和**冒泡**可以分开用。前者让它在大家聊天时判断要不要接话，后者让它在频道安静一阵后偶尔开个头。只想让它参与现有讨论，开前一项就够了。

开了主动发言的频道，它答过话以后会接着留意这场聊天。这时候让它点歌、设提醒、记东西或者看文件，不用再 @ 它。几个人同时在说话时，@ 一下更稳，免得它分不清是谁要的。改它的人设、改自己的人设卡、取消提醒和操作电脑，仍要明确叫它。

多数设置可以按频道、类别或全服务器调整。具体频道的设置优先，`config.toml` 提供默认值。如果改了配置却没生效，先看 `/dsadmin 状态` 里这一项来自哪一层。

### 在私信里，保留服务器人设，再加一点自己的偏好

直接给 Bot 发私信，它会从你们共同加入、允许私信的服务器中选择一个。用 `/ds-dm 状态` 可以查看当前归属和今天的私信费用。想自己选就用 `/ds-dm 服务器`。**切换服务器会清空 Bot 保存的原私信对话记录。**

用 `/ds-dm 个人提示词` 打开编辑框，试试写下这样的偏好。

> 私下叫我阿明。平时随意聊，问你代码时先给结论，再解释为什么。一次说得清楚的事就放在一条里。

个人提示词最多 1,000 字，按用户和服务器分别保存，清空再提交即可移除。它只在你的私信里叠加到服务器人设上，人设卡和记忆仍会照常更新。

| 想管理的内容 | 用哪个命令 |
| --- | --- |
| 自己的称呼、喜好和角色设定 | `/ds-rp` |
| 自己的私信记忆，包括删除和标记敏感 | `/ds-dm 记忆` |
| 允许它主动私信你的时段和频率 | `/ds-dm 主动` |
| 清空私信对话，保留单独保存的记忆 | `/ds-dm 清空` |
| 服务器共同的约定、剧情和长期记忆 | 管理员用 `/dsadmin 长期记忆 查看` |

### 三件可以直接试的事

- **设提醒。** 对它说「明天上午九点提醒我交报告」，看清时间和对象后点确认。用 `/ds-dm 提醒 查看` 检查自己的提醒。
- **读资料。** 附上图片、PDF、Office 文档或代码，告诉它你想找什么。默认每轮最多读 3 个文件，每个最多提取 2 万字，合计最多 4 万字。
- **聊链接。** 把网页或 X 帖子发给它，让它总结重点。主动接话时，它也可以按需读链接。X 帖子能看到正文、图片和回复数，视频只能看到封面和时长，目前不能展开整串评论。

## 记忆、隐私和费用

建议在频道说明里告诉大家，Bot 会把对话上下文和相关附件内容交给 DeepSeek 处理。启用搜索、网页读取或找图后，还可能调用其他服务。跨频道记忆和跨服务器共享默认关闭。

**私信里的事有可能在群里被提起。** 私聊内容可能更新你的人设卡和服务器长期记忆。你在绑定的服务器或同组服务器里点名时，Bot 还可能参考非敏感的私信记忆和近期对话。用 `/ds-dm 记忆` 可以把某条记忆标为敏感，限制它只在私信里使用。把 `[engine]` 下的 `share_recent_hours` 设为 `0` 可以停用近期对话摘录，已有的记忆和人设卡仍单独保留。

默认按 `Asia/Taipei` 的自然日计算预算。

| 范围 | 默认每日预算 | 达到预算后 |
| --- | ---: | --- |
| 普通用户的私信 | 每人 0.20 美元 | 暂停该用户的私信请求。私信费用同时计入服务器和全局预算 |
| 单个服务器 | 1 美元 | 暂停主动聊天等常规请求 |
| 所有服务器合计 | 3 美元 | 所有服务器暂停常规请求 |

**点名还有额外额度。** 群聊点名和主人直接私信可以继续用到对应预算的 2 倍，主人直接私信免个人限额。Bot 按配置中的价格估算费用，实际扣费以服务商账单为准。

主人可以在控制服务器用 `/dsowner 总览` 查看用量，用 `/dsowner 设置` 调整预算、搜索和读链接等选项。备份时请保护好 `.env`、`data/` 和快照，里面含有凭据或聊天数据。

## 可选功能和常见问题

<details>
<summary>为什么自检通过了，Bot 还是不说话？</summary>

先看 `rust_bot logs --tail 50 dsbot`。如果没看到 `已登录`，检查 Token 和应用 ID 是否属于同一应用，以及 `DISCORD_PROXY` 是否留空。已经上线就用 `/dsadmin 区域 查看` 和 `/dsadmin 状态` 检查频道范围、设置来源和用量，再确认 Bot 有权查看频道和发送消息。只有点名能触发时，检查主动发言开关和 Message Content Intent。

</details>

<details>
<summary>两个频道想接着聊同一件事，应该开哪个设置？</summary>

如果只想让 Bot 偶尔参考同服其他频道的聊天，在参与共享的频道分别用 `/dsadmin 设置 参数:记忆共享 值:开`。

如果想让两个公开文字频道延续同一段对话，主人可以用 `/dsowner chatsync 连通`。连通后，Bot 在一边的回复可能提到另一边的发言，断开后已经共享的记录可能保留。请先让两边的成员知道。

需要让多个服务器共用长期记忆时，再考虑服务器组。先[备份数据](RUST_DEPLOYMENT.md#构建和备份)，用 `/dsowner 服务器组 查看` 核对现有分组。

</details>

<details>
<summary>为什么有搜索功能，却不能上网找图？</summary>

搜索和普通网页读取优先使用 DeepSeek。上网找图需要另外填写 `TAVILY_API_KEY`。没有这个 Key 仍可以使用本地表情包和服务器上传的图片。

</details>

<details>
<summary>怎么点歌？怎么启用桌面操作？</summary>

点歌默认开着，只能放 B 站的视频。先进一个语音频道，再对它说「放首晴天」，或者发视频链接、BV 号。也可以用 `/ds-music`。按歌名找歌算一次联网搜索，和搜索共用每日次数。Bot 在那个语音频道需要「连接」和「说话」权限。`/dsadmin 状态` 会写点歌能不能用，用不了时写明原因。突然所有歌都放不了，多半是 B 站改版了，用 `rust_bot build --no-cache dsbot` 重新构建来更新 yt-dlp，再用 `rust_bot up -d dsbot` 换上新镜像。不想要点歌就把 `config.toml` 里 `[bot]` 的 `music` 改成 `false`。

桌面操作需要在自己的电脑上运行 [desktop_agent](desktop_agent/)，配置[应用白名单](desktop_agent/agent.example.toml)和相同的 `DESKTOP_TOKEN`，只在可信网络开放端口。Bot 只接受主人在当前这轮私信里明确提出的请求。

具体配置见[部署说明](RUST_DEPLOYMENT.md#切换前核对)。真实桌面操作仍待单独验收。

</details>

<details>
<summary>从 Python 版迁移，哪些数据要保留？</summary>

保留整个 `data/` 目录，包括 `dsbot.sqlite3`、`cards.sqlite3`、`memory.sqlite3`、SQLite 日志和表情包。另存配置、凭据和原镜像。停服后制作快照，先在副本上验证升级及恢复，再决定是否切换。完整步骤见[部署与回退](RUST_DEPLOYMENT.md)。

</details>

## 开发与测试

从 [Rust 入口](rust/src/main.rs) 开始读。[Discord 模块](rust/src/discord/) 处理事件和命令，[对话引擎](rust/src/engine.rs) 决定何时请求模型、如何执行动作，[存储层](rust/src/store/) 负责对话、记忆和用量。仓库里的 [Python 实现](dsbot/) 仍用于对照测试。

在仓库根目录使用 Python 3.12，Rust 版本由 [rust-toolchain.toml](rust-toolchain.toml) 固定。先激活 Python 虚拟环境，再执行以下命令。

```sh
python -m pip install -r requirements-dev.txt
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
DSBOT_TEST_PYTHON="$(command -v python)" python -S tests/compare_rust.py
```

[对照脚本](tests/compare_rust.py) 用虚构消息和临时数据库运行 Rust 测试，核对两版的模型请求、发送动作、记忆和三库读写。测试无需真实 Bot Token 或 DeepSeek API Key。各阶段的验证范围见[迁移记录](RUST_MIGRATION.md)。

[参与贡献](CONTRIBUTING.md) · [待办](TODO.md) · [MIT 许可证](LICENSE)
