-- Imagens no chat. O JPEG já vem comprimido de quem envia; o host só guarda.
-- Quando passa do limite de espaço, as mais antigas são apagadas (a mensagem fica, sem a imagem).
ALTER TABLE messages ADD COLUMN image_id BLOB;
ALTER TABLE messages ADD COLUMN image_w INTEGER;
ALTER TABLE messages ADD COLUMN image_h INTEGER;

CREATE TABLE images (
    id         BLOB PRIMARY KEY,
    data       BLOB NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX images_created ON images (created_at);
CREATE INDEX messages_image ON messages (image_id) WHERE image_id IS NOT NULL;
