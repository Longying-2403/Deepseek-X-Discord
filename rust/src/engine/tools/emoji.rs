//! 服务器自己的表情：第一次见到时看一眼图，记下一句说明，以后只附说明，不再为它花看图的钱。
use super::{Http, Round, media::Reader};
use crate::{
    engine::Failure,
    llm::{DeepSeekClient, RequestOptions, Thinking, build_payload},
    models::{ChatMessage, CustomEmoji, Role},
    prompts::{EMOJI_LOOK, SystemPrompt, build_system_prompt},
    render::{RoundOptions, neutralize, render_emojis},
    store::Store,
    textutil::one_line,
};
use futures_util::future::join_all;
use rusqlite::Result;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

/// 一轮最多看几个没见过的，放在一起问。
const MAX_LOOKS: usize = 10;
/// 上次没看成的最多补看几个。每个单独问：说不定就是其中一张让一起问的都没看成。
const MAX_RETRIES: usize = 2;
const MAX_BYTES: usize = 1_000_000;
const SIDE: usize = 128;
const MAX_TOKENS: usize = 400;
const MAX_NOTE: usize = 24;
/// 回话在等它，太久就先不看了。
const WAIT: Duration = Duration::from_secs(8);
const CDN: &[&str] = &["discordapp.com"];

/// 这一轮要看哪几个，每组问一次。
pub(super) fn unseen(
    store: &Store,
    round: &Round,
    render: &RoundOptions,
    at: f64,
) -> Result<Vec<Vec<CustomEmoji>>> {
    if !round.tools.vision {
        return Ok(Vec::new());
    }
    // 叫它的那几条先看，其余的从最近的开始。
    let messages = || round.numbered.iter().rev().map(|(_, m)| m);
    let used = messages()
        .filter(|m| m.trigger)
        .chain(messages().filter(|m| !m.trigger))
        .flat_map(|m| &m.emojis)
        .chain(render.reactions.iter().map(|r| &r.emoji));
    let mut seen = HashSet::new();
    let (mut fresh, mut groups) = (Vec::new(), Vec::new());
    for e in used.filter(|e| e.id != 0 && e.note.is_empty()) {
        if !seen.insert(e.id) {
            continue;
        }
        match store.emoji_note(e.id)? {
            None if fresh.len() < MAX_LOOKS => fresh.push(e.clone()),
            Some(old) if groups.len() < MAX_RETRIES && old.due(at) => groups.push(vec![e.clone()]),
            _ => {}
        }
    }
    if !fresh.is_empty() {
        groups.push(fresh);
    }
    Ok(groups)
}

impl<H: Http> Reader<'_, '_, H> {
    /// 看一组表情，说明写进库里。没看成的也记一笔，隔一阵再看。预算不够、已经不用回话了的不算。
    pub async fn look(
        &self,
        chat: &DeepSeekClient<'_, impl Http>,
        guild: u64,
        emojis: Vec<CustomEmoji>,
    ) -> Result<()> {
        let store = self.meter.store;
        let deadline = Instant::now() + WAIT;
        let pictures = join_all(emojis.iter().map(|e| async move {
            let url = format!("https://cdn.discordapp.com/emojis/{}.png", e.id);
            let fetched = self.web.http().fetch(&url, MAX_BYTES, Some(CDN)).await;
            self.parser.emoji_bytes(fetched.ok()?.0, SIDE).await
        }));
        let pictures = timeout_at(deadline, pictures).await.unwrap_or_default();
        if !self.guard.live() {
            return Ok(());
        }
        let mut shown = Vec::new();
        let mut pictures = pictures.into_iter();
        for e in &emojis {
            if let Some(uri) = pictures.next().flatten() {
                shown.push((e, uri));
            } else {
                store.save_emoji_note(e.id, "", (self.clock)())?;
            }
        }
        if shown.is_empty() {
            return Ok(());
        }
        let named = shown.iter().map(|(e, uri)| (e.name.as_str(), uri.as_str()));
        let input = [
            ChatMessage::new(Role::System, EMOJI_LOOK),
            ChatMessage::new(Role::User, render_emojis(named)),
        ];
        let mut options = RequestOptions::for_chat(guild, Thinking::Off, self.cfg);
        options.max_tokens = Some(MAX_TOKENS);
        let now = || (self.clock)();
        let Some(hold) = self.meter.ask("emoji", &input, options.max_tokens, now())? else {
            return Ok(());
        };
        let payload = build_payload(self.meter.model(), &input, &options);
        let request = chat.complete_checked(
            &payload,
            1.,
            || self.guard.current(store),
            &hold,
            self.clock,
        );
        let answer = match timeout_at(deadline, request).await {
            Ok(Ok(done)) => {
                hold.settle(done.usage, "emoji", now())?;
                done.content
            }
            // 等不及了：已经发出去的那次，费用按估算留在账上。
            Err(_) => String::new(),
            Ok(Err(Failure::Timeout)) => {
                hold.timeout(now())?;
                String::new()
            }
            Ok(Err(Failure::Rejected { usage, .. })) => {
                hold.fail(usage, now())?;
                String::new()
            }
            Ok(Err(Failure::Cancelled(_))) => return Ok(()),
            Ok(Err(Failure::Ledger(err))) => return Err(err),
        };
        for ((e, _), note) in shown.iter().zip(notes(&answer)) {
            store.save_emoji_note(e.id, &note, now())?;
        }
        Ok(())
    }
}

/// 按编号依次取说明。没写的、格式不对的都是空的。
fn notes(answer: &str) -> impl Iterator<Item = String> {
    let body = answer.find('{').zip(answer.rfind('}'));
    let body = body.and_then(|(start, end)| answer.get(start..=end));
    let data: Value = serde_json::from_str(body.unwrap_or_default()).unwrap_or_default();
    (1..).map(move |n: usize| {
        let note = data[n.to_string()].as_str().unwrap_or_default();
        neutralize(&one_line(note, MAX_NOTE))
            .trim_end_matches(['。', '.'])
            .to_owned()
    })
}

/// 系统提示里那份表情名单附着的说明。新记下一句就改名单，后面整段聊天记录的缓存都要作废，
/// 比看图贵得多。所以先照上次的写，等系统提示别的地方也变了，再一起换成新的。
#[derive(Default)]
pub(in crate::engine) struct Palette {
    rest: u64,
    notes: HashMap<String, String>,
}

impl Palette {
    pub fn write(&mut self, mut system: SystemPrompt) -> String {
        let notes = std::mem::take(&mut system.emoji_notes);
        let mut rest = DefaultHasher::new();
        build_system_prompt(&system).hash(&mut rest);
        let rest = rest.finish();
        if self.rest != rest {
            *self = Self { rest, notes };
        }
        system.emoji_notes.clone_from(&self.notes);
        build_system_prompt(&system)
    }
}
