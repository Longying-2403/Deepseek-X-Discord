# NAS 上部署和回退 Rust Bot

[迁移记录](RUST_MIGRATION.md)列出了各阶段的功能和测试。原有 `docker-compose.yml` 单独使用时继续运行 Python。加上 [Rust 覆盖文件](docker-compose.rust.yml) 后，同一服务改用 `dsbot --serve`，保留原有配置、挂载和 45 秒停止窗口。两个版本不能同时使用同一 Bot 账号或目录。

## 选择启动方式

| 命令 | 连接与数据范围 |
| --- | --- |
| `--check` | 离线检查配置范围、路径布局、解析子进程、内存三库和命令清单，并说明点歌能不能用。不验证网络、凭据或磁盘库 |
| `--init-data` | 仅供全新部署。先建空的 `./data` 目录。任一配置库已存在就退出 |
| `--migrate` | 离线检查并升级已有三库，执行启动恢复和隐私清理。会写入数据 |
| `--rehearse` | 使用与正式部署相同的数据挂载，限定一个测试应用、服务器和文字频道。关闭私信、桌面、语音、自动命令同步 |
| `--serve` | 正式服务。核对应用身份后接入已加入的服务器。按原有设置和成员资格处理私信，按 `sync_commands_on_start` 同步命令。控制命令只注册到已加入的控制服 |

P8、P9 的 `--run`、`--smoke`、`--voice-check` 与 `--sync` 仍供[独立测试应用](RUST_MIGRATION.md)使用。裸二进制不带参数时执行 `--check`。镜像的 `deployment` 阶段默认执行 `--serve`，需要挂载配置。默认构建的 `test` 阶段只做自检。

## 切换前核对

- 原有 `.env` 保留。正式服务另填 `DSBOT_APP_ID`，值为 Discord 应用 ID。不要混用 `DSBOT_TEST_APP_ID` 等测试范围变量。不要提交、打包或打印凭据。
- 镜像里带着 Python 版的代码，`python -m dsbot` 的 `--test-search`、`--test-link` 和 `--test-image` 照样能用，用来确认密钥和网络。不要用它启动 Python 版。
- `config.toml` 只读挂到 `/app/config.toml`。三库和两个表情包目录都要位于挂载的 `/app/data` 下，默认的 `data/...` 路径可直接使用。数据库路径不允许重叠或经过链接。旧版若只有一两个库，应先用对应 Python 版本在副本中补齐，核对后再升级。
- 旧版默认容器写出的数据库通常只有 root 能读写。部署镜像沿用该身份，Compose 只保留四项权限。SETUID、SETGID 用来给子进程降权，KILL 用来停掉超时的子进程，DAC_OVERRIDE 用来写不属于 root 的数据目录，NAS 上的文件夹多半属于自己的帐号。文件解析和语音子进程会切换到 65534，切换后没有这些权限。自行调整运行用户时，应先在副本核对文件属主和目录权限。
- Rust 暂不支持 `DISCORD_PROXY`，检测到会停止启动。需要代理的环境应继续使用 Python。
- `/dsadmin` 每次都核对使用者本人的「管理服务器」权限。在 Discord 的「整合」页面把它开放给别的身份组不会生效。
- 桌面操作比 Python 版严格。主人的一条私信只办一件事，要直接说出动作和目标，比如「帮我打开 Steam」。
- 可选桌面控制沿用 `DESKTOP_TOKEN` 和 `desktop_port`。只在可信网络映射端口，令牌至少 16 个字符。正式运行时仍需服务器允许私信、桌面操作和主人当轮授权。演练不会监听桌面端口。
- 点歌沿用 `[bot].music`，默认开，只放 B 站的视频，不需要另外设置。音频临时存在 `data/music-cache`，放完就删，每次启动时清空。Bot 在语音频道需要「连接」和「说话」权限。更新 yt-dlp 要用 `rust_bot build --no-cache dsbot` 重新构建，再用 `rust_bot up -d dsbot` 换上新镜像。

## 自检和启动故障

- `--check` 先按配置的路径名检查冲突。三库、各库的 `-wal`、`-shm`、`-journal` 文件和两个表情包目录必须在 `data` 内，路径不能重合或互相嵌套。此步骤不会新建数据目录或数据库。挂载、链接、文件类型、独占锁及三库完整性留给实际打开数据目录的步骤核验。
- 配置值不合法时按报错的字段修改 [config.toml](config.toml)。文件和模型请求超时须大于零且最多 3600 秒，模型重试最多 10 次，文件和图片大小上限分别为 100 MiB 和 20 MiB。完整范围见[字段检查](rust/src/config/validate.rs)。
- `--serve` 按全局和每个已加入的控制服分别同步。网络故障、HTTP 408、429 或 5xx 时，写入和回读各最多重试一次。写入失败时，只有回读确认现有命令的范围、权限和参数仍兼容才继续运行。命令缺项或缺少私信入口时会提示同步未完成。回读暂时失败时须有已核验的完整写入回执。无法确认身份、权限或命令范围时停止启动。测试入口的 `--sync` 始终要求写入和完整回读均成功。
- `--serve` 绑定桌面端口失败时会重试一次，再次失败就记录故障，本次不开桌面操作。点歌的辅助进程启动失败时，日志和 `/dsadmin 状态` 写明原因，本次不开点歌。运行中途退出的会自动重启。桌面令牌过短或数据库校验失败仍会阻止启动。
- 运行日志写明每一轮说了什么、用量和花费、断线重连和出错原因，详细程度由 `[bot].log_level` 决定。私信、人设卡和私信记忆的内容不写进日志。

## 构建和备份

从 Python 版升级时，先把 `rust` 分支的 `rust/`、`dsbot/`、`tools/`、`requirements.txt`、`.dockerignore` 和 `docker-compose.rust.yml` 复制进原来的项目目录。`.env`、`config.toml`、`docker-compose.yml` 和 `data/` 用自己原来的，不要拿仓库里的覆盖。尤其是 `config.toml`，其中 `shared_cards` 和仓库默认值不同时，启动会按新的值合并或拆开所有人的人设卡。新版多出来的设置项不写就用默认值。

以下命令在 NAS 项目根目录执行，使用 Docker Compose v2。示例按已有 Python 实例升级编写。先构建，再安排停机。首次安装只需构建、自检、配置身份、执行 `rust_bot run --rm --no-deps dsbot --init-data` 和启动。

```sh
set -eu
umask 077
rust_bot() {
  docker compose -f docker-compose.yml -f docker-compose.rust.yml "$@"
}
rust_bot build dsbot
rust_bot run --rm --no-deps dsbot --check

old=$(docker compose ps -q dsbot)
test -n "$old"
stamp=$(date +%Y%m%d-%H%M%S)
docker image tag "$(docker inspect -f '{{.Image}}' "$old")" "dsbot-python:before-$stamp"
docker compose stop -t 45 dsbot
test "$(docker inspect -f '{{.State.Running}}' "$old")" = false

mkdir -p snapshots
snapshot() {
  docker run --rm --network none --read-only --security-opt no-new-privileges \
    -v "$PWD/data:/source:ro" -v "$PWD/snapshots:/snapshots" \
    --entrypoint python dsbot-rust:local -I -B /app/tools/rust_migration.py "$@"
}
snapshot backup /source "/snapshots/before-$stamp"
snapshot verify "/snapshots/before-$stamp"
snapshot restore "/snapshots/before-$stamp" "/snapshots/trial-$stamp"
printf '记录本次回退编号 %s\n' "$stamp"
```

[备份工具](tools/rust_migration.py)复制整个目录，在私有副本内合并 SQLite 日志，检查数据库和文件清单。核对三个配置库均已包含。恢复目标必须是尚不存在的新目录。快照未加密，含聊天和记忆数据，限制访问并另存受保护的备份。另行保留原配置和凭据。只读挂载不能阻止其他进程写入源目录，操作前仍需停服。

## 先在副本演练

```sh
docker run --rm --network none --read-only --cap-drop ALL \
  --cap-add SETUID --cap-add SETGID --cap-add KILL --cap-add DAC_OVERRIDE --security-opt no-new-privileges -v "$PWD/config.toml:/app/config.toml:ro" \
  -v "$PWD/snapshots/trial-$stamp:/app/data" dsbot-rust:local --migrate
```

核对三库、设置、历史、记忆、表情包、费用和提醒。结果未知的提醒标记为待核对，不自动重发。重复升级应能完成。离线演练可以使用受保护的生产副本，联网验收只使用独立测试账号和测试数据。

模型请求交给 HTTP 客户端时会生成一笔 `usage.outcome='uncertain'` 的估算，计入预算。收到用量后更新同一行。关停后若仍有待核对估算，可按时间、服务器、频道和请求类型与服务商记录核对。该标记无法证明服务商已收到请求或实际扣费。重启不会补发请求或重复记账。

联网演练时，在独立项目目录准备测试账号专用的环境文件，除常规 Bot 变量外指定 `DSBOT_TEST_APP_ID`、`DSBOT_TEST_GUILD_ID`、`DSBOT_TEST_CHANNEL_ID`。此模式会真实处理该频道的消息和提醒。先停用相同测试账号的其他实例。

```sh
docker run -d --name dsbot-rehearsal --stop-timeout 45 --read-only \
  --cap-drop ALL --cap-add SETUID --cap-add SETGID --cap-add KILL --cap-add DAC_OVERRIDE \
  --security-opt no-new-privileges --tmpfs /tmp:rw,noexec,nosuid,size=64m --env-file .env \
  -v "$PWD/config.toml:/app/config.toml:ro" -v "$PWD/data:/app/data" \
  dsbot-rust:local --rehearse
docker logs dsbot-rehearsal
# 看到“已登录”并完成测试后再停机
docker stop -t 45 dsbot-rehearsal
docker inspect -f '{{.State.ExitCode}}' dsbot-rehearsal
docker logs --tail 5 dsbot-rehearsal
```

## 正式切换

确保已通过需要的功能验收，旧实例仍处于停止状态。若期间重启过 Python，先重新停服并制作最新快照。

```sh
rust_bot run --rm --no-deps dsbot --migrate
rust_bot up -d --no-build --force-recreate dsbot
rust_bot logs --tail 30 dsbot
```

确认日志里有“已登录”，各控制服的命令、私信来源、费用和提醒正常。运行期间继续用 `rust_bot` 管理服务。重新创建服务时漏掉覆盖文件可能切回 Python。Rust 在数据目录上取得互斥锁，只约束使用同一机制的 Rust 实例。收到 SIGTERM 或 Ctrl+C 后停止接收新事件，等待已提交的发送回执，同时退出语音，最后关闭三库。内部关停时限为 40 秒，Compose 给 45 秒。若关停超时或退出码非零，先核对费用和提醒。

## 回退

先停 Rust 并再次备份当前数据。优先让原镜像使用已验证兼容的当前数据，以保留升级后的消息。恢复切换前的快照会丢失之后的新增记录，也可能重新出现已经撤回的内容或已投递的提醒。必须先离线核对这些差异。

```sh
rust_bot stop -t 45 dsbot
snapshot backup /source "/snapshots/after-$stamp"
snapshot verify "/snapshots/after-$stamp"
docker compose -f docker-compose.yml -f - up -d --no-build --force-recreate dsbot <<EOF
services:
  dsbot:
    image: dsbot-python:before-$stamp
EOF
docker compose logs --tail 30 dsbot
```

如当前数据不兼容，保持两个服务都已停止，用 `snapshot restore "/snapshots/before-$stamp" "/snapshots/rollback-$stamp"` 导出到新目录。完成差异核对后，把回退配置中 `/app/data` 的挂载源改为该恢复目录。保留当前数据与新快照，确认恢复成功前不要覆盖任何目录。
