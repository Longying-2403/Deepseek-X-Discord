//! 不依赖 Discord 的启动恢复。连通频道的位置取自连通时保存的服务器和旧频道记录。
use super::{CardStore, MemoryStore, Store, encode, groups};
use crate::{
    actions::{dump_actions, mentions_kinds, parse_actions},
    config::AppConfig,
    render::{drop_dm_memory, drop_local},
    settings::{Context, Settings},
};
use rusqlite::{Error, Result, params};
use serde_json::Value;
use std::collections::BTreeSet;

pub struct Recovery {
    pub groups: groups::Startup,
    pub stale_channels: Vec<i64>,
    pub withdrawn: usize,
    pub scrubbed: usize,
}

impl Recovery {
    /// 启动时改动过已有数据的，写进日志。
    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (guild, group) in &self.groups.recovered {
            lines.push(format!(
                "接着做完了上次没做完的退组：服务器 {guild} 退出组 {}",
                group.abs()
            ));
        }
        for (group, (cards, memories)) in &self.groups.leftovers {
            lines.push(format!(
                "已经散掉的组 {} 还留着 {cards} 张人设卡、{memories} 条长期记忆，没有动它们",
                group.abs()
            ));
        }
        if let Some(change) = &self.groups.change {
            lines.push(if change.shared {
                format!(
                    "人设卡改成所有服务器共用：{} 个人的卡，其中 {} 个人的几张合成了一张",
                    change.people, change.merged
                )
            } else {
                format!(
                    "人设卡改成各服务器各用各的：{} 个人的卡搬到了各自的服务器，{} 个人的不知道该放哪，留在原处",
                    change.people, change.stayed
                )
            });
        }
        if !self.stale_channels.is_empty() {
            lines.push(format!(
                "有 {} 个频道在连通期间又往自己原来的记录里写过，多半是中间退回过旧版",
                self.stale_channels.len()
            ));
        }
        if self.withdrawn + self.scrubbed > 0 {
            lines.push(format!(
                "从聊天记录里清掉了 {} 处不该再看到的内容",
                self.withdrawn + self.scrubbed
            ));
        }
        lines
    }

    pub(crate) fn report(&self) {
        for line in self.lines() {
            crate::info!("{line}");
        }
    }
}

fn without_local_actions(
    content: &Value,
    keep_cards: bool,
    lookups: bool,
) -> Result<Option<Value>> {
    let mut kinds = vec!["memory"];
    if !keep_cards {
        kinds.push("card");
    }
    if lookups {
        kinds.extend(["recall", "who"]);
    }
    let owned;
    let raw = match content.as_str() {
        Some(s) => s,
        None => {
            owned = encode(content)?;
            &owned
        }
    };
    let (mut actions, ok) = parse_actions(raw);
    if !ok {
        return Ok(None);
    }
    let len = actions.len();
    actions.retain(|a| !kinds.contains(&a.kind()));
    if actions.len() == len && !mentions_kinds(raw, &kinds) {
        return Ok(None);
    }
    let new = dump_actions(&actions);
    Ok((new != raw).then(|| Value::String(new)))
}

impl Store {
    /// 加载对话前调用。任何阶段失败都返回错误，避免后续使用未清理的历史。
    pub fn recover_storage(
        &self,
        cards: &CardStore,
        memory: &MemoryStore,
        cfg: &AppConfig,
        at: f64,
    ) -> Result<Recovery> {
        let stale_channels = self.stale_syncs()?;
        let mut withdrawn = 0;
        let mut scrubbed = 0;
        let groups =
            groups::start_with_cleanup(self, cards, memory, cfg.bot.shared_cards, at, |exits| {
                if exits.is_empty() {
                    return Ok(());
                }
                // 退组会改变旧记录的可见范围，先按文件内原有的人设卡模式清理。
                let mut affected = BTreeSet::new();
                for &(guild, group) in exits {
                    affected.insert(guild);
                    affected.extend(self.group_members(group)?);
                }
                groups::durable(&[&self.db], || {
                    scrubbed += self.scrub_syncs(cards.shared()?, Some(&affected))?;
                    withdrawn = self.withdraw_departed(&affected, cfg)?;
                    Ok(())
                })
            })?;
        scrubbed += self.scrub_syncs(cards.shared()?, None)?;
        Ok(Recovery {
            groups,
            stale_channels,
            withdrawn,
            scrubbed,
        })
    }

    fn withdraw_departed(&self, affected: &BTreeSet<i64>, cfg: &AppConfig) -> Result<usize> {
        let settings =
            Settings::with_store(&cfg.defaults, self).map_err(|_| Error::InvalidQuery)?;
        let tx = self.db.unchecked_transaction()?;
        let mut changed = 0;
        for &guild in affected {
            let view = settings.view(Context {
                guild_id: Some(guild.try_into().map_err(|_| Error::InvalidQuery)?),
                ..Default::default()
            });
            let enabled = view.get("dm_memory").and_then(Value::as_bool) == Some(true);
            let cross = view.get("cross_server").and_then(Value::as_bool) == Some(true);
            let scope = self.memory_scope(guild)?;
            for (turn, _, user, name) in self.dm_memory_turns(None, Some(guild))? {
                let local = match self.dm_home(user)? {
                    Some((home, _)) => self.memory_scope(home)? == scope,
                    None => false,
                };
                if enabled && (local || cross) {
                    continue;
                }
                if let Some(content) = self.turn_content(turn)? {
                    let new = drop_dm_memory(&content, &name);
                    if new != content {
                        tx.execute(
                            "UPDATE turns SET content=? WHERE id=?",
                            params![encode(&new)?, turn],
                        )?;
                        changed += 1;
                    }
                }
                tx.execute(
                    "DELETE FROM dm_memory_attached WHERE turn_id=? AND user_id=?",
                    [turn, user],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 退组时先查受影响的记录。启动最后一次遍历时，才消费上次中断留下的检查标记。
    pub(crate) fn scrub_syncs(
        &self,
        keep_cards: bool,
        affected: Option<&BTreeSet<i64>>,
    ) -> Result<usize> {
        let mut changed = 0;
        let mut pending = self.pending_scrubs()?;
        for (key, members) in self.syncs()? {
            let mut guilds = BTreeSet::new();
            let mut scopes = BTreeSet::new();
            for &channel in &members {
                if let Some((guild, _)) = self.sync_place(channel)? {
                    guilds.insert(guild);
                    scopes.insert(self.memory_scope(guild)?);
                }
            }
            let (lookups, whole) = if let Some(affected) = affected {
                if affected.is_disjoint(&guilds) {
                    continue;
                }
                let mut departed = false;
                for &guild in affected {
                    if !scopes.contains(&self.memory_scope(guild)?) {
                        departed = true;
                        break;
                    }
                }
                (false, departed)
            } else {
                pending.remove(&key).unwrap_or_default()
            };
            let cross = scopes.len() > 1;
            let tx = self.db.unchecked_transaction()?;
            let turns = self.record_turns(key)?;
            // 尚未跨服的组也可能含有已断开、现已退组频道的旧发言。
            let mut outside = BTreeSet::new();
            if !cross && !scopes.is_empty() {
                let former = turns
                    .iter()
                    .filter_map(|t| t.origin)
                    .filter(|c| !members.contains(c))
                    .collect::<BTreeSet<_>>();
                for channel in former {
                    let guild = match self.sync_place(channel)? {
                        Some((guild, _)) => Some(guild),
                        None => self.record_guild(channel)?,
                    };
                    if let Some(g) = guild
                        && scopes.contains(&self.memory_scope(g)?)
                    {
                        continue;
                    }
                    outside.insert(channel);
                }
            }
            let all = cross || whole;
            let outsider = |origin: Option<i64>| origin.is_some_and(|c| outside.contains(&c));
            let mut stripped = false;
            for turn in &turns {
                if turn.role != "user" || !(all || outsider(turn.origin)) {
                    continue;
                }
                let new = drop_local(&turn.content, keep_cards);
                if new != turn.content {
                    tx.execute(
                        "UPDATE turns SET content=? WHERE id=?",
                        params![encode(&new)?, turn.id],
                    )?;
                    stripped = true;
                    changed += 1;
                }
            }
            for turn in &turns {
                if turn.role != "assistant" || !(all || outsider(turn.origin)) {
                    continue;
                }
                if let Some(new) = without_local_actions(
                    &turn.content,
                    keep_cards,
                    lookups || stripped || outsider(turn.origin),
                )? {
                    tx.execute(
                        "UPDATE turns SET content=? WHERE id=?",
                        params![encode(&new)?, turn.id],
                    )?;
                    changed += 1;
                }
            }
            if affected.is_none() {
                self.clear_scrub(key)?;
            }
            tx.commit()?;
        }
        if affected.is_none() {
            for key in pending.keys() {
                self.clear_scrub(*key)?;
            }
        }
        Ok(changed)
    }
}
