//! 几个面板共用的页面：标题、分页的列表、点开的一条、动手前再问一次，还有按钮编号的写法。
use super::ui::{self, Style};
use crate::{
    config::{Kind, LEVEL_LABELS, Spec, format_value, level_of},
    textutil::{one_line, split_for_discord},
};
use serde_json::{Value, json};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};

/// 一次点击。编号写全了要做什么：<前缀><做什么>:<参数…>，所以 Bot 重启以后按钮照样能用。
pub(super) struct Click<'a> {
    pub verb: &'a str,
    args: Vec<&'a str>,
}

impl<'a> Click<'a> {
    /// what 是编号去掉前缀以后的部分。
    pub fn of(what: &'a str) -> Self {
        let mut parts = what.split(':');
        Self {
            verb: parts.next().unwrap_or(""),
            args: parts.collect(),
        }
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

/// 标题下面那一行写刚改了什么，没改过就写提示。位置固定，点完按钮下面不会跟着跳。
pub(super) fn head(title: &str, notice: &str, hint: &str) -> Value {
    ui::text(match (notice, hint) {
        ("", "") => format!("### {title}"),
        ("", hint) => format!("### {title}\n-# {hint}"),
        (notice, _) => format!("### {title}\n{notice}"),
    })
}

/// 首页的一行：现在是什么，下面灰色小字写它管什么。
pub(super) fn line(name: &str, now: &str, about: &str, button: Value) -> Value {
    ui::line(format!("**{name}**：{now}\n-# {about}"), button)
}

/// 每个面板都用 home 回首页。
pub(super) fn back(prefix: &str) -> Value {
    up(prefix, "home")
}

fn up(prefix: &str, page: &str) -> Value {
    ui::button(format!("{prefix}{page}"), "‹ 返回", Style::Plain)
}

/// 一页最多几条、几个字。选单最多 25 项，整个面板最多 4000 个字，标题和提示也算在里面。
const PAGE_ITEMS: usize = 20;
const PAGE_CHARS: usize = 2600;
/// 列表里一条最多显示几个字，点开能看全文。
const LINE_CHARS: usize = 300;
/// 只有字的页面，一页最多几个字。
const READ_CHARS: usize = 3500;

/// 分页。每次都重新查过再分，页数变少了就退回最后一页。
fn paged(lines: &[String], page: usize) -> (Range<usize>, usize, usize) {
    let (mut starts, mut chars) = (vec![0], 0);
    for (n, line) in lines.iter().enumerate() {
        let size = line.chars().count() + 1;
        let start = *starts.last().unwrap();
        if n > start && (n - start == PAGE_ITEMS || chars + size > PAGE_CHARS) {
            starts.push(n);
            chars = 0;
        }
        chars += size;
    }
    let page = page.min(starts.len() - 1);
    let end = starts.get(page + 1).copied().unwrap_or(lines.len());
    (starts[page]..end, page, starts.len())
}

/// 正文最后写第几页，只有一页就不写。
pub(super) fn numbered(text: &str, page: usize, pages: usize) -> Value {
    ui::text(if pages < 2 {
        text.to_owned()
    } else {
        format!("{text}\n-# 第 {} / {pages} 页", page + 1)
    })
}

/// 翻页的两个按钮，只有一页就不放。同一条消息里的编号不能重复，所以后面加上方向。
pub(super) fn turn(
    prefix: &str,
    (verb, tail): (&str, &str),
    page: usize,
    pages: usize,
) -> Vec<Value> {
    if pages < 2 {
        return Vec::new();
    }
    let button = |to: usize, way: &str, name: &str, off: bool| {
        let id = format!("{prefix}{verb}:{to}{tail}:{way}");
        let mut b = ui::button(id, name, Style::Plain);
        b["disabled"] = off.into();
        b
    };
    vec![
        button(page.saturating_sub(1), "back", "上一页", page == 0),
        button(page + 1, "next", "下一页", page + 1 == pages),
    ]
}

/// 列表页：上面是说明，中间一条一条列出来，下面选一条点开。
#[derive(Default)]
pub(super) struct List<'a> {
    pub verb: &'a str,
    /// 一步一步选的时候，前面选好的写成 “:甲:乙”，跟在页码后面。
    pub tail: String,
    /// 返回哪一页，不写就是首页。
    pub from: &'a str,
    pub title: String,
    pub about: Vec<String>,
    pub lines: Vec<String>,
    /// 选单里每一条的编号和名字，和 lines 一一对应。
    pub picks: Vec<(String, String)>,
    pub hint: &'a str,
    pub empty: &'a str,
    pub buttons: Vec<Value>,
}

impl List<'_> {
    pub fn view(self, prefix: &str, page: usize, notice: &str) -> Vec<Value> {
        let lines: Vec<_> = (self.lines.iter().map(|l| one_line(l, LINE_CHARS))).collect();
        let (range, page, pages) = paged(&lines, page);
        let mut text = self.about;
        text.extend_from_slice(&lines[range.clone()]);
        if lines.is_empty() {
            text.push(self.empty.into());
        }
        let mut blocks = vec![
            head(&self.title, notice, ""),
            numbered(&text.join("\n"), page, pages),
        ];
        if !lines.is_empty() {
            let options = (self.picks[range].iter())
                .map(|(value, name)| ui::option(value, name, ""))
                .collect();
            let id = format!("{prefix}{}-pick:{page}{}", self.verb, self.tail);
            blocks.push(ui::select(id, self.hint, options));
        }
        let from = if self.from.is_empty() {
            "home"
        } else {
            self.from
        };
        let mut buttons = vec![up(prefix, from)];
        buttons.extend(turn(prefix, (self.verb, &self.tail), page, pages));
        buttons.extend(self.buttons);
        blocks.push(ui::row(buttons));
        blocks
    }
}

/// 点开的一条。list 是回列表的编号，acts 是能对它做的事。
pub(super) fn opened(
    title: &str,
    notice: &str,
    text: &str,
    list: &str,
    acts: Vec<Value>,
) -> Vec<Value> {
    let mut buttons = vec![ui::button(list, "‹ 返回列表", Style::Plain)];
    buttons.extend(acts);
    vec![head(title, notice, ""), ui::text(text), ui::row(buttons)]
}

/// 只有字的一页，长了就分页。
pub(super) fn reading(
    prefix: &str,
    verb: &str,
    title: &str,
    text: &str,
    page: usize,
) -> Vec<Value> {
    let pages = split_for_discord(text, READ_CHARS);
    let page = page.min(pages.len().saturating_sub(1));
    let mut buttons = vec![back(prefix)];
    buttons.extend(turn(prefix, (verb, ""), page, pages.len()));
    let again = format!("{prefix}{verb}:{page}:again");
    buttons.push(ui::button(again, "刷新", Style::Plain));
    vec![
        head(title, "", ""),
        numbered(
            pages.get(page).map_or("（没有内容）", String::as_str),
            page,
            pages.len(),
        ),
        ui::row(buttons),
    ]
}

/// 做了就找不回来的事，动手前再问一次。no、yes 是两个按钮的编号和名字。
pub(super) fn confirm(title: &str, text: &str, no: (&str, &str), yes: (&str, &str)) -> Vec<Value> {
    vec![
        head(title, "", ""),
        ui::text(text),
        ui::row(vec![
            ui::button(no.0, no.1, Style::Plain),
            ui::button(yes.0, yes.1, Style::Danger),
        ]),
    ]
}

/// 改一项设置的那几个按钮：开关、几档，或者弹窗里填。own 是这一级单独设的值，现在用的那个是蓝色的。
/// last 是“不单独设了”那个按钮上的字。
pub(super) fn values(prefix: &str, spec: &Spec, own: Option<&Value>, last: Option<&str>) -> Value {
    let mark = |chosen| if chosen { Style::Main } else { Style::Plain };
    let put = |value: &str, name: &str, chosen| {
        ui::button(
            format!("{prefix}put:{}:{value}", spec.key),
            name,
            mark(chosen),
        )
    };
    let ask = |name| {
        ui::button(
            format!("{prefix}ask:{}", spec.key),
            name,
            mark(own.is_some()),
        )
    };
    let mut buttons = match spec.kind {
        Kind::Bool(_) => vec![
            put("on", "开", own == Some(&json!(true))),
            put("off", "关", own == Some(&json!(false))),
        ],
        Kind::Text(_, codes) if !codes.is_empty() => {
            let now = own.and_then(|v| level_of(v).ok());
            let known = LEVEL_LABELS.iter().filter(|(code, _)| codes.contains(code));
            known
                .map(|&(code, name)| put(code, name, now == Some(code)))
                .collect()
        }
        Kind::Text(..) => vec![ask("修改")],
        Kind::Int(..) | Kind::Float(..) => vec![ask("填个数字")],
    };
    if let Some(last) = last {
        buttons.push(put("-", last, own.is_none()));
    }
    ui::row(buttons)
}

/// 弹出来填一项设置的框。只有开关、几档的不用填。
pub(super) fn fill(prefix: &str, spec: &Spec, now: Option<&Value>, place: &str) -> Option<Value> {
    let number = |label| (label, 20, true);
    let (label, limit, required) = match spec.kind {
        Kind::Int(_, low, high) => number(format!("填 {low}～{high} 的整数")),
        Kind::Float(_, low, high) => number(format!("填 {low}～{high} 的数字")),
        Kind::Text(_, []) => (spec.label.to_owned(), 300, false),
        _ => return None,
    };
    let now = match (spec.kind, now) {
        (_, None) => String::new(),
        (Kind::Text(..), Some(v)) => v.as_str().unwrap_or("").to_owned(),
        (_, Some(v)) => format_value(spec, v),
    };
    let input = ui::input("text", &now, limit, required);
    Some(ui::form(
        format!("{prefix}fill:{}", spec.key),
        &format!("{} · {place}", spec.label),
        vec![ui::field(&label, spec.help, input)],
    ))
}
