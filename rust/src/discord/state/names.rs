//! 只在发出普通聊天文字前建立所需索引，不将模型文字中的 ID 作为授权。
use super::{State, id, incoming, name, rows};
use crate::discord::{
    admin,
    mentions::{Directory, Names},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    rc::{Rc, Weak},
};

const MAX_AGE: f64 = 86400.;

pub(in crate::discord) struct Links {
    pub guild: u64,
    pub users: Vec<u64>,
    places: Weak<()>,
    speakers: Option<Weak<()>>,
    expires: f64,
}

impl Links {
    pub fn current(&self, now: f64) -> bool {
        now < self.expires
            && self.places.strong_count() != 0
            && self.speakers.as_ref().is_none_or(|s| s.strong_count() != 0)
    }
}

impl State {
    pub(super) fn forget_speaker(&mut self, gid: u64, user: u64) {
        for (d, at) in self.cache.values_mut() {
            if at.is_some()
                && id(&d["guild_id"]) == Some(gid)
                && id(&d["author"]["id"]) == Some(user)
            {
                *at = None;
                if let Some(cid) = id(&d["channel_id"]) {
                    self.name_windows.remove(&cid);
                }
            }
        }
    }

    pub(in crate::discord) fn link_names(
        &mut self,
        cid: u64,
        text: &mut String,
        known: &[(u64, String)],
        allowed: Option<&[u64]>,
        now: f64,
    ) -> Option<Links> {
        let people = text.contains(['@', '＠']);
        let channels = text.contains(['#', '＃']);
        if !(people || channels) {
            return None;
        }
        let (gid, None) = self.location(cid)? else {
            return None;
        };
        let guild = self.guilds.get(&gid)?;
        let bot = id(&self.bot["id"])?;
        let mut directory = Directory::default();
        let mut expires = f64::INFINITY;
        if people {
            let mut seen = HashSet::new();
            for (d, at) in self
                .order
                .iter()
                .rev()
                .filter_map(|mid| self.cache.get(mid))
            {
                let Some(at) = at else { continue };
                if now - at >= MAX_AGE
                    || id(&d["channel_id"]) != Some(cid)
                    || id(&d["guild_id"]) != Some(gid)
                    || d["author"]["bot"] == true
                    || !d["webhook_id"].is_null()
                {
                    continue;
                }
                let Some(uid) = id(&d["author"]["id"]) else {
                    continue;
                };
                if uid == bot || !seen.insert(uid) {
                    continue;
                }
                let label = incoming::display(&d["author"], &d["member"]);
                if label != "未知用户" {
                    directory.people.add(label, uid);
                    expires = expires.min(at + MAX_AGE);
                }
            }
            let mut older = Names::default();
            for (uid, label) in known {
                if *uid != bot && !seen.contains(uid) {
                    older.add(label, *uid);
                }
            }
            directory.people.fall_back(older);
        }
        if channels {
            let parents: HashMap<u64, &Value> = rows(&guild["channels"])
                .filter_map(|v| Some((id(&v["id"])?, v)))
                .collect();
            for ch in rows(&guild["channels"]).chain(rows(&guild["threads"])) {
                let Some(key) = id(&ch["id"]) else { continue };
                let Some(place) = self.channels.get(&key) else {
                    continue;
                };
                if place.guild_id != gid
                    || !place.public
                    || place.private_thread
                    || place.dm
                    || allowed.is_some_and(|ids| !ids.contains(&key))
                {
                    continue;
                }
                let target = place.parent_id.unwrap_or(key);
                if parents
                    .get(&target)
                    .is_some_and(|p| admin::can_view(guild, p, bot))
                {
                    directory.channels.add(&place.name, key);
                }
            }
        }
        let (linked, users) = directory.link(text, name(guild))?;
        *text = linked;
        let speakers =
            (!users.is_empty()).then(|| Rc::downgrade(self.name_windows.entry(cid).or_default()));
        Some(Links {
            guild: gid,
            users,
            expires,
            speakers,
            places: Rc::downgrade(self.name_windows.entry(gid).or_default()),
        })
    }
}
