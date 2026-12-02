-- NPC host: esquema P0 (ver NPC.md, seção 3.1)
-- Datas em Unix milissegundos. Chaves públicas: BLOB de 32 bytes.

CREATE TABLE server_info (
    id               INTEGER PRIMARY KEY CHECK (id = 1),   -- uma linha só
    name             TEXT    NOT NULL,
    description      TEXT    NOT NULL DEFAULT '',
    icon_path        TEXT,
    owner_public_key BLOB    NOT NULL,
    created_at       INTEGER NOT NULL
);

CREATE TABLE users (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    public_key   BLOB    NOT NULL UNIQUE,
    display_name TEXT    NOT NULL,
    avatar_path  TEXT,
    joined_at    INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);

CREATE TABLE channels (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT    NOT NULL,
    kind       TEXT    NOT NULL CHECK (kind IN ('text', 'voice')),
    position   INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_id  INTEGER NOT NULL REFERENCES users(id),
    content    TEXT,                 -- NULL depois de apagada
    created_at INTEGER NOT NULL,
    edited_at  INTEGER,
    deleted_at INTEGER
);
CREATE INDEX idx_messages_channel ON messages(channel_id, id);

CREATE TABLE invites (
    code       TEXT    PRIMARY KEY,
    created_by INTEGER REFERENCES users(id),   -- NULL = criado pelo terminal do host
    created_at INTEGER NOT NULL,
    expires_at INTEGER,                        -- NULL = não expira
    max_uses   INTEGER,                        -- NULL = ilimitado
    uses       INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE bans (
    public_key BLOB    PRIMARY KEY,
    banned_by  INTEGER REFERENCES users(id),
    reason     TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE read_states (
    user_id              INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    channel_id           INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    last_read_message_id INTEGER NOT NULL,
    PRIMARY KEY (user_id, channel_id)
);
