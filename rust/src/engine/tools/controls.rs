//! 只在当前点名轮执行外部操作。回复引用、工具返回及旧历史均不构成桌面授权。
use super::{
    Action, Channel, Engine, Features, Mode, Round, Store, SystemPrompt, View, neutralize, one_line,
};
use crate::{
    actions::{DesktopOp, MusicOp},
    desktop::Hub,
    models::IncomingMessage,
    prompts as p,
    voice::Voice,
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
            .filter(|v| room.dm.is_none() && v.enabled(room.guild, room.id));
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

fn caller(round: &Round, to: Option<i32>) -> Option<&IncomingMessage> {
    let sid = to
        .filter(|n| round.targets.contains(n))
        .or_else(|| round.targets.last().copied())?;
    round
        .numbered
        .iter()
        .find(|(n, m)| *n == sid && m.trigger && !m.is_bot)
        .map(|(_, m)| m)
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
    let Some(m) =
        caller(r, to).filter(|m| m.from_owner && m.private && Some(m.author_id) == r.lease.room.dm)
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
            r.lease.guard().live() && r.tools.controls.grant.upgrade().is_some()
        })
        .await;
    let result = if ok {
        text
    } else {
        format!("没办成：{text}")
    };
    p::DESKTOP_RESULT.replace("{text}", &neutralize(&one_line(&result, 300)))
}

pub(super) async fn execute(
    r: &Round,
    actions: &[Action],
    sections: &mut Vec<String>,
    clock: &impl Fn() -> f64,
) -> bool {
    let mut acted = false;
    if r.mode != Mode::Mention {
        return acted;
    }
    let room = r.lease.room;
    let mut music = vec![];
    for action in actions {
        if let Action::Music { to, op } = action
            && let Some(m) = caller(r, *to)
        {
            music.push((m.author_id, op.clone()));
        }
    }
    let guard = r.lease.guard();
    if !guard.live() || r.tools.controls.grant.upgrade().is_none() {
        return acted;
    }
    for batch in music.chunk_by(|a, b| a.0 == b.0) {
        if let Some(v) = &r.tools.controls.voice {
            let ops = batch.iter().map(|(_, op)| op.clone()).collect::<Vec<_>>();
            acted |= ops.iter().any(|op| !matches!(op, MusicOp::Queue));
            let text = v.request(room.guild, room.id, batch[0].0, &ops, clock());
            sections.push(p::MUSIC_RESULT.replace("{text}", &neutralize(&one_line(&text, 800))));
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
    acted || !attempted.is_empty()
}

/// Python 的对照模板仍保留原版说明。只在接入本地曲库时替换点歌段落。
pub(in crate::engine) fn local_prompt(mut s: String) -> String {
    if let Some(start) = s.find("## 点歌\n")
        && let Some(end) = s[start..].find("- 有人要从队列里删歌")
    {
        s.replace_range(start..start+end,"## 点歌\n- 只在被叫到时操作指定语音频道。只能点已获授权的本地曲库里的音频，不能下载外部链接。query 写文件名或歌曲名。播放、跳过、暂停、继续、停止和修改队列都要求发起人在该语音频道内。查看队列用 queue。\n");
    }
    s.replace("能用（只能放 B站的视频，不放直播）", "能用（仅限本地曲库）")
        .replace("歌名 歌手，或者 B站链接", "本地曲目名称")
}
