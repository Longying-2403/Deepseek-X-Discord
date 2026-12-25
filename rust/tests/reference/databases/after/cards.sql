BEGIN TRANSACTION;
CREATE TABLE card_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL           -- shared：1 = 所有服务器共用一张（卡都记在 0 下面），0 或者没有 = 每个服务器一张
);
INSERT INTO "card_meta" VALUES('shared','1');
CREATE TABLE card_seen (
    guild_id INTEGER NOT NULL,    -- 服务器组（组的 ID）：只有连成一组时才记；所有服务器共用一张卡时是 0
    user_id INTEGER NOT NULL,
    seen_in INTEGER NOT NULL,     -- 这个人的卡在组里哪个服务器用过、写过（退出组时只带走在那里出现过的人的卡）
    name TEXT NOT NULL,           -- 他在那个服务器的名字（各服务器的昵称可能不一样：@ 人、按名字查卡时用）
    PRIMARY KEY (guild_id, user_id, seen_in)
);
INSERT INTO "card_seen" VALUES(0,11,2,'甲');
INSERT INTO "card_seen" VALUES(0,12,1,'乙');
CREATE TABLE card_tombstones (
    guild_id INTEGER NOT NULL,    -- 0 = 所有服务器（bot 主人删的）
    user_id INTEGER NOT NULL,
    deleted_at REAL NOT NULL,     -- 整理记忆时，这之前的聊天不再拿来写这个人的卡（免得删掉的又被“想起来”）
    PRIMARY KEY (guild_id, user_id)
);
CREATE TABLE card_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    guild_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    text TEXT NOT NULL,           -- 被换掉的旧版本
    replaced_at REAL NOT NULL,
    merged INTEGER NOT NULL DEFAULT 0  -- 1 = 从别的服务器并进来的（连成一组、改成所有服务器共用一张时；不是这张卡以前的样子）：改回它时现在这张存成旧版本
);
INSERT INTO "card_versions" VALUES(5,0,12,'初版',2.0,0);
INSERT INTO "card_versions" VALUES(6,0,12,'新版',32.0,0);
CREATE TABLE cards (
    guild_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    name TEXT NOT NULL,           -- 最近一次看到的名字（按名字查人设卡时用）
    text TEXT NOT NULL,
    updated_at REAL NOT NULL,
    via TEXT NOT NULL,            -- chat（聊天里让它记）/ review（整理记忆）/ command（/ds-rp）/ restore（改回上一版）
    PRIMARY KEY (guild_id, user_id)
);
INSERT INTO "cards" VALUES(0,11,'甲','只属于乙服',3.0,'chat');
INSERT INTO "cards" VALUES(0,12,'乙','第三版',32.0,'command');
CREATE INDEX idx_card_versions ON card_versions (guild_id, user_id, id);
CREATE INDEX idx_card_seen_server ON card_seen (guild_id, seen_in, user_id);
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('card_versions',6);
COMMIT;
