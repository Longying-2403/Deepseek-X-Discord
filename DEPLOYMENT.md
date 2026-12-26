# 部署、升级和备份

第一次装看 [README](README.md#装起来)。这里写装好以后的事。命令都在项目文件夹里执行，NAS 上一般要在 `docker` 前面加 `sudo`。

[更新到新版本](#更新到新版本) · [从 Python 版升级](#从-python-版升级) · [备份](#备份) · [还原](#还原) · [启动不了时](#启动不了时) · [其他启动方式](#其他启动方式)

## 更新到新版本

先看[更新记录](CHANGELOG.md)里的“升级须知”，再[备份](#备份)一次。

```sh
git pull
docker image tag "$(docker inspect -f '{{.Image}}' dsbot)" dsbot:before
docker compose build
docker compose run --rm --no-deps dsbot --check
docker compose up -d
docker compose logs --tail 30 dsbot
```

- 构建时旧版照常在跑，最后一步才换上新版，中间停十几秒。
- `.env` 和 `data/` 不会动。`config.toml` 里没写的新设置用默认值。你改过 `config.toml` 或 `docker-compose.yml`、而新版也改了同一个文件时，`git pull` 会停下来，照它的提示把两边的改动合到一起。
- 数据库要升级的话，启动时自动做。
- 日志里看到 `dsbot 新版本号（Rust）启动中` 和 `已登录` 就好了。

新版有问题，先换回刚才那份旧镜像：

```sh
docker compose -f docker-compose.yml -f - up -d --no-build <<'YAML'
services:
  dsbot:
    image: dsbot:before
YAML
```

## 从 Python 版升级

4.0.0 起换成了 Rust 版。聊天方式、命令、设置和数据库都沿用原来的，设置、聊天记录、人设卡、记忆、提醒和花费记录直接接着用。

**先看这三处不一样，有用到的再决定要不要换：**

| 你在用的 | 新版 |
| --- | --- |
| 连 Discord 走代理（`DISCORD_PROXY`） | 不支持。`.env` 里填着它就不启动，不用代理的话把它留空 |
| 在“服务器设置 → 整合”里把 `/dsadmin` 开放给别的身份组 | 不生效，用的人自己要有「管理服务器」权限 |
| 私信里叫它操作电脑 | 一条消息只办一件事，要直接说，比如“帮我打开 Steam” |

**步骤：**

1. 停下旧版，把整个项目文件夹另存一份，有问题可以随时回到这一份：

   ```sh
   docker compose stop
   cp -a "$PWD" "$PWD-python"
   ```

2. 换上新代码。用 git 下载的，执行 `git pull`。直接放文件的，先删掉旧的 `dsbot` 文件夹、`requirements.txt` 和 `requirements-dev.txt`，再把新版的全部文件放进来，**`.env`、`config.toml` 和 `data/` 留自己原来的**。`docker-compose.yml` 要换成新的，以前为桌面操作打开过 `ports:` 的，在新文件里再打开一次。

   > `config.toml` 里的 `shared_cards` 尤其不要被覆盖。它和原来的值不一样时，启动时会把所有人的人设卡合并或者拆开。

3. 构建、检查、启动：

   ```sh
   docker compose build
   docker compose run --rm --no-deps dsbot --check
   docker compose up -d
   docker compose logs --tail 30 dsbot
   ```

   不要执行 `--init-data`，那是给全新安装用的。同一个 bot 账号和同一份 `data/`，不能新旧两版一起跑。

看到 `已登录` 以后，用 `/dsadmin 状态`、`/ds-dm 状态` 看看设置和记忆在不在。以前用 `python -m dsbot` 跑的检查，现在是 `docker compose run --rm --no-deps dsbot --check`；`--test-search`、`--test-link`、`--test-image` 没有了，在 Discord 里叫它搜一次、打开一个链接、找一张图就能确认。

**想换回 Python 版**：停下新版，到第 1 步另存的那份文件夹里 `docker compose up -d --build`。那份里的数据停在升级之前，要保留升级以后的聊天，就把新版的 `data/` 复制过去再启动；3.0.7 试过能直接用，更早的版本没有试过。

## 备份

聊天记录、设置、人设卡、记忆、提醒和表情包都在 `data/` 里。bot 停下来以后再备份，才不会备到写了一半的数据：

```sh
mkdir -p snapshots
stamp=$(date +%Y%m%d-%H%M%S)
snapshot() {
  docker compose run --rm --no-deps -v "$PWD/snapshots:/snapshots" dsbot "$@"
}
docker compose stop dsbot
snapshot --backup /app/data "/snapshots/$stamp"
snapshot --verify "/snapshots/$stamp"
docker compose up -d
```

它会检查每个数据库是不是完好、每个文件有没有抄对，全部没问题才留下这一份。`.env` 和 `config.toml` 不在 `data/` 里，要另外存一份。备份没有加密，里面有聊天内容，放在只有你能看的地方。

用 Hyper Backup 之类的工具备份整个项目文件夹也行，同样要先停下 bot。用过[服务器组](docs/guide.md#跨频道记忆)的，三个数据库要用同一时刻的一起还原，不能只换其中一个。

## 还原

先停下 bot，把备份导出成一个新文件夹，再换掉现在的 `data/`。上面的 `stamp` 换成要还原的那一份，`snapshot` 照上面的重新定义一次：

```sh
docker compose stop dsbot
snapshot --restore "/snapshots/$stamp" "/snapshots/data-$stamp"
mv data "data-old-$(date +%Y%m%d-%H%M%S)"
mv "snapshots/data-$stamp" data
docker compose up -d
```

还原以后，备份之后的聊天和记忆就没有了，那之后撤回过的消息、已经发过的提醒也可能重新出现。原来的 `data-old-…` 先留着，确认没问题再删。

## 启动不了时

先看 `docker compose logs --tail 50 dsbot`。

| 日志里写着 | 怎么办 |
| --- | --- |
| 缺少环境变量 | `.env` 里那几项没填。改完用 `docker compose up -d --force-recreate` |
| 请检查 DISCORD_TOKEN | Token 不对，到开发者后台重新生成一个。填了 `DSBOT_APP_ID` 的话，看看是不是另一个应用的 |
| 请核对 Message Content Intent | 开发者后台 → Bot → 打开 Message Content Intent |
| 首次建库请使用 --init-data | `data/` 里没有数据库。全新安装就执行 `docker compose run --rm --no-deps dsbot --init-data`；本来有数据的，是文件夹放错了位置，别急着建新的 |
| 无法独占数据目录 | 另一个 bot 正在用这份 `data/`，先把它停掉 |
| 打不开 data/…，请核对属主和权限 | `docker-compose.yml` 里 `cap_add` 那四项要都在 |
| config.toml 里 … 只能填 … | 照它说的改那一项 |
| 不支持 DISCORD_PROXY | 把 `.env` 里的 `DISCORD_PROXY` 清空 |
| DESKTOP_TOKEN 太短 | 至少 16 个字符；不用桌面操作就清空 |

点歌用不了、桌面操作的端口被占，都不影响启动，日志里会写原因。日志里不会写私信、人设卡和私信记忆的内容。嫌日志太多，把 `config.toml` 里的 `log_level` 改成 `"WARNING"`，只写警告和出错。

## 其他启动方式

`docker compose up` 用的是 `--serve`。下面几种用 `docker compose run --rm --no-deps dsbot 参数` 执行：

| 参数 | 做什么 |
| --- | --- |
| `--check` | 离线检查配置、读附件和点歌要用的东西、命令清单。不连 Discord，也不碰数据库 |
| `--init-data` | 全新安装时建好空的数据库。已经有数据库就停下，不会覆盖 |
| `--migrate` | 只升级和检查数据库，做完就退出。平时不用，`--serve` 启动时会自动做 |
| `--backup`、`--verify`、`--restore` | 备份、核对和还原整个数据文件夹，见[备份](#备份) |
| `--rehearse` | 演练：和正式运行一样，但只在指定的一个应用、一个服务器、一个文字频道里工作，不开私信、桌面操作和语音。要设好 `DSBOT_TEST_APP_ID`、`DSBOT_TEST_GUILD_ID`、`DSBOT_TEST_CHANNEL_ID`，用另一个 bot 账号和另一份 `data/` |

开发时还有几种只在测试频道里用的方式，见 [CONTRIBUTING](CONTRIBUTING.md#在本地跑起来)。
