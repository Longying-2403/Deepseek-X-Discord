//! 复查动作只能修改本段发言人的卡，以及给模型看过的当前服务器的记忆。
use super::{Engine, plan::Chunk};
use crate::{
    engine::memory::{apply_dm_ops, card_scope, copies_card, memory_op, reveals, screen_texts},
    memory::{MemoryOp, coerce_no, parse_memory_op},
    models::{ChatMessage, Role},
    prompts::{ReviewPrompt, build_review_prompt},
    render::{ReviewInput, ReviewPerson, neutralize, render_review_input},
    store::{
        cards::{SHARED, clean_card},
        memories::{DmMemory, Memory},
    },
    textutil::one_line,
};
use caseless::Caseless;
use regex::Regex;
use rusqlite::Result;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
};

pub struct Review {
    pub cards: Vec<(i32, String, Option<String>)>,
    pub memory: Vec<MemoryOp>,
    pub dm_memory: Vec<MemoryOp>,
}

fn items(value: &Value) -> &[Value] {
    match value {
        Value::Object(_) => std::slice::from_ref(value),
        Value::Array(all) => all,
        _ => &[],
    }
}

pub fn parse_review(text: &str) -> Option<Review> {
    let text = text.trim();
    let text = if let Some(fenced) = text.strip_prefix("```").and_then(|s| s.strip_suffix("```")) {
        if fenced
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
        {
            &fenced[4..]
        } else {
            fenced
        }
    } else {
        text
    };
    let value: Value = serde_json::from_str(text).ok().or_else(|| {
        let body = text.get(text.find('{')?..=text.rfind('}')?)?;
        serde_json::from_str(body).ok()
    })?;
    let data = value.as_object()?;
    let cards = items(&value["cards"])
        .iter()
        .filter_map(|card| {
            let to = coerce_no(&card["to"])?;
            let text = card["text"].as_str().filter(|s| !s.trim().is_empty())?;
            let name = card["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some((to, text.to_owned(), name))
        })
        .collect();
    let ops = |value: &Value| items(value).iter().filter_map(parse_memory_op).collect();
    let private = ["dm_memory", "private_memory", "私信记忆"]
        .iter()
        .find_map(|key| data.get(*key));
    Some(Review {
        cards,
        memory: ops(&value["memory"]),
        dm_memory: private.map(ops).unwrap_or_default(),
    })
}

pub fn same_name(name: &str, author: &str, number: Option<usize>) -> bool {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*[（(]\s*同名的第\s*(\d+)\s*位\s*[)）]\s*$").unwrap());
    let mut given = name.trim();
    if let Some(m) = SUFFIX.captures(given) {
        if number.is_some() && m[1].parse::<usize>().ok() != number {
            return false;
        }
        given = &given[..m.get(0).unwrap().start()];
    }
    fn norm(s: &str) -> String {
        neutralize(&s.split_whitespace().collect::<Vec<_>>().join(" "))
            .trim_matches(['「', '」', '"', '\'', ' '])
            .chars()
            .default_case_fold()
            .collect()
    }
    let found = norm(given);
    let real = norm(author);
    found == real
        || found == norm(&one_line(author, 32))
        || found
            .strip_suffix('…')
            .is_some_and(|p| !p.is_empty() && real.starts_with(p))
}

struct Person {
    name: String,
    number: Option<usize>,
    version: Option<f64>,
    text: Option<String>,
}

pub(super) struct Snapshot {
    scope: i64,
    group_epoch: u64,
    cards: i64,
    people: BTreeMap<i64, Person>,
    memories: Option<Vec<Memory>>,
    foreign: HashMap<usize, String>,
    private: Option<Vec<DmMemory>>,
}

impl Engine<'_> {
    fn foreign_entries(
        &self,
        scope: i64,
        guild: i64,
        entries: &[Memory],
    ) -> Result<HashMap<usize, String>> {
        if scope == guild {
            return Ok(HashMap::new());
        }
        let members = self.store.group_members(scope)?;
        Ok(entries
            .iter()
            .filter_map(|entry| {
                let origin = entry
                    .origin
                    .filter(|&g| g != guild && members.contains(&g))?;
                let name = self
                    .guild_names
                    .get(&origin)
                    .cloned()
                    .unwrap_or_else(|| origin.to_string());
                Some((entry.no as usize, neutralize(&one_line(&name, 40))))
            })
            .collect())
    }

    pub(super) fn prepare_review(
        &self,
        chunk: &Chunk,
    ) -> Result<Option<(Vec<ChatMessage>, Snapshot)>> {
        let source = &chunk.source;
        let room = source.room;
        let guild = room.guild as i64;
        let scope = self.store.memory_scope(guild)?;
        let cards = card_scope(self.store, self.cards, guild)?;
        let mut people = BTreeMap::new();
        let mut listed = Vec::new();
        if let Some(db) = self.cards.filter(|_| source.access.cards) {
            let mut users = Vec::<(i64, &str, Vec<i32>)>::new();
            for &sid in &chunk.sids {
                let Some((uid, name)) = chunk.authors.get(&sid) else {
                    continue;
                };
                if db
                    .forgotten_at(cards, *uid)?
                    .is_some_and(|d| d >= chunk.start)
                {
                    continue;
                }
                if let Some((_, _, sids)) = users.iter_mut().find(|(id, _, _)| id == uid) {
                    sids.push(sid as i32);
                } else {
                    users.push((*uid, name, vec![sid as i32]));
                }
            }
            let mut counts = HashMap::new();
            let mut seen = HashMap::new();
            for (_, name, _) in &users {
                *counts.entry(*name).or_insert(0) += 1;
            }
            for (uid, name, sids) in users {
                let card = db.get(cards, uid)?;
                let mut shown = one_line(
                    if name.is_empty() {
                        card.as_ref().map_or("", |c| &c.name)
                    } else {
                        name
                    },
                    32,
                );
                let number = (counts[name] > 1).then(|| {
                    let n = seen.entry(name).or_insert(0);
                    *n += 1;
                    shown.push_str(&format!("（同名的第 {n} 位）"));
                    *n
                });
                let version = card.as_ref().map(|c| c.updated_at);
                let text = card.map(|c| c.text);
                listed.push(ReviewPerson {
                    name: shown,
                    sids,
                    card: text.clone(),
                });
                people.insert(
                    uid,
                    Person {
                        name: name.into(),
                        number,
                        version,
                        text,
                    },
                );
            }
        }
        let memories = self
            .memory
            .filter(|_| source.access.memory)
            .map(|db| db.entries(scope))
            .transpose()?;
        let foreign =
            self.foreign_entries(scope, guild, memories.as_deref().unwrap_or_default())?;
        let private = if let (Some(uid), Some(db)) = (room.dm, self.memory)
            && source.access.private
            && db
                .dm_cleared_at(uid as i64)?
                .is_none_or(|at| at < chunk.start)
        {
            Some(db.dm_entries(uid as i64)?)
        } else {
            None
        };
        if people.is_empty() && memories.is_none() && private.is_none() {
            return Ok(None);
        }
        let cfg = &self.cfg.engine;
        let guild_name = || neutralize(&one_line(&source.info.guild_name, 40));
        let system = build_review_prompt(&ReviewPrompt {
            name: neutralize(&one_line(&source.info.bot_name, 40)),
            cards: !people.is_empty(),
            memory: memories.is_some(),
            card_max: cfg.card_max_chars,
            entry_max: cfg.memory_entry_chars,
            count: memories.as_ref().map_or(0, Vec::len),
            max_entries: cfg.memory_max_entries,
            dm: room.dm.is_some(),
            dm_memory: private.is_some(),
            dm_count: private.as_ref().map_or(0, Vec::len),
            dm_max_entries: cfg.dm_memory_max_entries,
            dm_entry_max: cfg.dm_memory_entry_chars,
            group: (scope != guild && room.dm.is_none()).then(guild_name),
            foreign: foreign.len(),
            shared: (cards == SHARED && room.dm.is_none()).then(guild_name),
        });
        let input = render_review_input(&ReviewInput {
            people: (!listed.is_empty()).then_some(listed),
            memories: memories.as_ref().map(|all| {
                all.iter()
                    .map(|e| (e.no as usize, e.text.clone()))
                    .collect()
            }),
            dm_memories: private.as_ref().map(|all| {
                all.iter()
                    .map(|e| (e.no as usize, e.text.clone(), e.sensitive))
                    .collect()
            }),
            foreign: foreign.clone(),
            lines: chunk.lines.clone(),
        });
        let snap = Snapshot {
            scope,
            group_epoch: self.store.group_epoch(guild),
            cards,
            people,
            memories,
            foreign,
            private,
        };
        Ok(Some((
            vec![
                ChatMessage::new(Role::System, system),
                ChatMessage::new(Role::User, input),
            ],
            snap,
        )))
    }
}

fn text(op: &MemoryOp) -> Option<&str> {
    match op {
        MemoryOp::Add { text, .. } => Some(text),
        MemoryOp::Edit { text, .. } => text.as_deref(),
        _ => None,
    }
}

impl Snapshot {
    pub(super) fn current(&self, engine: &Engine<'_>, chunk: &Chunk) -> Result<bool> {
        let room = chunk.source.room;
        let guild = room.guild as i64;
        // 复查期间本人可能已清空旧私信，或者改了、删了给它看过的几条。照旧的样子合并会把删掉的带回来，
        // 只挑一部分照办又会丢掉没动过的，所以旧结果整份作废，之后重新整理。这期间新记的不影响。
        if let (Some(uid), Some(shown), Some(db)) = (room.dm, &self.private, engine.memory) {
            let now = db.dm_entries(uid as i64)?;
            let cleared = db.dm_cleared_at(uid as i64)?;
            if cleared.is_some_and(|t| t >= chunk.start) || shown.iter().any(|e| !now.contains(e)) {
                return Ok(false);
            }
        }
        Ok(self.scope == engine.store.memory_scope(guild)?
            && self.group_epoch == engine.store.group_epoch(guild)
            && self.cards == card_scope(engine.store, engine.cards, guild)?)
    }

    pub(super) fn apply(
        self,
        engine: &mut Engine<'_>,
        chunk: &Chunk,
        review: Review,
        at: f64,
    ) -> Result<()> {
        let cfg = &engine.cfg.engine;
        let room = chunk.source.room;
        let guild = room.guild as i64;
        let heard = chunk.heard();
        let secrets = if let (Some(uid), Some(db)) = (room.dm, engine.memory) {
            crate::engine::memory::batch_secrets(&db.dm_entries(uid as i64)?, &review.dm_memory)
        } else {
            Vec::new()
        };
        if let Some(db) = engine.cards {
            let change_name = room.dm.is_none()
                && self.cards != SHARED
                && (self.cards == guild
                    || engine.store.group_members(self.cards)?.first() == Some(&guild));
            let mut done = HashSet::new();
            for (sid, raw, name) in review.cards {
                let Some((uid, author)) = chunk.authors.get(&i64::from(sid)) else {
                    continue;
                };
                let Some(person) = self.people.get(uid) else {
                    continue;
                };
                if done.contains(uid)
                    || name
                        .as_deref()
                        .is_some_and(|s| !same_name(s, &person.name, person.number))
                {
                    continue;
                }
                let body = clean_card(&raw);
                if body.is_empty()
                    || body.chars().count() > cfg.card_max_chars
                    || db
                        .forgotten_at(self.cards, *uid)?
                        .is_some_and(|t| t >= chunk.start)
                    || copies_card(
                        &body,
                        &db.others(self.cards, *uid)?,
                        &db.own_texts(self.cards, *uid)?,
                        &heard,
                    )
                    || reveals(&body, &secrets, person.text.as_deref().unwrap_or_default())
                {
                    continue;
                }
                let current = db.get(self.cards, *uid)?;
                let name = current
                    .as_ref()
                    .filter(|_| !change_name)
                    .map_or(author, |c| &c.name);
                if db.put_if_unchanged(
                    self.cards,
                    *uid,
                    name,
                    &body,
                    "review",
                    at,
                    person.version,
                )? && self.cards != guild
                {
                    db.note_seen(
                        self.cards,
                        *uid,
                        guild,
                        if room.dm.is_some() { "" } else { author },
                    )?;
                }
                done.insert(uid);
                if done.len() >= 3 {
                    break;
                }
            }
        }
        let Some(db) = engine.memory else {
            return Ok(());
        };
        if let Some(seen) = self.memories {
            let now = db.entries(self.scope)?;
            let foreign = engine.foreign_entries(self.scope, guild, &now)?;
            let locked = |no: i32| {
                self.foreign.contains_key(&(no as usize)) || foreign.contains_key(&(no as usize))
            };
            let base = now.iter().map(|e| e.text.clone()).collect::<Vec<_>>();
            let listed = self
                .people
                .values()
                .filter_map(|p| p.text.clone())
                .collect::<Vec<_>>();
            let wanted = review.memory.iter().take(10).collect::<Vec<_>>();
            let check = screen_texts(
                &base,
                &wanted.iter().map(|op| text(op)).collect::<Vec<_>>(),
                &listed,
                &heard,
            );
            let kept = wanted
                .into_iter()
                .zip(check)
                .filter_map(|(op, ok)| {
                    (ok && text(op).is_none_or(|s| !reveals(s, &secrets, ""))).then_some(op)
                })
                .collect::<Vec<_>>();
            let merging = kept
                .iter()
                .any(|op| matches!(op,MemoryOp::Edit{no,..} if locked(*no)));
            for op in kept {
                if let MemoryOp::Edit { no, .. } | MemoryOp::Delete(no) = op {
                    let shown = seen.iter().find(|e| e.no == i64::from(*no));
                    if locked(*no)
                        || shown.is_none()
                        || now.iter().find(|e| e.no == i64::from(*no)) != shown
                        || (merging && matches!(op, MemoryOp::Delete(_)))
                    {
                        continue;
                    }
                }
                memory_op(db, cfg, self.scope, op, "review", at, Some(guild))?;
            }
        }
        if let (Some(uid), Some(_)) = (room.dm, self.private) {
            let uid = uid as i64;
            let wanted = &review.dm_memory[..review.dm_memory.len().min(10)];
            let result = apply_dm_ops(db, cfg, uid, wanted, "review", at, false)?;
            if result.withdraw {
                engine.withdraw_dm_memory(Some(uid), None)?;
            } else if result.secret {
                // 新增敏感条目不会改动旧的公开记忆，但先前的私信原话不能继续引用。
                engine.forget_dm_recents(uid as u64, room.id);
            }
        }
        Ok(())
    }
}
