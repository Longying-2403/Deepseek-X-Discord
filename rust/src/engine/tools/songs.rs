//! 按歌名找 B站视频。和联网搜索共用每日次数，DeepSeek 按次收费，超了预算改用免费的。
use super::{
    Engine, Services,
    meter::{Meter, Refused, Ticket},
};
use crate::{
    engine::{
        budget::{Call, Limits},
        channel::sql_id,
    },
    models::Usage,
    net::Http,
    settings::Context,
    textutil::one_line,
    voice::SongSearch,
};
use rusqlite::Result;
use serde_json::Value;

pub(crate) struct SongTicket<'a>(Ticket<'a>);

fn is_video(url: &str) -> bool {
    let url = url.to_ascii_lowercase();
    url.contains("bilibili.com/") && url.contains("/video/")
}

impl<'a> Engine<'a> {
    /// 能搜就先占一次名额，不能搜返回说给点歌的人听的原因。
    pub(crate) fn song_search(
        &mut self,
        s: &SongSearch,
        paid: bool,
        at: f64,
    ) -> Result<std::result::Result<SongTicket<'a>, String>> {
        let place = self.places.get(&s.channel).map(|(p, _)| p);
        let context = Context {
            guild_id: Some(s.guild),
            channel_id: Some(s.channel),
            parent_id: place.and_then(|p| p.parent_id),
            category_id: place.and_then(|p| p.category_id),
        };
        let view = self.settings.view(context);
        let number = |key| view.get(key).and_then(Value::as_u64).unwrap_or(0);
        let limit = number("daily_search_limit");
        if limit == 0 {
            return Ok(Err(
                "这里不能按歌名找歌（每日搜索次数上限是 0）；直接贴 B站链接还能放".into(),
            ));
        }
        let guild = sql_id(s.guild)?;
        let used_up = || {
            Err(format!(
                "今天这个服务器的搜索次数用完了（{limit} 次），按歌名找不了；直接贴 B站链接还能放"
            ))
        };
        if self
            .store
            .count_usage(&self.budget.day(at)?, guild, "search")?
            >= limit
        {
            return Ok(used_up());
        }
        // /ds-music 不经过点名限速，免得一个人一下子把全服务器的次数用光。
        let often = number("mention_rate_limit").max(1) as usize;
        if !self.songs.allow((s.guild, s.user), often, 60., at) {
            return Ok(Err(
                "按歌名点歌太频繁了，过一分钟再点；直接贴 B站链接不受影响".into(),
            ));
        }
        let limits = Limits::from_settings(&self.settings, context)?;
        let call = Call {
            guild_id: guild,
            channel_id: sql_id(s.channel)?,
            kind: "search",
            private: false,
            owner: false,
            hard: Some(false),
        };
        let meter = Meter::new(self.budget.clone(), self.store, self.cfg, limits, call).for_songs();
        Ok(match meter.begin("search", limit, paid, true, at)? {
            Ok(ticket) => Ok(SongTicket(ticket)),
            Err(Refused::Limit | Refused::Budget | Refused::Cooldown) => used_up(),
        })
    }
}

impl<H: Http> Services<'_, H> {
    /// 返回网址和标题，由点歌那边排序、挑能放的。都没找到时它再用 B站自己的搜索。
    pub(crate) async fn find_songs(
        &self,
        ticket: SongTicket<'_>,
        query: &str,
        clock: impl Fn() -> f64,
    ) -> Result<Vec<(String, String)>> {
        let ticket = ticket.0;
        let web = self.web.metered(ticket.paid.clone());
        let (mut found, mut billed) = (Vec::new(), 0);
        if ticket.pay {
            // Search 的 query 最多 128 个字：歌名留 100 个字，后面接上只搜 B站。
            let asked = format!("{} site:bilibili.com", one_line(query, 100));
            if let Ok((hits, paid)) = web.search_hits(&asked, 10).await {
                billed = u64::from(paid);
                found = hits.into_iter().map(|h| (h.url, h.title)).collect();
            }
        }
        ticket.finish(true, billed, Usage::default(), clock())?;
        if !found.iter().any(|(url, _)| is_video(url))
            && web.free_search()
            && let Ok(links) = web.links(query, &["bilibili.com"], 10).await
        {
            found = links;
        }
        Ok(found)
    }
}
