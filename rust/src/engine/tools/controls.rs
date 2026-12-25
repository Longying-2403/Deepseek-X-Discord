//! 只在当前点名轮执行外部操作。回复引用、工具返回及旧历史均不构成桌面授权。
use super::{
    Action, Channel, Engine, Features, Mode, Round, Store, SystemPrompt, View, neutralize, one_line,
};
use crate::{
    actions::{DesktopOp, MusicOp},
    desktop::Hub,
    prompts as p,
    voice::{Ask, Voice},
};
use regex::Regex;
use std::{
    collections::HashSet,
    rc::{Rc, Weak},
    sync::LazyLock,
};

#[derive(Default)]
pub(super) struct Controls {
    pub(super) desktop: Option<Hub>,
    voice: Option<Voice>,
    grant: Weak<()>,
}

impl Controls {
    pub(super) fn prepare(
        e: &Engine<'_>,
        st: &Channel,
        view: &View<'_, &Store>,
        sys: &mut SystemPrompt,
        f: &Features,
        mode: Mode,
    ) -> Self {
        let room = st.room;
        let voice = f
            .voice
            .clone()
            .filter(|v| room.dm.is_none() && v.enabled(room.guild));
        sys.music = voice.is_some();
        let desktop = f.desktop.clone().filter(|_| {
            mode == Mode::Mention
                && room.dm.is_some()
                && room.dm == e.owner
                && view.get("desktop").is_some_and(|v| v == true)
        });
        if let Some(h) = &desktop {
            sys.desktop = Some(
                h.names()
                    .iter()
                    .map(|s| neutralize(&one_line(s, 40)))
                    .collect(),
            );
        }
        Self {
            desktop,
            voice,
            grant: Rc::downgrade(&e.settings.controls),
        }
    }
}

const UNCLEAR: &str = "（没有操作电脑。原话没有明确要求对这个目标执行这项操作。若只是在讨论就正常回答，需要操作时请他明确指定一个动作和目标。）";

/// 去掉明确的请求用语，只把整个宾语作为待核对目标，不从后文搜索应用名。
fn requested_target(text: &str, op: DesktopOp) -> Option<&str> {
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)\A
            (?:(?:(?<ask>能不能|能否|可以|(?:can|could)\s+you\b)
                 |麻[烦煩]|[请請]|[帮幫][我忙]|[给給]我|[现現]在|[你妳]|please\b)\s*)*
            (?:(?<open>打[开開]|[开開][启啟]?|open\s+)
              |(?<launch>[启啟][动動]|(?:start|launch)\s+)
              |(?<browse>[访訪][问問]|[浏瀏][览覽]|browse\s+)
              |(?<close>[关關][闭閉掉]?|退出|(?:close|quit)\s+)
              |(?<ba>把))\s*",
        )
        .unwrap()
    });
    static END_VERB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:(?<open>打[开開]|[开開][启啟]?|[启啟][动動])|(?<close>[关關][闭閉掉]?|退出))(?:了|一下)?\z").unwrap()
    });
    let text = text.trim();
    if text.contains(['\n', '\r']) {
        return None;
    }
    let cmd = COMMAND.captures(text)?;
    let mut rest = &text[cmd.get(0)?.end()..];
    if cmd.name("ba").is_none() {
        rest = rest.strip_prefix("一下").unwrap_or(rest).trim_start();
    }
    if op == DesktopOp::Url {
        if cmd.name("open").is_none() && cmd.name("browse").is_none() {
            return None;
        }
        // 链接中的查询参数及英文标点必须逐字保留。Discord 的 <...> 仅包裹链接。
        let link = rest.strip_suffix(['。', '！']).unwrap_or(rest).trim_end();
        return Some(
            link.strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .unwrap_or(link),
        );
    }
    if rest.contains("://") || rest.ends_with(['?', '？']) && cmd.name("ask").is_none() {
        return None;
    }
    rest = rest
        .trim_end_matches(['。', '！', '.', '!', '?', '？'])
        .trim_end();
    rest = rest.strip_suffix('吧').unwrap_or(rest).trim_end();
    if cmd.name("ask").is_some() {
        rest = rest.strip_suffix(['吗', '嗎']).unwrap_or(rest).trim_end();
    }
    let verb = if cmd.name("ba").is_some() {
        let end = END_VERB.captures(rest)?;
        rest = rest[..end.get(0)?.start()].trim_end();
        end
    } else {
        cmd
    };
    match op {
        DesktopOp::Close if verb.name("close").is_some() => Some(rest),
        DesktopOp::Open if verb.name("open").is_some() || verb.name("launch").is_some() => {
            Some(rest)
        }
        _ => None,
    }
}

async fn desktop(
    r: &Round,
    to: Option<i32>,
    op: DesktopOp,
    target: &str,
    attempted: &mut HashSet<u64>,
) -> String {
    let Some(h) = &r.tools.controls.desktop else {
        return p::DESKTOP_OFF.into();
    };
    let Some(m) = r
        .caller(to)
        .filter(|m| m.from_owner && m.private && Some(m.author_id) == r.lease.room.dm)
    else {
        return p::DESKTOP_NOT_OWNER.into();
    };
    let direct = m.authored_text.as_deref().unwrap_or(&m.text);
    let Some(wanted) = requested_target(direct, op) else {
        return UNCLEAR.into();
    };
    let (verb, key) = if op == DesktopOp::Url {
        if wanted != target {
            return p::DESKTOP_URL_NOT_HIS.into();
        }
        ("url", target.to_owned())
    } else {
        let Some(key) = h.resolve_exact(target) else {
            let names = h.names().join("、");
            return p::DESKTOP_NO_APP
                .replace("{name}", &neutralize(&one_line(target, 40)))
                .replace(
                    "{apps}",
                    if names.is_empty() {
                        "还没有"
                    } else {
                        &names
                    },
                );
        };
        if h.resolve_exact(wanted).as_ref() != Some(&key) {
            return UNCLEAR.into();
        }
        (
            if op == DesktopOp::Close {
                "close"
            } else {
                "open"
            },
            key,
        )
    };
    // 模型可能分别用程序名和别名重复请求。同一条原话最多授权一次下发。
    if !attempted.insert(m.message_id) {
        return "（这条桌面指令已处理，不重复执行。）".into();
    }
    let (ok, text) = h
        .run_if(verb, &key, || {
            let go = r.lease.guard().live()
                && r.tools.controls.grant.upgrade().is_some()
                && r.source_current(m.message_id);
            if go {
                r.lease.batch.settled.set(true);
                r.lease.batch.handled.borrow_mut().insert(m.message_id);
            }
            go
        })
        .await;
    let result = if ok {
        text
    } else {
        format!("没办成：{text}")
    };
    p::DESKTOP_RESULT.replace("{text}", &neutralize(&one_line(&result, 300)))
}

pub(super) async fn execute(r: &Round, actions: &[Action], sections: &mut Vec<String>) {
    if r.mode != Mode::Mention {
        return;
    }
    let room = r.lease.room;
    let mut music = Vec::new();
    let mut orders = HashSet::new();
    let mut unknown = false;
    for action in actions {
        if let Action::Music { to, op } = action {
            if let Some(m) = r.listener(*to, op) {
                if !matches!(op, MusicOp::Queue) {
                    orders.insert(m.message_id);
                }
                music.push(Ask {
                    user: m.author_id,
                    name: m.author_name.clone(),
                    said: m.text.clone(),
                    op: op.clone(),
                });
            } else {
                unknown = true;
            }
        }
    }
    let guard = r.lease.guard();
    if !guard.live() || r.tools.controls.grant.upgrade().is_none() {
        return;
    }
    let result = |text: &str| p::MUSIC_RESULT.replace("{text}", &neutralize(&one_line(text, 800)));
    if unknown {
        sections.push(result("不知道是谁要点歌，这次没点"));
    }
    if !music.is_empty() {
        // 看队列放在最后，“放 X，再看看队列”看到的是放好以后的。
        music.sort_by_key(|ask| matches!(ask.op, MusicOp::Queue));
        if let Some(v) = &r.tools.controls.voice {
            if !orders.is_empty() {
                r.lease.batch.settled.set(true);
                r.lease.batch.handled.borrow_mut().extend(orders);
            }
            let (texts, _) = v.request(room.guild, room.id, &music, true).await;
            sections.extend(texts.iter().map(|text| result(text)));
        } else {
            sections.push(p::MUSIC_OFF.into());
        }
    }
    let mut attempted = HashSet::new();
    for action in actions {
        if let Action::Desktop { to, op, target } = action {
            if !guard.live() || r.tools.controls.grant.upgrade().is_none() {
                break;
            }
            sections.push(desktop(r, *to, *op, target, &mut attempted).await);
        }
    }
}
