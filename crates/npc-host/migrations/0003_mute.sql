-- Silenciar: enquanto `muted_until` estiver no futuro, as mensagens da pessoa
-- saem com `hidden = 1` e só ela e os admins (por enquanto, o dono) veem.
ALTER TABLE users ADD COLUMN muted_until INTEGER;
ALTER TABLE messages ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
