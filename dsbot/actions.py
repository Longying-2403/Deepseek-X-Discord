"""解析模型输出的 JSON 动作。尽量宽容：模型偶尔会换个字段名或包一层代码块。"""

from __future__ import annotations

import json
import re
from typing import Any

from .memory import parse_memory_op
from .models import Action
from .textutil import DISCORD_LIMIT, split_for_discord

MAX_ACTIONS = 8
MAX_MESSAGES_PER_REPLY = 5
MAX_MESSAGE_CHARS = DISCORD_LIMIT
MAX_MESSAGES_PER_ROUND = MAX_MESSAGES_PER_REPLY  # 多个回复、超长文字分段和图片共用
SEND_KINDS = ("sticker", "meme", "pick")
MAX_QUERY_CHARS = 200
MAX_SALVAGE_TRIES = 200  # 输出被截断时，最多往回试几个“写完整的地方”
MAX_PERSONA_PARSE_CHARS = 8000  # 解析时先留这么多；超过人设上限（4000 字）的由引擎拒绝并告诉模型
MAX_CARD_PARSE_CHARS = 4000  # 人设卡同理（上限由引擎按配置检查）
MAX_MEMORY_OPS = 3  # 一轮里最多改几条长期记忆
MAX_DM_MEMORY_OPS = 3  # 一轮里最多改几条私信记忆
_MEMORY_KINDS = ("memory", "memo", "long_memory", "note", "长期记忆")
_DM_MEMORY_KINDS = ("dm_memory", "private_memory", "dm_note", "私信记忆")
_CARD_KINDS = ("card", "set_card", "update_card", "persona_card", "人设卡")
_WHO_KINDS = ("who", "lookup_card", "find_card", "card_lookup", "查人设卡")
_MUSIC_KINDS = ("music", "play_music", "song", "play", "点歌", "放歌")
_DESKTOP_KINDS = ("desktop", "computer", "pc", "电脑")
_REMIND_KINDS = ("remind", "reminder", "remind_me", "alarm", "timer", "提醒")
_REMIND_OPS = {
    **dict.fromkeys(("add", "set", "new", "create", "设", "设置", "添加"), "add"),
    **dict.fromkeys(("cancel", "delete", "remove", "del", "取消", "删除", "删"), "cancel"),
    **dict.fromkeys(("list", "show", "view", "查看", "列表"), "list"),
}
MAX_REMINDS = 3  # 一轮最多设几条提醒
MAX_REMIND_NAMES = 20  # 一条提醒最多写几个名字（真的能 @ 几个由引擎按配置管）
# 动作的几种写法（mentions_kinds 用）：翻记录只认这几个名字（"remember" 带着频道的也算翻记录，那种认得出的已经解析出来了）
_KIND_NAMES = {"card": _CARD_KINDS, "who": _WHO_KINDS, "recall": ("recall", "history", "look_back")}
_DESKTOP_OPS = {
    "open": "open", "launch": "open", "start": "open", "run": "open", "打开": "open", "开": "open", "启动": "open",
    "close": "close", "quit": "close", "exit": "close", "kill": "close", "stop": "close", "关": "close", "关掉": "close", "关闭": "close",
    "url": "url", "browse": "url", "open_url": "url", "link": "url", "网址": "url", "网页": "url",
}
MAX_DESKTOP = 3  # 一轮最多让电脑办几件事
MAX_MUSIC = 3  # 一轮最多点几首
MAX_REMOVE = 10  # 一轮最多从队列里删几首
_MUSIC_OPS = {
    **dict.fromkeys(("play", "add", "enqueue", "queue_add", "点歌", "放", "播放"), "play"),
    **dict.fromkeys(("skip", "next", "切歌", "下一首", "跳过"), "skip"),
    **dict.fromkeys(("pause", "暂停"), "pause"),
    **dict.fromkeys(("resume", "continue", "unpause", "继续"), "resume"),
    **dict.fromkeys(("stop", "leave", "disconnect", "停止", "停", "离开"), "stop"),
    **dict.fromkeys(("queue", "list", "now", "now_playing", "nowplaying", "status", "队列", "在放什么"), "queue"),
    **dict.fromkeys(("remove", "delete", "del", "drop", "unqueue", "dequeue", "删除", "删", "删歌", "移除", "去掉"), "remove"),
    **dict.fromkeys(("clear", "clear_queue", "clearqueue", "empty", "清空", "清空队列", "清掉"), "clear"),
}
_SERVER_SCOPE = {"server", "guild", "whole server", "all", "服务器", "全服务器", "整个服务器", "全服", "本服务器"}
_TRUE_WORDS = {"true", "yes", "1", "是", "对"}


def _persona_scope(raw: Any) -> str | None:
    """不写 = 改这里现在用的那份；明确是全服务器才算 server；其他写法（频道、帖子、类别……）一律按最小的“这个频道”。"""
    text = str(raw or "").strip().lower()
    if not text or text in ("auto", "default", "默认", "这里"):
        return None
    return "server" if text in _SERVER_SCOPE else "channel"

_FENCED = re.compile(r"^```(?:json)?\s*(.*?)\s*```$", re.S | re.I)
_OBJECT = re.compile(r"\{.*\}", re.S)
_ASCII_DIGITS = re.compile(r"[0-9]{1,18}")


def _coerce_id(value: Any) -> int | None:
    """消息编号、图和歌的序号：都是不大的数。大得离谱的不认（存不进 SQLite，写进记录后每一轮都会出错）。"""
    if isinstance(value, bool):
        return None
    number: int | None = None
    if isinstance(value, int):
        number = value
    elif isinstance(value, float) and value.is_integer():
        number = int(value)
    elif isinstance(value, str):
        digits = value.strip().lstrip("#")
        if _ASCII_DIGITS.fullmatch(digits):  # str.isdigit() 会放过 "①" "²" 之类，int() 却转不了
            number = int(digits)
    return number if number is not None and abs(number) < 2**31 else None


def _coerce_index(value: Any) -> int | None:
    """找到的图的编号：2、"2"、"图2"、"#2"、"第2张" 都认。"""
    if isinstance(value, str):
        value = value.strip().removeprefix("图").removeprefix("第").removesuffix("张").strip()
    return _coerce_id(value)


def _music_numbers(value: Any) -> tuple[list[int], list[str]]:
    """music remove 的 index：2、"2"、[2, 3] → 队列里的编号；别的写法（"第2首"、"2-4"、"稻香"）另外返回，当成 query。"""
    numbers: list[int] = []
    words: list[str] = []
    for v in (value if isinstance(value, list) else [value])[:MAX_REMOVE]:
        number = None
        if isinstance(v, str):
            number = _coerce_id(v)  # 只认纯数字（"2"、"#2"）；"第2首"“2-4”这些原样交给点歌那边认（它们不算歌名《1874》）
            name = " ".join(v.split())[:MAX_QUERY_CHARS]
            if number is None and name and name not in words:
                words.append(name)
        elif isinstance(v, (int, float)):
            number = _coerce_id(v)
        if number is not None and number not in numbers:
            numbers.append(number)
    return numbers, words


def _music_removals(item: dict[str, Any], to: int | None, query: str | None) -> list[Action]:
    """{"op": "remove"}：写了 query（歌名）就按歌名删（编号可能是它猜的，歌名不会错位），没写就按 index 删，
    都没写就是删叫它的那个人自己最近点的那首。"""
    raw = next((item[k] for k in ("index", "number", "no", "position", "n") if item.get(k) is not None), None)
    numbers, words = _music_numbers(raw) if raw is not None else ([], [])
    if query:
        return [Action("music", to, op="remove", query=query)]
    out = [Action("music", to, op="remove", index=n) for n in numbers]
    out += [Action("music", to, op="remove", query=w) for w in words]  # index 里写成了“第2首”、歌名之类
    return out or [Action("music", to, op="remove")]


def _text_field(item: dict[str, Any], *keys: str) -> str | None:
    for key in keys:
        value = item.get(key)
        if isinstance(value, list):
            value = " ".join(str(v) for v in value if isinstance(v, (str, int, float)))
        if isinstance(value, (str, int, float)) and not isinstance(value, bool):
            text = " ".join(str(value).split())[:MAX_QUERY_CHARS]
            if text:
                return text
    return None


def _invalid_constant(value: str) -> None:
    # json.loads 默认接受 NaN、Infinity，这些不是合法的 JSON 数字。
    raise ValueError(value)


def _load(text: str, *, strict: bool = False) -> Any:
    text = text.strip()
    m = _FENCED.match(text)
    if m:
        text = m.group(1)
    try:
        return json.loads(text, parse_constant=_invalid_constant if strict else None)
    except (ValueError, RecursionError):
        if strict:
            return None
        m = _OBJECT.search(text)
        if m:
            try:
                return json.loads(m.group(0))
            except (ValueError, RecursionError):
                return None
    return None


def _items(data: Any) -> list[Any] | None:
    if isinstance(data, list):
        return data
    if not isinstance(data, dict):
        return None
    if str(data.get("action", "")).lower() == "pass" or str(data.get("type", "")).lower() == "pass":
        return []
    if "actions" not in data:
        return [data] if "type" in data else None
    items = data["actions"]
    if items is None or (isinstance(items, str) and items.strip().lower() in ("pass", "none", "")):
        return []
    if isinstance(items, dict):
        return [items]
    return items if isinstance(items, list) else None


def complete_response(content: str) -> bool:
    """判断整段是否写完，不从未闭合的数组或代码块中提取内层对象。"""
    return _items(_load(content, strict=True)) is not None


def _load_cut(text: str) -> Any:
    """写到一半被截断的 JSON：退回到最后一个写完整的字符串或括号，补上没闭合的括号再解析。
    写了一半的字符串（比如只写了一半的那条话）不要；一个能用的都没有就是 None。"""
    text = text.strip()
    fence = re.match(r"```(?:json)?\s*", text, re.I)
    if fence:
        text = text[fence.end():]
    starts = [i for i in (text.find("{"), text.find("[")) if i >= 0]
    if not starts:
        return None
    text = text[min(starts):]
    closers: list[str] = []  # 还没闭合的括号，要补的那一半
    cuts: list[tuple[int, str]] = []  # (写完整到哪里, 那里要补的括号)
    in_string = escaped = False
    for i, ch in enumerate(text):
        if in_string:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_string = False
                cuts.append((i + 1, "".join(reversed(closers))))
        elif ch == '"':
            in_string = True
        elif ch in "{[":
            closers.append("}" if ch == "{" else "]")
        elif ch in "}]":
            if not closers:
                break
            closers.pop()
            cuts.append((i + 1, "".join(reversed(closers))))
            if not closers:
                break
    for end, tail in reversed(cuts[-MAX_SALVAGE_TRIES:]):
        try:
            return json.loads(text[:end] + tail)
        except (ValueError, RecursionError):
            continue  # 停在键名后面之类的：再往前退
    return None


def salvage_response(content: str) -> tuple[list[Action], str | None]:
    """补括号可能丢失作用范围、目标等字段。只要整段没写完，就只保留已闭合的回复文字。"""
    data = _load(content, strict=True)
    replies_only = data is None
    if replies_only:
        data = _load_cut(content)
    if not isinstance(data, (dict, list)):
        return [], None
    actions, _ = _parse_items(_items(data) or [], replies_only=replies_only)
    return actions, dump_actions(actions)


def reply_messages(raw: list[Any]) -> list[str]:
    """一段话放得下就原样发，超长时按 Discord 上限分段。纯文本回退也走这里。"""
    messages: list[str] = []
    for value in raw:
        if not isinstance(value, str):
            continue
        left = MAX_MESSAGES_PER_REPLY - len(messages)
        if not left:
            break
        messages.extend(split_for_discord(value.strip()[:MAX_MESSAGE_CHARS * left])[:left])
    return messages


def parse_actions(content: str) -> tuple[list[Action], bool]:
    """返回 (动作列表, 是否成功解析)。空列表 + True 表示模型决定不说话。"""
    actions, stored = parse_response(content)
    return actions, stored is not None


def parse_response(content: str) -> tuple[list[Action], str | None]:
    """返回动作和要写进历史的内容。没解析出来是 None，没分段或裁剪时保留原文以便命中缓存。"""
    if not content or not content.strip():
        return [], None
    items = _items(_load(content))
    if items is None:
        return [], None
    actions, changed = _parse_items(items)
    return actions, dump_actions(actions) if changed else content


def _parse_items(items: list[Any], *, replies_only: bool = False) -> tuple[list[Action], bool]:
    actions: list[Action] = []
    changed = False
    reacted: set[int | None] = set()
    for item in items[:MAX_ACTIONS]:
        if not isinstance(item, dict):
            continue
        kind = str(item.get("type", "")).strip().lower()
        to = _coerce_id(item.get("to"))
        quote = to is not None and item.get("quote") is True
        if kind in ("reply", "message", "say", "send", "text"):
            raw = item.get("messages")
            if raw is None:
                raw = item.get("message", item.get("text", item.get("content")))
            if isinstance(raw, str):
                raw = [raw]
            if not isinstance(raw, list):
                continue
            msgs = reply_messages(raw)
            if msgs != raw:
                changed = True
            if msgs:
                actions.append(Action("reply", to, msgs, quote=quote))
        elif replies_only:
            continue
        elif kind in ("react", "reaction", "emoji"):
            emoji = item.get("emoji")
            if isinstance(emoji, str) and 0 < len(emoji.strip()) <= 64 and to not in reacted:
                reacted.add(to)
                actions.append(Action("react", to, emoji=emoji.strip()))
        elif kind in ("sticker", "send_sticker"):
            name = _text_field(item, "name", "sticker", "text")
            if name and not any(a.kind == "sticker" for a in actions):  # 一轮最多一张贴图
                actions.append(Action("sticker", to, name=name, quote=quote))
        elif kind in ("meme", "send_meme", "表情包"):
            name = _text_field(item, "name", "meme", "text")
            if name and not any(a.kind == "meme" for a in actions):  # 一轮最多一张表情包
                actions.append(Action("meme", to, name=name, quote=quote))
        elif kind in ("image", "find_image", "image_search", "search_image", "picture") and _text_field(item, "query", "q", "keywords", "text"):
            query = _text_field(item, "query", "q", "keywords", "text")
            if not any(a.kind == "image" for a in actions):  # 一轮只找一次图
                actions.append(Action("image", query=query))
        elif kind in ("pick", "send_image", "choose", "choose_image", "image"):
            # {"type": "image", "image": 2} 这种写混了的也当成发图
            index = _coerce_index(item.get("image", item.get("pick", item.get("index", item.get("n")))))
            if index is not None and not any(a.kind == "pick" for a in actions):
                actions.append(Action("pick", to, image=index, quote=quote))
        elif kind in ("persona", "set_persona", "change_persona"):
            raw = item.get("text", item.get("persona", item.get("content")))
            text = raw.strip()[:MAX_PERSONA_PARSE_CHARS] if isinstance(raw, str) else None  # None：没写新的人设
            undo = item.get("undo") is True or str(item.get("undo", "")).strip().lower() in _TRUE_WORDS
            if not any(a.kind == "persona" for a in actions):
                actions.append(Action("persona", to, text=text, scope=_persona_scope(item.get("scope")), undo=undo))
        elif kind in _CARD_KINDS:
            raw = item.get("text", item.get("card", item.get("content")))
            if isinstance(raw, str) and to is not None and not any(a.kind == "card" and a.to == to for a in actions):
                actions.append(Action("card", to, text=raw.strip()[:MAX_CARD_PARSE_CHARS]))
        elif kind in _DM_MEMORY_KINDS:
            op = parse_memory_op(item)
            if op is not None and sum(a.kind == "dm_memory" for a in actions) < MAX_DM_MEMORY_OPS:
                actions.append(Action("dm_memory", op=op.op, index=op.no, text=op.text, sensitive=op.sensitive))
        elif kind in _MEMORY_KINDS or (kind == "remember" and not any(k in item for k in ("channel", "from", "where"))):
            op = parse_memory_op(item)
            if op is not None and sum(a.kind == "memory" for a in actions) < MAX_MEMORY_OPS:
                actions.append(Action("memory", op=op.op, index=op.no, text=op.text, sensitive=op.sensitive))
        elif kind in _WHO_KINDS:
            name = _text_field(item, "name", "who", "user", "query")
            if name and not any(a.kind == "who" and a.name == name for a in actions):
                actions.append(Action("who", name=name.lstrip("@＠ ").strip() or name))
        elif kind in _MUSIC_KINDS:
            raw_op = str(item.get("op", item.get("action", item.get("do", ""))) or "").strip().lower()
            query = _text_field(item, "query", "song", "q", "url", "link", "name", "title", "text")
            op = _MUSIC_OPS.get(raw_op) or ("play" if not raw_op and query else None)
            if op == "queue" and query:
                op = "play"  # {"op": "queue", "query": "稻香"}：是要加进队列
            if op == "remove":
                removes = [a for a in actions if a.kind == "music" and a.op == "remove"]
                for removal in _music_removals(item, to, query):
                    same = any((a.to, a.query, a.index) == (removal.to, removal.query, removal.index) for a in removes)
                    if len(removes) < MAX_REMOVE and not same:
                        actions.append(removal)
                        removes.append(removal)
                continue
            if op == "play" and not query:
                continue
            if op is not None and op != "play":
                query = None
            plays = [a.query for a in actions if a.kind == "music" and a.op == "play"]
            if op == "play" and len(plays) < MAX_MUSIC and query not in plays:
                actions.append(Action("music", to, query=query, op=op))
            elif op is not None and op != "play" and not any(a.kind == "music" and a.op == op for a in actions):
                actions.append(Action("music", to, op=op))
        elif kind in _REMIND_KINDS:
            raw_op = str(item.get("op", item.get("action", "")) or "").strip().lower()
            at = item.get("at", item.get("time", item.get("when")))
            minutes = next((item[k] for k in ("in_minutes", "minutes", "in", "after_minutes") if item.get(k) is not None), None)
            op = _REMIND_OPS.get(raw_op) or ("add" if not raw_op and (at is not None or minutes is not None) else None)
            if op is None or sum(a.kind == "remind" for a in actions) >= MAX_REMINDS:
                continue
            raw_text = item.get("text", item.get("content", item.get("what")))
            text = " ".join(raw_text.split())[:500] if isinstance(raw_text, str) else None
            if op == "add":
                if not text:
                    continue
                names = item.get("who", item.get("users", item.get("mention")))
                if isinstance(names, str):
                    names = [names]
                who = [n.strip().lstrip("@＠ ").strip()[:64] for n in names if isinstance(n, str)] if isinstance(names, list) else []
                say = item.get("say", item.get("message"))
                try:
                    ahead = float(minutes) if minutes is not None and not isinstance(minutes, bool) else None
                except (TypeError, ValueError):
                    ahead = None
                actions.append(
                    Action(
                        "remind", to, op="add", text=text,
                        at=str(at).strip()[:40] if isinstance(at, (str, int)) and not isinstance(at, bool) and ahead is None else None,
                        minutes=ahead,
                        who=[n for n in dict.fromkeys(who) if n][:MAX_REMIND_NAMES],
                        dm=item.get("dm") is True or str(item.get("dm", item.get("where", ""))).strip().lower() in (*_TRUE_WORDS, "dm", "私信"),
                        say=" ".join(say.split())[:500] if isinstance(say, str) and say.strip() else None,
                    )
                )
            elif not any(a.kind == "remind" and a.op == op and a.text == text for a in actions):
                actions.append(Action("remind", to, op=op, text=text))
        elif kind in _DESKTOP_KINDS:
            op = _DESKTOP_OPS.get(str(item.get("op", item.get("action", "")) or "").strip().lower())
            target = _text_field(item, "target", "app", "program", "name", "url", "link")
            if op is None and target and target.lower().startswith(("http://", "https://")):
                op = "url"
            same = any(a.kind == "desktop" and (a.op, a.query) == (op, target) for a in actions)
            if op and target and not same and sum(a.kind == "desktop" for a in actions) < MAX_DESKTOP:
                actions.append(Action("desktop", to, op=op, query=target[:500]))
        elif kind in ("read", "read_file", "open", "look"):
            if to is not None and not any(a.kind == "read" and a.to == to for a in actions):
                actions.append(Action("read", to))
        elif kind in ("search", "web_search", "websearch", "google", "lookup"):
            query = _text_field(item, "query", "q", "keywords", "text")
            if query and not any(a.kind == "search" and a.query == query for a in actions):
                actions.append(Action("search", query=query))
        elif kind in ("recall", "remember", "history", "look_back"):
            channel = _text_field(item, "channel", "from", "where")
            if channel:
                channel = channel.lstrip("#＃ ").strip()
            about = _text_field(item, "about", "query", "keywords")
            if channel and not any(a.kind == "recall" and a.channel == channel and a.query == about for a in actions):
                actions.append(Action("recall", channel=channel, query=about))
        elif kind in ("pass", "none", "silence"):
            continue
    # 到了上限只跳过多出的文字和图片，仍要处理表情、记忆等动作。
    remaining = MAX_MESSAGES_PER_ROUND
    kept: list[Action] = []
    for action in actions:
        if not remaining and (action.kind == "reply" or action.kind in SEND_KINDS):
            changed = True
            continue
        if action.kind == "reply":
            if len(action.messages) > remaining:
                action.messages = action.messages[:remaining]
                changed = True
            remaining -= len(action.messages)
        elif action.kind in SEND_KINDS:
            remaining -= 1
        kept.append(action)
    return kept, changed


def mentions_kinds(raw: str, kinds: Any) -> bool:
    """模型原话里有没有写这几种动作（写错了没认出来的、超过条数没看的也算）：只看 "type" 写的是什么。"""
    names = [n for k in kinds for n in _KIND_NAMES.get(k, (k,))]
    if not names:
        return False
    pattern = r'"type"\s*:\s*"\s*(?:' + "|".join(re.escape(n) for n in names) + r')\s*"'
    return re.search(pattern, raw, re.IGNORECASE) is not None


def dump_actions(actions: list[Action]) -> str:
    """规范化的 JSON，用于模型输出解析失败时写进历史。"""
    return json.dumps({"actions": [a.to_json() for a in actions]}, ensure_ascii=False)
