//! 冒泡话题、链接、更新公告和待发送的频道说明。
use super::{Store, now};
use rusqlite::{Connection, OptionalExtension, Result, params};
use std::collections::BTreeMap;

fn trim_interests(tx: &Connection, channel: i64, keep: usize) -> Result<()> {
    tx.execute("DELETE FROM interests WHERE channel_id=?1 AND kind='auto' AND topic NOT IN
        (SELECT topic FROM interests WHERE channel_id=?1 AND kind='auto' ORDER BY MAX(used_at,added_at) DESC,topic LIMIT ?2)",
        params![channel,keep])?;
    Ok(())
}

impl Store {
    pub fn interests(&self, channel: i64) -> Result<Vec<(String, String, f64, i64)>> {
        self.db.prepare("SELECT topic,kind,used_at,uses FROM interests WHERE channel_id=? ORDER BY added_at DESC,rowid DESC")?
            .query_map([channel],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect()
    }

    pub fn set_interest(&self, channel: i64, topic: &str, kind: &str, at: f64) -> Result<()> {
        self.db.execute(
            "INSERT INTO interests(channel_id,topic,kind,added_at) VALUES(?,?,?,?)
            ON CONFLICT(channel_id,topic) DO UPDATE SET kind=excluded.kind",
            params![channel, topic, kind, at],
        )?;
        Ok(())
    }

    pub fn note_interests(
        &self,
        channel: i64,
        topics: &[impl AsRef<str>],
        at: f64,
        keep: usize,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for topic in topics {
            tx.execute("INSERT OR IGNORE INTO interests(channel_id,topic,kind,added_at) VALUES(?,?,'auto',?)",
                params![channel,topic.as_ref(),at])?;
        }
        trim_interests(&tx, channel, keep)?;
        tx.commit()
    }

    pub fn use_interest(&self, channel: i64, topic: &str, at: f64, keep: usize) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("INSERT INTO interests(channel_id,topic,kind,added_at,used_at,uses) VALUES(?1,?2,'auto',?3,?3,1)
            ON CONFLICT(channel_id,topic) DO UPDATE SET used_at=excluded.used_at,uses=uses+1",params![channel,topic,at])?;
        trim_interests(&tx, channel, keep)?;
        tx.commit()
    }

    pub fn clear_interests(&self, channel: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for table in ["interests", "bubble_links", "bubble_state"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE channel_id=?"),
                [channel],
            )?;
        }
        tx.commit()
    }

    pub fn delete_interest(&self, channel: i64, topic: &str) -> Result<bool> {
        Ok(self.db.execute(
            "DELETE FROM interests WHERE channel_id=? AND topic=?",
            params![channel, topic],
        )? > 0)
    }

    pub fn bubble_state(&self, channel: i64) -> Result<(f64, i64, String, i64)> {
        Ok(self
            .db
            .query_row(
                "SELECT last_at,waiting,day,count FROM bubble_state WHERE channel_id=?",
                [channel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn set_bubble_state(
        &self,
        channel: i64,
        last: f64,
        waiting: i64,
        day: &str,
        count: i64,
    ) -> Result<()> {
        self.db.execute(
            "INSERT INTO bubble_state(channel_id,last_at,waiting,day,count) VALUES(?,?,?,?,?)
            ON CONFLICT(channel_id) DO UPDATE SET last_at=excluded.last_at,waiting=excluded.waiting,
            day=excluded.day,count=excluded.count",
            params![channel, last, waiting, day, count],
        )?;
        Ok(())
    }

    pub fn bubble_links(&self, channel: i64, limit: usize) -> Result<Vec<String>> {
        self.db
            .prepare("SELECT url FROM bubble_links WHERE channel_id=? ORDER BY at DESC LIMIT ?")?
            .query_map(params![channel, limit], |r| r.get(0))?
            .collect()
    }

    pub fn add_bubble_links(
        &self,
        channel: i64,
        urls: &[impl AsRef<str>],
        at: f64,
        keep: usize,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for url in urls {
            tx.execute(
                "INSERT OR REPLACE INTO bubble_links(channel_id,url,at) VALUES(?,?,?)",
                params![channel, url.as_ref(), at],
            )?;
        }
        tx.execute(
            "DELETE FROM bubble_links WHERE channel_id=?1 AND url NOT IN
            (SELECT url FROM bubble_links WHERE channel_id=?1 ORDER BY at DESC LIMIT ?2)",
            params![channel, keep],
        )?;
        tx.commit()
    }

    pub fn announce_channel(&self, guild: i64) -> Result<Option<i64>> {
        self.db
            .query_row(
                "SELECT channel_id FROM announce_channels WHERE guild_id=?",
                [guild],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn announce_channels(&self) -> Result<BTreeMap<i64, i64>> {
        self.db
            .prepare("SELECT guild_id,channel_id FROM announce_channels")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn set_announce_channel(&self, guild: i64, channel: Option<i64>) -> Result<()> {
        if let Some(channel) = channel {
            self.db.execute("INSERT INTO announce_channels(guild_id,channel_id,updated_at) VALUES(?,?,?)
                ON CONFLICT(guild_id) DO UPDATE SET channel_id=excluded.channel_id,updated_at=excluded.updated_at",
                params![guild,channel,now()])?;
        } else {
            self.db
                .execute("DELETE FROM announce_channels WHERE guild_id=?", [guild])?;
        }
        Ok(())
    }

    pub fn announce_off(&self, user: i64) -> Result<bool> {
        self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM announce_off WHERE user_id=?)",
            [user],
            |r| r.get(0),
        )
    }

    pub fn set_announce_off(&self, user: i64, off: bool) -> Result<()> {
        if off {
            self.db.execute(
                "INSERT OR REPLACE INTO announce_off(user_id,at) VALUES(?,?)",
                params![user, now()],
            )?;
        } else {
            self.db
                .execute("DELETE FROM announce_off WHERE user_id=?", [user])?;
        }
        Ok(())
    }

    pub fn dm_people(&self) -> Result<Vec<(i64, i64, i64, f64)>> {
        self.db.prepare("SELECT h.user_id,h.guild_id,h.channel_id,MAX(h.updated_at,COALESCE(c.updated_at,0))
            FROM dm_homes h LEFT JOIN conversations c ON c.channel_id=h.channel_id
            WHERE h.channel_id IS NOT NULL ORDER BY h.user_id")?
            .query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect()
    }

    /// counts 依次记录发送到频道、私信和失败的数量。
    pub fn add_announcement(
        &self,
        ts: f64,
        scope: &str,
        title: &str,
        text: &str,
        counts: (usize, usize, usize),
    ) -> Result<i64> {
        self.db.execute("INSERT INTO announcements(ts,scope,title,text,channels,dms,failed) VALUES(?,?,?,?,?,?,?)",
            params![ts,scope,title,text,counts.0,counts.1,counts.2])?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn add_channel_note(&self, channel: i64, note: &str, at: f64) -> Result<()> {
        self.db.execute(
            "INSERT INTO channel_notes(channel_id,note,at) VALUES(?,?,?)",
            params![channel, note, at],
        )?;
        Ok(())
    }

    pub fn channel_notes(&self, channel: i64) -> Result<Vec<(i64, String)>> {
        self.db
            .prepare("SELECT id,note FROM channel_notes WHERE channel_id=? ORDER BY id")?
            .query_map([channel], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn drop_channel_notes(&self, ids: &[i64]) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for id in ids {
            tx.execute("DELETE FROM channel_notes WHERE id=?", [id])?;
        }
        tx.commit()
    }

    pub fn tidy_channel_notes(&self, before: f64) -> Result<()> {
        self.db
            .execute("DELETE FROM channel_notes WHERE at<?", [before])?;
        Ok(())
    }
}
