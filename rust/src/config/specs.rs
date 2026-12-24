//! 运行时参数的名称、权限、默认值和约束。按照命令菜单的顺序排列。

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Admin,
    Owner,
}

/// 数字参数依次存放默认值、最小值、最大值。空的选项列表表示自由文本。
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Bool(bool),
    Int(i64, i64, i64),
    Float(f64, f64, f64),
    Text(&'static str, &'static [&'static str]),
}

#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub key: &'static str,
    pub label: &'static str,
    pub level: Level,
    pub kind: Kind,
    pub help: &'static str,
}

macro_rules! spec {
    ($key:literal, $label:literal, $level:ident, $kind:ident($($args:expr),*), $help:literal) => {
        Spec { key:$key, label:$label, level:Level::$level, kind:Kind::$kind($($args),*), help:$help }
    };
}

#[rustfmt::skip]
pub const SPECS: &[Spec] = &[
    spec!("enabled", "允许回应", Admin, Bool(true),
        "关掉后这里的消息它完全不看：不回 @、不主动说话，也不会发给 DeepSeek"),
    spec!("proactive", "主动发言", Admin, Bool(false),
        "没被点名时，是否自己判断要不要说话"),
    spec!("check_minutes", "几分钟看一眼", Admin, Int(5, 1, 720),
        "开了主动发言时，平时隔多久看一眼这个频道有没有新的聊天（填 5 就是每 5～8 分钟，随机）"),
    spec!("follow", "聊起来就跟着", Admin, Bool(true),
        "它开口了、或者有人叫了它之后，接着留意这里的聊天，有人说话就看要不要接；5 分钟没人说话、或者连着几次都没话说就回到平时"),
    spec!("bubble", "冒泡", Admin, Text("off", &["off", "low", "mid", "high"]),
        "这个频道安静久了，它自己冒个泡：说说大家感兴趣的新鲜事（多半是 X 上的）、打个招呼、提起以前聊过的事，也可能不说。关 / 低（安静 8～12 小时，一天最多 1 次）/ 中（4～6 小时，3 次）/ 高（2～3 小时，5 次）。只对本频道生效（见 /dsadmin 兴趣）"),
    spec!("quiet_seconds", "冷场秒数", Admin, Int(30, 5, 3600),
        "平时看一眼时，等多久没人说话、也没人在打字才判断（别人正说着不插话）"),
    spec!("max_wait_seconds", "最长等待秒", Admin, Int(180, 30, 86400),
        "平时看一眼时一直有人在说话：最多等多久也判断一次"),
    spec!("mention_rate_limit", "每人每分钟点名", Admin, Int(3, 1, 60),
        "每个人每分钟最多能叫它几次"),
    spec!("aliases", "别名", Admin, Text("", &[]),
        "消息里出现这些名字也算叫它，用逗号分隔，例如：DS,小D"),
    spec!("persona", "人设", Admin, Text("", &[]),
        "人设描述，留空用默认人设"),
    spec!("share_memory", "记忆共享", Admin, Bool(false),
        "和别的也开了共享的频道互通记忆（私密频道要单独开才会分享出去）"),
    spec!("images", "发图", Admin, Bool(true),
        "让它自己发表情包库里的图，或者上网找图（找到的图它会先看一遍再决定发不发）"),
    spec!("cards", "人设卡", Admin, Bool(true),
        "记住群友自己说的称呼、设定、喜好，聊天时用上（群友用 /ds-rp 管自己的卡，管理员看不到）"),
    spec!("long_memory", "长期记忆", Admin, Bool(true),
        "记住这个服务器的约定、大事、长期的梗和剧情（用 /dsadmin 长期记忆 管理）"),
    spec!("dm", "私信", Admin, Bool(true),
        "让服务器成员私信它：私信里用这个服务器的人设、长期记忆和他的人设卡；私信里聊的可能记进来，也可能在他叫它的频道里被提起（只看全服务器这一级）"),
    spec!("dm_memory", "私信记忆", Admin, Bool(true),
        "私信挂在这个服务器的人：私信里聊的、他和它之间的事记进他自己的私信记忆；他在这里叫它时，带上不敏感的那些（只看全服务器这一级）"),
    spec!("cross_server", "跨服务器", Admin, Bool(false),
        "和别的也开了这项的服务器之间，同一个人跟它聊过的会跟着他走：他最近几小时在那边跟它的对话、私信记忆里不敏感的那些（只看全服务器这一级）"),
    spec!("reminders", "提醒", Admin, Bool(true),
        "被叫到时可以让它到点提醒：本人点了确认才设上，到点在说的那个频道里 @ 他（或者发私信）。关掉以后已经设好的照样会提醒（用 /dsadmin 提醒 取消）"),
    spec!("proactive_thinking", "主动判断思考", Owner, Text("low", &["off", "low", "high"]),
        "主动判断时的思考强度"),
    spec!("mention_thinking", "点名回复思考", Owner, Text("off", &["off", "low", "high"]),
        "被叫到时的思考强度"),
    spec!("daily_budget_usd", "每日预算美元", Owner, Float(1.0, 0.0, 1000.0),
        "单个服务器每天最多花多少美元，超了只回点名"),
    spec!("global_daily_budget_usd", "全局每日预算美元", Owner, Float(3.0, 0.0, 10000.0),
        "所有服务器加起来每天最多花多少美元"),
    spec!("context_budget_tokens", "上下文预算", Owner, Int(30000, 8000, 200000),
        "上下文超过这么多 token 就把旧记录压成摘要"),
    spec!("vision", "看图", Owner, Bool(true),
        "是否把群里的图片发给模型"),
    spec!("files", "读文件", Owner, Bool(true),
        "是否读取群友上传的文件（文本、代码、PDF、Word、Excel、PPT）"),
    spec!("web_search", "联网搜索", Owner, Bool(true),
        "被叫到时，需要最新信息就上网搜（用 DeepSeek 的搜索，Tavily 备用）"),
    spec!("daily_search_limit", "每日搜索上限", Owner, Int(30, 0, 1000),
        "每个服务器每天最多搜几次（0 = 不搜）"),
    spec!("proactive_search", "主动搜索", Owner, Bool(true),
        "没人叫它、它自己想接话时，碰到不懂的可以先上网搜一下再说（要开着联网搜索）"),
    spec!("daily_proactive_search_limit", "每日主动搜索上限", Owner, Int(0, 0, 1000),
        "每个服务器每天最多主动搜几次（0 = 不限）。不占被叫到时的每日搜索上限，花费照样算进预算"),
    spec!("links", "读链接", Owner, Bool(true),
        "被叫到时打开消息里的链接（推文走 FxTwitter，别的网页由 DeepSeek 读，Tavily 备用）"),
    spec!("proactive_links", "主动读链接", Owner, Bool(true),
        "没人叫它、它自己想接话时，大家聊的是某个链接里的内容，可以先打开那一个链接再说（要开着读链接；和被叫到时共用每天打开链接的次数）"),
    spec!("daily_image_limit", "每日找图上限", Owner, Int(10, 0, 1000),
        "每个服务器每天最多上网找几次图（0 = 不找，表情包库照常能用）"),
    spec!("desktop", "桌面操作", Owner, Bool(true),
        "替你开关电脑上登记过的程序、打开网址（只认你本人；要在电脑上运行桌面小程序）"),
    spec!("dm_daily_budget_usd", "每人每日私信预算美元", Owner, Float(0.2, 0.0, 100.0),
        "每个人每天私信它最多花多少美元（也算进那个服务器的预算；你自己不受限）"),
];

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

pub fn keys(level: Level) -> impl Iterator<Item = &'static str> {
    SPECS
        .iter()
        .filter(move |s| s.level == level)
        .map(|s| s.key)
}

pub fn builtin_defaults() -> Map<String, Value> {
    SPECS
        .iter()
        .map(|s| {
            let value = match s.kind {
                Kind::Bool(v) => json!(v),
                Kind::Int(v, ..) => json!(v),
                Kind::Float(v, ..) => json!(v),
                Kind::Text(v, _) => json!(v),
            };
            (s.key.to_owned(), value)
        })
        .collect()
}
