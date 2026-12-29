//! /dsadmin 的面板：首页、改一项、人设、公告频道、详细状态，还有清空前的确认。
//! 按钮的编号写全了要做什么，Bot 重启以后照样能用。点的时候重新核对权限、范围和目标。
use super::{Context, Kind, Level, Room, Scope, id, lists, rows, show, status};
use crate::{
    config::{self, LEVEL_LABELS, PRESETS, Spec, check_range, format_value},
    discord::{
        naming::safe,
        ui::{self, Style},
    },
    engine::{Engine, persona},
    prompts::{DEFAULT_PERSONA, clean_persona},
    textutil::{discord_safe, one_line, split_for_discord},
};
use rusqlite::Result;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const PREFIX: &str = "p8admin:";
/// 详细状态、哪里会回应一页最多几个字。整个面板最多 4000 个字，标题和提示也算在里面。
const PAGE_CHARS: usize = 3500;

/// 一次点击。编号写成 p8admin:<范围>:<做什么>:<参数…>
pub(super) struct Click<'a> {
    pub code: &'a str,
    pub verb: &'a str,
    args: Vec<&'a str>,
}

impl<'a> Click<'a> {
    pub fn parse(custom_id: &'a str) -> Option<Self> {
        let mut parts = custom_id.strip_prefix(PREFIX)?.split(':');
        Some(Self {
            code: parts.next()?,
            verb: parts.next()?,
            args: parts.collect(),
        })
    }

    pub fn arg(&self, index: usize) -> &'a str {
        self.args.get(index).copied().unwrap_or("")
    }

    /// 不是数字就当成 0。页数超过了，显示时会退回最后一页。
    pub fn number(&self, index: usize) -> usize {
        self.arg(index).parse().unwrap_or(0)
    }
}

/// 名字和内容不放进按钮编号，只放指纹。对不上就是点之前已经变了。
pub(super) fn tag(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn code(scope: Scope) -> String {
    match scope {
        Scope::Channel(_) => "c".into(),
        Scope::Category(id) => format!("a{id}"),
        Scope::Guild(_) | Scope::Global => "g".into(),
    }
}

pub(super) fn category(code: &str) -> Option<u64> {
    code.strip_prefix('a')?.parse().ok()
}

/// 类别要和频道现在所在的那个对得上：频道换了类别以后，旧面板改不到别的类别去。
pub(super) fn scope(code: &str, guild: u64, room: Room) -> Option<Scope> {
    match code {
        "c" => room.channel_id.map(Scope::Channel),
        "g" => Some(Scope::Guild(guild)),
        _ => category(code)
            .filter(|&id| room.category_id == Some(id))
            .map(Scope::Category),
    }
}

/// 面板开在哪个频道、正在改哪个范围。
#[derive(Clone, Copy)]
pub(super) struct At<'a> {
    pub guild: &'a Value,
    pub gid: u64,
    pub cid: u64,
    pub room: Room,
    pub scope: Scope,
}

impl At<'_> {
    pub fn prefix(&self) -> String {
        format!("{PREFIX}{}:", code(self.scope))
    }

    pub fn id(&self, what: &str) -> String {
        self.prefix() + what
    }

    pub fn button(&self, what: &str, label: &str, style: Style) -> Value {
        ui::button(self.id(what), label, style)
    }

    pub fn back(&self) -> Value {
        self.button("home", "‹ 返回", Style::Plain)
    }

    /// 有几项不管选了哪个范围，都只有一个地方能设。
    pub fn target(&self, key: &str) -> Scope {
        match key {
            "dm" | "dm_memory" | "cross_server" => Scope::Guild(self.gid),
            "bubble" => Scope::Channel(self.cid),
            _ => self.scope,
        }
    }

    /// 这一级看到的设置。看全服务器的时候，不受这个频道单独设的影响。
    pub fn level(&self, scope: Scope) -> Room {
        let room = Room {
            guild_id: self.room.guild_id,
            ..Room::default()
        };
        match scope {
            Scope::Channel(_) => self.room,
            Scope::Category(_) => Room {
                category_id: self.room.category_id,
                ..room
            },
            _ => room,
        }
    }

    fn category_name(&self) -> String {
        let name = rows(&self.guild["channels"])
            .find(|c| id(&c["id"]) == self.room.category_id)
            .and_then(|c| c["name"].as_str())
            .unwrap_or("没有名字");
        one_line(name, 60)
    }

    fn place(&self, scope: Scope) -> String {
        match scope {
            Scope::Channel(id) => format!("<#{id}>"),
            Scope::Category(_) => format!("类别「{}」", safe(&self.category_name())),
            _ => "全服务器".into(),
        }
    }

    /// 现在的值是哪一级定的。
    fn from(&self, e: &Engine<'_>, key: &str) -> &'static str {
        let scope = self.target(key);
        match e.settings.origin(key, self.level(scope)) {
            None => "默认",
            Some(origin) if origin == scope => "在这里设的",
            Some(Scope::Channel(_)) => "跟着所在频道",
            Some(Scope::Category(_)) => "跟着本类别",
            Some(Scope::Guild(_)) => "跟着全服务器",
            Some(Scope::Global) => "跟着 bot 主人设的",
        }
    }

    /// 改动的范围。选了以后留在哪一页，由 what 决定。
    fn scopes(&self, what: &str) -> Value {
        let mut all = vec![(
            Scope::Channel(self.cid),
            "本频道".to_owned(),
            "只管这个频道，比类别、全服务器优先",
        )];
        if let Some(category) = self.room.category_id {
            all.push((
                Scope::Category(category),
                format!("本类别（{}）", self.category_name()),
                "管这个类别里没有单独设过的频道",
            ));
        }
        all.push((
            Scope::Guild(self.gid),
            "全服务器".into(),
            "管所有没有单独设过的频道",
        ));
        let options = all
            .into_iter()
            .map(|(scope, name, about)| {
                let mut item = ui::option(code(scope), &format!("改动的范围：{name}"), about);
                item["default"] = (scope == self.scope).into();
                item
            })
            .collect();
        ui::select(self.id(what), "改动的范围", options)
    }

    /// 只有一个地方能设的，不用再选范围。
    fn fixed(&self, key: &str) -> bool {
        matches!(key, "dm" | "dm_memory" | "cross_server" | "bubble")
    }
}

/// 标题下面那一行写刚改了什么，没改过就写提示。位置固定，点完按钮下面不会跟着跳。
pub(super) fn head(title: &str, notice: &str, hint: &str) -> Value {
    ui::text(match (notice, hint) {
        ("", "") => format!("### {title}"),
        ("", hint) => format!("### {title}\n-# {hint}"),
        (notice, _) => format!("### {title}\n{notice}"),
    })
}

/// 首页的一行：现在是什么，下面灰色小字写它管什么、是哪一级定的。
fn line(name: &str, now: &str, about: &str, button: Value) -> Value {
    ui::line(format!("**{name}**：{now}\n-# {about}"), button)
}

pub(super) fn home(
    at: &At<'_>,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    notice: &str,
) -> Result<Vec<Value>> {
    let s = e.status(at.room, ctx.now)?;
    let e = &*e;
    let level = at.level(at.scope);
    let server = safe(at.guild["name"].as_str().unwrap_or("这个服务器"));
    let title = format!("{server} · {}", at.place(at.scope));

    let on = status::on(e, level, "enabled");
    let about = match (at.scope, on) {
        (Scope::Channel(_), true) => "被 @、被叫到名字时会回话",
        (Scope::Channel(_), false) => "这里的消息它完全不看",
        (Scope::Category(_), true) => "类别里的频道都回应，单独关掉的除外",
        (Scope::Category(_), false) => "类别里的频道都不回应，单独打开的除外",
        (_, true) => "所有频道都回应，单独关掉的除外",
        (_, false) => "白名单：只在单独打开的频道、类别里回应",
    };
    let answers = line(
        "允许回应",
        status::switch(on),
        &format!("{about} · {}", at.from(e, "enabled")),
        if on {
            at.button("set:enabled:off", "关掉", Style::Plain)
        } else {
            at.button("set:enabled:on", "打开", Style::Good)
        },
    );

    let talks = if status::on(e, level, "proactive") {
        (
            format!("开，{}", status::preset(e, level)),
            status::rhythm(e, level),
        )
    } else {
        ("关".into(), "没人叫它时，它自己判断要不要接话".into())
    };
    let talks = line(
        "主动发言",
        &talks.0,
        &format!("{} · {}", talks.1, at.from(e, "proactive")),
        at.button("item:proactive", "调整", Style::Plain),
    );

    let mut blocks = vec![
        head(&title, notice, "点右边的按钮就能改，改完马上生效"),
        at.scopes("go"),
        answers,
        talks,
    ];
    // 冒泡只能一个频道一个频道开，看全服务器、类别时不放在这里。
    if matches!(at.scope, Scope::Channel(_)) {
        let about = match &s.bubble {
            Some(b) => format!("安静久了自己找话说，今天 {} / {} 次", b.today, b.limit),
            None => "频道安静久了，它自己找点新鲜事说".into(),
        };
        blocks.push(line(
            "冒泡",
            &show(e, level, "bubble"),
            &about,
            at.button("item:bubble", "调整", Style::Plain),
        ));
    }
    let (owner, text) = current_persona(e, level);
    blocks.push(line(
        "人设",
        owner,
        &discord_safe(&one_line(&text, 45)),
        at.button("item:persona", "修改", Style::Plain),
    ));
    let troubles = status::troubles(e, ctx, at.room, &s)?;
    if !troubles.is_empty() {
        blocks.push(ui::text(troubles.join("\n")));
    }

    blocks.push(ui::rule());
    let items = config::SPECS
        .iter()
        .filter(|s| s.level == Level::Admin)
        .map(|spec| {
            let target = at.target(spec.key);
            let only = match target {
                _ if target == at.scope => "",
                Scope::Guild(_) => "（全服务器）",
                _ => "（本频道）",
            };
            let now = show(e, at.level(target), spec.key);
            ui::option(spec.key, &format!("{}{only}：{now}", spec.label), spec.help)
        })
        .collect();
    blocks.push(ui::select(at.id("more"), "要改哪一项", items));
    let guild = at.gid as i64;
    let count = |name: &str, n: usize| match n {
        0 => name.to_owned(),
        n => format!("{name} {n}"),
    };
    let memories = match e.memory {
        Some(memory) => memory.count(ctx.db.memory_scope(guild)?)?,
        None => 0,
    };
    let entry = |what, name, n| at.button(what, &count(name, n), Style::Plain);
    blocks.push(ui::row(vec![
        entry("mem:0", "长期记忆", memories),
        entry("img:0", "表情包", super::library(ctx.cfg).counts(at.gid).0),
        entry("int:0", "兴趣", ctx.db.interests(at.cid as i64)?.len()),
        entry("rem:0", "提醒", ctx.db.guild_reminders(guild)?.len()),
        entry("news", "公告频道", 0),
    ]));
    blocks.push(ui::row(vec![
        entry("area:0", "哪里会回应", 0),
        entry("info:0", "详细状态", 0),
        at.button("wipe", "清空记忆", Style::Danger),
    ]));
    Ok(blocks)
}

/// 这一级用的人设，和它是谁的。
fn current_persona(e: &Engine<'_>, level: Room) -> (&'static str, String) {
    let owner = match e.settings.origin("persona", level) {
        None => "默认的",
        Some(Scope::Channel(id)) if level.channel_id == Some(id) => "本频道单独的",
        Some(Scope::Channel(_)) => "所在频道的",
        Some(Scope::Category(_)) => "本类别的",
        Some(Scope::Guild(_)) => "全服务器的",
        Some(Scope::Global) => "bot 主人设的",
    };
    let text = e
        .settings
        .get("persona", level)
        .and_then(Value::as_str)
        .map(clean_persona)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PERSONA.into());
    (owner, text)
}

/// 单独改一项。不认识、不归管理员改的，返回 None。
pub(super) fn item(
    at: &At<'_>,
    e: &mut Engine<'_>,
    ctx: &Context<'_>,
    key: &str,
    notice: &str,
) -> Result<Option<Vec<Value>>> {
    let Some(spec) = super::admin_spec(key) else {
        return Ok(None);
    };
    if key == "persona" {
        return Ok(Some(personas(at, e, notice)));
    }
    let s = e.status(at.room, ctx.now)?;
    let e = &*e;
    let target = at.target(key);
    let level = at.level(target);
    let own = e.settings.overrides(target).get(key).cloned();

    let range = match spec.kind {
        Kind::Int(_, low, high) => format!("，能填 {low}～{high}"),
        _ => String::new(),
    };
    let mut lines = vec![
        discord_safe(spec.help),
        format!(
            "现在：**{}**（{}{range}）",
            discord_safe(&show(e, level, key)),
            at.from(e, key)
        ),
    ];
    match key {
        "proactive" => {
            lines.push(status::pace(e, at.room, &s));
            lines.extend(PRESETS.iter().map(|&(name, minutes, follow)| {
                let (low, high) = check_range(minutes);
                let after = if follow {
                    "聊起来就跟着"
                } else {
                    "说完就回到平时，不跟着聊"
                };
                format!("-# {name}：平时每 {low}～{high} 分钟看一眼，{after}")
            }));
        }
        "bubble" if show(e, level, key) != "关" => {
            lines.push(status::bubble(e, ctx, at.cid, &s));
        }
        "share_memory" => lines.push(status::share(e, ctx, at.room)?),
        _ => {}
    }
    let title = format!("{} · {}", spec.label, at.place(target));
    let mut blocks = vec![head(&title, notice, ""), ui::text(lines.join("\n"))];
    if !at.fixed(key) {
        blocks.push(at.scopes(&format!("at:{key}")));
    }

    let mark = |chosen| if chosen { Style::Main } else { Style::Plain };
    let put = |value: &str, name: &str, chosen: bool| {
        at.button(&format!("put:{key}:{value}"), name, mark(chosen))
    };
    let mut buttons = match spec.kind {
        _ if key == "bubble" => {
            let now = config::level_of(own.as_ref().unwrap_or(&json!("off"))).unwrap_or("off");
            LEVEL_LABELS
                .iter()
                .map(|&(code, name)| put(code, name, code == now))
                .collect()
        }
        Kind::Bool(_) => vec![
            put("on", "开", own == Some(json!(true))),
            put("off", "关", own == Some(json!(false))),
        ],
        Kind::Int(..) => vec![at.button(&format!("ask:{key}"), "填个数字", mark(own.is_some()))],
        _ => vec![at.button(&format!("ask:{key}"), "修改", mark(own.is_some()))],
    };
    if key != "bubble" {
        buttons.push(put("-", &inherit(e, at.room, target, spec), own.is_none()));
    }
    blocks.push(ui::row(buttons));
    if key == "proactive" {
        let now = status::preset(e, level);
        let pick = |(n, &(name, ..)): (usize, &(&str, usize, bool))| {
            at.button(&format!("pace:{n}"), name, mark(name == now))
        };
        blocks.push(ui::row(PRESETS.iter().enumerate().map(pick).collect()));
    }
    blocks.push(ui::row(vec![at.back()]));
    Ok(Some(blocks))
}

/// 不单独设的那个按钮，写上那样会变成什么。
fn inherit(e: &Engine<'_>, room: Room, target: Scope, spec: &Spec) -> String {
    let now = show(e, persona::above(room, target), spec.key);
    let name = if matches!(target, Scope::Guild(_)) {
        "默认"
    } else {
        "跟着上一级"
    };
    format!("{name}（{}）", now.trim_matches(['（', '）']))
}

/// 弹出来填数字、填别名的框。
pub(super) fn ask(at: &At<'_>, e: &Engine<'_>, key: &str) -> Option<Value> {
    let spec = super::admin_spec(key)?;
    let target = at.target(key);
    let now = e.settings.get(key, at.level(target));
    let (label, about, input) = match spec.kind {
        Kind::Int(_, low, high) => (
            format!("填 {low}～{high} 的整数"),
            spec.help,
            ui::input(
                "text",
                &now.map_or_else(String::new, |v| format_value(spec, v)),
                10,
                true,
            ),
        ),
        Kind::Text(..) if key == "aliases" => (
            "别名".into(),
            "消息里出现这些名字也算叫它。用逗号分隔，例如：DS,小D",
            ui::input(
                "text",
                now.and_then(Value::as_str).unwrap_or(""),
                300,
                false,
            ),
        ),
        _ => return None,
    };
    let title = format!("{} · {}", spec.label, super::label(target));
    Some(ui::form(
        at.id(&format!("fill:{key}")),
        &title,
        vec![ui::field(&label, about, input)],
    ))
}

/// 现在用的是谁的人设，以及每一级的修改按钮。
fn personas(at: &At<'_>, e: &Engine<'_>, notice: &str) -> Vec<Value> {
    let (owner, text) = current_persona(e, at.room);
    let shown: String = text.chars().take(1200).collect();
    let more = if text.chars().count() > 1200 {
        "\n> ……"
    } else {
        ""
    };
    let quote: Vec<_> = shown
        .lines()
        .map(|line| format!("> {}", discord_safe(line)))
        .collect();
    let now = format!(
        "<#{}> 现在用的是**{owner}**人设（{} 字）：\n{}{more}",
        at.cid,
        text.chars().count(),
        quote.join("\n")
    );
    let origin = e.settings.origin("persona", at.room);
    let mut levels = vec![(Scope::Guild(at.gid), "改全服务器的", "给全服务器写一份")];
    if let Some(category) = at.room.category_id {
        levels.push((
            Scope::Category(category),
            "改本类别的",
            "给本类别单独写一份",
        ));
    }
    levels.push((Scope::Channel(at.cid), "改本频道的", "给本频道单独写一份"));
    let buttons = levels
        .into_iter()
        .map(|(scope, change, write)| {
            let own = e.settings.overrides(scope).contains_key("persona");
            let used =
                origin == Some(scope) || origin.is_none() && matches!(scope, Scope::Guild(_));
            at.button(
                &format!("role:{}", code(scope)),
                if own { change } else { write },
                if used { Style::Main } else { Style::Plain },
            )
        })
        .collect();
    vec![
        head("人设", notice, "写它是谁、什么性格、和群友是什么关系"),
        ui::text(now),
        ui::row(buttons),
        ui::row(vec![at.back()]),
    ]
}

/// 编辑人设的框。原来是沿用上一级的，框里先放上一级的内容，原样交回来就还是沿用。
pub(super) fn role(at: &At<'_>, e: &Engine<'_>, target: Scope, limit: usize) -> Value {
    let base = persona::inherited(&e.settings, at.room, target);
    let own = e.settings.overrides(target);
    let text = own.get("persona").and_then(Value::as_str).unwrap_or(&base);
    let about = if matches!(target, Scope::Guild(_)) {
        "写它是谁、什么性格、和群友是什么关系。清空就是默认人设。"
    } else {
        "写它是谁、什么性格、和群友是什么关系。清空就是沿用上一级的人设。"
    };
    ui::form(
        at.id(&format!("persona:{}:{}", code(target), tag(base.trim()))),
        &format!("修改人设 · {}", super::label(target)),
        vec![ui::field(
            "人设",
            about,
            ui::paragraph("text", text, limit, false),
        )],
    )
}

/// 能收公告的只有文字频道和公告频道。
pub(super) fn text_channel(guild: &Value, channel: u64) -> Option<&Value> {
    rows(&guild["channels"]).find(|c| {
        id(&c["id"]) == Some(channel)
            && matches!(c["type"].as_u64(), Some(0 | 5))
            && (c["guild_id"].is_null() || id(&c["guild_id"]) == id(&guild["id"]))
    })
}

pub(super) fn news(at: &At<'_>, ctx: &Context<'_>, notice: &str) -> Result<Vec<Value>> {
    let now = ctx.db.announce_channel(at.gid as i64)?.map(|c| c as u64);
    let mut pick = json!({"type":8,"custom_id":at.id("news-set"),"channel_types":[0,5],
        "placeholder":"选一个频道来收公告"});
    // 频道已经删掉的话不能写成默认值，Discord 会拒收整个面板。
    if let Some(cid) = now.filter(|&c| text_channel(at.guild, c).is_some()) {
        pick["default_values"] = json!([{"id":cid.to_string(),"type":"channel"}]);
    }
    let mut buttons = vec![at.back()];
    if now != Some(at.cid) && text_channel(at.guild, at.cid).is_some() {
        buttons.push(at.button("news-here", "就发到这个频道", Style::Plain));
    }
    if now.is_some() {
        buttons.push(at.button("news-off", "不收了", Style::Plain));
    }
    Ok(vec![
        head(
            "更新公告",
            notice,
            "说的是 bot 有什么新功能、改了什么，不会 @ 任何人",
        ),
        ui::text(match now {
            Some(cid) => format!("现在：bot 主人发的更新公告会发到 <#{cid}>。"),
            None => "现在：不收。选一个频道，以后 bot 主人发更新公告时就会发到那里。".into(),
        }),
        ui::row(vec![pick]),
        ui::row(buttons),
    ])
}

/// 只有字的一页：详细状态、哪里会回应。
pub(super) fn reading(at: &At<'_>, verb: &str, title: &str, text: &str, page: usize) -> Vec<Value> {
    let pages = split_for_discord(text, PAGE_CHARS);
    let page = page.min(pages.len().saturating_sub(1));
    let mut buttons = vec![at.back()];
    buttons.extend(lists::turn(&at.prefix(), verb, page, pages.len()));
    buttons.push(at.button(&format!("{verb}:{page}:again"), "刷新", Style::Plain));
    vec![
        head(title, "", ""),
        lists::numbered(
            pages.get(page).map_or("（没有内容）", String::as_str),
            page,
            pages.len(),
        ),
        ui::row(buttons),
    ]
}

/// 清空以前再问一次。back 是不清空时回到哪里。
pub(super) fn confirm(at: &At<'_>, title: &str, text: &str, sure: &str, back: &str) -> Vec<Value> {
    vec![
        head(title, "", ""),
        ui::text(text),
        ui::row(vec![
            at.button(back, "‹ 不清空，返回", Style::Plain),
            at.button(sure, "确认清空", Style::Danger),
        ]),
    ]
}
