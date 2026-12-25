BEGIN TRANSACTION;
CREATE TABLE card_versions(id INTEGER PRIMARY KEY AUTOINCREMENT, guild_id INTEGER NOT NULL,
                user_id INTEGER NOT NULL, text TEXT NOT NULL, replaced_at REAL NOT NULL);
INSERT INTO "card_versions" VALUES(1,1,11,'旧卡',1.0);
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('card_versions',1);
COMMIT;
