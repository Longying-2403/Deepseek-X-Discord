//! 大家在消息下面点的表情。只记着，下一轮顺便告诉它，不会因为有人点了就开口。
use super::{
    Engine,
    channel::{Channel, Room, same_home, sql_id},
    delivery::Outbox,
};
use crate::{
    models::CustomEmoji,
    render::{Reacted, message_line, neutralize},
    store::chat::Conversation,
    textutil::one_line,
};
use rusqlite::Result;
use std::collections::{HashMap, VecDeque};

/// 一个频道最多记这么多种，每种最多记这么多人。
const MAX_KINDS: usize = 20;
const MAX_PEOPLE: usize = 20;
/// 告诉它的时候最多写几个名字。
const MAX_NAMES: usize = 5;
/// 记得自己最近说的多少条是哪句。
const MAX_SAID: usize = 50;

struct Reaction {
    message: u64,
    /// 点在它自己的话上。
    own: bool,
    emoji: CustomEmoji,
    who: Vec<(u64, String)>,
    at: f64,
}

impl Reaction {
    fn is(&self, message: u64, emoji: &CustomEmoji) -> bool {
        self.message == message && same(&self.emoji, emoji)
    }
}

/// 服务器表情看 ID，普通表情看它自己。
fn same(a: &CustomEmoji, b: &CustomEmoji) -> bool {
    a.id == b.id && (a.id != 0 || a.name == b.name)
}

/// 一轮里看过的：哪条、什么表情、哪些人。
pub(super) type Told = Vec<(u64, CustomEmoji, Vec<u64>)>;

#[derive(Default)]
pub(super) struct Reactions {
    pending: Vec<Reaction>,
    said: VecDeque<(u64, String)>,
}

impl Reactions {
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn prune(&mut self, cutoff: f64) {
        self.pending.retain(|r| r.at >= cutoff);
    }

    /// 那几条消息删掉了。
    pub fn forget(&mut self, ids: &[u64]) {
        self.pending.retain(|r| !ids.contains(&r.message));
        self.said.retain(|(mid, _)| !ids.contains(mid));
    }

    fn add(&mut self, message: u64, own: bool, person: (u64, String), emoji: CustomEmoji, at: f64) {
        let found = self.pending.iter_mut().find(|r| r.is(message, &emoji));
        if let Some(r) = found {
            r.at = at;
            if r.who.len() < MAX_PEOPLE && r.who.iter().all(|(uid, _)| *uid != person.0) {
                r.who.push(person);
            }
            return;
        }
        if self.pending.len() == MAX_KINDS {
            self.pending.remove(0);
        }
        self.pending.push(Reaction {
            message,
            own,
            emoji,
            who: vec![person],
            at,
        });
    }

    /// 收回了。没写是谁就是所有人的，没写是哪种就是所有表情。
    fn remove(&mut self, message: u64, user: Option<u64>, emoji: Option<&CustomEmoji>) {
        for r in &mut self.pending {
            if r.message == message && emoji.is_none_or(|e| same(&r.emoji, e)) {
                r.who.retain(|(uid, _)| user.is_some_and(|u| u != *uid));
            }
        }
        self.pending.retain(|r| !r.who.is_empty());
    }

    /// 写给它看的。群友的那条要它还看得到，已经压进摘要的不提。
    pub fn shown(&self, sids: &HashMap<u64, i32>, visible: impl Fn(i32) -> bool) -> Vec<Reacted> {
        let all = self.pending.iter().filter_map(|r| {
            let on = if r.own {
                let said = self.said.iter().find(|(mid, _)| *mid == r.message);
                said.map_or_else(|| "你发的一条消息".into(), |(_, what)| what.clone())
            } else {
                let sid = sids.get(&r.message).filter(|&&sid| visible(sid))?;
                format!(" #{sid} ")
            };
            let names = r.who.iter().take(MAX_NAMES);
            let names = names.map(|(_, name)| neutralize(&one_line(name, 32)));
            let mut who = names.collect::<Vec<_>>().join("、");
            if r.who.len() > MAX_NAMES {
                who.push_str(&format!("等 {} 人", r.who.len()));
            }
            Some(Reacted {
                who,
                on,
                emoji: r.emoji.clone(),
            })
        });
        all.collect()
    }

    pub fn told(&self) -> Told {
        let people = |r: &Reaction| r.who.iter().map(|(uid, _)| *uid).collect();
        self.pending
            .iter()
            .map(|r| (r.message, r.emoji.clone(), people(r)))
            .collect()
    }

    /// 写进记录了就不再说第二遍。等模型的时候新点的留到下一轮。
    pub fn settle(&mut self, told: &Told) {
        for (message, emoji, people) in told {
            for r in self.pending.iter_mut().filter(|r| r.is(*message, emoji)) {
                r.who.retain(|(uid, _)| !people.contains(uid));
            }
        }
        self.pending.retain(|r| !r.who.is_empty());
    }
}

/// 这条还在它看得到的记录里。
pub(super) fn visible(conv: &Conversation, sid: i32) -> bool {
    let mut asked = conv.turns.iter().filter(|t| t.role == "user");
    asked.any(|t| message_line(&t.content, sid).is_some())
}

impl Engine<'_> {
    /// 有人在一条消息下面点了表情。own 是点在它自己的话上。
    pub fn handle_reaction(
        &mut self,
        (channel, message, own): (u64, u64, bool),
        (user, name): (u64, &str),
        emoji: CustomEmoji,
        at: f64,
    ) -> Result<()> {
        // 刚启动、安静了一阵的频道还没有登记，照平时的位置补上。
        let room = match (self.channels.get(&channel), self.places.get(&channel)) {
            (Some(st), _) => st.room,
            (None, Some((place, _))) if !place.dm => Room::from_place(channel, place),
            _ => match self.store.dm_home(sql_id(user)?)? {
                Some((guild, Some(home))) if home == sql_id(channel)? => Room {
                    id: channel,
                    guild: guild as u64,
                    dm: Some(user),
                    parent: None,
                    category: None,
                },
                _ => return Ok(()),
            },
        };
        if room.dm.is_some_and(|partner| partner != user)
            || !self.allowed(room)?
            || !same_home(self.store, room)?
        {
            return Ok(());
        }
        let st = self
            .channels
            .entry(channel)
            .or_insert_with(|| Channel::new(room));
        if !st.deleted.contains(&message) {
            let person = (user, name.to_owned());
            st.reactions.add(message, own, person, emoji, at);
        }
        Ok(())
    }

    /// 表情收回了，或者被管理员清掉了。
    pub fn handle_unreaction(
        &mut self,
        channel: u64,
        message: u64,
        user: Option<u64>,
        emoji: Option<&CustomEmoji>,
    ) {
        if let Some(st) = self.channels.get_mut(&channel) {
            st.reactions.remove(message, user, emoji);
        }
    }

    /// 刚发出去的那条是哪句话。之后有人在下面点表情，才说得清点的是哪句。
    pub fn said(&mut self, out: &Outbox, message: u64) {
        if let Some(what) = out.excerpt()
            && let Some(st) = self.channels.get_mut(&out.channel())
        {
            let said = &mut st.reactions.said;
            said.push_back((message, what));
            if said.len() > MAX_SAID {
                said.pop_front();
            }
        }
    }
}
