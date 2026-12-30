# DeepSeek 群友

[![tests](https://github.com/Longying-2403/Deepseek-X-Discord/actions/workflows/tests.yml/badge.svg?branch=main)](https://github.com/Longying-2403/Deepseek-X-Discord/actions/workflows/tests.yml?query=branch%3Amain)

像群友一样待在 Discord 服务器里的聊天 bot，用 DeepSeek 说话。叫它就回；平时也会隔一阵看看大家在聊什么，有话想说才开口。

[它会做什么](#它会做什么) · [装起来](#装起来) · [上线以后](#上线以后) · [隐私和费用](#隐私和费用) · [使用手册](docs/guide.md) · [升级和备份](DEPLOYMENT.md) · [更新记录](CHANGELOG.md) · [English](#english)

> [!NOTE]
> 从 4.0.0 起，这个 bot 用 Rust 写。以前的 Python 版存在 [`python` 分支](https://github.com/Longying-2403/Deepseek-X-Discord/tree/python)，不再更新。正在用 Python 版的，设置、聊天记录、人设卡和记忆都能直接带过来，看[从 Python 版升级](DEPLOYMENT.md#从-python-版升级)。

## 它会做什么

**聊天**

- 有人 @ 它、回复它，或者叫它的别名，它马上回。一次回 1～5 条，长短看场合。你说声晚安，它可能只回个表情。
- 某个频道打开“主动发言”以后，它隔几分钟看一眼，多数时候不说话，真有话想说才接。跟它聊起来了，让它放歌、设提醒、看文件都不用再 @。
- 看得懂、也会用服务器的表情和贴图，会发表情包，能陪着演剧情。有人给它的话点个 👍，它也知道。
- 你改了字、撤回了消息，它的记录也跟着改。

**记事**

- 每个人一张人设卡，记怎么称呼、喜好和雷点、给自己定的设定。本人打开 `/ds` 随时能看、能改。
- 服务器里约好的事、正在演的剧情，记进长期记忆。
- 可以私信它。在 `/ds` 里写一份个人提示词，告诉它私下怎么称呼你、用什么语气。

**办事**

- 看图，读 PDF、Word、Excel、PPT 和代码，打开网页和 X 帖子，上网搜最新的消息。
- 到点提醒：“明天早上九点提醒我交报告”。
- 进语音频道放 B 站的歌：“放首晴天”。
- 替你开关自己电脑上登记过的程序（可选，只认 bot 主人本人）。

每条命令、每个参数的说明，和它在什么情况下会做什么，都在[使用手册](docs/guide.md)里。

## 装起来

要一台能一直开着的 Linux 机器或者 NAS，装好 Git 和 Docker Compose v2。NAS 上的 `docker` 命令一般要在前面加 `sudo`。

### 1. 建一个 Discord 应用

1. 打开 [Discord 开发者后台](https://discord.com/developers/applications)，点 New Application。
2. 左边 **Bot** 页：点 Reset Token，把 Token 抄下来；再往下找到 **Message Content Intent**，打开。不打开它看不到聊天内容，也启动不了。
3. 左边 **OAuth2 → URL Generator**：勾 `bot` 和 `applications.commands`，权限勾查看频道、发送消息、在帖子中发送消息、读取消息历史、添加反应、嵌入链接、附加文件、连接、说话。用生成的链接把它邀请进服务器。

再到 [DeepSeek 开放平台](https://platform.deepseek.com/)建一个 API key，充一点余额。

### 2. 下载，填密钥

```sh
git clone https://github.com/Longying-2403/Deepseek-X-Discord.git
cd Deepseek-X-Discord
cp .env.example .env
```

打开 `.env`，这三项一定要填：

| 变量 | 填什么 |
| --- | --- |
| `DISCORD_TOKEN` | 刚才抄下来的 Bot Token |
| `DEEPSEEK_API_KEY` | DeepSeek 的 API key |
| `OWNER_ID` | 你自己的 Discord 用户 ID。打开 Discord 的开发者模式，右键自己的头像就能复制 |

其余的都可以先空着。想在 Discord 里改预算这类主人才能动的设置，把一个服务器的 ID 填进 `CONTROL_GUILD_ID`，那里就会有 `/dsowner`。想让它上网找图，填 `TAVILY_API_KEY`。

默认它在看得到的每个频道都会回应点名，不会主动说话。只想先放开一个频道的话，启动前把 [config.toml](config.toml) 里 `[defaults]` 下面的 `enabled` 改成 `false`，上线后到那个频道输入 `/dsadmin`，把「允许回应」打开。私信是另一个开关，也想先关着，就把 `dm` 一起改成 `false`。

### 3. 构建，启动

```sh
docker compose build
docker compose run --rm --no-deps dsbot --check
docker compose run --rm --no-deps dsbot --init-data
docker compose up -d
```

- 第一次构建要下载和编译，NAS 上可能要十几分钟。
- `--check` 离线检查配置和读附件、点歌要用的东西，不连 Discord，也不验证密钥。
- `--init-data` 在 `./data` 里建好空的数据库，只有第一次要做。提示已有数据库时不要删，先看看是不是放错了文件夹。

### 4. 看看它上线没有

```sh
docker compose logs --tail 50 -f dsbot
```

看到 `已登录：…，在 N 个服务器里` 就好了，按 Ctrl+C 退出，bot 会继续运行。到频道里 @ 它说句话试试；想确认能不能上网搜，就叫它“搜一下今天的天气”。

改了 `.env` 或 `config.toml`，用 `docker compose up -d --force-recreate` 生效。

## 上线以后

在 Discord 里就能调，不用改文件。一共四条指令，每条打开一个面板，点按钮就能改：

| 指令 | 谁能用 | 管什么 |
| --- | --- | --- |
| `/ds` | 所有人 | 自己的人设卡、私信设置、私信记忆和提醒，只有自己看得到 |
| `/ds-music` | 所有人 | 填歌名就点一首，不填就打开播放面板 |
| `/dsadmin` | 有「管理服务器」权限的人 | 它在这个服务器里怎么说话、在哪里说话 |
| `/dsowner` | bot 主人 | 花费、上网、发公告、把几个服务器连起来 |

常改的在这里：

| 想做什么 | 在哪里改 |
| --- | --- |
| 给它换个性格 | `/dsadmin` 的「人设」 |
| 让它在这个频道主动接话 | `/dsadmin` 的「主动发言」 |
| 觉得它话太多或太少 | 也在「主动发言」里，选安静、普通或话痨 |
| 频道冷清时让它自己开个话题 | `/dsadmin` 的「冒泡」 |
| 有些频道不想让它看 | 在那个频道打开 `/dsadmin`，关掉「允许回应」 |
| 看现在的设置、今天花了多少 | `/dsadmin` 的「详细状态」 |
| 看、改自己的人设卡 | `/ds` 的「人设卡」 |
| 选私信用哪个服务器的人设 | `/ds` 的「私信用的服务器」 |

设置按频道、类别、服务器一级一级来，越具体的越优先。改了 `config.toml` 却没变化，在 `/dsadmin` 里看这一项是在哪一级改的。

## 隐私和费用

**聊天内容会发给 DeepSeek 处理。** 建议在频道说明里告诉大家。用到搜索、读网页、找图时，还会经过 FxTwitter 或 Tavily。在 `/dsadmin` 里关掉「允许回应」的地方，消息它完全不看，也不会发出去。

**私信里说的事，可能在群里被它提起。** 你在同一个服务器叫它时，它会带上最近私信里聊的几句，和私信记忆里不敏感的那些。说一声“保密”，那一段就不带出去；打开 `/ds`，在「私信记忆」里可以把某条标成敏感，只在私信里用。

默认每天最多花这么多，按 `config.toml` 里的时区算自然日：

| 范围 | 上限 | 用完以后 |
| --- | ---: | --- |
| 每个人的私信 | 0.20 美元 | 当天先不聊了，bot 主人不受这条限制 |
| 每个服务器 | 1 美元 | 不再主动说话，只回点名；到 2 倍时点名也不回 |
| 所有服务器加起来 | 3 美元 | 同上 |

花费按 `config.toml` 里的价格估算，实际扣多少以 DeepSeek 的账单为准。主人打开 `/dsowner` 就能看用量、改上限。

`.env` 和 `data/` 里有密钥和聊天数据，备份时也要保护好。怎么备份、怎么升级，见[部署、升级和备份](DEPLOYMENT.md)。

## 遇到问题

| 情况 | 先看这里 |
| --- | --- |
| 启动不了，一直重启 | `docker compose logs --tail 50 dsbot`，常见的几种在[启动不了时](DEPLOYMENT.md#启动不了时) |
| 上线了，@ 它没反应 | 在那里打开 `/dsadmin`，看「允许回应」开没开，再看它有没有查看频道、发送消息的权限 |
| 开了主动发言，它还是不说话 | 它隔几分钟才看一眼，而且多数时候选择不说。`/dsadmin` 的「详细状态」里有它上次是怎么想的 |
| 歌放不出来 | 突然所有歌都放不了，多半是 B 站改版了。先[更新到新版本](DEPLOYMENT.md#更新到新版本)，已经是最新的就提个 [issue](https://github.com/Longying-2403/Deepseek-X-Discord/issues) |

更多的在[使用手册的常见问题](docs/guide.md#常见问题)里。

## 开发

| 位置 | 是什么 |
| --- | --- |
| [rust/src](rust/src/) | 主程序。从 [main.rs](rust/src/main.rs) 看起：[discord](rust/src/discord/) 收发消息和处理命令，[engine](rust/src/engine/) 决定什么时候说话、怎么办事，[store](rust/src/store/) 存聊天记录、记忆和花费，[files](rust/src/files/) 读附件，[music](rust/src/music/) 和 [voice](rust/src/voice/) 点歌，[prompts](rust/src/prompts/templates.rs) 是给模型看的规则 |
| [desktop_agent](desktop_agent/) | 桌面操作用的小程序，单独编译成一个 exe，放在你自己的电脑上运行 |
| [rust/tests](rust/tests/) | 测试。不连 Discord，也不用密钥 |

怎么在本地跑测试、改代码要注意什么，见 [CONTRIBUTING.md](CONTRIBUTING.md)。打算做的事记在 [TODO.md](TODO.md)。

本项目采用 [MIT 许可证](LICENSE)。

## English

A Discord bot that hangs out in your server like another member and talks through DeepSeek. Mention it and it answers. Turn on conversation starters in a channel and it checks in every few minutes, speaking up only when it has something to say. It remembers people and long-running topics, chats in DMs, reads images, server emoji, files, web pages and posts on X, searches the web, sets reminders and plays music from Bilibili in voice channels. Daily spending limits apply per user, per server and overall.

Since 4.0.0 the bot is written in Rust. Commands, replies and documentation on this branch are in Chinese. It answers in the language it is spoken to.

**Setup** (Linux or a NAS with Git and Docker Compose v2)

1. Create an application in the [Discord developer portal](https://discord.com/developers/applications), turn on **Message Content Intent**, and invite the bot with the `bot` and `applications.commands` scopes. Give it permission to view channels, send messages (also in threads), read message history, add reactions, embed links, attach files, connect and speak.
2. Clone this repository, copy `.env.example` to `.env`, and fill in `DISCORD_TOKEN`, `DEEPSEEK_API_KEY` and `OWNER_ID` (your own Discord user ID).
3. Run the four commands under [构建，启动](#3-构建启动). `--init-data` creates the databases and is only needed once.

**Coming from the Python edition?** Your settings, chat history, persona cards and memories carry over. Follow the [upgrade steps](DEPLOYMENT.md#从-python-版升级). The last Python version is kept on the [`python` branch](https://github.com/Longying-2403/Deepseek-X-Discord/tree/python) and no longer updated. The last edition with English commands is [v2.6.0](https://github.com/Longying-2403/Deepseek-X-Discord/releases/tag/v2.6.0), also in Python.
