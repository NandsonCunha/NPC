-- M5: expulsar / sair. O usuário continua existindo (as mensagens dele apontam para ele),
-- mas deixa de ser membro. Para voltar, precisa de um convite novo.
ALTER TABLE users ADD COLUMN left_at INTEGER;   -- NULL = membro
