-- Configurações do servidor, cargos e permissões.
ALTER TABLE server_info ADD COLUMN icon BLOB;                                   -- PNG pequeno
ALTER TABLE server_info ADD COLUMN locked INTEGER NOT NULL DEFAULT 0;           -- ninguém novo entra
ALTER TABLE server_info ADD COLUMN everyone_can_invite INTEGER NOT NULL DEFAULT 1;
ALTER TABLE server_info ADD COLUMN retention_days INTEGER;                      -- NULL = guarda para sempre

CREATE TABLE roles (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT    NOT NULL,
    color       INTEGER NOT NULL DEFAULT 0,
    permissions INTEGER NOT NULL DEFAULT 0,
    position    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

CREATE TABLE member_roles (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, role_id)
);
