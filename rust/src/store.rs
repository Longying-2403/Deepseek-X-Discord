//! 三个 SQLite 库，沿用 Python 版的格式，旧数据可以直接打开。只读打开不执行建表、升级及启动恢复。

use rusqlite::{Connection, Result, types::Type};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

mod activity;
pub mod cards;
mod changes;
pub mod chat;
pub(crate) mod documents;
pub mod emoji;
pub mod groups;
mod membership;
pub mod memories;
pub mod preferences;
pub mod recovery;
pub mod reminders;
mod schema;
pub(crate) mod sources;
pub mod sync;
pub mod usage;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

fn decode<T: DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_str(s)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(e)))
}

/// 打开写入连接意味着接管该库。执行恢复前须保证原进程已停止。
pub struct Store {
    db: Connection,
    epochs: RefCell<HashMap<i64, u64>>,
}

pub struct CardStore {
    db: Connection,
}

pub struct MemoryStore {
    db: Connection,
}

macro_rules! database {
    ($store:ident, $schema:ident $(, $field:ident)*) => {
        impl $store {
            fn from_connection(db:Connection) -> Self {
                Self { db, $($field:Default::default(),)* }
            }

            /// 核对备份时使用。不存在的文件会报错，不会建库或改变投递状态。
            pub fn open_read_only(path: &Path) -> Result<Self> {
                schema::read_only(path).map(Self::from_connection)
            }

            pub fn open(path: &Path) -> Result<Self> {
                schema::open(path, schema::Database::$schema, now()).map(Self::from_connection)
            }

            pub fn in_memory() -> Result<Self> {
                Self::open(Path::new(":memory:"))
            }

            pub fn connection(&self) -> &Connection {
                &self.db
            }
        }
    };
}

database!(Store, Chat, epochs);
database!(CardStore, Cards);
database!(MemoryStore, Memory);

impl Store {
    /// 指定恢复时间，便于重放中断后首次启动的行为。
    pub fn open_at(path: &Path, recovered_at: f64) -> Result<Self> {
        schema::open(path, schema::Database::Chat, recovered_at).map(Self::from_connection)
    }
}
