"""配置：.env 里的密钥 + config.toml 里的默认值 + 运行时可调参数的定义。"""

from __future__ import annotations

import math
import os
import re
import tomllib
import unicodedata
from dataclasses import dataclass, field, fields
from pathlib import Path
from typing import Any

from .pricing import Pricing


# ---------------------------------------------------------------------------
# 可调参数的定义
# level = "admin"：服务器管理员可以用 /dsadmin 改（服务器默认或单个频道）
# level = "owner"：只有你能改（config.toml 或 CONTROL_GUILD_ID 里那几个服务器的 /dsowner）
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Spec:
    key: str
    label: str  # 命令里显示的中文名
    kind: type  # bool / int / float / str
    level: str  # "admin" | "owner"
    help: str
    min: float | None = None
    max: float | None = None
    choices: tuple[str, ...] | None = None


_SPEC_LIST = [
    # —— 管理员 ——
    Spec("enabled", "允许回应", bool, "admin", "关掉后这里的消息它完全不看：不回 @、不主动说话，也不会发给 DeepSeek"),
    Spec("proactive", "主动发言", bool, "admin", "没被点名时，是否自己判断要不要说话"),
    Spec("check_minutes", "几分钟看一眼", int, "admin", "开了主动发言时，平时隔多久看一眼这个频道有没有新的聊天（填 5 就是每 5～8 分钟，随机）", 1, 720),
    Spec("follow", "聊起来就跟着", bool, "admin", "它开口了、或者有人叫了它之后，接着留意这里的聊天，有人说话就看要不要接；5 分钟没人说话、或者连着几次都没话说就回到平时"),
    Spec(
        "bubble", "冒泡", str, "admin",
        "这个频道安静久了，它自己冒个泡：说说大家感兴趣的新鲜事（多半是 X 上的）、打个招呼、提起以前聊过的事，也可能不说。"
        "关 / 低（安静 8～12 小时，一天最多 1 次）/ 中（4～6 小时，3 次）/ 高（2～3 小时，5 次）。只对本频道生效（见 /dsadmin 兴趣）",
        choices=("off", "low", "mid", "high"),
    ),
    Spec("quiet_seconds", "冷场秒数", int, "admin", "平时看一眼时，等多久没人说话、也没人在打字才判断（别人正说着不插话）", 5, 3600),
    Spec("max_wait_seconds", "最长等待秒", int, "admin", "平时看一眼时一直有人在说话：最多等多久也判断一次", 30, 86400),
    Spec("mention_rate_limit", "每人每分钟点名", int, "admin", "每个人每分钟最多能叫它几次", 1, 60),
    Spec("aliases", "别名", str, "admin", "消息里出现这些名字也算叫它，用逗号分隔，例如：DS,小D"),
    Spec("persona", "人设", str, "admin", "人设描述，留空用默认人设"),
    Spec("share_memory", "记忆共享", bool, "admin", "和别的也开了共享的频道互通记忆（私密频道要单独开才会分享出去）"),
    Spec("images", "发图", bool, "admin", "让它自己发表情包库里的图，或者上网找图（找到的图它会先看一遍再决定发不发）"),
    Spec("cards", "人设卡", bool, "admin", "记住群友自己说的称呼、设定、喜好，聊天时用上（群友用 /ds-rp 管自己的卡，管理员看不到）"),
    Spec("long_memory", "长期记忆", bool, "admin", "记住这个服务器的约定、大事、长期的梗和剧情（用 /dsadmin 长期记忆 管理）"),
    Spec("dm", "私信", bool, "admin", "让服务器成员私信它：私信里用这个服务器的人设、长期记忆和他的人设卡；私信里聊的可能记进来，也可能在他叫它的频道里被提起（只看全服务器这一级）"),
    Spec("dm_memory", "私信记忆", bool, "admin", "私信挂在这个服务器的人：私信里聊的、他和它之间的事记进他自己的私信记忆；他在这里叫它时，带上不敏感的那些（只看全服务器这一级）"),
    Spec("cross_server", "跨服务器", bool, "admin", "和别的也开了这项的服务器之间，同一个人跟它聊过的会跟着他走：他最近几小时在那边跟它的对话、私信记忆里不敏感的那些（只看全服务器这一级）"),
    Spec("reminders", "提醒", bool, "admin", "被叫到时可以让它到点提醒：本人点了确认才设上，到点在说的那个频道里 @ 他（或者发私信）。关掉以后已经设好的照样会提醒（用 /dsadmin 提醒 取消）"),
    # —— 主人 ——
    Spec("proactive_thinking", "主动判断思考", str, "owner", "主动判断时的思考强度", choices=("off", "low", "high")),
    Spec("mention_thinking", "点名回复思考", str, "owner", "被叫到时的思考强度", choices=("off", "low", "high")),
    Spec("daily_budget_usd", "每日预算美元", float, "owner", "单个服务器每天最多花多少美元，超了只回点名", 0, 1000),
    Spec("global_daily_budget_usd", "全局每日预算美元", float, "owner", "所有服务器加起来每天最多花多少美元", 0, 10000),
    Spec("context_budget_tokens", "上下文预算", int, "owner", "上下文超过这么多 token 就把旧记录压成摘要", 8000, 200000),
    Spec("vision", "看图", bool, "owner", "是否把群里的图片发给模型"),
    Spec("files", "读文件", bool, "owner", "是否读取群友上传的文件（文本、代码、PDF、Word、Excel、PPT）"),
    Spec("web_search", "联网搜索", bool, "owner", "被叫到时，需要最新信息就上网搜（用 DeepSeek 的搜索，Tavily 备用）"),
    Spec("daily_search_limit", "每日搜索上限", int, "owner", "每个服务器每天最多搜几次（0 = 不搜）", 0, 1000),
    Spec(
        "proactive_search", "主动搜索", bool, "owner",
        "没人叫它、它自己想接话时，碰到不懂的可以先上网搜一下再说（要开着联网搜索）",
    ),
    Spec(
        "daily_proactive_search_limit", "每日主动搜索上限", int, "owner",
        "每个服务器每天最多主动搜几次（0 = 不限）。不占被叫到时的每日搜索上限，花费照样算进预算", 0, 1000,
    ),
    Spec("links", "读链接", bool, "owner", "被叫到时打开消息里的链接（推文走 FxTwitter，别的网页由 DeepSeek 读，Tavily 备用）"),
    Spec(
        "proactive_links", "主动读链接", bool, "owner",
        "没人叫它、它自己想接话时，大家聊的是某个链接里的内容，可以先打开那一个链接再说（要开着读链接；和被叫到时共用每天打开链接的次数）",
    ),
    Spec("daily_image_limit", "每日找图上限", int, "owner", "每个服务器每天最多上网找几次图（0 = 不找，表情包库照常能用）", 0, 1000),
    Spec("desktop", "桌面操作", bool, "owner", "替你开关电脑上登记过的程序、打开网址（只认你本人；要在电脑上运行桌面小程序）"),
    Spec("dm_daily_budget_usd", "每人每日私信预算美元", float, "owner", "每个人每天私信它最多花多少美元（也算进那个服务器的预算；你自己不受限）", 0, 100),
]

SPECS: dict[str, Spec] = {s.key: s for s in _SPEC_LIST}
ADMIN_KEYS = [s.key for s in _SPEC_LIST if s.level == "admin"]
OWNER_KEYS = [s.key for s in _SPEC_LIST if s.level == "owner"]

BUILTIN_DEFAULTS: dict[str, Any] = {
    "enabled": True,
    "proactive": False,
    "check_minutes": 5,
    "follow": True,
    "bubble": "off",
    "quiet_seconds": 30,
    "max_wait_seconds": 180,
    "mention_rate_limit": 3,
    "aliases": "",
    "persona": "",
    "share_memory": False,
    "images": True,
    "cards": True,
    "long_memory": True,
    "dm": True,
    "dm_memory": True,
    "cross_server": False,
    "reminders": True,
    "proactive_thinking": "low",
    "mention_thinking": "off",
    "daily_budget_usd": 1.0,
    "global_daily_budget_usd": 3.0,
    "context_budget_tokens": 30000,
    "vision": True,
    "files": True,
    "web_search": True,
    "daily_search_limit": 30,
    "proactive_search": True,
    "proactive_links": True,
    "daily_proactive_search_limit": 0,
    "links": True,
    "daily_image_limit": 10,
    "dm_daily_budget_usd": 0.2,
    "desktop": True,
}

# 一键档位：平时隔多久看一眼（下面的数到它的 1.5 倍之间，随机）、聊起来以后跟不跟着
PRESETS: dict[str, dict[str, Any]] = {
    "安静": {"check_minutes": 10, "follow": False},
    "普通": {"check_minutes": 5, "follow": True},
    "话痨": {"check_minutes": 3, "follow": True},
}


def check_range(minutes: int) -> tuple[int, int]:
    """平时看一眼的间隔：最短、最长几分钟（10 → 10～15，5 → 5～8，3 → 3～5）。"""
    return minutes, max(minutes + 1, math.ceil(minutes * 1.5))

# 冒泡（频道）、主动私信（每个人自己的）的档位：安静多久以后（最短、最长几小时，每次随机）、一天最多几次（最少、最多，每天随机）
LEVEL_LABELS = {"off": "关", "low": "低", "mid": "中", "high": "高"}
BUBBLE_LEVELS: dict[str, tuple[float, float, int, int]] = {"low": (8, 12, 1, 1), "mid": (4, 6, 3, 3), "high": (2, 3, 5, 5)}
REACH_LEVELS: dict[str, tuple[float, float, int, int]] = {"low": (6, 10, 1, 2), "mid": (3, 5, 3, 4), "high": (1.5, 3, 5, 7)}
_LEVEL_WORDS = {"关": "off", "低": "low", "中": "mid", "高": "high", "开": "mid", "medium": "mid", "middle": "mid"}


def level_of(raw: Any) -> str:
    """档位：off / low / mid / high。也认 关 / 低 / 中 / 高；以前的 开（true）算中档。认不出来抛 ValueError。"""
    if isinstance(raw, bool):
        return "mid" if raw else "off"
    text = str(raw).strip().lower()
    text = _LEVEL_WORDS.get(text, text)
    if text in _TRUE:
        return "mid"
    if text in _FALSE:
        return "off"
    if text not in LEVEL_LABELS:
        raise ValueError("只能是：关 / 低 / 中 / 高")
    return text


_TRUE = {"on", "true", "1", "yes", "y", "开", "是", "启用", "打开"}
_FALSE = {"off", "false", "0", "no", "n", "关", "否", "停用", "关闭"}
RESET_WORDS = {"默认", "default", "reset", "清除"}


def parse_value(spec: Spec, raw: Any) -> Any:
    """把命令里输入的字符串（或 toml 里的值）转成参数值，不合法就抛 ValueError（中文说明）。"""
    if spec.key == "bubble":
        try:
            return level_of(raw)
        except ValueError:
            raise ValueError(f"「{spec.label}」只能是：关 / 低 / 中 / 高") from None
    if spec.kind is bool:
        if isinstance(raw, bool):
            return raw
        s = str(raw).strip().lower()
        if s in _TRUE:
            return True
        if s in _FALSE:
            return False
        raise ValueError(f"「{spec.label}」只能填 开/关")
    if spec.kind is int:
        try:
            number = float(str(raw).strip())
            if not math.isfinite(number):
                raise ValueError
            value: Any = int(number)
        except (ValueError, OverflowError):
            raise ValueError(f"「{spec.label}」要填整数") from None
    elif spec.kind is float:
        try:
            value = float(str(raw).strip())
        except (ValueError, OverflowError):
            raise ValueError(f"「{spec.label}」要填数字") from None
        if not math.isfinite(value):
            raise ValueError(f"「{spec.label}」要填正常的数字")
    else:
        value = str(raw).strip()
        if spec.choices is not None and value.lower() not in spec.choices:
            raise ValueError(f"「{spec.label}」只能是：{' / '.join(spec.choices)}")
        if spec.choices is not None:
            value = value.lower()
        return value
    if spec.min is not None and value < spec.min:
        raise ValueError(f"「{spec.label}」不能小于 {spec.min:g}")
    if spec.max is not None and value > spec.max:
        raise ValueError(f"「{spec.label}」不能大于 {spec.max:g}")
    return value


def format_value(spec: Spec, value: Any) -> str:
    if spec.key == "bubble":
        try:
            return LEVEL_LABELS[level_of(value)]
        except ValueError:
            return "关"
    if spec.kind is bool:
        return "开" if value else "关"
    if spec.kind is float:
        return f"{value:g}"
    if spec.key == "persona":
        return "（默认人设）" if not value else f"{len(str(value))} 字的自定义人设"
    if value == "":
        return "（无）"
    return str(value)


# ---------------------------------------------------------------------------
# config.toml
# ---------------------------------------------------------------------------


@dataclass
class DeepSeekConfig:
    base_url: str = "https://api.deepseek.com"
    model: str = "deepseek-flash"
    timeout_seconds: float = 90.0
    max_retries: int = 2
    # 联网搜索、打开网页用 DeepSeek 的 Search / Fetch 接口：base_url 后面加 /v1/tools/search、/v1/tools/fetch


@dataclass
class BotConfig:
    timezone: str = "Asia/Taipei"
    database: str = "data/dsbot.sqlite3"
    sync_commands_on_start: bool = True
    log_level: str = "INFO"
    tick_seconds: float = 5.0
    meme_dir: str = "data/表情包"  # 通用表情包库：自己在 NAS 上建这个文件夹放图
    server_meme_dir: str = "data/服务器表情包"  # 各服务器用 /dsadmin 表情包 上传的
    cards_database: str = "data/cards.sqlite3"  # 人设卡（和聊天记录分开存，方便备份、搬家）
    memory_database: str = "data/memory.sqlite3"  # 长期记忆
    # true = 每个人在所有服务器（和私信里）共用一张人设卡；false = 每个服务器一张（连成服务器组的几个服务器共用一张）。
    # 改了重启时自动把卡并成一张、或者分回各个服务器（memory.py 的 CardStore.set_shared）
    shared_cards: bool = False
    music: bool = True  # 点歌（B站，/ds-music）：要 yt-dlp、ffmpeg 和语音库（Docker 镜像里都装好了）
    desktop_port: int = 8765  # 桌面小程序连过来的端口（还要在 .env 填 DESKTOP_TOKEN、docker-compose.yml 开这个端口；0 = 不开）


@dataclass
class EngineConfig:
    max_batch_messages: int = 40  # 一轮最多带多少条新消息（更早的只记数量）
    max_pending_messages: int = 120  # 缓冲区上限，防止长期没人叫它时无限增长
    pending_max_age_seconds: float = 21600  # 缓冲区里超过 6 小时的旧消息直接丢掉
    max_chars_per_message: int = 1800  # 单条消息进上下文前截断到多少字（角色卡之类更长的，发 .txt 再叫它）
    max_images_per_round: int = 4
    image_max_side: int = 1024  # 叫到它的那条消息里的图片：缩到最长边多少像素
    low_detail_max_side: int = 512  # 其他图片（detail=low，模型那边也只看 512×512）
    file_max_bytes: int = 20_000_000  # 文件超过这个大小不读
    file_max_chars: int = 20000  # 单个文件最多读多少字
    file_round_max_chars: int = 40000  # 一轮里所有文件加起来最多多少字
    max_files_per_round: int = 3
    file_timeout_seconds: float = 30.0  # 解析一个文件最多等多久
    turn_merge_seconds: float = 20.0  # 同一个人这么多秒内连发算一轮
    # 冒泡（/dsadmin 设置 参数:冒泡 在频道里打开）
    bubble_from_hour: int = 8  # 几点以后才冒泡（bot.timezone 的时间）
    bubble_until_hour: int = 23  # 几点以后不冒泡
    bubble_greet_share: float = 0.3  # 多少比例的冒泡不去搜新鲜事（打个招呼，或者提起以前聊过的事）
    reach_search_share: float = 0.3  # 主动私信时，多少比例先替它搜一条他感兴趣的新鲜事（其余它自己决定说什么）
    reach_max_unanswered: int = 3  # 主动私信连着几次没人回就停下，等他说话了再继续
    bubble_x_share: float = 0.7  # 去搜新鲜事时，多少比例只搜 X 上的（其余搜全网的新闻）
    bubble_fresh_days: int = 3  # 只要最近几天的
    bubble_max_topics: int = 20  # 它自己看出来的兴趣每个频道最多留几个
    typing_chars_per_second: float = 3.0
    typing_min_seconds: float = 2.0
    typing_max_seconds: float = 10.0
    max_output_tokens: int = 2000  # 不思考时
    max_thinking_tokens: int = 6000  # 思考时（含推理）
    hard_stop_multiplier: float = 2.0  # 花费超过预算这么多倍后，连点名也不回
    summary_max_chars: int = 600
    max_searches_per_round: int = 2  # 被叫到的一轮里最多搜几次
    search_max_chars: int = 2000  # 一次搜索的结果最多多少字
    share_recent_hours: float = 6.0  # 同一个人这么久之内在别的频道跟它聊过，就把那几句带过来
    recall_max_chars: int = 3000  # 翻别的频道的记录，一次最多多少字
    share_list_limit: int = 30  # 告诉它可以翻哪些频道，最多列多少个
    emoji_list_limit: int = 100  # 告诉它服务器里有哪些表情，最多列多少个
    sticker_list_limit: int = 30  # 告诉它服务器里有哪些贴图，最多列多少个
    link_max_chars: int = 4000  # 打开一个链接，最多读多少字
    max_links_per_round: int = 3  # 一轮最多打开几个链接
    daily_link_limit: int = 100  # 每个服务器每天最多打开多少个链接（DeepSeek 每读到一个网页算一次钱）
    image_cooldown_seconds: float = 600  # 同一个频道两次上网找图至少隔多久
    image_candidates: int = 4  # 上网找图时给它看几张候选
    image_max_bytes: int = 8_000_000  # 发出去的图最大多少（Discord 默认上传上限 10 MB）
    meme_list_limit: int = 80  # 告诉它表情包库里有哪些图，最多列多少个
    card_max_chars: int = 1600  # 一张人设卡最多多少字
    cards_per_round: int = 6  # 一轮最多附几个人的人设卡
    card_list_limit: int = 100  # 告诉它哪些人有人设卡，最多列多少个名字
    memory_max_entries: int = 300  # 每个服务器的长期记忆最多几条
    memory_entry_chars: int = 200  # 每条长期记忆最多多少字
    memory_prompt_chars: int = 10000  # 聊天时最多列出多少字的长期记忆（太多了只列最近改过的；整理记忆时全都看得到）
    dm_memory_max_entries: int = 150  # 每个人的私信记忆最多几条（满了它会自己合并、删掉旧的）
    dm_memory_entry_chars: int = 200  # 每条私信记忆最多多少字
    dm_memory_prompt_chars: int = 6000  # 私信里最多列出多少字的私信记忆（太多了只列最近改过的；整理记忆时全都看得到）
    dm_shared_prompt_chars: int = 2000  # 服务器里最多列出多少字群友标成“可共享”的私信记忆（太多了只列最近改过的）
    remind_max_per_person: int = 15  # 每个人最多同时挂着几条提醒（私信里的、服务器里的加在一起）
    remind_max_per_server: int = 30  # 每个服务器里最多同时挂着几条到点在频道里说的提醒（所有人加起来）
    remind_max_targets: int = 10  # 频道里的一条提醒最多 @ 几个人
    remind_late_hours: float = 6.0  # 到点时 bot 不在线：上线后晚了不到这么久就补发，再晚就不发了（列表里标“错过了”）
    dm_memory_attach_entries: int = 20  # 他在服务器里叫它时，最多附上几条不敏感的私信记忆（最近改过的）
    review_idle_seconds: float = 600  # 频道安静这么久、又攒了几轮新聊天，就整理一次记忆
    review_min_rounds: int = 3  # 至少攒了几轮新聊天才整理
    review_max_chars: int = 16000  # 整理记忆时一次给它看多少字的聊天记录（更长的分几次）


@dataclass
class AppConfig:
    deepseek: DeepSeekConfig = field(default_factory=DeepSeekConfig)
    pricing: Pricing = field(default_factory=Pricing)
    bot: BotConfig = field(default_factory=BotConfig)
    engine: EngineConfig = field(default_factory=EngineConfig)
    defaults: dict[str, Any] = field(default_factory=lambda: dict(BUILTIN_DEFAULTS))
    # 不认识的配置项（拼错了，或者 config.toml 比代码新）：跳过并在日志里提醒，不让 bot 因此起不来
    unknown: list[str] = field(default_factory=list)


# 以前有、现在不用了的配置项：旧的 config.toml 里还留着也不提醒（删掉也行）
RETIRED = {
    "deepseek": {"search_base_url", "search_timeout_seconds", "search_max_uses"},  # 2.5.0 起联网搜索改用 Search 接口
    # 2.10.0 起主动发言不按“额度”算了（平时隔几分钟看一眼、聊起来就跟着）
    # 2.12.0 起冒泡按档位算（低 / 中 / 高），不再单独填间隔和每天几次
    "defaults": {"refill_turns", "quota_capacity", "min_speak_gap", "min_eval_interval", "bubble_hours"},
    "engine": {"react_cost", "bubble_daily_limit"},
}


def _fill(cls: type, data: dict[str, Any], section: str, unknown: list[str]) -> Any:
    known = {f.name: f for f in fields(cls)}
    kwargs: dict[str, Any] = {}
    for key, value in data.items():
        if key in RETIRED.get(section, ()):
            continue
        if key not in known:
            unknown.append(f"[{section}] {key}")
            continue
        kwargs[key] = value
    return cls(**kwargs)


def _switch(section: str, key: str, value: Any) -> bool:
    """开关类的配置项：true / false（也认 "开"、"关" 这些写法）。别的抛 ValueError。"""
    if isinstance(value, bool):
        return value
    text = str(value).strip().lower()
    if text in _TRUE:
        return True
    if text in _FALSE:
        return False
    raise ValueError(f"config.toml 里 [{section}] {key} 只能填 true 或 false（现在是 {value!r}）")


def load_config(path: str | Path | None) -> AppConfig:
    data: dict[str, Any] = {}
    if path is not None and Path(path).exists():
        with open(path, "rb") as fh:
            data = tomllib.load(fh)

    cfg = AppConfig()
    unknown = cfg.unknown
    if "deepseek" in data:
        cfg.deepseek = _fill(DeepSeekConfig, data["deepseek"], "deepseek", unknown)
    if "bot" in data:
        cfg.bot = _fill(BotConfig, data["bot"], "bot", unknown)
        cfg.bot.shared_cards = _switch("bot", "shared_cards", cfg.bot.shared_cards)  # 填错了要报错：猜错了会把卡并起来、分开
    if "engine" in data:
        cfg.engine = _fill(EngineConfig, data["engine"], "engine", unknown)
    if "pricing" in data:
        p = dict(data["pricing"])
        if "peak_hours_utc" in p:
            p["peak_hours_utc"] = tuple(tuple(int(x) for x in pair) for pair in p["peak_hours_utc"])
        cfg.pricing = _fill(Pricing, p, "pricing", unknown)

    defaults = dict(BUILTIN_DEFAULTS)
    for key, raw in (data.get("defaults") or {}).items():
        if key in RETIRED["defaults"]:
            continue
        if key not in SPECS:
            unknown.append(f"[defaults] {key}")
            continue
        defaults[key] = parse_value(SPECS[key], raw)  # 认识的参数填错了值还是要报错
    cfg.defaults = defaults
    for section in data:
        if section not in ("deepseek", "bot", "engine", "pricing", "defaults"):
            unknown.append(f"[{section}]")
    return cfg


def unknown_note(cfg: AppConfig) -> str | None:
    """给日志和自检看的提醒。"""
    if not cfg.unknown:
        return None
    return (
        "config.toml 里有不认识的配置项，已跳过：" + "、".join(cfg.unknown)
        + "（拼错了？或者 config.toml 比代码新：换了新版要重新构建）"
    )


# ---------------------------------------------------------------------------
# .env
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Secrets:
    discord_token: str
    deepseek_api_key: str
    owner_id: int
    control_guild_ids: tuple[int, ...] = ()  # 放 /dsowner 的服务器（可以填几个，用逗号隔开；不填就没有 /dsowner）
    discord_proxy: str | None = None
    tavily_api_key: str | None = None  # 可选：上网找图靠它；DeepSeek 搜不到、打不开网页时也改用它
    desktop_token: str | None = None  # 可选：桌面小程序连过来时核对的密钥（不填就不开桌面操作）


def parse_guild_ids(raw: str) -> tuple[int, ...]:
    """CONTROL_GUILD_ID：一个或几个服务器 ID，用逗号（中英文都行）、顿号、分号或空格隔开。全角数字也认；
    重复的只算一次；0 当没填（以前就是这样）。有不是纯数字的抛 ValueError。"""
    parts = [p for p in re.split(r"[\s,，、;；]+", unicodedata.normalize("NFKC", raw).strip()) if p]
    if any(not (p.isascii() and p.isdecimal()) for p in parts):
        raise ValueError(raw)
    return tuple(dict.fromkeys(n for n in (int(p) for p in parts) if n > 0))


def load_secrets(env: dict[str, str] | None = None) -> Secrets:
    env = dict(os.environ) if env is None else env
    missing = [k for k in ("DISCORD_TOKEN", "DEEPSEEK_API_KEY", "OWNER_ID") if not env.get(k, "").strip()]
    if missing:
        raise SystemExit("缺少环境变量：" + "、".join(missing) + "（请按 .env.example 填好 .env）")
    try:
        owner_id = int(env["OWNER_ID"].strip())
        control_ids = parse_guild_ids(env.get("CONTROL_GUILD_ID", ""))
    except ValueError:
        raise SystemExit("OWNER_ID / CONTROL_GUILD_ID 必须是纯数字 ID（CONTROL_GUILD_ID 可以填几个，用逗号隔开）") from None
    return Secrets(
        discord_token=env["DISCORD_TOKEN"].strip(),
        deepseek_api_key=env["DEEPSEEK_API_KEY"].strip(),
        owner_id=owner_id,
        control_guild_ids=control_ids,
        discord_proxy=env.get("DISCORD_PROXY", "").strip() or None,
        tavily_api_key=env.get("TAVILY_API_KEY", "").strip() or None,
        desktop_token=env.get("DESKTOP_TOKEN", "").strip() or None,
    )
