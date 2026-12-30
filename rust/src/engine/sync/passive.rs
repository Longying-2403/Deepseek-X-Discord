//! 点名时先收录其他公开频道尚未入库的闲聊。不发送，也不触发额外的模型请求。
use super::super::{Engine, channel::sql_id};
use crate::{
    actions::dump_actions,
    render::{RoundOptions, render_round},
    store::chat::Assignment,
};
use rusqlite::{Error, Result};
use std::collections::HashSet;

impl Engine<'_> {
    pub(in crate::engine) fn absorb_others(&mut self, channel: u64, at: f64) -> Result<()> {
        let Some(key) = self.store.sync_of(sql_id(channel)?)? else {
            return Ok(());
        };
        for member in self.store.sync_members(key)? {
            let id = member as u64;
            if id != channel {
                self.passive(id, Some(key), at)?;
            }
        }
        Ok(())
    }

    /// 连通前写入自己的历史时只带普通消息，已连通时只带首条点名以前的消息。
    pub(super) fn passive(&mut self, id: u64, shared: Option<i64>, at: f64) -> Result<()> {
        let Some(st) = self.channels.get(&id) else {
            return Ok(());
        };
        let room = st.room;
        let cid = sql_id(id)?;
        if !self.allowed(room)?
            || !self.public_at(id, room.guild)
            || room.dm.is_some()
            || room.parent.is_some()
        {
            if shared.is_none() {
                self.shut(id)?;
            }
            return Ok(());
        }
        if st.busy.strong_count() > 0 {
            return Err(Error::InvalidQuery);
        }
        let ec = &self.cfg.engine;
        let st = self.channels.get_mut(&id).unwrap();
        st.queue
            .prune(at - ec.pending_max_age_seconds, ec.max_pending_messages);
        let batch = &st.queue.messages;
        let quiet = batch
            .iter()
            .take_while(|m| shared.is_none() || !m.trigger)
            .filter(|m| !m.trigger && !st.deleted.contains(&m.message_id))
            .collect::<Vec<_>>();
        if quiet.is_empty() && st.edit_notes.is_empty() {
            return Ok(());
        }
        let key = shared.unwrap_or(cid);
        let guild = if shared.is_some() {
            0
        } else {
            sql_id(room.guild)?
        };
        let mut conv = self.store.load_conversation(key, guild)?;
        let ids = quiet.iter().map(|m| m.message_id).collect::<HashSet<_>>();
        let skipped = quiet.len().saturating_sub(ec.max_batch_messages.max(1));
        let mut numbered = Vec::new();
        let mut assignments = Vec::new();
        let mut sid_by_msg = self
            .store
            .load_msgmap(key)?
            .into_iter()
            .filter_map(|(s, m)| Some((u64::try_from(m).ok()?, i32::try_from(s).ok()?)))
            .collect::<std::collections::HashMap<_, _>>();
        for m in quiet.into_iter().skip(skipped) {
            let sid = i32::try_from(conv.next_short_id).map_err(|_| Error::InvalidQuery)?;
            conv.next_short_id += 1;
            sid_by_msg.insert(m.message_id, sid);
            assignments.push(Assignment {
                short_id: i64::from(sid),
                message_id: sql_id(m.message_id)?,
                author_id: (!m.is_bot).then_some(sql_id(m.author_id)?),
                author_name: Some(m.author_name.clone()),
            });
            numbered.push((sid, m.clone()));
        }
        self.store
            .note_emojis(numbered.iter_mut().flat_map(|(_, m)| &mut m.emojis))?;
        let mut options = RoundOptions {
            sid_by_msg,
            kind: if shared.is_some() {
                "passive"
            } else {
                "proactive"
            }
            .into(),
            now: at,
            tz: self.cfg.bot.timezone.clone(),
            omitted: if ids.is_empty() {
                0
            } else {
                st.queue.omitted + skipped
            },
            max_chars: ec.max_chars_per_message,
            context: st.edit_notes.values().map(|n| n.text.clone()).collect(),
            ..Default::default()
        };
        if shared.is_some() {
            options.where_ = Some(self.sync_label(cid)?);
        }
        let content = render_round(&numbered, &options).map_err(|_| Error::InvalidQuery)?;
        self.store.append_round_with(
            &mut conv,
            content,
            &dump_actions(&[]),
            &assignments,
            at,
            shared.map(|_| cid),
            |turn, _| {
                let (mut turns, edits) = self.store.load_unvetted(key)?;
                turns.push(turn);
                self.store
                    .save_unvetted(key, &turns, &edits.into_iter().collect::<Vec<_>>())
            },
        )?;
        let st = self.channels.get_mut(&id).unwrap();
        st.edit_notes.clear();
        if !ids.is_empty() {
            st.queue.messages.retain(|m| !ids.contains(&m.message_id));
            st.queue.omitted = 0;
        }
        Ok(())
    }
}
