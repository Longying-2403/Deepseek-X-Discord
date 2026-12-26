//! 对播放队列的操作：切歌、暂停、停止、删歌、清空、查看。/ds-music 和模型写的动作共用。
use super::{
    Source, Stage, Track, Voice, among,
    links::{positions, squash, title_matches},
    player::{Guild, Player},
    same,
};
use crate::textutil::one_line;
use std::rc::Rc;

/// 看队列时最多列几首。
const SHOWN: usize = 15;
/// /ds-music 删除 输入时最多列几首，Discord 最多 25 个。
const CHOICES: usize = 25;
const NOT_PLAYING: &str = "现在没在放歌";
const NOT_QUEUED: &str = "这首已经不在队列里了（可能刚放完，或者被删了）";

type Songs<A> = Vec<Rc<Track<A>>>;
/// 找到的，和找不到的原因。
type Found<A> = (Songs<A>, Option<String>);

/// 模型一次输出的几个点歌动作共用的记录。动作照模型写的顺序一个一个办，看队列放在最后，但是：
/// - 编号按这一轮开始时的队列数，群友说“第 2 首”时看到的就是它。前面先删了、切了，后面的编号也不会错位。
/// - 切歌只切这一轮开始时正在放的那首。它已经切掉了、放完了，或者那时根本没在放，就不切。
/// - 清空只清这一轮开始时排着的，“放 X，后面那些都不要了”不会把 X 也清掉。
/// - “放 X，然后删掉”删的是 X，X 没点上就不删。
/// - 这一轮里见过、现在已经不在的歌都还认得。按歌名、“他最近点的”找到的是它们，就说已经不在了，
///   不会改删另一首同名的，或者他更早点的。
pub struct Round<A> {
    /// 这一轮开始时正在放的、排着的，和切歌会切掉的那首。
    current: Option<Rc<Track<A>>>,
    queue: Songs<A>,
    playing: Option<u64>,
    /// 这一轮里删掉、切掉、清掉的。
    gone: Songs<A>,
    /// 这一轮里点上的。
    pub(super) added: Songs<A>,
    /// 这一轮里的每次点歌：谁点的，点上了哪首。
    pub(super) tried: Vec<(u64, Option<Rc<Track<A>>>)>,
}

impl<A> Guild<A> {
    /// 现在切歌会切掉的那一首：正在放的，还没开始放就是队列里的第一首。
    fn playing(&self) -> Option<u64> {
        let track = self.current.as_ref().or(self.queue.front());
        track.map(|track| track.serial)
    }
}

/// 找要删的歌时看到的队列。
struct Sight<'a, A> {
    current: Option<&'a Rc<Track<A>>>,
    live: &'a [Rc<Track<A>>],
    /// 这一轮见过、现在已经不在的。
    ghosts: Songs<A>,
    round: Option<&'a Round<A>>,
    user: u64,
}

impl<'a, A> Sight<'a, A> {
    fn new(
        current: Option<&'a Rc<Track<A>>>,
        live: &'a [Rc<Track<A>>],
        round: Option<&'a Round<A>>,
        user: u64,
    ) -> Self {
        let mut sight = Self {
            current,
            live,
            ghosts: Vec::new(),
            round,
            user,
        };
        if let Some(r) = round {
            let seen = r
                .current
                .iter()
                .chain(&r.queue)
                .chain(&r.added)
                .chain(&r.gone);
            for track in seen {
                if !sight.has(track) && !among(track, &sight.ghosts) {
                    sight.ghosts.push(track.clone());
                }
            }
        }
        sight
    }
    fn has(&self, track: &Rc<Track<A>>) -> bool {
        self.current.is_some_and(|t| same(t, track)) || among(track, self.live)
    }
    fn one(&self, track: &Rc<Track<A>>) -> Found<A> {
        if self.has(track) {
            (vec![track.clone()], None)
        } else {
            (Vec::new(), Some(NOT_QUEUED.into()))
        }
    }

    /// 要删的是哪几首。编号按这一轮开始时的队列数，不是模型叫的就按现在的。
    fn pick(&self, target: &str) -> Found<A> {
        if target.is_empty() {
            return self.latest();
        }
        if let Some(serial) = picked(target) {
            let mut alive = self.current.into_iter().chain(self.live);
            return match alive.find(|t| t.serial == serial) {
                Some(track) => self.one(track),
                None => (Vec::new(), Some(NOT_QUEUED.into())),
            };
        }
        match positions(target) {
            Some(numbers) => self.numbered(target, numbers),
            None => self.titled(target, true),
        }
    }

    /// 这个人自己最近点的那首。
    fn latest(&self) -> Found<A> {
        let tried = self.round.map_or(&[][..], |r| &r.tried);
        let last = tried.iter().rev().find(|(user, _)| *user == self.user);
        let track = match last {
            // “放 X，然后删掉”删的是这一轮刚点的 X
            Some((_, Some(track))) => Some(track),
            Some((_, None)) => {
                return (Vec::new(), Some("这次点的歌没点上，没有要删的".into()));
            }
            None => {
                let known = self
                    .current
                    .into_iter()
                    .chain(self.live)
                    .chain(&self.ghosts);
                known
                    .filter(|t| t.user == self.user)
                    .max_by_key(|t| t.serial)
            }
        };
        match track {
            Some(track) => self.one(track),
            None => {
                let why = "队列里没有你点的歌；要删别人点的，说是第几首或者歌名";
                (Vec::new(), Some(why.into()))
            }
        }
    }

    fn numbered(&self, target: &str, numbers: Vec<i64>) -> Found<A> {
        let counted = self.round.map_or(self.live, |r| &r.queue);
        let len = counted.len() as i64;
        // 倒着数的，-1 是最后一首
        let numbers: Vec<_> = numbers
            .iter()
            .map(|n| if *n < 0 { len + n + 1 } else { *n })
            .collect();
        let (mut found, mut problems, mut bad) = (Vec::new(), Vec::new(), Vec::new());
        for n in numbers {
            if !(1..=len).contains(&n) {
                bad.push(n);
                continue;
            }
            let track = &counted[n as usize - 1];
            if self.has(track) {
                found.push(track.clone());
                continue;
            }
            // 这一轮前面已经删掉、切掉了
            let why = format!("第 {n} 首{}已经不在队列里了", track.label());
            if !problems.contains(&why) {
                problems.push(why);
            }
        }
        if !bad.is_empty() {
            let digits = target.chars().count() >= 3 && target.chars().all(char::is_numeric);
            if found.is_empty() && problems.is_empty() && digits {
                // 歌名就是数字，比如《1874》，队列又没那么长。照按歌名找的规矩，
                // 但不算正在放的那首，说的是编号，别切歌
                let mut others = self.live.iter().chain(&self.ghosts);
                if others.any(|t| t.matches(target)) {
                    return self.titled(target, false);
                }
            }
            // 这一轮里队列变过
            let moved = self.round.is_some() && self.live.len() != counted.len();
            let then = if moved { "说的时候" } else { "" };
            problems.push(if counted.is_empty() {
                let tail = if moved {
                    ""
                } else {
                    "了（正在放的这首要用切歌）"
                };
                format!("{then}后面没有排着的歌{tail}")
            } else if bad.iter().any(|n| *n <= 0) {
                "编号从 1 开始（1 是下一首；正在放的这首要用切歌）".into()
            } else {
                let listed: Vec<_> = bad.iter().take(5).map(i64::to_string).collect();
                let more = if bad.len() > 5 { "…" } else { "" };
                let listed = listed.join("、");
                format!("{then}队列里只有 {len} 首，没有第 {listed}{more} 首")
            });
        }
        (found, (!problems.is_empty()).then(|| problems.join("；")))
    }

    /// 按歌名找。已经不在的也算进来，对上的是它就说已经不在了，不改删另一首同名的。
    fn titled(&self, target: &str, playing: bool) -> Found<A> {
        let current = self.current.filter(|_| playing);
        let known = current.into_iter().chain(self.live).chain(&self.ghosts);
        let found: Vec<_> = known.filter(|t| t.matches(target)).collect();
        let quoted = one_line(target, 30);
        let Some(first) = found.first() else {
            return (
                Vec::new(),
                Some(format!("队列里没有对得上「{quoted}」的歌")),
            );
        };
        if found.len() == 1 {
            return self.one(first);
        }
        if found.iter().all(|t| t.song.url == first.song.url) {
            // 同一首点了好几次：删后点的那次，正在放的接着放
            let last = found.iter().max_by_key(|t| t.serial).unwrap_or(first);
            return self.one(last);
        }
        let mut mine = found.iter().filter(|t| t.user == self.user);
        if let (Some(track), None) = (mine.next(), mine.next()) {
            return self.one(track); // 好几首对得上，其中只有一首是他点的
        }
        let place = |track: &&Rc<Track<A>>| {
            let label = track.label();
            if current.is_some_and(|t| same(t, track)) {
                return format!("正在放的{label}");
            }
            match self.live.iter().position(|t| same(t, track)) {
                Some(i) => format!("第 {} 首{label}", i + 1),
                None => format!("已经不在队列里的{label}"),
            }
        };
        let listed: Vec<_> = found.iter().take(5).map(place).collect();
        let listed = listed.join("、");
        let why = format!("有好几首对得上「{quoted}」：{listed}，说一下是第几首");
        (Vec::new(), Some(why))
    }
}

/// /ds-music 删除 输入时选的那一首。
fn picked(target: &str) -> Option<u64> {
    let digits = target.strip_prefix("id:")?;
    let plain = (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    digits.parse().ok().filter(|_| plain)
}

impl<S: Source + 'static, V: Voice + 'static> Player<S, V> {
    /// 一轮点歌动作开始之前，记下现在的队列。
    pub fn round(&self, id: u64) -> Round<S::Audio> {
        let now = self.with(id, |g| {
            (g.current.clone(), g.queue.clone().into(), g.playing())
        });
        let (current, queue, playing) = now.unwrap_or_default();
        Round {
            current,
            queue,
            playing,
            gone: Vec::new(),
            added: Vec::new(),
            tried: Vec::new(),
        }
    }

    /// 没在放歌，或者这个人不在它放歌的语音频道里。
    fn refused(&self, id: u64, user: u64) -> Option<String> {
        if self.with(id, |g| g.playing()).flatten().is_none() {
            return Some(NOT_PLAYING.into());
        }
        self.outsider(id, user)
    }

    /// 切歌。模型叫的只切这一轮开始时正在放的那首：它已经不在放了，就别再把下一首也切掉。
    /// 那时根本没在放，就别把这一轮刚点的切掉。
    pub fn skip(&self, id: u64, user: u64, round: Option<&mut Round<S::Audio>>) -> String {
        if let Some(problem) = self.refused(id, user) {
            return problem;
        }
        if let Some(round) = &round
            && self.with(id, |g| g.playing()).flatten() != round.playing
        {
            return match round.playing {
                None => "叫我切歌的时候还没在放歌，刚点的这首照放".into(),
                Some(_) => "要切的那首已经不在放了".into(),
            };
        }
        let Some(gone) = self.cut(id) else {
            return NOT_PLAYING.into();
        };
        let text = format!("跳过了{}{}", gone.label(), self.after_cut(id));
        if let Some(round) = round {
            round.gone.push(gone);
        }
        text
    }

    /// 切掉正在放的那首，还没开始放的话就是队列里的第一首，接着放下一首。
    fn cut(&self, id: u64) -> Option<Rc<Track<S::Audio>>> {
        let gone = match self.with(id, |g| g.current.take())? {
            Some(track) => {
                self.0.voice.stop(id);
                self.discard(&track);
                track
            }
            None => {
                let track = self.with(id, |g| g.queue.pop_front())??;
                self.give_up(&track);
                track
            }
        };
        self.after_removal(id);
        Some(gone)
    }
    /// 接着放下一首。回复里会说接下来放什么，频道里不用再说“现在放”。
    fn after_removal(&self, id: u64) {
        self.with(id, |g| g.skipped = true);
        self.start_next(id);
    }

    /// 切歌之后接着放什么，接在回复后面。
    fn after_cut(&self, id: u64) -> String {
        let next = self.with(id, |g| (g.current.clone(), g.queue.front().cloned()));
        match next {
            Some((Some(current), _)) => format!("，接下来放{}", current.label()),
            Some((None, Some(next))) => {
                let label = next.label();
                if next.stage.get() == Stage::Ready {
                    return format!("，下一首{label}等一下就放");
                }
                match self.held_back(id, &next) {
                    Some(why) => format!("，{why}，下一首{label}过几分钟再开始下载"),
                    None => format!("，下一首{label}还在下载，下好了就放"),
                }
            }
            _ => "，后面没有歌了".into(),
        }
    }

    /// 从队列里拿掉的一首：不用再下载了，下好的删掉。
    fn give_up(&self, track: &Track<S::Audio>) {
        track.cancelled.set(); // 还在下载的停下来，由 fetch 收尾
        self.discard(track);
        if !track.fetching.get() && track.stage.get() == Stage::Waiting {
            track.stage.set(Stage::Cancelled);
            track.finished.set();
        }
    }
    fn take_out(&self, id: u64, tracks: &[Rc<Track<S::Audio>>]) {
        self.with(id, |g| g.queue.retain(|t| !among(t, tracks)));
        for track in tracks {
            self.give_up(track);
        }
    }

    /// 从队列里删歌。targets 每一项是队列里的编号（"2"、"第2首"、"2 3"、"2-4"）、歌名，或者 /ds-music 删除
    /// 输入时选的那一首（"id:17"）。都没写就是这个人自己最近点的那首。删到正在放的那首就是切歌。
    /// 一次删好几首时，编号都按删之前的队列算。
    pub fn remove(
        &self,
        id: u64,
        user: u64,
        targets: &[String],
        round: Option<&mut Round<S::Audio>>,
    ) -> String {
        if let Some(problem) = self.refused(id, user) {
            return problem;
        }
        let now = self.with(id, |g| (g.current.clone(), Songs::from(g.queue.clone())));
        let (current, live) = now.unwrap_or_default();
        let mut wanted: Vec<String> = Vec::new();
        for target in targets {
            let target = target.split_whitespace().collect::<Vec<_>>().join(" ");
            if !wanted.contains(&target) {
                wanted.push(target);
            }
        }
        if wanted.is_empty() {
            wanted.push(String::new());
        }
        let (mut found, mut reasons): (Songs<_>, Vec<String>) = Default::default();
        let sight = Sight::new(current.as_ref(), &live, round.as_deref(), user);
        for target in &wanted {
            let (tracks, problem) = sight.pick(target);
            reasons.extend(problem.filter(|why| !reasons.contains(why)));
            for track in tracks {
                // “2 2”“3 最后一首”：同一首只删一次
                if !among(&track, &found) {
                    found.push(track);
                }
            }
        }
        if found.is_empty() {
            return if reasons.is_empty() {
                "没找到要删的歌".into()
            } else {
                reasons.join("；")
            };
        }
        let playing = current.filter(|t| among(t, &found));
        let mut dropped = found;
        dropped.retain(|t| playing.as_ref().is_none_or(|p| !same(p, t)));
        self.take_out(id, &dropped);
        let mut parts = Vec::new();
        if !dropped.is_empty() {
            let names = dropped
                .iter()
                .map(|t| format!("{}（{} 点的）", t.label(), t.name));
            let names = names.collect::<Vec<_>>().join("、");
            parts.push(match dropped.len() {
                1 => format!("从队列里删掉了{names}"),
                n => format!("从队列里删掉了 {n} 首：{names}"),
            });
        }
        let idle = self.with(id, |g| g.current.is_none()) == Some(true);
        let tail = if let Some(track) = &playing {
            self.cut(id);
            parts.push(format!("跳过了正在放的{}", track.label()));
            self.after_cut(id)
        } else if idle && live.first().is_some_and(|head| among(head, &dropped)) {
            // 删掉的是马上就要放的那首，还在下载：接着放下一首
            self.after_removal(id);
            self.after_cut(id)
        } else {
            self.pump(id); // 后面的往前挪了：该下载的接着下载
            match self.queued(id) {
                0 => "，后面没有排着的歌了".into(),
                n => format!("，后面还有 {n} 首"),
            }
        };
        if let Some(last) = parts.last_mut() {
            *last += &tail;
        }
        if let Some(round) = round {
            round.gone.extend(dropped);
            round.gone.extend(playing);
        }
        parts.append(&mut reasons);
        parts.join("；")
    }

    /// 清掉排着的歌，正在放的这首接着放完。模型叫的只清这一轮开始时排着的，这一轮里新点的留着。
    /// 那时排着的、这会儿已经开始放了（前面先切了歌）的也一起切掉。
    pub fn clear(&self, id: u64, user: u64, round: Option<&mut Round<S::Audio>>) -> String {
        if let Some(problem) = self.refused(id, user) {
            return problem;
        }
        let now = self.with(id, |g| (g.current.clone(), Songs::from(g.queue.clone())));
        let (current, live) = now.unwrap_or_default();
        let sight = Sight::new(current.as_ref(), &live, None, user);
        let gone: Songs<_> = match &round {
            Some(round) => round
                .queue
                .iter()
                .filter(|t| sight.has(t))
                .cloned()
                .collect(),
            None => live.clone(),
        };
        if gone.is_empty() {
            return "后面没有排着的歌".into();
        }
        let playing = current.as_ref().is_some_and(|t| among(t, &gone));
        let waiting: Songs<_> = gone.iter().filter(|t| among(t, &live)).cloned().collect();
        self.take_out(id, &waiting);
        if playing {
            self.cut(id);
        } else if current.is_none() {
            // 第一首还在下载就清掉了：放这一轮新点的，或者开始算闲置
            self.start_next(id);
        } else {
            self.pump(id);
        }
        let now = self.with(id, |g| (g.current.clone(), Songs::from(g.queue.clone())));
        let (current, left) = now.unwrap_or_default();
        let count = gone.len();
        let text = if !left.is_empty() {
            let added = round.as_ref().map_or(&[][..], |r| &r.added);
            let ours: Vec<_> = left.iter().filter(|t| among(t, added)).collect();
            let mut text = format!("清掉了之前排着的 {count} 首");
            if !ours.is_empty() {
                let names: Vec<_> = ours.iter().take(3).map(|t| t.label()).collect();
                let more = if ours.len() > 3 { "等" } else { "" };
                text += &format!("，这次点的{}{more}留着", names.join("、"));
            }
            if ours.len() < left.len() {
                let others = left.len() - ours.len();
                text += &format!("，后面还有别人刚点的 {others} 首");
            }
            text
        } else if let Some(track) = current {
            let label = track.label();
            format!("清掉了后面排着的 {count} 首，正在放的{label}放完就没了")
        } else {
            format!("清掉了队列里的 {count} 首，现在没有歌了")
        };
        if let Some(round) = round {
            round.gone.extend(gone);
        }
        text
    }

    /// 能暂停、继续的那首，和现在是不是暂停着。第一首还没开始放时说 early。
    fn at_hand(&self, id: u64, user: u64, early: &str) -> Result<(String, bool), String> {
        let now = self.with(id, |g| match &g.current {
            Some(track) => Ok((track.label(), g.paused)),
            None if g.queue.is_empty() => Err(NOT_PLAYING),
            None => Err(early),
        });
        let now = now.unwrap_or(Err(NOT_PLAYING))?;
        self.outsider(id, user).map_or(Ok(now), Err)
    }
    pub fn pause(&self, id: u64, user: u64) -> String {
        match self.at_hand(id, user, "第一首还没开始放（还在下载）") {
            Err(why) => why,
            Ok((_, true)) => "已经暂停了".into(),
            Ok((label, false)) => {
                self.0.voice.pause(id);
                self.with(id, |g| g.paused = true);
                format!("暂停了{label}")
            }
        }
    }
    pub fn resume(&self, id: u64, user: u64) -> String {
        match self.at_hand(id, user, "第一首还没开始放（还在下载），下好了就放")
        {
            Err(why) => why,
            Ok((_, false)) => "没有暂停，正在放".into(),
            Ok((label, true)) => {
                self.0.voice.resume(id);
                self.with(id, |g| g.paused = false);
                format!("继续放{label}")
            }
        }
    }

    pub async fn stop(&self, id: u64, user: u64) -> String {
        const OUT: &str = "我没在语音频道里";
        let queued = self.with(id, |g| (g.queue.len(), g.playing().is_some()));
        if self.0.voice.bot_channel(id).is_none() {
            let Some((_, anything)) = queued else {
                return OUT.into();
            };
            self.leave(id).await; // 语音已经断了：把剩下的队列清掉
            return format!(
                "{OUT}{}",
                if anything {
                    "，队列也清掉了"
                } else {
                    ""
                }
            );
        }
        if let Some(problem) = self.outsider(id, user) {
            return problem;
        }
        self.leave(id).await;
        let tail = match queued.map_or(0, |(count, _)| count) {
            0 => String::new(),
            count => format!("（后面排着的 {count} 首也清掉了）"),
        };
        format!("停了，我先离开语音频道{tail}")
    }

    pub fn queue_text(&self, id: u64, separator: &str) -> String {
        let lines = self.with(id, |g| {
            let mut lines = Vec::new();
            if let Some(track) = &g.current {
                let state = if g.paused { "暂停中" } else { "正在放" };
                lines.push(format!("{state}：{}（{} 点的）", track.label(), track.name));
            }
            for (i, track) in g.queue.iter().take(SHOWN).enumerate() {
                let loading = track.fetching.get() && track.stage.get() == Stage::Waiting;
                let state = if loading { "（下载中）" } else { "" };
                let (label, name) = (track.label(), &track.name);
                lines.push(format!("{}. {label}{state}（{name} 点的）", i + 1));
            }
            if g.queue.len() > SHOWN {
                lines.push(format!("……后面还有 {} 首", g.queue.len() - SHOWN));
            }
            lines.join(separator)
        });
        lines
            .filter(|text| !text.is_empty())
            .unwrap_or(NOT_PLAYING.into())
    }

    /// 一句话：这个服务器现在在放什么。没在放就是 None。
    pub fn status(&self, id: u64) -> Option<String> {
        let place = match self.0.voice.bot_channel(id) {
            Some(here) => format!("语音频道「{}」", self.0.voice.channel_name(here)),
            None => "语音频道".into(),
        };
        self.with(id, |g| {
            let track = g.current.as_ref()?;
            let state = if g.paused { "暂停在" } else { "正在放" };
            let tail = match g.queue.len() {
                0 => String::new(),
                count => format!("，后面还有 {count} 首"),
            };
            let (label, name) = (track.label(), &track.name);
            Some(format!("{place}{state}：{label}，{name} 点的{tail}"))
        })?
    }

    /// 后面排着几首。
    pub fn queued(&self, id: u64) -> usize {
        self.with(id, |g| g.queue.len()).unwrap_or(0)
    }

    /// /ds-music 删除 输入时列出来的歌：显示的字和值。值是 "id:编号"，选好之后队列往前走了也不会删错。
    /// typed 是已经输入的字：编号的开头，或者歌名、点歌的人的一部分。
    pub fn choices(&self, id: u64, typed: &str) -> Vec<(String, String)> {
        let typed = typed.split_whitespace().collect::<Vec<_>>().join(" ");
        let numbers = positions(&typed);
        if numbers.as_ref().is_some_and(|numbers| numbers.len() != 1) {
            return Vec::new(); // 一次写了好几个编号：不列出来，照写的删
        }
        let listed = self.with(id, |g| {
            let prefix = numbers.map(|numbers| match numbers[0] {
                _ if typed.bytes().all(|b| b.is_ascii_digit()) => typed.clone(),
                n if n < 0 => (g.queue.len() as i64 + n + 1).to_string(),
                n => n.to_string(),
            });
            let fits = |place: &str, track: &Track<S::Audio>| {
                if let Some(prefix) = &prefix {
                    return place.starts_with(prefix.as_str());
                }
                let wanted = squash(&typed);
                let words = [&track.song.title, &track.song.uploader, &track.name];
                wanted.is_empty()
                    || words.iter().any(|text| squash(text).contains(&wanted))
                    || title_matches(&typed, &track.song.title, &track.song.uploader)
            };
            let current = g.current.iter().map(|track| (String::new(), track));
            let queue = g.queue.iter().enumerate();
            let rows = current.chain(queue.map(|(i, track)| ((i + 1).to_string(), track)));
            let rows = rows
                .filter(|(place, track)| fits(place, track))
                .take(CHOICES);
            rows.map(|(place, track)| {
                let head = if place.is_empty() {
                    "正在放：".into()
                } else {
                    format!("{place}. ")
                };
                let title = one_line(&track.song.title, 70);
                let title = if title.is_empty() {
                    "没有标题"
                } else {
                    &title
                };
                let name = format!("{head}{title}（{} 点的）", one_line(&track.name, 20));
                (
                    name.chars().take(100).collect(),
                    format!("id:{}", track.serial),
                )
            })
            .collect()
        });
        listed.unwrap_or_default()
    }
}
