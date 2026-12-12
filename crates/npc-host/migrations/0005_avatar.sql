-- Foto de perfil de cada membro: PNG pequeno (o app reduz para 96x96) e o identificador
-- dele (8 primeiros bytes do SHA-256), que vai junto com a lista de membros.
ALTER TABLE users ADD COLUMN avatar BLOB;
ALTER TABLE users ADD COLUMN avatar_id BLOB;
