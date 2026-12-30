//! 已提交历史的删改和私信换服。消息内容、映射和撤回索引使用同一个 SQLite 事务。
use super::{Store, chat::Turn, documents::Key, now};
use crate::{
    models::{DocSource, IncomingMessage},
    prompts::{EDIT_NOTE, EDITED_MARK, format_prompt},
    render::{
        content_text, deleted_line, drop_dm_memory, is_deleted_line, message_block, message_line,
        neutralize, render_line, rewrite_message, rewrite_selected,
    },
    textutil::{one_line, strip_emoji_notes},
    web::{MAX_LINKS_PER_MESSAGE, find_urls},
};
use rusqlite::{Error, Result, params};
use std::collections::{BTreeSet, HashMap, HashSet};

const RECENT_EDIT_TURNS: usize = 8;

fn edit_note(sid: i32, message: &IncomingMessage) -> String {
    let author = if message.author_name.is_empty() {
        "某人"
    } else {
        &message.author_name
    };
    format_prompt(
        EDIT_NOTE,
        &[
            ("sid", &sid.to_string()),
            ("name", &neutralize(&one_line(author, 32))),
            ("text", &neutralize(&one_line(&message.text, 300))),
        ],
    )
}

/// 只在正式消息行匹配。压进摘要的原话、已删除的行和文件里的伪编号不能被重建。
fn revise(
    store: &Store,
    turns: &mut [Turn],
    sid: i32,
    message: &IncomingMessage,
    rendered: &str,
    dirty: &mut BTreeSet<i64>,
    immediate: bool,
) -> Result<Option<String>> {
    let marker = format!("#{sid} ");
    let original = turns.iter().enumerate().find_map(|(i, t)| {
        if t.role != "user" || !content_text(&t.content).contains(&marker) {
            return None;
        }
        message_block(&t.content, sid).map(|lines| (i, lines.join("\n")))
    });
    if original
        .as_ref()
        .is_some_and(|(_, text)| is_deleted_line(text))
    {
        return Ok(None);
    }
    let old = original.as_ref().map_or("", |(_, s)| s.as_str());
    // 写进记录以后才看过图的表情，多出一句说明不算改过。
    let changed = strip_emoji_notes(old.strip_suffix(EDITED_MARK).unwrap_or(old))
        != strip_emoji_notes(rendered);
    let recent = immediate
        || original
            .as_ref()
            .is_some_and(|(i, _)| *i >= turns.len().saturating_sub(RECENT_EDIT_TURNS));
    let note = (changed && !recent && original.is_some()).then(|| edit_note(sid, message));
    let lines: Option<Vec<_>> = (changed && recent && original.is_some()).then(|| {
        format!("{rendered}{EDITED_MARK}")
            .split('\n')
            .map(str::to_owned)
            .collect()
    });
    // 文本不变也可能是同名附件替换。较旧的正文继续走编辑提示，但失效资料仍要清除。
    let links = if message.links.is_empty() && !message.links_parsed {
        find_urls(&message.text, MAX_LINKS_PER_MESSAGE)
    } else {
        message.links.iter().map(|l| l.url.clone()).collect()
    };
    let current = Key::files(message)
        .map(|(key, _)| key)
        .chain(links.iter().map(|url| Key::link(url)))
        .collect::<HashSet<_>>();
    let previous = find_urls(old, MAX_LINKS_PER_MESSAGE);
    let keep_legacy_links = !previous.is_empty() && previous.iter().all(|url| links.contains(url));
    let doc = format!("【#{sid} 的");
    for t in turns.iter_mut().filter(|t| t.role == "user") {
        let text = content_text(&t.content);
        if !text.contains(&marker) || (lines.is_none() && !text.contains(&doc)) {
            continue;
        }
        let sources = store.document_sources(t.id, sid)?;
        // 旧库的原消息已压缩且工具轮没有来源索引时，不能从迟到的编辑反推原附件。
        // 删除仍会通过消息编号清理该工具轮。
        if original.is_none() && sources.is_none() {
            continue;
        }
        let mut kept = Vec::new();
        let mut index = 0;
        let (new, changed) = rewrite_selected(
            &t.content,
            sid,
            lines.as_deref(),
            recent && message.images.is_empty(),
            |kind, name| {
                let Some(keys) = &sources else {
                    // 老记录没有来源指纹，只在还能核对到原网址或文件名时保留对应种类。
                    return match kind {
                        DocSource::Link => !keep_legacy_links,
                        DocSource::File => !message.files.iter().any(|f| {
                            name.starts_with(&format!(
                                "{}」",
                                neutralize(&one_line(&f.filename, 60))
                            ))
                        }),
                    };
                };
                let key = keys.get(index);
                index += 1;
                if let Some(key) = key.filter(|key| current.contains(*key)) {
                    kept.push(*key);
                    false
                } else {
                    true
                }
            },
            false,
        );
        if changed {
            if sources.as_ref().is_some_and(|keys| *keys != kept) {
                store.save_document_sources(t.id, sid, &kept)?;
            }
            store.relocate_recall(t.id, &t.content, &new)?;
            t.content = new;
            dirty.insert(t.id);
        }
    }
    Ok(note)
}

impl Store {
    /// 换服时保留用户自己的提示词、私信记忆和下一编号，禁止在新服依据旧编号引用消息。
    /// 返回被撤回记忆影响的频道，以便引擎使尚未发出的回复失效。
    pub fn switch_dm(&self, channel: i64, user: i64, guild: i64) -> Result<BTreeSet<i64>> {
        if channel <= 0 || user <= 0 || guild <= 0 {
            return Err(Error::InvalidQuery);
        }
        let tx = self.db.unchecked_transaction()?;
        let home = self.dm_home(user)?;
        let bound = home.and_then(|(_, id)| id);
        let recorded = self.record_guild(channel)?;
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM dm_homes WHERE channel_id=? AND user_id!=?)",
            [channel, user],
            |r| r.get(0),
        )?;
        if occupied
            || bound.is_some_and(|id| id != channel)
            || (recorded.is_some() && bound != Some(channel))
            || self.sync_of(channel)?.is_some()
            || !self.origin_syncs(channel)?.is_empty()
        {
            return Err(Error::InvalidQuery);
        }

        let mut changed = BTreeSet::new();
        if home != Some((guild, Some(channel))) {
            self.set_dm_home(user, guild, Some(channel))?;
        }
        if home.is_some_and(|(g, _)| g != guild) || recorded.is_some_and(|g| g != guild) {
            // 转服和清空历史不同。旧映射也要删除，但不能让已用过的短编号指向新消息。
            tx.execute("UPDATE conversations SET guild_id=?1,summary=NULL,updated_at=?2,
                next_short_id=MAX(next_short_id,COALESCE((SELECT MAX(short_id)+1 FROM msgmap WHERE channel_id=?3),1))
                WHERE channel_id=?3",params![guild,now(),channel])?;
            tx.execute("DELETE FROM turns WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM chat_unvetted WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM msgmap WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM channel_notes WHERE channel_id=?", [channel])?;
            for (turn, affected, _, name) in self.dm_memory_turns(Some(user), None)? {
                changed.insert(affected);
                if let Some(content) = self.turn_content(turn)? {
                    let new = drop_dm_memory(&content, &name);
                    if new != content {
                        self.update_turn(turn, &new)?;
                    }
                }
            }
            tx.execute("DELETE FROM dm_memory_attached WHERE user_id=?", [user])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 返回需在下一轮附上的旧消息编辑提示。最近八条记录直接改写。
    pub fn revise_message(
        &self,
        channel: i64,
        updated: &IncomingMessage,
        max_chars: usize,
    ) -> Result<Option<String>> {
        self.revise_copies(channel, updated, max_chars, false, false)
    }

    /// 只有引擎确认来源仍然公开且允许回应后，才能把新正文写入连通副本。
    /// now 时很早的消息也直接改写，不留到下一轮提示。
    pub(crate) fn revise_copies(
        &self,
        channel: i64,
        updated: &IncomingMessage,
        max_chars: usize,
        public: bool,
        now: bool,
    ) -> Result<Option<String>> {
        if channel <= 0 || updated.channel_id != channel as u64 || updated.is_bot {
            return Ok(None);
        }
        let mid = i64::try_from(updated.message_id).map_err(|_| Error::InvalidQuery)?;
        let tx = self.db.unchecked_transaction()?;
        if self
            .record_guild(channel)?
            .is_some_and(|g| g as u64 != updated.guild_id)
        {
            return Ok(None);
        }
        let mut note = None;
        let current = self.conversation_key(channel)?;
        for key in self.message_keys(&[mid])? {
            if key != channel && key >= 0 {
                continue;
            }
            let hits = self
                .message_rows(key, &[mid])?
                .remove(&mid)
                .unwrap_or_default();
            let sids: Vec<_> = hits.iter().map(|(sid, _)| *sid).collect();
            let authors = self.load_authors(key, &sids)?;
            if sids.iter().any(|sid| {
                authors
                    .get(sid)
                    .is_some_and(|(id, _)| *id as u64 != updated.author_id)
            }) {
                continue;
            }
            // 连通层未确认公开权限时，组副本只做撤回，不把改后的正文带入其他频道。
            if key < 0 && !public {
                self.redact(key, channel, &[mid])?;
                continue;
            }
            let origins = self.msg_origins(key, &sids)?;
            let replies = self
                .load_msgmap(key)?
                .into_iter()
                .filter_map(|(sid, id)| Some((u64::try_from(id).ok()?, i32::try_from(sid).ok()?)))
                .collect::<HashMap<_, _>>();
            let mut turns = self.record_turns(key)?;
            let mut dirty = BTreeSet::new();
            for sid in sids {
                if origins.get(&sid).copied().unwrap_or(key) != channel {
                    continue;
                }
                let sid = i32::try_from(sid).map_err(|_| Error::InvalidQuery)?;
                if let Some(text) = revise(
                    self,
                    &mut turns,
                    sid,
                    updated,
                    &render_line(updated, sid, &replies, max_chars),
                    &mut dirty,
                    now || key != current,
                )? {
                    note = Some(text);
                }
            }
            if key < 0 && !dirty.is_empty() {
                let (unvetted, mut edits) = self.load_unvetted(key)?;
                edits.insert(mid);
                self.save_unvetted(key, &unvetted, &edits.into_iter().collect::<Vec<_>>())?;
            }
            for t in turns {
                if dirty.contains(&t.id) {
                    self.update_turn(t.id, &t.content)?;
                }
            }
        }
        tx.commit()?;
        Ok(note)
    }

    /// 按来源频道核对每份副本。只撤回本人频道和明确标记该来源的连通记录。
    pub fn delete_messages(&self, channel: i64, ids: &[i64]) -> Result<()> {
        if channel <= 0 || ids.is_empty() {
            return Ok(());
        }
        let tx = self.db.unchecked_transaction()?;
        self.withdraw_sources(channel, ids)?;
        for key in self.message_keys(ids)? {
            if key == channel || key < 0 {
                self.redact(key, channel, ids)?;
            }
        }
        tx.commit()
    }

    pub(crate) fn redact(&self, key: i64, channel: i64, ids: &[i64]) -> Result<()> {
        let hits: Vec<_> = self
            .message_rows(key, ids)?
            .into_values()
            .flatten()
            .collect();
        let sids: Vec<_> = hits.iter().map(|(sid, _)| *sid).collect();
        let origins = self.msg_origins(key, &sids)?;
        let mut targets = Vec::new();
        for (sid, name) in hits {
            if origins.get(&sid).copied().unwrap_or(key) == channel {
                targets.push((
                    i32::try_from(sid).map_err(|_| Error::InvalidQuery)?,
                    name,
                    format!("#{sid} "),
                ));
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        for mut turn in self
            .record_turns(key)?
            .into_iter()
            .filter(|t| t.role == "user")
        {
            let mut changed = false;
            let text = content_text(&turn.content);
            let present: Vec<_> = targets
                .iter()
                .filter(|(_, _, marker)| text.contains(marker))
                .collect();
            for (sid, name, _) in present {
                let lines = message_line(&turn.content, *sid)
                    .map(|old| [deleted_line(*sid, name.as_deref(), &old)]);
                let (new, did) = rewrite_message(
                    &turn.content,
                    *sid,
                    lines.as_ref().map(|a| a.as_slice()),
                    true,
                    true,
                    true,
                );
                if did {
                    self.save_document_sources(turn.id, *sid, &[])?;
                    self.relocate_recall(turn.id, &turn.content, &new)?;
                    turn.content = new;
                    changed = true;
                }
            }
            if changed {
                self.update_turn(turn.id, &turn.content)?;
            }
        }
        Ok(())
    }
}
