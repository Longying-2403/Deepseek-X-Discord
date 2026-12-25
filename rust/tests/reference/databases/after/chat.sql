BEGIN TRANSACTION;
CREATE TABLE announce_channels (
    guild_id INTEGER PRIMARY KEY, -- 这个服务器的公告频道（管理员用 /dsadmin 公告频道 设的；没有这一行 = 不收更新公告）
    channel_id INTEGER NOT NULL,
    updated_at REAL NOT NULL
);
CREATE TABLE announce_off (
    user_id INTEGER PRIMARY KEY,  -- 不要私信收更新公告的人（/ds-dm 更新公告 值:关）
    at REAL NOT NULL
);
CREATE TABLE announcements (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    scope TEXT NOT NULL,          -- server / dm / all
    title TEXT NOT NULL,
    text TEXT NOT NULL,
    channels INTEGER NOT NULL,    -- 发到了几个服务器的公告频道
    dms INTEGER NOT NULL,         -- 私信发出去几个人（只记数，不记是谁）
    failed INTEGER NOT NULL       -- 没发出去的（频道 + 私信）
);
CREATE TABLE bubble_links (
    channel_id INTEGER NOT NULL,   -- 冒泡时分享过的链接：不重复发
    url TEXT NOT NULL,
    at REAL NOT NULL,
    PRIMARY KEY (channel_id, url)
);
CREATE TABLE bubble_state (
    channel_id INTEGER PRIMARY KEY,  -- 开了冒泡的频道：重启以后也记得今天冒过几次、上次有没有人理
    last_at REAL NOT NULL DEFAULT 0,
    waiting INTEGER NOT NULL DEFAULT 0,  -- 连着冒了几次泡都没人说话（频道：1 次就等有人说话；主动私信：3 次）
    day TEXT NOT NULL DEFAULT '',
    count INTEGER NOT NULL DEFAULT 0     -- day 那天冒了几次
);
CREATE TABLE channel_notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id INTEGER NOT NULL,  -- 程序在这个频道（私信）里替它发过的话：下一轮告诉它一声（重启了也还在）
    note TEXT NOT NULL,
    at REAL NOT NULL
);
CREATE TABLE chat_sync_kept (
    sync_id INTEGER NOT NULL,       -- 断开时没能拿回自己那部分的频道（它自己那份记录在连通期间被旧版本写过）：
    channel_id INTEGER NOT NULL,    -- 那部分留在组里，照样在组里整理记忆
    from_turn INTEGER NOT NULL,     -- 那次连进来时最新的那条记录（这之后的是那次连通期间说的）
    PRIMARY KEY (sync_id, channel_id)
);
CREATE TABLE chat_sync_scrub (
    sync_id INTEGER PRIMARY KEY,        -- 服务器退出服务器组时这个连通组正在跑一轮：那一轮写完以后要再查一遍（scrub_cross）
    lookups INTEGER NOT NULL DEFAULT 0, -- 那一轮按原来的组要翻记录、查人设卡的动作也拿掉
    whole INTEGER NOT NULL DEFAULT 0    -- 整份记录都查（组里原来有的服务器退出了服务器组）
);
CREATE TABLE chat_sync_seq (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    next_no INTEGER NOT NULL        -- 下一个新组的编号（组的 ID 是它的负数；散掉的组的编号不再用）
);
INSERT INTO "chat_sync_seq" VALUES(1,2);
CREATE TABLE chat_sync_summary (
    sync_id INTEGER NOT NULL,       -- 连通组：它共用的记录压缩出的摘要里有这个频道的事
    channel_id INTEGER NOT NULL,    -- （这个频道断开以后清空记忆，原话都压掉了也知道要清掉那份摘要）
    PRIMARY KEY (sync_id, channel_id)
);
CREATE TABLE chat_syncs (
    channel_id INTEGER PRIMARY KEY, -- 连通的频道（bot 主人用 /dsowner chatsync 连的）
    sync_id INTEGER NOT NULL,       -- 哪一组：负数。这一组共用的聊天记录按它存（conversations、turns、msgmap 的 channel_id 填它）
    guild_id INTEGER NOT NULL,      -- 频道在哪个服务器
    name TEXT NOT NULL DEFAULT '',  -- 连的时候的频道名（频道删掉了、bot 被移出那个服务器了，列名单时照样认得出）
    joined_at REAL NOT NULL,
    joined_turn INTEGER NOT NULL DEFAULT 0,  -- 连进来时最新的一条记录：断开时只拿回这之后它的那些（之前那次连通拿回过的不再拿）
    joined_sid INTEGER NOT NULL DEFAULT 0,   -- 连进来时共用记录的下一个编号：它这次连通期间的消息编号都不小于它
    joined_next INTEGER NOT NULL DEFAULT 0   -- 连进来时它自己那份的下一个编号：断开时比这大，就是连通期间旧版本往里写过
);
INSERT INTO "chat_syncs" VALUES(201,-1,1,'一',7.0,4,1,1);
INSERT INTO "chat_syncs" VALUES(202,-1,2,'二',7.001,4,1,1);
CREATE TABLE chat_unvetted (
    channel_id INTEGER PRIMARY KEY,   -- 哪份记录（连通组共用的那份是负数，频道自己那份是频道 ID）
    turns TEXT NOT NULL DEFAULT '[]', -- 没问过模型就记进去的那几轮（turns 的 id）：带着它们的请求过了才划掉，被拒了换成一句
    edits TEXT NOT NULL DEFAULT '[]'  -- 连通组的记录里直接改成了新内容、还没问过模型的那几条消息（message id）
);
CREATE TABLE conversations (
    channel_id INTEGER PRIMARY KEY,
    guild_id INTEGER NOT NULL,
    summary TEXT,
    next_short_id INTEGER NOT NULL DEFAULT 1,
    updated_at REAL,
    reviewed_upto INTEGER NOT NULL DEFAULT 0  -- 整理记忆（人设卡、长期记忆）整理到哪条记录了
, took_back INTEGER NOT NULL DEFAULT 0);
INSERT INTO "conversations" VALUES(-1,0,NULL,2,8.0,0,0);
INSERT INTO "conversations" VALUES(100,1,NULL,4,32.0,0,0);
CREATE TABLE dm_homes (
    user_id INTEGER PRIMARY KEY,  -- 私信它的人
    guild_id INTEGER NOT NULL,    -- 这段私信挂在哪个服务器（用它的人设、记忆、人设卡、预算）
    channel_id INTEGER,           -- 和这个人的私信频道
    updated_at REAL NOT NULL
);
INSERT INTO "dm_homes" VALUES(11,2,999,10.0);
INSERT INTO "dm_homes" VALUES(12,1,NULL,10.0);
CREATE TABLE dm_memory_attached (
    turn_id INTEGER NOT NULL,     -- 频道里附上某人私信记忆的那条记录
    channel_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    name TEXT NOT NULL,           -- 附的时候写的名字（撤回时按它找到那一段）
    PRIMARY KEY (turn_id, user_id)
);
INSERT INTO "dm_memory_attached" VALUES(3,100,12,'乙');
CREATE TABLE dm_notices (
    user_id INTEGER NOT NULL,
    what TEXT NOT NULL,           -- 私信里说明过的事（比如 dm_memory：私信记忆）
    at REAL NOT NULL,
    PRIMARY KEY (user_id, what)
);
CREATE TABLE dm_prompts (
    user_id INTEGER NOT NULL,
    guild_id INTEGER NOT NULL,  -- 各服务器的人设不同，私信补充也分开存
    prompt TEXT NOT NULL,
    PRIMARY KEY (user_id, guild_id)
);
INSERT INTO "dm_prompts" VALUES(11,1,'修改 A');
INSERT INTO "dm_prompts" VALUES(11,2,'B 偏好');
CREATE TABLE dm_reach (
    user_id INTEGER PRIMARY KEY,  -- 让它主动私信自己的人（/ds-dm 主动；每个人只管自己的）
    level TEXT NOT NULL,          -- low / mid / high（关掉就删掉这一行）
    from_hour INTEGER,            -- 只在几点到几点之间发（都是 NULL = 全天）；可以跨夜（22 到 2）
    until_hour INTEGER,
    updated_at REAL NOT NULL
);
CREATE TABLE document_sources (
    turn_id INTEGER NOT NULL,
    short_id INTEGER NOT NULL,
    sources TEXT NOT NULL,        -- 同一条消息的文档按展示顺序记录来源指纹，不另存网址
    PRIMARY KEY (turn_id, short_id)
) WITHOUT ROWID;
CREATE TABLE interests (
    channel_id INTEGER NOT NULL,   -- 这个频道的人感兴趣的话题（冒泡时去搜新鲜事用，/dsadmin 兴趣 管）
    topic TEXT NOT NULL,
    kind TEXT NOT NULL,            -- auto（它从聊天里看出来、搜过的）/ manual（管理员加的）/ blocked（管理员删掉、不让搜的）
    added_at REAL NOT NULL,
    used_at REAL NOT NULL DEFAULT 0,  -- 上一次拿它去搜是什么时候
    uses INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, topic)
);
CREATE TABLE msgmap (
    channel_id INTEGER NOT NULL,
    short_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    author_id INTEGER,            -- 发这条消息的人（整理记忆时知道 #12 是谁说的）；bot 发的是 NULL
    author_name TEXT, origin INTEGER,
    PRIMARY KEY (channel_id, short_id)
);
INSERT INTO "msgmap" VALUES(100,1,1001,11,'甲',NULL);
INSERT INTO "msgmap" VALUES(100,2,1002,12,'乙',NULL);
INSERT INTO "msgmap" VALUES(-1,1,2001,11,'甲',202);
INSERT INTO "msgmap" VALUES(100,3,1003,11,'甲',NULL);
CREATE TABLE overrides (
    scope TEXT NOT NULL,          -- global / guild / channel
    scope_id INTEGER NOT NULL,    -- global 用 0
    key TEXT NOT NULL,
    value TEXT NOT NULL,          -- JSON
    PRIMARY KEY (scope, scope_id, key)
);
INSERT INTO "overrides" VALUES('guild',1,'persona','"新设定"');
CREATE TABLE persona_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    scope TEXT NOT NULL,          -- guild / category / channel
    scope_id INTEGER NOT NULL,
    old TEXT,                     -- 改之前这一级单独设置的人设；NULL = 没单独设置（沿用上一级）
    new TEXT,                     -- 改之后；NULL = 不再单独设置
    by_user INTEGER NOT NULL,     -- 谁改的（用户 ID）
    via TEXT NOT NULL,            -- chat（聊天里让它改）/ command（/dsadmin 人设）/ undo（撤销）
    request TEXT,                 -- 当时那条要求，方便以后查
    reverted INTEGER NOT NULL DEFAULT 0  -- 这次修改已经被撤销了
);
CREATE TABLE reminders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id INTEGER NOT NULL,    -- 谁让它提醒的（只有他能确认、取消）
    owner_name TEXT NOT NULL,
    guild_id INTEGER NOT NULL,    -- 在哪个服务器说的（私信里说的：私信挂在的那个服务器）
    channel_id INTEGER NOT NULL,  -- 在哪个频道说的；不是私信提醒的就发在这里
    dm INTEGER NOT NULL,          -- 1 = 到点了发私信
    private INTEGER NOT NULL,     -- 1 = 是在私信里说的
    targets TEXT NOT NULL,        -- 要提醒的人：[[ID, 名字], ...]
    text TEXT NOT NULL,
    say TEXT,                     -- 到点时说的那句话（设的时候就写好了）
    due_at REAL NOT NULL,
    created_at REAL NOT NULL,
    status TEXT NOT NULL          -- pending / set / sending / done / uncertain（投递待核对）/ missed / failed / cancelled
, uncertain_at REAL);
INSERT INTO "reminders" VALUES(1,11,'甲',1,100,0,0,'[[12, "乙"]]','提醒',NULL,15.0,5.0,'uncertain',30.0);
INSERT INTO "reminders" VALUES(2,11,'甲',1,100,0,0,'[[12, "乙"]]','提醒',NULL,15.0,5.0,'done',NULL);
INSERT INTO "reminders" VALUES(3,11,'甲',1,100,0,0,'[[12, "乙"]]','提醒',NULL,50.0,31.0,'set',NULL);
CREATE TABLE server_group_leaving (
    guild_id INTEGER PRIMARY KEY,  -- 正在退出组的服务器：已经不算组里的了，还没拿到组里那份的副本（中途断了，下次接着做完）
    group_id INTEGER NOT NULL,
    at REAL NOT NULL
);
CREATE TABLE server_group_seq (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    next_no INTEGER NOT NULL       -- 下一个新组的编号（组的 ID 是它的负数；散掉的组的编号不再用）
);
INSERT INTO "server_group_seq" VALUES(1,2);
CREATE TABLE server_groups (
    guild_id INTEGER PRIMARY KEY,  -- 连成一组的服务器（bot 主人用 /dsowner 服务器组 连的）
    group_id INTEGER NOT NULL,     -- 哪个组：负数，组里共用的人设卡、长期记忆按它存（和服务器 ID 撞不上）
    joined_at REAL NOT NULL
);
CREATE TABLE turn_sources (
    turn_id INTEGER NOT NULL,
    fragment BLOB NOT NULL,       -- 共享行或回复分段的指纹，不另存原文
    source_channel INTEGER NOT NULL,
    source_message INTEGER NOT NULL,
    PRIMARY KEY (turn_id, fragment, source_channel, source_message)
) WITHOUT ROWID;
CREATE TABLE turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,        -- JSON：字符串或内容块数组，原样回放保证缓存前缀一致
    created_at REAL NOT NULL
, origin INTEGER, reviewed INTEGER NOT NULL DEFAULT 0);
INSERT INTO "turns" VALUES(1,100,'user','[{"type":"text","text":"#1 甲：测试图片"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]',4.0,NULL,0);
INSERT INTO "turns" VALUES(2,100,'assistant','" { \"actions\": [{\"type\":\"reply\",\"messages\":[\"保留原文🐟\"]}] } \n"',4.0,NULL,0);
INSERT INTO "turns" VALUES(3,100,'user','"（乙 私信里跟你聊过、记在私信记忆里的：\n  仍可见）\n#2 乙：普通发言"',5.0,NULL,0);
INSERT INTO "turns" VALUES(4,100,'assistant','"{}"',5.0,NULL,0);
INSERT INTO "turns" VALUES(5,-1,'user','"#1 甲：跨服可见"',8.0,202,0);
INSERT INTO "turns" VALUES(6,-1,'assistant','"{\"actions\": []}"',8.0,202,0);
INSERT INTO "turns" VALUES(7,100,'user','"#3 甲：追加"',32.0,NULL,0);
INSERT INTO "turns" VALUES(8,100,'assistant','" { \"actions\": [{\"type\":\"reply\",\"messages\":[\"保留原文🐟\"]}] } \n"',32.0,NULL,0);
CREATE TABLE usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    day TEXT NOT NULL,            -- 按 bot.timezone 的日期
    guild_id INTEGER NOT NULL,
    channel_id INTEGER NOT NULL,
    kind TEXT NOT NULL,           -- mention / proactive / summary / search
    outcome TEXT NOT NULL,        -- reply / react / pass / error / summary（超时、断线的 error 行：用量和花费是估的）
    hit INTEGER NOT NULL DEFAULT 0,
    miss INTEGER NOT NULL DEFAULT 0,
    output INTEGER NOT NULL DEFAULT 0,
    reasoning INTEGER NOT NULL DEFAULT 0,
    cost REAL NOT NULL DEFAULT 0,
    estimated INTEGER NOT NULL DEFAULT 0  -- 用量含估算，和回复、失败等处理结果独立
);
INSERT INTO "usage" VALUES(1,8.0,'2025-01-03',1,100,'mention','error',88,11,10,4,0.125,0);
INSERT INTO "usage" VALUES(2,32.0,'2025-01-03',1,100,'mention','reply',12,4,8,2,0.25,0);
CREATE INDEX idx_turns_channel ON turns (channel_id, id);
CREATE INDEX idx_turn_sources_message ON turn_sources (source_channel, source_message);
CREATE TRIGGER drop_turn_sources AFTER DELETE ON turns BEGIN
    DELETE FROM turn_sources WHERE turn_id=OLD.id;
END;
CREATE TRIGGER drop_document_sources AFTER DELETE ON turns BEGIN
    DELETE FROM document_sources WHERE turn_id=OLD.id;
END;
CREATE INDEX idx_dm_memory_attached_user ON dm_memory_attached (user_id);
CREATE INDEX idx_msgmap_message ON msgmap (channel_id, message_id);
CREATE INDEX idx_usage_day ON usage (day, guild_id, channel_id);
CREATE INDEX idx_usage_day_channel ON usage (day, channel_id);
CREATE INDEX idx_dm_homes_channel ON dm_homes (channel_id);
CREATE INDEX idx_dm_homes_guild ON dm_homes (guild_id);
CREATE INDEX idx_reminders_due ON reminders (status, due_at);
CREATE INDEX idx_channel_notes ON channel_notes (channel_id, id);
CREATE INDEX idx_server_groups_group ON server_groups (group_id);
CREATE INDEX idx_msgmap_msgid ON msgmap (message_id);
CREATE INDEX idx_chat_sync_summary_channel ON chat_sync_summary (channel_id);
CREATE TRIGGER drop_turn_dm_memory AFTER DELETE ON turns BEGIN DELETE FROM dm_memory_attached WHERE turn_id = OLD.id; END;
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('turns',8);
INSERT INTO "sqlite_sequence" VALUES('usage',2);
INSERT INTO "sqlite_sequence" VALUES('reminders',3);
COMMIT;
