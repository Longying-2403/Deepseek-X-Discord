CREATE TABLE IF NOT EXISTS memories (
    guild_id INTEGER NOT NULL,
    no INTEGER NOT NULL,          -- 这个服务器里的编号（删掉的不再用，免得改错）
    text TEXT NOT NULL,
    created_at REAL NOT NULL,
    updated_at REAL NOT NULL,
    via TEXT NOT NULL,            -- chat / review / command
    origin INTEGER,               -- 哪个服务器记的（连成一组时：整理记忆只动自己服务器记的）；NULL = 不知道（旧数据）
    PRIMARY KEY (guild_id, no)
);
CREATE TABLE IF NOT EXISTS memory_seq (
    guild_id INTEGER PRIMARY KEY,
    next_no INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dm_memories (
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
CREATE TABLE IF NOT EXISTS dm_memory_seq (
    user_id INTEGER PRIMARY KEY,
    next_no INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dm_memory_cleared (
    user_id INTEGER PRIMARY KEY,
    cleared_at REAL NOT NULL      -- 整理记忆时，这之前的聊天不再拿来写他的私信记忆（免得清掉的又被“想起来”）
);
