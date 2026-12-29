//! 先单独确认交互。各服按接收顺序修改自己的表情包库，慢下载不占用网关事件循环。
use super::*;
use crate::discord::{
    admin::{
        self,
        upload::{self, Board, Edit, Prepared},
    },
    commands::{Interaction, reply},
};
use std::{result::Result as StdResult, sync::Arc};

const MAX_ACTIVE: usize = 2;
const MAX_TOTAL: usize = 8;
const MAX_PER_GUILD: usize = 4;

struct Entry {
    iid: u64,
    guild: u64,
    channel: u64,
    user: u64,
    path: String,
    board: Board,
    phase: Phase,
    permit: Option<Arc<()>>,
}

enum Phase {
    Confirming,
    Waiting(Edit),
    Preparing,
    Finishing,
}

#[derive(Default)]
pub(super) struct Queue(Vec<Entry>);

pub(super) enum Progress {
    Ack(u64, Option<Edit>),
    Checked(u64, StdResult<(Prepared, Value), String>),
    Finished(u64),
}

impl Queue {
    // 老授权在离线或来源变化时立即失效。即使排队的阻塞任务之后才运行也不能凭旧身份写文件。
    pub(super) fn observe(&mut self, kind: &str, data: &Value) {
        let guild = id(&data["guild_id"]).or_else(|| id(&data["id"]));
        for entry in &mut self.0 {
            let changed = match kind {
                "DISCONNECTED" | "READY" => true,
                "GUILD_CREATE" | "GUILD_DELETE" | "GUILD_ROLE_DELETE" | "GUILD_ROLE_UPDATE" => {
                    guild == Some(entry.guild)
                }
                "GUILD_UPDATE" => {
                    guild == Some(entry.guild)
                        && (!data["roles"].is_null() || !data["owner_id"].is_null())
                }
                "CHANNEL_DELETE" | "THREAD_DELETE" | "CHANNEL_UPDATE" | "THREAD_UPDATE" => {
                    id(&data["id"]) == Some(entry.channel)
                }
                "GUILD_MEMBER_REMOVE" | "GUILD_MEMBER_UPDATE" => {
                    guild == Some(entry.guild) && id(&data["user"]["id"]) == Some(entry.user)
                }
                _ => false,
            };
            if changed {
                entry.permit = None;
            }
        }
    }

    fn full(&self, guild: u64) -> bool {
        self.0.len() >= MAX_TOTAL
            || self.0.iter().filter(|e| e.guild == guild).count() >= MAX_PER_GUILD
    }

    fn next(&mut self) -> Option<(&Entry, Edit)> {
        let active = self
            .0
            .iter()
            .filter(|e| matches!(e.phase, Phase::Preparing | Phase::Finishing));
        if active.count() >= MAX_ACTIVE {
            return None;
        }
        // 较晚的交互可能先收到回执，仍须等本服前面的任务结束。
        let mut seen = HashSet::new();
        let entry = self
            .0
            .iter_mut()
            .find(|e| seen.insert(e.guild) && matches!(e.phase, Phase::Waiting(_)))?;
        let Phase::Waiting(edit) = std::mem::replace(&mut entry.phase, Phase::Preparing) else {
            unreachable!()
        };
        Some((entry, edit))
    }
}

fn cancelled() -> String {
    "⚠️ Bot 正在关停，已取消这次表情包操作，请稍后重试。".into()
}

impl<'a, A: Api + 'a, H: Http + 'a> Bot<'a, A, H> {
    /// 图存得进去，但这个频道关着发图的话它不会发，面板上要说一声。
    fn quiet(&self, guild: u64, channel: u64) -> bool {
        let place = self.state.channels.get(&channel);
        let room = Context {
            guild_id: Some(guild),
            channel_id: Some(channel),
            parent_id: place.and_then(|p| p.parent_id),
            category_id: place.and_then(|p| p.category_id),
        };
        self.engine.settings.get("images", room) != Some(&Value::Bool(true))
    }

    /// 排进队里，先在面板上写“正在保存”。做不了就直接返回要显示的内容。
    pub(super) fn queue_upload(
        &mut self,
        board: Board,
        i: &Interaction,
        event: &Value,
        token: &str,
    ) -> Option<Value> {
        let Some(gid) = i
            .guild
            .and_then(|g| self.state.guilds.get(&g))
            .and_then(|guild| admin::authorized(i, event, guild))
        else {
            return Some(reply(upload::DENIED));
        };
        let show = |notice: &str| board.show(self.cfg, self.quiet(gid, i.channel), notice);
        if self.uploads.full(gid) {
            return Some(show("⚠️ 表情包队列已满，请稍后重试。"));
        }
        let edit = match Edit::parse(i, event, self.cfg) {
            Ok(edit) => edit,
            Err(why) => return Some(show(&why)),
        };
        let doing = show(edit.doing());
        let iid = i.id;
        self.uploads.0.push(Entry {
            iid,
            guild: gid,
            user: i.user,
            channel: i.channel,
            path: format!(
                "/webhooks/{}/{token}/messages/@original",
                self.policy.application
            ),
            board,
            phase: Phase::Confirming,
            permit: Some(Arc::new(())),
        });
        let api = self.api.clone();
        let callback = format!("/interactions/{iid}/{token}/callback");
        let stop = self.stopping.subscribe();
        self.jobs.push(Box::pin(async move {
            let ok = !*stop.borrow() && api.call("POST", &callback, Some(doing)).await.is_ok();
            Ok(Done::Upload(Progress::Ack(iid, ok.then_some(edit))))
        }));
        None
    }

    pub(super) fn stop_uploads(&mut self) {
        // 取消下载和排队任务，已经开始编辑原回执的任务不重复发送。
        let mut cancel = Vec::new();
        for entry in &mut self.uploads.0 {
            entry.permit = None;
            if matches!(entry.phase, Phase::Waiting(_) | Phase::Preparing) {
                cancel.push(entry.iid);
            }
        }
        for iid in cancel {
            self.finish_upload(iid, Err(cancelled()));
        }
    }

    fn finish_upload(&mut self, iid: u64, result: StdResult<(Prepared, Value), String>) {
        let Some(index) = self.uploads.0.iter().position(|e| e.iid == iid) else {
            return;
        };
        let entry = &self.uploads.0[index];
        if matches!(entry.phase, Phase::Finishing) {
            return;
        }
        let (gid, cid) = (entry.guild, entry.channel);
        let quiet = self.quiet(gid, cid);
        let ready = result.and_then(|(prepared, member)| {
            let authorized = self.permitted(cid)
                && self.state.location(cid) == Some((gid, None))
                && self
                    .state
                    .guilds
                    .get(&gid)
                    .is_some_and(|g| upload::can_manage(g, &member, entry.user));
            entry
                .permit
                .as_ref()
                .filter(|_| authorized)
                .map(|p| (prepared, Arc::downgrade(p)))
                .ok_or_else(|| upload::DENIED.into())
        });
        let entry = &mut self.uploads.0[index];
        entry.phase = Phase::Finishing;
        let (path, board) = (std::mem::take(&mut entry.path), entry.board.clone());
        let (cfg, api) = (self.cfg, self.api.clone());
        // 已经开始的写入和交互回执参加正常关停收尾。
        self.jobs.push(Box::pin(async move {
            let notice = match ready {
                Ok((prepared, permit)) => {
                    prepared
                        .save(gid, cfg, move || permit.strong_count() != 0)
                        .await
                }
                Err(why) => why,
            };
            let body = board.show(cfg, quiet, &notice)["data"].take();
            if api.call("PATCH", &path, Some(body)).await.is_err() {
                crate::warning!("表情包的处理结果没能告诉管理员");
            }
            Ok(Done::Upload(Progress::Finished(iid)))
        }));
    }

    pub(super) fn upload_progress(&mut self, progress: Progress) {
        let stopping = *self.stopping.borrow();
        match progress {
            Progress::Ack(iid, None) | Progress::Finished(iid) => {
                self.uploads.0.retain(|e| e.iid != iid)
            }
            Progress::Ack(iid, Some(edit)) => {
                if stopping {
                    self.finish_upload(iid, Err(cancelled()));
                } else if let Some(e) = self.uploads.0.iter_mut().find(|e| e.iid == iid) {
                    e.phase = Phase::Waiting(edit);
                }
            }
            Progress::Checked(iid, result) => self.finish_upload(iid, result),
        }
        if stopping {
            return;
        }
        while let Some((entry, edit)) = self.uploads.next() {
            let (iid, gid, user) = (entry.iid, entry.guild, entry.user);
            let permit = entry
                .permit
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default();
            let (api, svc) = (self.api.clone(), self.services);
            self.background(async move {
                let result = async {
                    let denied = || upload::DENIED.to_owned();
                    if permit.strong_count() == 0 {
                        return Err(denied());
                    }
                    let prepared = edit.prepare(svc.http(), svc.parser).await?;
                    if permit.strong_count() == 0 {
                        return Err(denied());
                    }
                    let member = api
                        .call("GET", &format!("/guilds/{gid}/members/{user}"), None)
                        .await
                        .map_err(|_| denied())?;
                    Ok((prepared, member))
                }
                .await;
                Ok(Done::Upload(Progress::Checked(iid, result)))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(iid: u64, guild: u64) -> Entry {
        Entry {
            iid,
            guild,
            user: 1,
            channel: 1,
            path: String::new(),
            board: Board::default(),
            phase: Phase::Waiting(Edit::Delete("旧图".into())),
            permit: Some(Arc::new(())),
        }
    }

    #[test]
    fn scheduling_limits_active_guilds_and_respects_out_of_order_callbacks() {
        let mut q = Queue(vec![
            entry(1, 1),
            entry(2, 1),
            entry(3, 2),
            entry(4, 3),
            entry(5, 4),
        ]);
        q.0[0].phase = Phase::Confirming;
        assert_eq!(q.next().unwrap().0.iid, 3);
        assert_eq!(q.next().unwrap().0.iid, 4);
        assert!(q.next().is_none());
        q.0[2].phase = Phase::Finishing;
        assert!(q.next().is_none());
        q.0.remove(2);
        q.0[0].phase = Phase::Waiting(Edit::Delete("旧图".into()));
        assert_eq!(q.next().unwrap().0.iid, 1);
        assert!(!q.full(5));
        q.0.extend((6..10).map(|id| entry(id, id)));
        assert!(q.full(5));
    }
}
