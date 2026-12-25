BEGIN TRANSACTION;
CREATE TABLE dm_memories (
    user_id INTEGER NOT NULL,
    no INTEGER NOT NULL,          -- 这个人的编号（删掉的不再用，免得改错）
    text TEXT NOT NULL,
    sensitive INTEGER NOT NULL,   -- 1 = 敏感：只在他自己的私信里用
    shared_as TEXT,               -- 不是 NULL = 可共享：他本人同意它在服务器里自己提起（存的是那时他的名字）
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    via TEXT NOT NULL,            -- chat / review / command
    PRIMARY KEY (user_id, no)
);
INSERT INTO "dm_memories" VALUES(11,1,'私密',1,NULL,4.0,4.0,'chat');
INSERT INTO "dm_memories" VALUES(11,2,'不敏感',0,NULL,5.0,5.0,'chat');
CREATE TABLE dm_memory_cleared (
    user_id INTEGER PRIMARY KEY,
    cleared_at REAL NOT NULL      -- 整理记忆时，这之前的聊天不再拿来写他的私信记忆（免得清掉的又被“想起来”）
);
CREATE TABLE dm_memory_seq (
    user_id INTEGER PRIMARY KEY,
    next_no INTEGER NOT NULL
);
INSERT INTO "dm_memory_seq" VALUES(11,3);
CREATE TABLE memories (
    guild_id INTEGER NOT NULL,
    no INTEGER NOT NULL,          -- 这个服务器里的编号（删掉的不再用，免得改错）
    text TEXT NOT NULL,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    via TEXT NOT NULL,            -- chat / review / command
    origin INTEGER,               -- 哪个服务器记的（连成一组时：整理记忆只动自己服务器记的）；NULL = 不知道（旧数据）
    PRIMARY KEY (guild_id, no)
);
INSERT INTO "memories" VALUES(2,1,'第一件事',2.0,2.0,'chat',1);
INSERT INTO "memories" VALUES(2,2,'第二件事',3.0,3.0,'chat',2);
INSERT INTO "memories" VALUES(1,1,'第一件事',2.0,2.0,'chat',1);
INSERT INTO "memories" VALUES(1,2,'第二件事',3.0,3.0,'chat',2);
INSERT INTO "memories" VALUES(2,3,'续写',32.0,32.0,'chat',2);
CREATE TABLE memory_seq (
    guild_id INTEGER PRIMARY KEY,
    next_no INTEGER NOT NULL
);
INSERT INTO "memory_seq" VALUES(1,3);
INSERT INTO "memory_seq" VALUES(2,4);
COMMIT;
