//! 服务器表情长什么样。图只看一次，记下一句说明，以后附在名字后面。所有服务器共用。
use super::Store;
use crate::models::CustomEmoji;
use rusqlite::{OptionalExtension, Result, params};

/// 没看成的，隔多久再看一次。之后每次再隔六倍的时间，一直看不了的就不会老去看。
const RETRY_SECONDS: f64 = 600.;

/// 一个看过图的表情。
pub struct EmojiNote {
    /// 空的是没看成。
    pub note: String,
    tries: i32,
    at: f64,
}

impl EmojiNote {
    /// 上次没看成，隔得够久了，可以再看一次。
    pub fn due(&self, now: f64) -> bool {
        self.note.is_empty() && now >= self.at + RETRY_SECONDS * 6_f64.powi(self.tries - 1)
    }
    /// 和别的一起看、单独看都没看成。
    pub fn hopeless(&self) -> bool {
        self.note.is_empty() && self.tries > 1
    }
}

impl Store {
    pub fn emoji_note(&self, id: u64) -> Result<Option<EmojiNote>> {
        self.db
            .prepare_cached("SELECT note,tries,at FROM emoji_notes WHERE emoji_id=?")?
            .query_row([id as i64], |r| {
                Ok(EmojiNote {
                    note: r.get(0)?,
                    tries: r.get(1)?,
                    at: r.get(2)?,
                })
            })
            .optional()
    }

    /// note 是空的就是这次没看成。别的频道同时看成了的，说明留着。
    pub fn save_emoji_note(&self, id: u64, note: &str, now: f64) -> Result<()> {
        self.db.execute(
            "INSERT INTO emoji_notes(emoji_id,note,tries,at) VALUES(?1,?2,1,?3)
             ON CONFLICT(emoji_id) DO UPDATE SET
             note=CASE ?2 WHEN '' THEN note ELSE ?2 END,tries=tries+1,at=?3",
            params![id as i64, note, now],
        )?;
        Ok(())
    }

    /// 补上已经记下的说明。
    pub fn note_emojis<'e>(
        &self,
        emojis: impl IntoIterator<Item = &'e mut CustomEmoji>,
    ) -> Result<()> {
        for e in emojis.into_iter().filter(|e| e.id != 0) {
            if let Some(known) = self.emoji_note(e.id)? {
                e.note = known.note;
            }
        }
        Ok(())
    }
}
