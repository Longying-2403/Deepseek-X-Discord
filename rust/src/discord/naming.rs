//! 命令的回复里共用的说法：服务器名、和谁共用、次数。外来的名字都先转义。
use crate::{
    engine::Engine,
    store::Store,
    textutil::{discord_safe, one_line},
};
use rusqlite::Result;

pub(super) fn safe(text: &str) -> String {
    discord_safe(&one_line(text, 60))
}

pub(super) fn server(e: &Engine<'_>, guild: i64) -> String {
    match e.guild_names.get(&guild) {
        Some(name) => format!("「{}」", safe(name)),
        None => format!("「{guild}」（bot 已经不在那里了）"),
    }
}

/// 和这个服务器连成一组的别的服务器，按加入的先后。
pub(super) fn others(e: &Engine<'_>, db: &Store, guild: i64) -> Result<Vec<String>> {
    let Some(group) = db.group_of(guild)? else {
        return Ok(Vec::new());
    };
    let members = db.group_members(group)?.into_iter();
    Ok(members
        .filter(|&g| g != guild)
        .map(|g| server(e, g))
        .collect())
}

pub(super) fn times(low: usize, high: usize) -> String {
    if low == high {
        format!("{low} 次")
    } else {
        format!("{low}～{high} 次")
    }
}

/// 这个频道和别的服务器（不在同一个服务器组）的频道连通着。
pub(super) fn foreign(e: &Engine<'_>, db: &Store, channel: u64, guild: u64) -> Result<bool> {
    let Some(sync) = db.sync_of(channel as i64)? else {
        return Ok(false);
    };
    let scope = db.memory_scope(guild as i64)?;
    for member in db.sync_members(sync)? {
        let home = match e.places.get(&(member as u64)) {
            Some((place, _)) => Some(place.guild_id as i64),
            None => db.sync_place(member)?.map(|(guild, _)| guild),
        };
        if let Some(home) = home
            && db.memory_scope(home)? != scope
        {
            return Ok(true);
        }
    }
    Ok(false)
}
