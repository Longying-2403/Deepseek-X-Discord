"""启动入口：python -m dsbot [--config config.toml] [--check]"""

from __future__ import annotations

import argparse
import json
import logging
import os
import sys

from . import __version__
from .config import Secrets, load_config, load_secrets, unknown_note


def _load_dotenv() -> None:
    try:
        from dotenv import load_dotenv
    except ImportError:
        return
    load_dotenv()


def check_files() -> bool:
    """读文件需要的组件：真的开一个解析子进程读一个小 Word 文件。"""
    import asyncio
    import io
    import zipfile

    ok = True
    try:
        import pypdf

        print(f"✓ PDF 支持：pypdf {pypdf.__version__}")
    except ImportError:
        print("✗ 没装 pypdf，读不了 PDF（pip install -r requirements.txt）")
        ok = False

    from .files import _child_user, _probe, read_file

    xml = (
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        "<w:body><w:p><w:r><w:t>自检</w:t></w:r></w:p></w:body></w:document>"
    )
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("word/document.xml", xml)
    result = asyncio.run(read_file(buf.getvalue(), "check.docx", None, 100))
    if result.text == "自检":
        print("✓ 文件解析子进程正常")
        # 读文件时子进程只先导入那种文件用得到的库（读上面那个 Word 文件一个都不用）：读 PDF、猜文本编码、缩页面图要用的
        # 那几个它导入得了没有，另外开一个不带文件的子进程（全部导入）看一下
        if asyncio.run(_probe(_child_user())) != "ok":
            print("✗ 文件解析子进程导入不了要用的库（pypdf、charset_normalizer、Pillow）：PDF、不是 UTF-8 的文本可能读不了")
            ok = False
    else:
        print(f"✗ 文件解析子进程出问题：{result.error or result}")
        ok = False
    if hasattr(os, "geteuid") and os.geteuid() == 0:
        if _child_user():
            print("✓ 解析子进程以 nobody 用户运行，读不到 token 和 API key")
        else:
            print("! 解析子进程没法降成 nobody（bot 的代码或装的库别的用户读不到），会以 root 运行")
    return ok


def check(config_path: str) -> int:
    """离线自检：配置能不能读、斜杠命令定义是否合法（不连 Discord、不花钱）。"""
    from .discord_app import DSBot
    from .ledger import Ledger
    from .llm import DeepSeekClient
    from .settings import Settings
    from .store import Store

    cfg = load_config(config_path)
    print(f"dsbot {__version__}")
    print(f"✓ 配置文件 {config_path} 读取成功，模型：{cfg.deepseek.model}")
    note = unknown_note(cfg)
    if note:
        print(f"! {note}")
    ok = True
    try:
        secrets = load_secrets()
        control = "、".join(str(g) for g in secrets.control_guild_ids) or "未设置"
        print(f"✓ .env 已填写（OWNER_ID={secrets.owner_id}，CONTROL_GUILD_ID={control}）")
    except SystemExit as exc:
        print(f"✗ {exc}")
        ok = False
        secrets = Secrets("x", "x", 0, control_guild_ids=(1,))
    if not check_files():
        ok = False
    from .dstools import tools_base

    base = tools_base(cfg.deepseek.base_url)
    backup = "，没搜到、出错了改用 Tavily" if secrets.tavily_api_key else ""
    print(f"✓ 联网搜索：DeepSeek 的 Search 接口（{base}/v1/tools/search）{backup}。想实际搜一次试试：python -m dsbot --test-search 关键词")
    backup = "，读不了改用 Tavily" if secrets.tavily_api_key else ""
    print(f"✓ 读链接：推文走 FxTwitter，网页走 DeepSeek 的 Fetch 接口（{base}/v1/tools/fetch）{backup}。"
          "想试试：python -m dsbot --test-link 网址")
    if secrets.tavily_api_key:
        print("✓ 上网找图：Tavily。想试试：python -m dsbot --test-image 关键词")
    else:
        print("! 没填 TAVILY_API_KEY：不能上网找图（表情包库照常能用）；DeepSeek 搜不到、打不开的网页也没有备用的")
    from .music import missing_parts

    if str(cfg.bot.music).strip().lower() in ("false", "0", "no", "off", ""):
        print("· 点歌：config.toml 里关掉了（[bot] music = false）")
    elif missing := missing_parts():
        print(f"! 点歌用不了：{missing}")
    else:
        how = "DeepSeek 的搜索" + ("，找不到再用 Tavily" if secrets.tavily_api_key else "") + "，最后用 B站自己的搜索"
        print(f"✓ 点歌：yt-dlp、ffmpeg、语音库都在（只能放 B站的；按歌名找歌先用 {how}）")
    port = int(cfg.bot.desktop_port or 0)
    if not secrets.desktop_token:
        print("· 桌面操作：没填 DESKTOP_TOKEN，不开（可选）")
    elif port <= 0:
        print("· 桌面操作：config.toml 里 desktop_port = 0，不开")
    elif len(secrets.desktop_token) < 16:
        print("! 桌面操作：DESKTOP_TOKEN 太短，至少 16 个字符（电脑上的小程序也不认）")
    else:
        print(f"✓ 桌面操作：电脑上的小程序连端口 {port}（docker-compose.yml 里要开这个端口）")
    from .memes import MemeLibrary

    memes = MemeLibrary(cfg.bot.meme_dir, cfg.bot.server_meme_dir, max_bytes=cfg.engine.image_max_bytes)
    shared = memes.names(0) if os.path.isdir(cfg.bot.meme_dir) else []
    print(f"✓ 通用表情包库 {cfg.bot.meme_dir}/：{len(shared)} 张" if shared else f"· 通用表情包库 {cfg.bot.meme_dir}/ 还是空的（可选）")

    from .memory import CardStore, MemoryStore

    for label, path in (("聊天记录", cfg.bot.database), ("人设卡", cfg.bot.cards_database), ("长期记忆", cfg.bot.memory_database)):
        state = "已有" if os.path.exists(path) else "第一次启动时新建"
        print(f"· {label}存在 {path}（{state}）")
    if cfg.bot.shared_cards:
        print("· 人设卡：每个人在所有服务器共用一张（[bot] shared_cards = true；刚改的话，启动时会把各服务器的卡并成一张）")
    else:
        print("· 人设卡：每个服务器一张，连成服务器组的共用一张（[bot] shared_cards = false）")
    store = Store(":memory:")
    bot = DSBot(
        cfg,
        secrets,
        store,
        Settings(cfg.defaults, store),
        Ledger(store, cfg.bot.timezone),
        DeepSeekClient(api_key="x", base_url=cfg.deepseek.base_url, model=cfg.deepseek.model),
        cards=CardStore(":memory:"),
        memory=MemoryStore(":memory:"),
    )
    groups = [(None, bot.tree.get_commands())]
    if secrets.control_guild_ids:  # 填了几个服务器都是同一份命令：查第一个就行
        import discord

        first = secrets.control_guild_ids[0]
        groups.append((first, bot.tree.get_commands(guild=discord.Object(id=first))))
    for guild_id, commands in groups:
        for command in commands:
            payload = command.to_dict(bot.tree)
            json.dumps(payload, ensure_ascii=False)
            subs = [opt["name"] for opt in payload.get("options", [])]
            where = "全局" if guild_id is None else f"CONTROL_GUILD_ID 里的 {len(secrets.control_guild_ids)} 个服务器"
            print(f"✓ /{payload['name']}（{where}）：{' '.join(subs)}")
    print("自检完成。" if ok else "自检失败，请检查上方标有 ✗ 的项目。")
    return 0 if ok else 1


def test_search(config_path: str, query: str) -> int:
    """用 .env 里的 key 真的搜一次（花一点点钱），确认联网搜索能用。"""
    import asyncio

    from .dstools import DeepSeekTools
    from .net import HttpClient
    from .search import SearchError, WebSearch
    from .tavily import Tavily

    cfg = load_config(config_path)
    secrets = load_secrets()

    async def run():  # type: ignore[no-untyped-def]
        http = HttpClient()
        try:
            tavily = Tavily(http, secrets.tavily_api_key) if secrets.tavily_api_key else None
            searcher = WebSearch(DeepSeekTools(http, secrets.deepseek_api_key, cfg.deepseek.base_url), tavily, tz=cfg.bot.timezone)
            return await searcher.search(query, max_chars=cfg.engine.search_max_chars)
        finally:
            await http.close()

    print(f"搜索「{query}」……")
    try:
        result = asyncio.run(run())
    except SearchError as exc:
        print(f"✗ 搜索失败：{exc}")
        return 1
    print(f"✓ 用 {result.provider} 搜到了：\n{result.summary}")
    for title, url in result.sources:
        print(f"  - {title} {url}")
    print(f"花费：约 ${cfg.pricing.search_cost(result.paid):.5f}（DeepSeek 按次收费，Tavily 用的是免费额度）")
    return 0


def test_link(config_path: str, url: str) -> int:
    """真的打开一个链接（推文走 FxTwitter，网页先用 DeepSeek 的 Fetch，花一点点钱），确认读链接能用。"""
    import asyncio

    from .dstools import DeepSeekTools
    from .links import LinkReader, openable
    from .net import HttpClient
    from .tavily import Tavily

    cfg = load_config(config_path)
    secrets = load_secrets()
    if not openable(url):
        print("✗ 这个网址不会被打开（图片、视频、Discord 自己的链接、内网地址之类）")
        return 1

    async def run():  # type: ignore[no-untyped-def]
        http = HttpClient()
        try:
            tavily = Tavily(http, secrets.tavily_api_key) if secrets.tavily_api_key else None
            tools = DeepSeekTools(http, secrets.deepseek_api_key, cfg.deepseek.base_url)
            reader = LinkReader(http, tavily, tz=cfg.bot.timezone, tools=tools)
            if not reader.readable(url):
                return None
            return await reader.read(url, max_chars=cfg.engine.link_max_chars, image_side=cfg.engine.image_max_side)
        finally:
            await http.close()

    print(f"打开 {url} ……")
    got = asyncio.run(run())
    if got is None:
        print("✗ 这个网址打不开")
        return 1
    if got.result.error:
        print(f"✗ {got.result.error}")
        return 1
    print(f"✓ {got.result.kind}「{got.title}」（{got.result.detail}）\n{got.result.text[:1500]}")
    if got.result.images:
        print(f"（附了 {len(got.result.images)} 张图）")
    return 0


def test_image(config_path: str, query: str) -> int:
    """真的找一次图（用掉 1 次 Tavily 额度），把候选图存到 data/找图测试/ 看看。"""
    import asyncio
    from pathlib import Path

    from .net import HttpClient
    from .pictures import PictureFinder
    from .tavily import Tavily, TavilyError

    cfg = load_config(config_path)
    secrets = load_secrets()
    if not secrets.tavily_api_key:
        print("✗ 上网找图要在 .env 里填 TAVILY_API_KEY")
        return 1

    async def run():  # type: ignore[no-untyped-def]
        http = HttpClient()
        try:
            finder = PictureFinder(
                http, Tavily(http, secrets.tavily_api_key), keep=cfg.engine.image_candidates, max_bytes=cfg.engine.image_max_bytes
            )
            return await finder.find(query)
        finally:
            await http.close()

    print(f"找「{query}」的图……")
    try:
        found = asyncio.run(run())
    except TavilyError as exc:
        print(f"✗ {exc}")
        return 1
    if not found:
        print("✗ 没找到能用的图")
        return 1
    out = Path("data") / "找图测试"
    out.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(out, 0o777)  # 测试用的图：NAS 上的账号看完能直接删
    except OSError:
        pass
    for i, picture in enumerate(found, 1):
        path = out / f"图{i}-{picture.filename}"
        path.write_bytes(picture.data)
        try:
            os.chmod(path, 0o666)
        except OSError:
            pass
        print(f"  图{i}：{picture.description or '（没有说明）'}（{picture.host}，{len(picture.data) // 1024} KB）→ {path}")
    print("✓ 找到了。真正聊天时，它会先看这几张、觉得合适才发。")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(prog="dsbot", description="DeepSeek 群友 Discord bot")
    parser.add_argument("--version", action="version", version=f"dsbot {__version__}")
    parser.add_argument("--config", default=os.environ.get("DSBOT_CONFIG", "config.toml"))
    parser.add_argument("--check", action="store_true", help="只做离线自检，不启动")
    parser.add_argument("--test-search", metavar="关键词", help="真的搜一次，确认联网搜索能用（花一点点钱）")
    parser.add_argument("--test-link", metavar="网址", help="真的打开一个链接，确认读链接能用（网页按次花一点点钱）")
    parser.add_argument("--test-image", metavar="关键词", help="真的找一次图，候选图存到 data/找图测试/（用掉 1 次 Tavily 额度）")
    args = parser.parse_args()
    _load_dotenv()

    if args.check:
        return check(args.config)
    if args.test_search:
        return test_search(args.config, args.test_search)
    if args.test_link:
        return test_link(args.config, args.test_link)
    if args.test_image:
        return test_image(args.config, args.test_image)

    cfg = load_config(args.config)
    logging.basicConfig(
        level=getattr(logging, cfg.bot.log_level.upper(), logging.INFO),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    logging.getLogger("discord").setLevel(logging.WARNING)
    logging.getLogger("dsbot").info("dsbot %s 启动中", __version__)  # 换了代码看日志就知道新版有没有生效
    note = unknown_note(cfg)
    if note:
        logging.getLogger("dsbot").warning(note)
    secrets = load_secrets()

    from .discord_app import DSBot
    from .ledger import Ledger
    from .llm import DeepSeekClient
    from .memory import CardStore, MemoryStore
    from .settings import Settings
    from .store import Store

    os.umask(0o077)  # 数据库里有聊天记录：新建的文件只给自己读写
    store = Store(cfg.bot.database)
    cards = CardStore(cfg.bot.cards_database)  # 人设卡、长期记忆各一个文件，方便备份、搬家
    memory = MemoryStore(cfg.bot.memory_database)
    bot = DSBot(
        cfg,
        secrets,
        store,
        Settings(cfg.defaults, store),
        Ledger(store, cfg.bot.timezone),
        DeepSeekClient(
            api_key=secrets.deepseek_api_key,
            base_url=cfg.deepseek.base_url,
            model=cfg.deepseek.model,
            timeout=cfg.deepseek.timeout_seconds,
            max_retries=cfg.deepseek.max_retries,
        ),
        cards=cards,
        memory=memory,
    )
    bot.run(secrets.discord_token, log_handler=None)
    return 0


if __name__ == "__main__":
    sys.exit(main())
