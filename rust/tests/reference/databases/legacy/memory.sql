BEGIN TRANSACTION;
CREATE TABLE dm_memories(user_id INTEGER NOT NULL, no INTEGER NOT NULL, text TEXT NOT NULL,
                sensitive INTEGER NOT NULL, created_at REAL NOT NULL, updated_at REAL NOT NULL,
                via TEXT NOT NULL, PRIMARY KEY(user_id,no));
INSERT INTO "dm_memories" VALUES(11,1,'旧私信',0,1.0,1.0,'chat');
CREATE TABLE memories(guild_id INTEGER NOT NULL, no INTEGER NOT NULL, text TEXT NOT NULL,
                created_at REAL NOT NULL, updated_at REAL NOT NULL, via TEXT NOT NULL, PRIMARY KEY(guild_id,no));
INSERT INTO "memories" VALUES(1,1,'旧记忆',1.0,1.0,'chat');
COMMIT;
