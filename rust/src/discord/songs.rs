//! 点歌：/ds-music 填了歌名就点，不填就打开播放面板。
//! 面板大家都看得到、都能点，谁做了什么写在标题下面。能不能操作由辅助进程核对：要和它在同一个语音频道里。
use super::{
    commands::Interaction,
    naming::safe,
    pages::{Click, head},
    ui::{self, Style, Tone},
};
use crate::{
    actions::{MusicOp, Removal},
    music::Board,
    textutil::{discord_safe, one_line},
};
use serde_json::Value;

pub(super) const PREFIX: &str = "p8song:";
/// 歌名、链接最多几个字，和命令里的一样。
const SONG_CHARS: usize = 200;

/// 要做的事。
pub(super) enum Press {
    /// 打开面板，或者刷新。
    Look,
    /// 弹出点歌的框。
    Ask,
    Do(MusicOp),
}

pub(super) fn press(i: &Interaction) -> Option<Press> {
    let given = |key: &str| i.options[key].as_str().unwrap_or("").trim().to_owned();
    let Some(what) = i.custom_id.strip_prefix(PREFIX) else {
        let song = given("歌");
        return Some(if song.is_empty() {
            Press::Look
        } else {
            Press::Do(MusicOp::Play(song))
        });
    };
    let click = Click::of(what);
    if (i.kind == 5) != (click.verb == "play") {
        return None;
    }
    // 按编号删，不是按“正在放的那首”切：两个人一起点切歌，只切一首。
    let drop = |song: String| Press::Do(MusicOp::Remove(Removal::Query(song)));
    Some(match click.verb {
        "look" => Press::Look,
        "ask" => Press::Ask,
        "play" => Press::Do(MusicOp::Play(given("song"))),
        "pause" => Press::Do(MusicOp::Pause),
        "resume" => Press::Do(MusicOp::Resume),
        "clear" => Press::Do(MusicOp::Clear),
        "stop" => Press::Do(MusicOp::Stop),
        "skip" | "undo" => drop(format!("id:{}", click.arg(0))),
        "drop" => drop(given("value")),
        _ => return None,
    })
}

fn button(what: &str, label: &str, style: Style) -> Value {
    ui::button(format!("{PREFIX}{what}"), label, style)
}

/// 面板上选的歌写成 id:编号，按钮里只放编号。
fn serial(choice: &str) -> &str {
    choice.trim_start_matches("id:")
}

/// 只有一句话。
pub(super) fn plain(text: &str) -> Value {
    ui::body(Tone::Normal, vec![ui::text(discord_safe(text))])
}

/// 用命令点完歌的那一条：一句结果，和两个小按钮。added 是刚点上的那首。
pub(super) fn result(text: &str, added: Option<&str>) -> Value {
    let mut buttons = vec![button("look", "播放面板", Style::Plain)];
    if let Some(song) = added {
        let undo = format!("undo:{}", serial(song));
        buttons.push(button(&undo, "点错了，删掉", Style::Plain));
    }
    let blocks = vec![ui::text(discord_safe(text)), ui::row(buttons)];
    ui::body(Tone::Normal, blocks)
}

/// 找歌要几秒，这时候写在面板上的话。
pub(super) fn looking(who: &str, song: &str) -> String {
    let song = discord_safe(&one_line(song, 60));
    format!("**{who}** 点了「{song}」，正在找……")
}

/// notice 是刚才谁做了什么。
pub(super) fn card(board: &Board, notice: &str) -> Value {
    let busy = board.playing || board.queued > 0;
    let title = match board {
        Board { paused: true, .. } => "暂停中",
        Board { playing: true, .. } => "正在放歌",
        _ if busy => "马上开始放",
        _ => "没在放歌",
    };
    let hint = match &board.place {
        Some(place) => format!("在「{}」里，和它在同一个语音频道的人都能点", safe(place)),
        None => "先进一个语音频道，再点一首".into(),
    };
    let text = if busy {
        discord_safe(&board.text)
    } else {
        "想听什么就点一首：写歌名（加上歌手更准），或者贴 B站视频链接。\n也可以直接叫它“放首晴天”。"
            .into()
    };
    let mut blocks = vec![head(title, notice, &hint), ui::text(text)];
    if let Some((_, first)) = board.songs.first() {
        let mut pause = if board.paused {
            button("resume", "继续", Style::Good)
        } else {
            button("pause", "暂停", Style::Plain)
        };
        // 第一首还在下载，没有能暂停的。
        pause["disabled"] = (!board.playing).into();
        let skip = button(&format!("skip:{}", serial(first)), "切歌", Style::Plain);
        let mut buttons = vec![pause, skip];
        if board.playing && board.queued > 0 {
            buttons.push(button("clear", "清空后面的", Style::Plain));
        }
        buttons.push(button("stop", "停止", Style::Danger));
        blocks.push(ui::row(buttons));
    }
    if board.songs.len() > 1 {
        let songs = (board.songs.iter()).map(|(name, value)| ui::option(value, name, ""));
        let id = format!("{PREFIX}drop");
        blocks.push(ui::select(id, "删掉哪一首", songs.collect()));
    }
    let ask = if busy { Style::Plain } else { Style::Main };
    let mut buttons = vec![
        button("ask", "点一首", ask),
        button("look", "刷新", Style::Plain),
    ];
    if !busy && board.place.is_some() {
        buttons.push(button("stop", "让它离开", Style::Plain));
    }
    blocks.push(ui::row(buttons));
    ui::body(Tone::Normal, blocks)
}

/// 管理员不让它在这个频道说话了，和它一起听歌的人还能叫停。只有点的人看得到。
pub(super) fn only_stop(board: &Board) -> Value {
    let blocks = vec![
        head(
            "还能叫停",
            "",
            "管理员不让它在这个频道说话了，点歌要换个频道",
        ),
        ui::text(discord_safe(&board.text)),
        ui::row(vec![button("stop", "停止，离开语音频道", Style::Danger)]),
    ];
    ui::panel(false, Tone::Normal, blocks)
}

pub(super) fn form() -> Value {
    let song = ui::field(
        "歌名，或者 B站视频链接、BV 号",
        "比如“周杰伦 晴天”。只能放 B站的，不放直播",
        ui::input("song", "", SONG_CHARS, true),
    );
    ui::form(format!("{PREFIX}play"), "点一首歌", vec![song])
}
