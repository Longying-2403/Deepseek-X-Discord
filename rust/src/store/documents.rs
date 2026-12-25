//! 记录实际呈现的文件和网页来源。来源顺序与每个消息编号的文档块顺序一致，
//! 不依赖文件名、网页标题或原消息里的链接顺序来反推下载结果。
use super::{Store, decode, encode};
use crate::models::{FileAttachment, IncomingMessage};
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, Result, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Key([u8; 32]);

impl Key {
    fn hash(s: &str) -> Self {
        Self(digest(&SHA256, s.as_bytes()).as_ref().try_into().unwrap())
    }

    pub fn link(url: &str) -> Self {
        Self::hash(url)
    }

    pub fn files(m: &IncomingMessage) -> impl Iterator<Item = (Self, &FileAttachment)> {
        // 测试或其他适配器可能只给出了整条消息的附件编号。图文混排时不能按位置猜。
        let ids = m
            .attachment_ids
            .as_ref()
            .filter(|v| v.len() == m.files.len());
        m.files.iter().enumerate().map(move |(i, f)| {
            let id = f.id.or_else(|| ids.map(|v| v[i]));
            let key = Self::hash(&format!("file:{id:?}:{}:{}", f.size, f.filename));
            (key, f)
        })
    }
}

#[derive(Default)]
pub(crate) struct Documents(HashMap<usize, HashMap<i32, Vec<Key>>>);

impl Documents {
    pub fn note(&mut self, step: usize, label: &str, key: Key) {
        if let Some(sid) = label.strip_prefix('#').and_then(|s| s.parse().ok()) {
            self.0
                .entry(step)
                .or_default()
                .entry(sid)
                .or_default()
                .push(key);
        }
    }

    pub fn forget(&mut self, step: usize) {
        self.0.remove(&step);
    }

    pub fn save(&self, store: &Store, step: usize, turn: i64) -> Result<()> {
        if let Some(blocks) = self.0.get(&step) {
            for (&sid, sources) in blocks {
                store.save_document_sources(turn, sid, sources)?;
            }
        }
        Ok(())
    }
}

impl Store {
    pub(super) fn document_sources(&self, turn: i64, sid: i32) -> Result<Option<Vec<Key>>> {
        self.db
            .prepare_cached("SELECT sources FROM document_sources WHERE turn_id=? AND short_id=?")?
            .query_row(params![turn, sid], |r| decode(&r.get::<_, String>(0)?))
            .optional()
    }

    pub(super) fn save_document_sources(&self, turn: i64, sid: i32, sources: &[Key]) -> Result<()> {
        if sources.is_empty() {
            self.db.execute(
                "DELETE FROM document_sources WHERE turn_id=? AND short_id=?",
                params![turn, sid],
            )?;
        } else {
            self.db.execute(
                "INSERT OR REPLACE INTO document_sources(turn_id,short_id,sources) VALUES (?,?,?)",
                params![turn, sid, encode(&sources)?],
            )?;
        }
        Ok(())
    }
}
