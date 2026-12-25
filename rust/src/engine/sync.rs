//! 公开频道的对话连通、来源校验和隐私撤回。
mod history;
mod passive;

use super::{
    Engine,
    channel::{Room, same_home, sql_id},
};
use crate::{
    models::ChannelPlace,
    render::{drop_recents, label_music, neutralize},
    settings::Context,
    store::sync::{SyncError, Unlinked},
    textutil::one_line,
};
use rusqlite::{Error, Result};
use std::collections::BTreeSet;

/// 费用、权限和发送目标仍使用来源频道的 ID。只有历史、消息编号和摘要使用 key。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SyncContext {
    pub key: i64,
    pub guild: i64,
    pub origin: Option<i64>,
    pub here: Option<String>,
    pub others: Vec<String>,
    pub past: Option<String>,
    pub past_vetted: bool,
    pub foreign: bool,
    pub members: Vec<i64>,
}

fn is_public(place: &ChannelPlace) -> bool {
    place.public && !place.dm && !place.private_thread && place.parent_id.is_none()
}

impl Engine<'_> {
    /// 服务器加入、改名、退出时调用。退出以后不再记得名字，暂时故障不算退出。
    pub fn set_guild(&mut self, id: u64, name: Option<&str>) -> Result<()> {
        let guild = sql_id(id)?;
        match name.filter(|s| !s.is_empty()) {
            Some(name) => self.guild_names.insert(guild, name.into()),
            None => self.guild_names.remove(&guild),
        };
        Ok(())
    }

    /// 由适配器在取得频道或权限变化时调用。不再可见时应提供 public=false 的位置。
    /// 保存的名字仅供标注历史，不能作为现时的访问授权。
    pub fn set_place(&mut self, id: u64, place: ChannelPlace, guild_name: &str) -> Result<()> {
        let cid = sql_id(id)?;
        let guild = sql_id(place.guild_id)?;
        if cid == 0 || guild == 0 {
            return Err(Error::InvalidQuery);
        }
        if !guild_name.is_empty() {
            self.guild_names.insert(guild, guild_name.into());
        }
        let room = Room::from_place(id, &place);
        let is_dm = place.dm;
        let old = self.places.get(&id).map(|(p, _)| p);
        let moved = old.is_some_and(|p| Room::from_place(id, p) != room);
        let tracked = self.channels.get(&id).map(|st| st.room);
        let stale = tracked.is_some_and(|previous| previous != room);
        // 只是改了名字的不影响任何正在进行的回复。换了分类的，让不让看由那边的设置决定。
        let place_of = |r: Room| (r.guild, r.dm, r.parent);
        let exposure = |p: &ChannelPlace| (p.dm, p.public, p.private_thread);
        let exposed = old.is_some_and(|p| {
            exposure(p) != exposure(&place) || place_of(Room::from_place(id, p)) != place_of(room)
        }) || tracked.is_some_and(|previous| place_of(previous) != place_of(room));
        if old == Some(&place) && !stale {
            self.places.insert(id, (place, guild_name.into()));
            return Ok(());
        }
        self.places.insert(id, (place, guild_name.into()));
        if moved || stale || exposed {
            self.checked_privacy = None;
            if exposed || !self.allowed(room)? {
                self.sources.invalidate(id);
                if let Some(key) = self.store.sync_of(cid)? {
                    self.invalidate_members(&self.store.sync_members(key)?);
                }
            } else {
                self.sources.relocate(id, room.context());
                self.refresh_sources();
            }
        }
        let Some(previous) = tracked else {
            return Ok(());
        };
        if is_dm || previous.dm.is_some() || previous.guild != room.guild {
            self.suspend(id);
            return Ok(());
        }
        // 普通频道、连通频道和子区同步更新。进入禁用区域立即丢弃触发，
        // 即使同一次定时检查之前又移回允许区域，也不能重放原消息。
        let allowed = self.allowed(room)?;
        let st = self.channels.get_mut(&id).unwrap();
        if previous != room {
            st.relocate(room);
        }
        if !allowed {
            st.schedule = Default::default();
            self.suspend(id);
        } else if previous != room {
            for msg in &mut st.queue.messages {
                msg.parent_id = room.parent;
                msg.category_id = room.category;
            }
        }
        Ok(())
    }

    pub(super) fn public_at(&self, id: u64, guild: u64) -> bool {
        self.places
            .get(&id)
            .is_some_and(|(place, _)| place.guild_id == guild && is_public(place))
    }

    pub(super) fn sync_allowed(&self, room: Room) -> Result<bool> {
        let cid = sql_id(room.id)?;
        let Some(key) = self.store.sync_of(cid)? else {
            return Ok(true);
        };
        Ok(room.dm.is_none()
            && room.parent.is_none()
            && self.public_at(room.id, room.guild)
            && self
                .places
                .get(&room.id)
                .is_some_and(|(p, _)| p.category_id == room.category)
            && self
                .store
                .sync_place(cid)?
                .is_some_and(|(g, _)| g as u64 == room.guild)
            && self.store.pending_scrub(key)?.is_none())
    }

    pub(super) fn server_label(&self, guild: i64) -> String {
        self.guild_names
            .get(&guild)
            .filter(|name| !name.is_empty())
            .map_or_else(|| guild.to_string(), |name| neutralize(&one_line(name, 40)))
    }

    fn sync_label(&self, id: i64) -> Result<String> {
        let (guild, saved) = self.store.sync_place(id)?.ok_or(Error::InvalidQuery)?;
        let name = self
            .places
            .get(&(id as u64))
            .filter(|(place, _)| place.guild_id == guild as u64 && is_public(place))
            .map_or(saved.as_str(), |(place, _)| place.name.as_str());
        Ok(format!(
            "#{}（「{}」服务器）",
            neutralize(&one_line(name, 40)),
            self.server_label(guild)
        ))
    }

    pub(super) fn sync_context(&self, room: Room) -> Result<SyncContext> {
        let cid = sql_id(room.id)?;
        let guild = sql_id(room.guild)?;
        let Some(key) = self.store.sync_of(cid)? else {
            return Ok(SyncContext {
                key: cid,
                guild,
                ..Default::default()
            });
        };
        let scope = self.store.memory_scope(guild)?;
        let members = self.store.sync_members(key)?;
        let mut others = Vec::new();
        let mut foreign = false;
        for &member in &members {
            if member != cid {
                let (g, _) = self.store.sync_place(member)?.ok_or(Error::InvalidQuery)?;
                foreign |= self.store.memory_scope(g)? != scope;
                others.push(self.sync_label(member)?);
            }
        }
        Ok(SyncContext {
            key,
            guild: 0,
            origin: Some(cid),
            here: Some(self.sync_label(cid)?),
            others,
            foreign,
            members,
            ..Default::default()
        })
    }

    fn invalidate_members(&mut self, members: &[i64]) {
        for &member in members {
            self.sources.invalidate(member as u64);
            self.maintenance.pause(member as u64);
            if let Some(st) = self.channels.get_mut(&(member as u64)) {
                st.invalidate();
                st.forget_context();
            }
        }
    }

    fn ensure_idle(&self, members: &[i64]) -> Result<(), SyncError> {
        if members.iter().any(|id| {
            self.channels
                .get(&(*id as u64))
                .is_some_and(|st| st.busy.strong_count() > 0)
        }) {
            return Err(SyncError::Busy);
        }
        Ok(())
    }

    fn candidate(&self, id: u64) -> Result<(i64, i64, String), SyncError> {
        let Some((place, _)) = self.places.get(&id) else {
            return Err(SyncError::Unavailable);
        };
        let room = Room {
            id,
            guild: place.guild_id,
            dm: None,
            parent: None,
            category: place.category_id,
        };
        if !is_public(place)
            || !same_home(self.store, room)?
            || !self.sync_allowed(room)?
            || self.channels.get(&id).is_some_and(|st| {
                st.room.dm.is_some() || st.room.guild != room.guild || st.room.parent.is_some()
            })
        {
            return Err(SyncError::Unavailable);
        }
        Ok((sql_id(id)?, sql_id(room.guild)?, place.name.clone()))
    }

    /// 连通前的闲聊只能写入原频道的独立历史。未处理的点名保留，连通后由来源频道回答。
    /// 若有在途请求返回 Busy，适配器可在完成后重试，不在旧请求上切换记录。
    pub fn link_channels(&mut self, a: u64, b: u64, at: f64) -> Result<i64, SyncError> {
        if a == b {
            return Err(SyncError::SameChannel);
        }
        let (aid, ag, an) = self.candidate(a)?;
        let (bid, bg, bn) = self.candidate(b)?;
        let (existing, joining) = match (self.store.sync_of(aid)?, self.store.sync_of(bid)?) {
            (Some(x), Some(y)) => {
                return Err(if x == y {
                    SyncError::AlreadyLinked
                } else {
                    SyncError::DifferentGroups
                });
            }
            (Some(k), None) => (Some(k), vec![b]),
            (None, Some(k)) => (Some(k), vec![a]),
            (None, None) => (None, vec![a, b]),
        };
        let mut members = if let Some(k) = existing {
            self.store.sync_members(k)?
        } else {
            vec![]
        };
        self.ensure_idle(&members)?;
        self.ensure_idle(&[aid, bid])?;
        for &id in &joining {
            self.passive(id, None, at)?;
        }
        if let Some(k) = existing {
            // 新服务器没有开启跨服时，在它加入之前撤回组外近况。
            let mut guilds = BTreeSet::new();
            for &id in &members {
                guilds.insert(self.store.sync_place(id)?.ok_or(Error::InvalidQuery)?.0);
            }
            let new_guild = if joining[0] == a { ag } else { bg };
            if !guilds.contains(&new_guild) {
                let context = Context {
                    guild_id: Some(new_guild as u64),
                    ..Default::default()
                };
                let hide = self
                    .settings
                    .get("cross_server", context)
                    .and_then(|v| v.as_bool())
                    != Some(true);
                self.label_and_scrub(k, hide)?;
            }
        }
        let (key, added) =
            self.store
                .link_channels_checked((aid, ag, &an), (bid, bg, &bn), at, true)?;
        members.extend(added);
        self.invalidate_members(&members);
        self.scrub_syncs()?;
        Ok(key)
    }

    fn label_and_scrub(&self, key: i64, hide: bool) -> Result<()> {
        let mut changed = Vec::new();
        for t in self.store.record_turns(key)? {
            if t.role != "user" {
                continue;
            }
            let mut new = if hide {
                drop_recents(&t.content)
            } else {
                t.content.clone()
            };
            if let Some(origin) = t.origin {
                let guild = match self.store.sync_place(origin)? {
                    Some((guild, _)) => Some(guild),
                    None => self.store.record_guild(origin)?,
                };
                if let Some(g) = guild {
                    new = label_music(&new, &self.server_label(g));
                }
            }
            if t.content != new {
                changed.push((t.id, new));
            }
        }
        self.store.update_turns(&changed)
    }

    pub fn unlink_channel(&mut self, id: u64, at: f64) -> Result<Unlinked, SyncError> {
        let cid = sql_id(id)?;
        let key = self.store.sync_of(cid)?.ok_or(SyncError::NotLinked)?;
        let members = self.store.sync_members(key)?;
        self.ensure_idle(&members)?;
        self.scrub_syncs()?;
        // 很早的消息改过、还没来得及告诉它的，趁还连着写进共用的记录。
        self.settle_edit_notes(id)?;
        let result = self.store.unlink_channel(cid, at)?;
        self.invalidate_members(&members);
        // 组散了的话，剩下的那个频道也一起离开。
        for &left in &result.1 {
            self.maintenance.hand_over(key, left as u64);
        }
        Ok(result)
    }

    /// 退组和改变卡片共享方式时复用启动恢复的撤回逻辑。若中途失败，持久化标记仍在。
    pub fn scrub_syncs(&mut self) -> Result<usize> {
        let shared = self.cards.map(|c| c.shared()).transpose()?.unwrap_or(false);
        let result = self.store.scrub_syncs(shared, None);
        if !matches!(result, Ok(0)) {
            for (_, members) in self.store.syncs()? {
                self.invalidate_members(&members);
            }
        }
        result
    }

    /// 只清理这个频道的消息，同时处理它以前离开的组及含有它内容的摘要。
    pub fn reset_linked(&mut self, channel: u64) -> Result<()> {
        let cid = sql_id(channel)?;
        let current = self.store.sync_of(cid)?;
        self.maintenance.invalidate(channel);
        self.recent.remove_channel(channel);
        let mut keys = self
            .store
            .origin_syncs(cid)?
            .into_iter()
            .collect::<BTreeSet<_>>();
        keys.extend(current);
        self.invalidate_members(&[cid]);
        for key in keys {
            self.invalidate_members(&self.store.sync_members(key)?);
            self.store.drop_origin(key, cid, current == Some(key))?;
        }
        self.store.reset_conversation(cid)?;
        if let Some(st) = self.channels.get_mut(&channel) {
            st.renew();
        }
        Ok(())
    }
}
