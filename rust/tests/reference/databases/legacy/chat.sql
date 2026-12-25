BEGIN TRANSACTION;
CREATE TABLE conversations(channel_id INTEGER PRIMARY KEY, guild_id INTEGER NOT NULL, summary TEXT,
                next_short_id INTEGER NOT NULL DEFAULT 1, updated_at REAL);
INSERT INTO "conversations" VALUES(5,1,'旧摘要',9,1.0);
INSERT INTO "conversations" VALUES(6,1,NULL,1,1.0);
CREATE TABLE dm_memory_attached(turn_id INTEGER NOT NULL, channel_id INTEGER NOT NULL,
                user_id INTEGER NOT NULL, name TEXT NOT NULL, PRIMARY KEY(turn_id,user_id));
INSERT INTO "dm_memory_attached" VALUES(7,5,11,'甲');
INSERT INTO "dm_memory_attached" VALUES(888,5,12,'乙');
CREATE TABLE msgmap(channel_id INTEGER NOT NULL, short_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
                PRIMARY KEY(channel_id,short_id));
INSERT INTO "msgmap" VALUES(5,3,333);
CREATE TABLE turns(id INTEGER PRIMARY KEY AUTOINCREMENT, channel_id INTEGER NOT NULL,
                role TEXT NOT NULL, content TEXT NOT NULL, created_at REAL NOT NULL);
INSERT INTO "turns" VALUES(7,5,'user','"旧原文"',1.0);
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('turns',7);
COMMIT;
