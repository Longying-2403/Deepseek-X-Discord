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
pub use ops::{DmResult, Speech, apply_dm_ops, memory_op, reveals};
pub(in crate::engine) use ops::{batch_secrets, quotes_message};
pub use quotes::{copies_card, screen_texts};
pub(in crate::engine) use writes::unsay;

/// 撤回后也要识别不足四个字的短原文。较长的内容再检查近似复述。
pub(super) fn quotes_dm(text: &str, private: &[String]) -> bool {
    private.iter().any(|s| !s.is_empty() && text.contains(s)) || reveals(text, private, "")
}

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
    pub fn is_empty(&self) -> bool {
        self.cards.is_empty() && self.dm.is_empty()
    }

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
    /// 办最近一步之前附过哪些人设卡。
    earlier_marks: BTreeMap<i64, Option<f64>>,
    dm_marks: BTreeMap<i64, (Option<String>, String)>,
    versions: BTreeMap<i64, f64>,
    entries: Vec<Memory>,
    visible: BTreeSet<i64>,
    private: Vec<DmMemory>,
    visible_dm: BTreeSet<i64>,
    cleared: Option<f64>,
    shared: Vec<(i64, DmMemory)>,
    attached: Vec<(i64, i64, String)>,
    history_dm: BTreeMap<i64, BTreeSet<String>>,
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
    round.dm_lines(env, shown, conv, numbered)?;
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
    /// 结果能不能用。频道里附过的私信记忆被本人撤回，或者共用范围变了，就要重来。
    /// 等模型的时候别人新记了长期记忆、改了人设卡都不影响这一轮，真正写入时再各自核对版本。
    pub fn live(&self, env: Env<'_>) -> Result<bool> {
        if self.snapshot != Snapshot::new(env)? {
            return Ok(false);
        }
        let Some(db) = env.memory.filter(|_| env.dm.is_none()) else {
            return Ok(true);
        };
        for (uid, seen) in &self.shared {
            if db.dm_get(*uid, seen.no)?.is_none_or(|now| {
                now.sensitive || now.shared_as != seen.shared_as || now.text != seen.text
            }) {
                return Ok(false);
            }
        }
        if !self.attached.is_empty() {
            let now = context::attached(env.store, env.channel)?;
            if self.attached.iter().any(|row| !now.contains(row)) {
                return Ok(false);
            }
        }
        for (&uid, seen) in &self.sources {
            let Some(seen) = seen.as_ref().filter(|s| !s.is_empty()) else {
                continue;
            };
            if self.snapshot.public_memory(env, uid)?.is_none() {
                return Ok(false);
            }
            let now = db.dm_entries(uid)?;
            if seen
                .iter()
                .any(|text| !now.iter().any(|e| !e.sensitive && e.text == *text))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 模型这一轮看得到人设卡或私信记忆，它的想法里可能引用了。
    pub fn has_private(&self) -> bool {
        !self.seen.is_empty() || !self.private.is_empty() || self.quoted().next().is_some()
    }

    /// 记下模型能看到的原文，包括旧轮次里仍在的片段，即使它已不在最新条目之列。
    pub fn quoted(&self) -> impl Iterator<Item = (u64, Vec<String>)> + '_ {
        let own = self.dm_marks.iter().filter_map(|(&uid, (text, _))| {
            let text = text.as_ref()?;
            Some((uid as u64, text.lines().map(str::to_owned).collect()))
        });
        let history = self
            .history_dm
            .iter()
            .map(|(&uid, entries)| (uid as u64, entries.iter().cloned().collect()));
        own.chain(history).chain(
            self.shared
                .iter()
                .map(|(uid, entry)| (*uid as u64, vec![entry.text.clone()])),
        )
    }

    /// 模型看到的那一条还在、内容没变，才照它说的改或删。
    fn unchanged(&self, env: Env<'_>, op: &crate::memory::MemoryOp, private: bool) -> Result<bool> {
        use crate::memory::MemoryOp::{Add, Delete, Edit};
        let no = match op {
            Add { .. } => return Ok(true),
            Edit { no, .. } | Delete(no) => i64::from(*no),
        };
        let Some(db) = env.memory else {
            return Ok(false);
        };
        Ok(if private {
            let Some(user) = env.dm else { return Ok(false) };
            let seen = self.private.iter().find(|e| e.no == no);
            let now = db.dm_get(user, no)?;
            seen.zip(now.as_ref())
                .is_some_and(|(a, b)| a.text == b.text && a.sensitive == b.sensitive)
        } else {
            let seen = self.entries.iter().find(|e| e.no == no);
            let now = db.get(self.snapshot.scope, no)?;
            seen.zip(now.as_ref())
                .is_some_and(|(a, b)| a.text == b.text)
        })
    }

    pub fn begin_step(&mut self) {
        self.earlier_marks.clone_from(&self.card_marks);
    }

    /// 这一步没能答上来，查到的人设卡不算给它看过。
    pub fn undo_step(&mut self) {
        self.card_marks = std::mem::take(&mut self.earlier_marks);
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
