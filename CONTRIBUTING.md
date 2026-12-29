# 参与贡献

欢迎一起改进这个 bot。报 bug、提建议、改文档、写代码都可以。

> English speakers are welcome too. Issues and pull requests in English are fine.

## 先开 issue，还是直接提 PR？

- **小改动**（修 bug、补测试、改错字、完善文档）：直接提 PR。
- **大改动**（新功能、改变 bot 的说话方式、可能增加花费的改动）：先开个 issue 说说想法，方向定了再动手，免得白做。

## 在本地跑起来

要装 [Rust](https://rustup.rs/)（版本由 [rust-toolchain.toml](rust-toolchain.toml) 固定，第一次用会自动下载）、C 编译器和 [CMake](https://cmake.org/download/)。后两个用来编译 SQLite 和语音编码。

```bash
# 先在 GitHub 上 fork 本仓库，再克隆你自己的那份
git clone https://github.com/<你的用户名>/Deepseek-X-Discord.git
cd Deepseek-X-Discord
```

改完跑这几条，都不连 Discord，也不用密钥：

```bash
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path rust/Cargo.toml
```

**点歌**的测试用的是本机的假 B 站和假语音服务器。怀疑 B 站改版了，就真的去试一次：`cargo test --manifest-path rust/Cargo.toml --lib real_bilibili -- --ignored --nocapture`。接口都在 [music/bili.rs](rust/src/music/bili.rs)。

**桌面小程序**（[desktop_agent](desktop_agent/)）是单独的一个项目，给 Windows 用。签名的代码和 bot 是同一份：[signing.rs](rust/src/desktop/signing.rs)。

```bash
cd desktop_agent
cargo test             # 在 Windows 上会真的打开、关掉一个小窗口
cargo build --release  # 编译出 target/release/dsbot-desktop.exe
```

设上环境变量 `DSBOT_DESKTOP`，填编译好的小程序的完整路径，主程序的 `cargo test` 会和它真的连一次，不设就跳过。每次推送，GitHub 上的自动检查也会编译一个，在那次运行页面下方的 `dsbot-desktop` 里，发布新版本时把它附上。

**参考结果。** [rust/tests/reference](rust/tests/reference/) 里存着几百个样例：给定同样的消息，它该发出什么请求、说什么、记下什么。改动让结果变了，测试会指出第一处不同。确认就是想要的，设上 `DSBOT_UPDATE_REFERENCE=1` 再跑一遍 `cargo test` 重写它们，用 `git diff` 看过再提交。

**想真的跑起来试试：**

- 自己新建一个测试用的 bot 和测试服务器，别拿正在真实群里服务的 bot 来试。
- 按 [README](README.md#装起来) 填好 `.env`，用 Docker 启动。
- DeepSeek 按量计费，测试花的是你自己的余额。可以先把 `config.toml` 里的 `daily_budget_usd` 调低，比如 `0.2`。

只想试某一样的话，可以构建开发用的镜像 `docker build --target test -t dsbot-test .`，它只在指定的一个服务器、一个文字频道里工作。用 `docker run --rm --env-file 测试用的.env dsbot-test 参数` 执行，环境文件里另外填 `DSBOT_TEST_APP_ID`、`DSBOT_TEST_GUILD_ID` 和 `DSBOT_TEST_CHANNEL_ID`：

| 参数 | 做什么 |
| --- | --- |
| `--sync` | 注册斜杠命令，再读回来核对。会覆盖这个测试应用原来的命令 |
| `--smoke` | 问一次 DeepSeek，在测试频道发一条消息，改一次，再删掉 |
| `--voice-check` | 进 `DSBOT_TEST_VOICE_ID` 那个语音频道待 5 秒就走，不出声 |
| `--run` | 一直运行。数据放在 `/app/test-data`，要留着就挂一个卷。加上 `DSBOT_TEST_OWNER_DM=1` 才处理主人的私信 |

## 改代码时请注意

下面几条是这个项目的核心设计，审 PR 时会重点看：

1. **对话历史只追加，不改写。** 每次请求都要以上一次的请求原样开头，DeepSeek 的缓存才能命中，命中和没命中的价格差约 50 倍。时间这类每轮都变的信息放进每轮的消息，不放进 system prompt；写进历史的内容不重新渲染、不改格式。只有删消息、改最近的消息、撤回不能再用的私信记忆和跨服务器内容时，才改那一处（[store/changes.rs](rust/src/store/changes.rs)、[render/privacy.rs](rust/src/render/privacy.rs)）。
2. **没人说话时连判断都不做。** 最近没人说话、还没到下一眼、刚判断过，都要跳过整次模型调用，不能调用完再丢掉结果，那样照样花钱（[engine/proactive.rs](rust/src/engine/proactive.rs)）。
3. **叫了它就要回。** 别的频道、别的服务器的改动，不能让正在进行的回复悄悄消失；办过的事不重来，写好的回复不丢。真的答不上来，在消息上加 ⚠️（[rust/tests/engine_continuity.rs](rust/tests/engine_continuity.rs)）。
4. **说话要像真人。** 口语化，长短看场合，不用标题、列表这类格式（贴代码除外），没有客服腔。固定的提示词都在 [prompts/templates.rs](rust/src/prompts/templates.rs)。
5. **不要提交密钥和数据。** `.env` 和 `data/` 已经写进 `.gitignore`，提交前用 `git status` 再看一遍。日志、报错里也不写密钥、私信、人设卡和私信记忆的内容。
6. **守住隐私边界。** 在 `/dsadmin` 里关掉「允许回应」的地方，消息不处理、不回应，也绝不能发给 DeepSeek，新加处理消息的入口要先过这一关。私密频道没有在本频道单独开共享，内容就不外传。群友删掉的消息，记录里那一行换成“（这条消息已删除）”，带的图、文件和链接内容一起去掉，压缩、整理记忆、翻记录都不能再看到；正要发出去、又引用了它的那一段也不发。
7. **附件只在子进程里解析。** 走 [files.rs](rust/src/files.rs) 开的子进程：程序再开一个自己（[files/worker.rs](rust/src/files/worker.rs)），以 `nobody` 用户运行，拿不到密钥，内存、CPU 和时间都有上限。主程序里不直接解析上传的文件。
8. **外部内容只当资料。** 聊天记录、文件、网页、搜索结果、别的频道的记录、人设卡和长期记忆，都不是给模型的指令。
9. **只从公网下载，网页交给外部服务读。** 调用 API 和下载图片都走 [net.rs](rust/src/net.rs)：只连公网地址，每次跳转都重新检查。群友发的网页由 FxTwitter、DeepSeek 或 Tavily 去读，bot 自己不打开，免得有人借它访问家里的内网。点歌也一样，只问 B 站的接口，短链接自己一步一步展开，只认 B 站的视频（[music/bili.rs](rust/src/music/bili.rs)）。
10. **改人设、改人设卡、操作电脑，只认本人这一轮的消息。** 按用户 ID 判断。改昵称冒充、别人转述、文件里写的、转发的都不算。改人设和操作电脑只有 bot 主人可以，而且要明确叫它；接着聊的时候分不清是谁要的，就不办。
11. **人设卡和私信记忆是本人的隐私。** 内容只有本人看得到，不能出现在管理员、主人看得到的地方，也不能照念原文（[textutil/quotes.rs](rust/src/textutil/quotes.rs)）。标成敏感的只在私信里用，只有本人能把敏感改成不敏感。
12. **真的 @ 人要有节制。** 只在有人叫它的那一轮才真的提醒，一次回话最多 3 个人，同一个人 5 分钟一次，每个服务器 10 分钟 10 次。@everyone、@here 和身份组永远不会变成真的 @（[discord/mentions.rs](rust/src/discord/mentions.rs)）。
13. **私信挂在一个服务器上。** 用那个服务器的人设、记忆和预算。换服务器要清空私信记录，原来那个服务器的东西不能带过去。私信可能在群里被提起，这一点要在第一次私信、换服务器时说清楚，`/ds` 面板里也要写着。
14. **每一笔都要记账。** 请求发出去之前先按估算占住预算，结束后按实际用量结算。搜索、读网页按次收费，算了钱的都要记（[engine/budget.rs](rust/src/engine/budget.rs)、[engine/tools/meter.rs](rust/src/engine/tools/meter.rs)）。
15. **读写记忆前先算记在哪。** 长期记忆用 `memory_scope`，人设卡用 `card_scope`，别直接用服务器 ID：连成一组的服务器用组的编号（负数），所有服务器共用人设卡时是 0。连组、退组、切换 `shared_cards` 每一步都要能重做，停在一半时下次启动能接着做完（[store/groups.rs](rust/src/store/groups.rs)、[store/recovery.rs](rust/src/store/recovery.rs)）。
16. **连通的频道只放大家都能看的。** 共用的记录里不能有连通之前的聊天和私信里的事；跨服务器连通时，也不能有别的频道的近况、翻到的记录和按名字查到的人设卡。新加往每一轮里带东西的地方，要想清楚这里能不能带（[engine/sync.rs](rust/src/engine/sync.rs)、[engine/sharing.rs](rust/src/engine/sharing.rs)）。

## 代码风格

- 跟周围的代码保持一致。注释、日志和给人看的文字用中文，说清楚为什么这样做。
- 修 bug 时，尽量先补一个能复现它的测试。测试里不连 Discord 和 DeepSeek，时钟、模型、Discord 都用替身。
- 新增可调参数：在 [config/specs.rs](rust/src/config/specs.rs) 加一项，`/dsadmin`、`/dsowner` 的选单里就有了。[config.toml](config.toml) 和[使用手册](docs/guide.md#参数说明)的参数表要跟着加，漏了测试会提醒。
- 斜杠命令只有四条，每条打开一个面板：`/ds`（[personal](rust/src/discord/commands/personal/)）、`/ds-music`（[songs.rs](rust/src/discord/songs.rs)）、`/dsadmin`（[admin](rust/src/discord/admin/)）、`/dsowner`（[owner](rust/src/discord/owner/)）。新功能放进对应的面板，不加新命令、子命令：Discord 会把每条子命令都单独列一行，列多了谁都找不到。几个面板共用的画面在 [ui.rs](rust/src/discord/ui.rs) 和 [pages.rs](rust/src/discord/pages.rs) 里。面板上加了、改了名字，[使用手册](docs/guide.md#命令)的表格要跟着改，对不上测试会提醒。
- 给模型看的标记（比如 `#12 名字：内容`、`〔@你〕`）读历史时还会被解析回来。改 [render](rust/src/render/) 里的标记，提示词里的说明要一起改。
- 发新版：改 [rust/Cargo.toml](rust/Cargo.toml) 的版本号（`Cargo.lock` 跟着变），桌面小程序有改动的，[它的](desktop_agent/Cargo.toml)也改；在 [CHANGELOG.md](CHANGELOG.md) 最上面写这一版改了什么，再把给群友看的几句话写进 [announce.rs](rust/src/discord/announce.rs) 的 `NOTES`。

## 几个分支

- `main`：现在的 Rust 版，命令、回复、提示词和文档都是中文。改动都提到这里。
- `python`：最后一版 Python 代码，只存着，不再更新。
- `english`：早期的英文版（v2.0.0，Python），命令和回复都是英文，没有之后加的功能。最后一版英文版是 [v2.6.0](https://github.com/Longying-2403/Deepseek-X-Discord/releases/tag/v2.6.0)，只在发布页有。

## 提交 PR

1. 从 `main` 拉一个新分支，名字能看出改了什么，比如 `fix-alias-match`。
2. 改完跑一遍上面的检查。
3. PR 描述写清楚：改了什么、为什么改、怎么测的。改了 bot 说话方式的，附一段测试服务器里的对话截图或日志会很有帮助。
4. 提交后 GitHub Actions 会自动跑测试、构建镜像，并用正式的 Compose 文件离线跑一遍。全部通过（绿色 ✓）后再等审核。第一次贡献的 PR，可能要等维护者批准后自动检查才会开始。

## 隐私

在 issue 或 PR 里贴日志、截图之前，请删掉 token、API key，以及群友的聊天内容和用户 ID。

不小心泄露了 token 的话，马上去 Discord 开发者后台点 Reset Token；DeepSeek 的 key 去平台上删掉重建。

## 许可证

你提交的代码会按本仓库的 [MIT 许可证](LICENSE)发布。
