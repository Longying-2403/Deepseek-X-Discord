//! 提醒持久化。抢占投递、取消与确认共用同一条有前置状态的 UPDATE。
use super::{Store, decode, encode};
use rusqlite::{OptionalExtension, Result, Row, params};

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Reminder {
    pub id: i64,
    pub owner_id: i64,
    pub owner_name: String,
    pub guild_id: i64,
    pub channel_id: i64,
    pub dm: bool,
    pub private: bool,
    pub targets: Vec<(i64, String)>,
    pub text: String,
    pub say: Option<String>,
    pub due_at: f64,
    pub created_at: f64,
    pub status: String,
}

pub enum ReminderScope {
    Owner(i64),
    Guild(i64),
}

impl Reminder {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            owner_id: row.get("owner_id")?,
            owner_name: row.get("owner_name")?,
            guild_id: row.get("guild_id")?,
            channel_id: row.get("channel_id")?,
            dm: row.get("dm")?,
            private: row.get("private")?,
            targets: decode(&row.get::<_, String>("targets")?)?,
            text: row.get("text")?,
            say: row.get("say")?,
            due_at: row.get("due_at")?,
            created_at: row.get("created_at")?,
            status: row.get("status")?,
        })
    }
}

impl Store {
    pub fn add_reminder(&self, r: &Reminder) -> Result<i64> {
        self.db.execute("INSERT INTO reminders(owner_id,owner_name,guild_id,channel_id,dm,private,targets,text,say,due_at,created_at,status)
            VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",params![r.owner_id,r.owner_name,r.guild_id,r.channel_id,r.dm,r.private,
            encode(&r.targets)?,r.text,r.say,r.due_at,r.created_at,r.status])?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn reminder(&self, id: i64) -> Result<Option<Reminder>> {
        self.db
            .query_row(
                "SELECT * FROM reminders WHERE id=?",
                [id],
                Reminder::from_row,
            )
            .optional()
    }

    pub fn move_reminder(&self, id: i64, before: &str, after: &str) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE reminders SET status=? WHERE id=? AND status=?",
            params![after, id, before],
        )? == 1)
    }

    pub fn reminders_of(&self, owner: i64, missed_since: Option<f64>) -> Result<Vec<Reminder>> {
        self.db.prepare("SELECT * FROM reminders WHERE owner_id=? AND (status='set' OR
            (status IN ('missed','uncertain') AND COALESCE(uncertain_at,due_at)>=?)) ORDER BY due_at,id")?
            .query_map(params![owner,missed_since],Reminder::from_row)?.collect()
    }

    pub fn mark_delivery_uncertain(&self, id: i64, at: f64) -> Result<()> {
        self.db.execute("UPDATE reminders SET status='uncertain',uncertain_at=? WHERE id=? AND status='sending'",params![at,id])?;
        Ok(())
    }

    pub fn guild_reminders(&self, guild: i64) -> Result<Vec<Reminder>> {
        self.db.prepare("SELECT * FROM reminders WHERE guild_id=? AND status='set' AND dm=0 AND private=0 ORDER BY due_at,id")?
            .query_map([guild],Reminder::from_row)?.collect()
    }

    pub fn reminders_due(&self, at: f64) -> Result<Vec<Reminder>> {
        self.db
            .prepare("SELECT * FROM reminders WHERE status='set' AND due_at<=? ORDER BY due_at,id")?
            .query_map([at], Reminder::from_row)?
            .collect()
    }

    pub fn tidy_reminders(&self, pending_before: f64, gone_before: f64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE reminders SET status='cancelled' WHERE status='pending' AND created_at<?",
            [pending_before],
        )?;
        tx.execute(
            "DELETE FROM reminders WHERE status NOT IN ('set','pending','sending')
                    AND COALESCE(uncertain_at,due_at)<?",
            [gone_before],
        )?;
        tx.commit()
    }

    pub fn drop_reminders(&self, scope: ReminderScope) -> Result<usize> {
        match scope {
            ReminderScope::Owner(id) => self
                .db
                .execute("DELETE FROM reminders WHERE owner_id=?", [id]),
            ReminderScope::Guild(id) => self
                .db
                .execute("DELETE FROM reminders WHERE guild_id=?", [id]),
        }
    }
}
