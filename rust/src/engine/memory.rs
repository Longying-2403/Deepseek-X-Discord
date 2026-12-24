//! 一轮对话所见的卡片和记忆。写入时只认该轮看到的版本和编号。
use crate::{
    actions::{Action, parse_actions},
    config::AppConfig,
    models::{ChannelInfo, IncomingMessage},
    prompts::SystemPrompt,
    render::{card_texts, public_lines},
    settings::View,
    store::{
        CardStore, MemoryStore, Store,
        cards::SHARED,
        chat::Conversation,
        memories::{DmMemory, Memory},
    },
};
use rusqlite::Result;
use std::collections::{BTreeMap, BTreeSet};
mod context;
mod ops;
mod quotes;
mod writes;
pub(in crate::engine) use ops::batch_secrets;
pub use ops::{DmResult, apply_dm_ops, memory_op, reveals};
pub use quotes::{copies_card, screen_texts};

pub fn card_scope(store: &Store, cards: Option<&CardStore>, guild: i64) -> Result<i64> {
    if cards
        .map(CardStore::shared)
        .transpose()?
        .unwrap_or_default()
    {
        Ok(SHARED)
    } else {
        store.memory_scope(guild)
    }
}

#[derive(Clone, Copy)]
pub struct Env<'a> {
    pub store: &'a Store,
    pub cards: Option<&'a CardStore>,
    pub memory: Option<&'a MemoryStore>,
    pub cfg: &'a AppConfig,
    pub view: &'a View<'a, &'a Store>,
    pub guild: i64,
    pub channel: i64,
    pub dm: Option<i64>,
    pub synced: bool,
    pub foreign: bool,
    pub guild_names: &'a BTreeMap<i64, String>,
    pub now: f64,
}

/// 缓存随对话而存在。被压缩掉的轮次、旧版本和其他范围的卡不复用。
#[derive(Default, Clone)]
pub struct Shown {
    cards: BTreeMap<i64, (i64, f64, i64)>,
    dm: BTreeMap<i64, (i64, String)>,
}

impl Shown {
    pub fn forget_dm(&mut self, user: i64) {
        self.dm.remove(&user);
    }
}

#[derive(Default, PartialEq)]
struct Snapshot {
    guild: i64,
    channel: i64,
    dm: Option<i64>,
    synced: bool,
    foreign: bool,
    scope: i64,
    epoch: u64,
    guilds: Vec<i64>,
    card_scope: i64,
    shared_cards: bool,
    cards_on: bool,
    long_on: bool,
    dm_on: bool,
    cross: bool,
    names_here: bool,
}

impl Snapshot {
    fn new(env: Env<'_>) -> Result<Self> {
        let scope = env.store.memory_scope(env.guild)?;
        let guilds = if scope == env.guild {
            vec![env.guild]
        } else {
            env.store.group_members(scope)?
        };
        let enabled = |key| env.view.get(key).and_then(|v| v.as_bool()) == Some(true);
        let shared_cards = env
            .cards
            .map(CardStore::shared)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            guild: env.guild,
            channel: env.channel,
            dm: env.dm,
            synced: env.synced,
            foreign: env.foreign,
            scope,
            epoch: env.store.group_epoch(env.guild),
            card_scope: if shared_cards { SHARED } else { scope },
            shared_cards,
            names_here: env.dm.is_none() && !shared_cards && guilds.first() == Some(&env.guild),
            guilds,
            cards_on: env.cards.is_some() && enabled("cards"),
            long_on: env.memory.is_some() && enabled("long_memory"),
            dm_on: env.memory.is_some() && enabled("dm_memory"),
            cross: enabled("cross_server"),
        })
    }
}

#[derive(Default)]
pub struct MemoryRound {
    pub cards: Vec<String>,
    pub context: Vec<String>,
    snapshot: Snapshot,
    card_marks: BTreeMap<i64, Option<f64>>,
    dm_marks: BTreeMap<i64, (Option<String>, String)>,
    versions: BTreeMap<i64, f64>,
    entries: Vec<Memory>,
    visible: BTreeSet<i64>,
    private: Vec<DmMemory>,
    visible_dm: BTreeSet<i64>,
    cleared: Option<f64>,
    shared: Vec<(i64, DmMemory)>,
    attached: Vec<(i64, i64)>,
    sources: BTreeMap<i64, Option<Vec<String>>>,
    seen: Vec<String>,
    said: Vec<String>,
    own: Vec<String>,
    drafts: BTreeMap<i64, Vec<String>>,
    trusted: bool,
}

pub fn prepare(
    env: Env<'_>,
    shown: &Shown,
    conv: &Conversation,
    info: &ChannelInfo,
    numbered: &[(i32, IncomingMessage)],
    system: &mut SystemPrompt,
) -> Result<MemoryRound> {
    let mut round = MemoryRound {
        snapshot: Snapshot::new(env)?,
        ..Default::default()
    };
    let oldest = conv.turns.first().map(|t| t.id);
    // 名单先取快照，本轮的改名和首次出现从下一轮才进入系统提示词。
    round.snapshot.list_cards(env, info, system)?;
    round.card_lines(env, shown, oldest, numbered)?;
    round.dm_lines(env, shown, oldest, numbered)?;
    round.trusted = numbered
        .iter()
        .all(|(_, m)| !m.is_bot && m.files.is_empty() && m.images.is_empty() && m.links.is_empty());
    let mut writes = Vec::new();
    for turn in &conv.turns {
        if turn.role == "user" {
            round.seen.extend(card_texts(&turn.content));
        } else if let Some(raw) = turn.content.as_str()
            && (raw.to_ascii_lowercase().contains("card") || raw.contains("人设卡"))
        {
            for a in parse_actions(raw).0 {
                if let Action::Card { to, text } = a {
                    round.seen.push(text.clone());
                    writes.push((i64::from(to), text));
                }
            }
        }
    }
    if !writes.is_empty() {
        let ids = writes.iter().map(|(sid, _)| *sid).collect::<Vec<_>>();
        let authors = env.store.load_authors(conv.channel_id, &ids)?;
        for (sid, text) in writes {
            if let Some((uid, _)) = authors.get(&sid) {
                round.drafts.entry(*uid).or_default().push(text);
            }
        }
    }
    if !round.cards.is_empty() {
        round.seen.extend(card_texts(&serde_json::Value::String(
            round.cards.join("\n"),
        )));
    }
    if round.snapshot.cards_on || !round.seen.is_empty() {
        round
            .said
            .extend(numbered.iter().map(|(_, m)| m.text.clone()));
        for turn in conv.turns.iter().filter(|t| t.role == "user") {
            round.said.extend(public_lines(&turn.content));
        }
    }
    round.system(env, system)?;
    Ok(round)
}

impl MemoryRound {
    /// 不把请求期间改过、撤回过或改变授权范围的材料写进下一轮。
    pub fn live(&self, env: Env<'_>) -> Result<bool> {
        if self.snapshot != Snapshot::new(env)? {
            return Ok(false);
        }
        if let Some(cards) = env.cards {
            for (&uid, &updated) in &self.versions {
                if cards
                    .get(self.snapshot.card_scope, uid)?
                    .is_none_or(|card| card.updated_at != updated)
                {
                    return Ok(false);
                }
            }
        }
        if let Some(db) = env.memory {
            if let Some(user) = env.dm
                && (db.dm_entries(user)? != self.private || db.dm_cleared_at(user)? != self.cleared)
            {
                return Ok(false);
            }
            if self.snapshot.long_on && db.entries(self.snapshot.scope)? != self.entries {
                return Ok(false);
            }
            if !self.shared.is_empty() && self.snapshot.shared(env)? != self.shared {
                return Ok(false);
            }
            if !self.attached.is_empty()
                && context::attached(env.store, env.channel)? != self.attached
            {
                return Ok(false);
            }
            for (&uid, text) in &self.sources {
                if self.snapshot.public_memory(env, uid)? != *text {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// 调用方在保存用户消息的同一事务内记录撤回索引。
    pub fn mark(&self, db: &Store, shown: &mut Shown, turn_id: i64) -> Result<()> {
        for (&uid, (text, name)) in &self.dm_marks {
            if text.is_some() {
                db.note_dm_memory(turn_id, self.snapshot.channel, uid, name)?;
            }
        }
        for (&uid, &version) in &self.card_marks {
            if let Some(stamp) = version {
                shown
                    .cards
                    .insert(uid, (turn_id, stamp, self.snapshot.card_scope));
            } else {
                shown.cards.remove(&uid);
            }
        }
        for (&uid, (text, _)) in &self.dm_marks {
            if let Some(s) = text {
                shown.dm.insert(uid, (turn_id, s.clone()));
            } else {
                shown.forget_dm(uid);
            }
        }
        Ok(())
    }
}
