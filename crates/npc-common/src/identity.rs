//! Identidade do usuário: um par de chaves Ed25519 **sorteado** ao criar a conta.
//!
//! - A chave não sai de senha nenhuma: ver a chave pública não ajuda ninguém a adivinhar nada.
//! - Neste PC, a semente fica em `identity.key` (permissão 600).
//! - Para usar em outro PC, o usuário exporta o **arquivo de perfil** (`.npc`), trancado
//!   com uma senha: `chave = Argon2id(senha, sal sorteado)` e ChaCha20-Poly1305. Só quem tem o
//!   arquivo pode tentar adivinhar a senha.
//! - Perdeu o PC sem ter exportado o perfil = perdeu a conta (o app avisa para fazer a cópia).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

const FILE_HEADER: &str = "# NPC identity v3 - NAO compartilhe este arquivo";
/// Primeira linha do arquivo de perfil (também entra na autenticação da criptografia).
const PROFILE_MAGIC: &str = "NPC-PERFIL 1";
/// Extensão do arquivo de perfil exportado.
pub const PROFILE_EXT: &str = "npc";

pub const MIN_PASSWORD_CHARS: usize = 10;
pub const MIN_USERNAME_CHARS: usize = 3;
pub const MAX_USERNAME_CHARS: usize = 32;

/// Custo do Argon2id. Nos testes usa um custo baixo para não demorar.
fn kdf_params() -> Params {
    #[cfg(not(test))]
    let p = Params::new(64 * 1024, 3, 1, Some(32));
    #[cfg(test)]
    let p = Params::new(1024, 1, 1, Some(32));
    p.expect("parâmetros do Argon2 válidos")
}

/// Lê `argon2id <memória KiB> <passadas> <paralelismo>` do arquivo de perfil, com limites
/// (um arquivo malicioso não pode pedir 100 GB de memória).
fn parse_kdf(s: &str) -> Option<Params> {
    let mut it = s.split_whitespace();
    if it.next()? != "argon2id" {
        return None;
    }
    let mut num = || it.next()?.parse::<u32>().ok();
    let (m, t, p) = (num()?, num()?, num()?);
    if m > 1024 * 1024 || !(1..=20).contains(&t) || !(1..=16).contains(&p) {
        return None;
    }
    Params::new(m, t, p, Some(32)).ok()
}

/// Chave pública: é a "conta" do usuário nos servidores.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    pub fn from_slice(b: &[u8]) -> Result<Self> {
        let arr: [u8; 32] = b.try_into().map_err(|_| anyhow!("chave pública com tamanho inválido"))?;
        Ok(Self(arr))
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        Self::from_slice(&hex::decode(s.trim()).context("chave pública não é hex válido")?)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Fingerprint legível: `npc:7f3a 9c21 e4b8 0d56 a1f2 6b9e 3c47 d802`
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.0);
        let hex = hex::encode(&digest[..16]);
        let groups: Vec<&str> = (0..8).map(|i| &hex[i * 4..i * 4 + 4]).collect();
        format!("npc:{}", groups.join(" "))
    }

    /// 4 primeiros caracteres do fingerprint, para mostrar ao lado do nome.
    pub fn short(&self) -> String {
        hex::encode(&Sha256::digest(self.0)[..2])
    }

    /// Confere uma assinatura feita com a chave privada correspondente.
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        let Ok(sig) = <[u8; 64]>::try_from(signature) else { return false };
        let Ok(vk) = VerifyingKey::from_bytes(&self.0) else { return false };
        vk.verify_strict(message, &Signature::from_bytes(&sig)).is_ok()
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.fingerprint())
    }
}

/// Deixa o usuário no formato canônico: minúsculas, sem espaços nas pontas.
pub fn normalize_username(username: &str) -> String {
    username.trim().to_lowercase()
}

/// Regras do nome de usuário: 3 a 32 caracteres, letras minúsculas, números, `.`, `_` ou `-`.
pub fn check_username(username: &str) -> Result<(), String> {
    let u = normalize_username(username);
    let n = u.chars().count();
    if !(MIN_USERNAME_CHARS..=MAX_USERNAME_CHARS).contains(&n) {
        return Err(format!("o usuário precisa ter de {MIN_USERNAME_CHARS} a {MAX_USERNAME_CHARS} caracteres"));
    }
    if !u.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')) {
        return Err("use só letras sem acento, números, ponto, _ ou -".into());
    }
    Ok(())
}

/// Regras da senha do arquivo de perfil. Devolve a lista do que falta (vazia = senha aceita).
pub fn password_problems(username: &str, password: &str) -> Vec<&'static str> {
    let mut v = Vec::new();
    if password.chars().count() < MIN_PASSWORD_CHARS {
        v.push("pelo menos 10 caracteres");
    }
    if !password.chars().any(|c| c.is_alphabetic()) {
        v.push("uma letra");
    }
    if !password.chars().any(|c| c.is_ascii_digit()) {
        v.push("um número");
    }
    if !password.chars().any(|c| !c.is_alphanumeric() && !c.is_whitespace()) {
        v.push("um símbolo (ex.: _ ! @ #)");
    }
    let u = normalize_username(username);
    if u.len() >= MIN_USERNAME_CHARS && password.to_lowercase().contains(&u) {
        v.push("não conter o nome de usuário");
    }
    v
}

/// A identidade completa (com a chave privada). Nunca sai do computador do usuário.
#[derive(Clone)]
pub struct Identity {
    username: String,
    seed: Zeroizing<[u8; 32]>,
    signing: SigningKey,
    /// Chave que tranca o arquivo de perfil (calculada da senha uma vez só). Com ela o app
    /// gera o arquivo atualizado sem pedir a senha de novo. `None` = conta sem senha (demo/testes).
    lock: Option<FileLock>,
    /// Já exportou o arquivo de perfil (ou veio de um)? Se não, o app lembra de fazer a cópia.
    backed_up: bool,
}

/// Chave do arquivo de perfil + como ela foi calculada (vai no cabeçalho do arquivo).
#[derive(Clone)]
struct FileLock {
    key: Zeroizing<[u8; 32]>,
    salt: Vec<u8>,
    /// Memória (KiB), passadas e paralelismo do Argon2id.
    kdf: (u32, u32, u32),
}

impl FileLock {
    /// Calcula a chave a partir da senha (demora ~0,5 s de propósito).
    fn derive(password: &str, salt: Vec<u8>, params: &Params) -> Result<Self> {
        let mut key = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params.clone())
            .hash_password_into(password.as_bytes(), &salt, key.as_mut_slice())
            .map_err(|e| anyhow!("falha ao calcular a chave do arquivo: {e}"))?;
        Ok(Self { key, salt, kdf: (params.m_cost(), params.t_cost(), params.p_cost()) })
    }

    fn aead(&self) -> Result<LessSafeKey> {
        let k = UnboundKey::new(&CHACHA20_POLY1305, self.key.as_slice()).map_err(|_| anyhow!("chave inválida"))?;
        Ok(LessSafeKey::new(k))
    }

    fn kdf_text(&self) -> String {
        format!("argon2id {} {} {}", self.kdf.0, self.kdf.1, self.kdf.2)
    }
}

/// O que vai dentro do arquivo de perfil, depois de destrancado.
#[derive(Serialize, Deserialize)]
struct ProfilePayload {
    username: String,
    seed: [u8; 32],
    /// Dados do app (nome, cor, lista de servidores...), em formato livre.
    extra: Vec<u8>,
}

impl Drop for ProfilePayload {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

impl Identity {
    /// Conta nova: sorteia a chave e prepara o arquivo de perfil trancado com `password`
    /// (demora ~0,5 s de propósito). O usuário é só um apelido (`@marina`); quem identifica
    /// de verdade é a chave.
    pub fn create(username: &str, password: &str) -> Result<Self> {
        check_username(username).map_err(|e| anyhow!(e))?;
        let problems = password_problems(username, password);
        if !problems.is_empty() {
            bail!("a senha precisa ter: {}", problems.join(", "));
        }
        let mut id = Self::random(normalize_username(username));
        let mut salt = vec![0u8; 16];
        getrandom::getrandom(&mut salt)?;
        id.lock = Some(FileLock::derive(password, salt, &kdf_params())?);
        Ok(id)
    }

    /// Identidade aleatória, sem usuário nem senha (testes e modo de demonstração).
    pub fn generate() -> Self {
        Self::random("demo".into())
    }

    fn random(username: String) -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(seed.as_mut_slice()).expect("o sistema não forneceu números aleatórios");
        Self::from_seed(username, seed)
    }

    fn from_seed(username: String, seed: Zeroizing<[u8; 32]>) -> Self {
        let signing = SigningKey::from_bytes(&seed);
        Self { username, seed, signing, lock: None, backed_up: false }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn backed_up(&self) -> bool {
        self.backed_up
    }

    pub fn set_backed_up(&mut self, v: bool) {
        self.backed_up = v;
    }

    /// Dá para gerar o arquivo de perfil? (contas antigas, sem senha, não dão)
    pub fn can_export(&self) -> bool {
        self.lock.is_some()
    }

    // ---------- Arquivo de perfil (levar a conta para outro PC) ----------

    /// Gera o arquivo de perfil, trancado com a senha escolhida ao criar a conta.
    /// `extra` vai junto, também criptografado. É rápido: a chave já está calculada.
    pub fn export_profile(&self, extra: &[u8]) -> Result<Vec<u8>> {
        let lock = self.lock.as_ref().ok_or_else(|| {
            anyhow!("esta conta é do formato antigo, sem arquivo de perfil. Saia da conta e crie uma nova.")
        })?;
        let mut nonce = [0u8; 12];
        getrandom::getrandom(&mut nonce)?;
        let payload = ProfilePayload { username: self.username.clone(), seed: *self.seed, extra: extra.to_vec() };
        let mut data = Zeroizing::new(postcard::to_allocvec(&payload)?);
        lock.aead()?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(PROFILE_MAGIC.as_bytes()),
                &mut *data,
            )
            .map_err(|_| anyhow!("falha ao criptografar o perfil"))?;
        let text = format!(
            "{PROFILE_MAGIC}\n# Perfil do NPC (@{}). Trancado com senha: guarde uma cópia em lugar seguro.\n\
             kdf={}\nsalt={}\nnonce={}\ndata={}\n",
            self.username,
            lock.kdf_text(),
            hex::encode(&lock.salt),
            hex::encode(nonce),
            hex::encode(&*data),
        );
        Ok(text.into_bytes())
    }

    /// Abre um arquivo de perfil (demora ~0,5 s). Devolve a identidade (já marcada como
    /// "com cópia", e que continua podendo gerar o arquivo) e o `extra`.
    pub fn import_profile(file: &[u8], password: &str) -> Result<(Self, Vec<u8>)> {
        let text = std::str::from_utf8(file).map_err(|_| anyhow!("isto não é um arquivo de perfil do NPC"))?;
        let mut lines = text.lines();
        if lines.next().map(str::trim) != Some(PROFILE_MAGIC) {
            bail!("isto não é um arquivo de perfil do NPC (ou é de uma versão mais nova)");
        }
        let (mut kdf, mut salt, mut nonce, mut data) = (None, None, None, None);
        for line in lines {
            match line.split_once('=') {
                Some(("kdf", v)) => kdf = Some(v.trim()),
                Some(("salt", v)) => salt = Some(v.trim()),
                Some(("nonce", v)) => nonce = Some(v.trim()),
                Some(("data", v)) => data = Some(v.trim()),
                _ => {}
            }
        }
        let corrupt = || anyhow!("arquivo de perfil corrompido");
        let params = parse_kdf(kdf.ok_or_else(corrupt)?).ok_or_else(corrupt)?;
        let salt = hex::decode(salt.ok_or_else(corrupt)?).map_err(|_| corrupt())?;
        let nonce: [u8; 12] =
            hex::decode(nonce.ok_or_else(corrupt)?).ok().and_then(|n| n.try_into().ok()).ok_or_else(corrupt)?;
        let mut data = Zeroizing::new(hex::decode(data.ok_or_else(corrupt)?).map_err(|_| corrupt())?);
        if !(16..=64).contains(&salt.len()) {
            return Err(corrupt());
        }
        let lock = FileLock::derive(password, salt, &params)?;
        let plain = lock
            .aead()?
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(PROFILE_MAGIC.as_bytes()), &mut data)
            .map_err(|_| anyhow!("senha errada (ou arquivo de perfil corrompido)"))?;
        let payload: ProfilePayload = postcard::from_bytes(plain).map_err(|_| corrupt())?;
        check_username(&payload.username).map_err(|_| corrupt())?;
        let mut id = Self::from_seed(payload.username.clone(), Zeroizing::new(payload.seed));
        id.lock = Some(lock);
        id.backed_up = true;
        Ok((id, payload.extra.clone()))
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey(self.signing.verifying_key().to_bytes())
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.signing.sign(message).to_bytes().to_vec()
    }

    // ---------- Arquivo local ----------

    /// `~/.local/share/npc/identity.key` (Linux) · `%APPDATA%\npc\identity.key` (Windows)
    pub fn default_path() -> PathBuf {
        data_dir().join("identity.key")
    }

    /// Carrega a identidade salva neste PC, se houver.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let text = Zeroizing::new(
            std::fs::read_to_string(path).with_context(|| format!("não consegui ler {}", path.display()))?,
        );
        let mut user = None;
        let mut seed_hex = None;
        let mut backed_up = false;
        let (mut file_key, mut file_salt, mut file_kdf) = (None, None, None);
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("user=") {
                user = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("seed=") {
                seed_hex = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("backup=") {
                backed_up = v.trim() == "1";
            } else if let Some(v) = line.strip_prefix("filekey=") {
                file_key = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("filesalt=") {
                file_salt = Some(v.trim());
            } else if let Some(v) = line.strip_prefix("filekdf=") {
                file_kdf = Some(v.trim());
            }
        }
        // Chave do arquivo de perfil (contas antigas não têm)
        let lock = (|| {
            let raw = Zeroizing::new(hex::decode(file_key?).ok()?);
            let key: [u8; 32] = raw.as_slice().try_into().ok()?;
            let params = parse_kdf(file_kdf?)?;
            Some(FileLock {
                key: Zeroizing::new(key),
                salt: hex::decode(file_salt?).ok()?,
                kdf: (params.m_cost(), params.t_cost(), params.p_cost()),
            })
        })();
        let (Some(user), Some(seed_hex)) = (user, seed_hex) else {
            bail!("arquivo de identidade em formato antigo ou corrompido: {}", path.display());
        };
        let raw = Zeroizing::new(hex::decode(seed_hex).context("semente inválida")?);
        let mut seed = Zeroizing::new([0u8; 32]);
        if raw.len() != 32 {
            bail!("semente com tamanho inválido");
        }
        seed.copy_from_slice(&raw);
        let mut id = Self::from_seed(user, seed);
        id.backed_up = backed_up;
        id.lock = lock;
        Ok(Some(id))
    }

    /// Salva com permissão 600, de forma atômica.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut hex = hex::encode(self.seed.as_slice());
        let mut content = Zeroizing::new(format!(
            "{FILE_HEADER}\nuser={}\nseed={hex}\nbackup={}\n",
            self.username,
            if self.backed_up { 1 } else { 0 }
        ));
        hex.zeroize();
        if let Some(l) = &self.lock {
            let mut key = hex::encode(l.key.as_slice());
            content.push_str(&format!("filekey={key}\nfilesalt={}\nfilekdf={}\n", hex::encode(&l.salt), l.kdf_text()));
            key.zeroize();
        }
        write_private(path, content.as_bytes())
    }

    /// "Sair da conta" neste PC: apaga a chave local (para voltar, só com o arquivo de perfil).
    pub fn forget(path: &Path) -> Result<()> {
        if path.exists() {
            std::fs::remove_file(path).with_context(|| format!("não consegui apagar {}", path.display()))?;
        }
        Ok(())
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Nunca imprime a chave privada.
        write!(f, "Identity({} · {})", self.username, self.public_key().fingerprint())
    }
}

/// Pasta de dados do NPC. `NPC_DATA_DIR` troca a pasta (útil para rodar dois NPCs no mesmo PC).
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("NPC_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("npc")
}

/// Escreve um arquivo legível só pelo dono (600 no Unix), de forma atômica.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("não consegui criar {}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp).with_context(|| format!("não consegui escrever {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENHA: &str = "Pato_Verde_42";

    #[test]
    fn conta_nova_tem_chave_sorteada() {
        let a = Identity::create("  MARINA ", SENHA).unwrap();
        let b = Identity::create("marina", SENHA).unwrap();
        assert_eq!(a.username(), "marina", "usuário é normalizado");
        assert_ne!(a.public_key(), b.public_key(), "mesmo usuário e senha não geram a mesma chave");
        assert!(!a.backed_up());
        assert!(a.can_export());
        assert!(Identity::create("ab", SENHA).is_err());
        assert!(Identity::create("marina", "fraca").is_err(), "senha fraca não cria conta");
        assert!(!Identity::generate().can_export());
    }

    #[test]
    fn perfil_exportado_volta_com_a_mesma_chave() {
        let a = Identity::create("marina", SENHA).unwrap();
        let file = a.export_profile(b"servidores").unwrap();
        let text = String::from_utf8(file.clone()).unwrap();
        assert!(text.starts_with(PROFILE_MAGIC));
        assert!(!text.contains(&hex::encode(a.seed.as_slice())), "a semente não aparece no arquivo");
        let (b, extra) = Identity::import_profile(&file, SENHA).unwrap();
        assert_eq!(a.public_key(), b.public_key());
        assert_eq!(b.username(), "marina");
        assert_eq!(extra, b"servidores");
        assert!(b.backed_up(), "quem veio de um arquivo já tem cópia");
        // O PC novo também consegue gerar o arquivo (com a mesma senha)
        let again = b.export_profile(b"novo").unwrap();
        assert_ne!(again, file, "cada arquivo usa um nonce novo");
        assert_eq!(Identity::import_profile(&again, SENHA).unwrap().1, b"novo");
    }

    #[test]
    fn perfil_com_senha_errada_ou_mexido_nao_abre() {
        let a = Identity::create("marina", SENHA).unwrap();
        let file = a.export_profile(b"").unwrap();
        let e = Identity::import_profile(&file, "Pato_Verde_43").err().unwrap();
        assert!(e.to_string().contains("senha errada"));
        // Um byte trocado nos dados criptografados: a autenticação pega
        let mut text = String::from_utf8(file).unwrap();
        let i = text.find("data=").unwrap() + 6;
        let c = if &text[i..i + 1] == "0" { "1" } else { "0" };
        text.replace_range(i..i + 1, c);
        assert!(Identity::import_profile(text.as_bytes(), SENHA).is_err());
        assert!(Identity::import_profile(b"qualquer coisa", SENHA).is_err());
        // Arquivo pedindo memória absurda para o Argon2 é recusado
        let evil = String::from_utf8(a.export_profile(b"").unwrap())
            .unwrap()
            .replace("kdf=argon2id 1024", "kdf=argon2id 99999999");
        assert!(Identity::import_profile(evil.as_bytes(), SENHA).is_err());
    }

    #[test]
    fn regras_da_senha() {
        assert!(password_problems("marina", SENHA).is_empty());
        assert!(password_problems("marina", "Letra_17").contains(&"pelo menos 10 caracteres"));
        assert!(password_problems("marina", "semnumero_!!").contains(&"um número"));
        assert!(password_problems("marina", "SemSimbolo123").iter().any(|p| p.starts_with("um símbolo")));
        assert!(password_problems("marina", "1234567890_").contains(&"uma letra"));
        assert!(password_problems("marina", "Marina_2024!").contains(&"não conter o nome de usuário"));
        assert!(Identity::generate().export_profile(b"").is_err(), "conta sem senha não exporta");
    }

    #[test]
    fn regras_do_usuario() {
        assert!(check_username("marina").is_ok());
        assert!(check_username("joao.silva_2").is_ok());
        assert!(check_username("ab").is_err());
        assert!(check_username("joão").is_err());
        assert!(check_username("com espaço").is_err());
        assert!(check_username(&"a".repeat(33)).is_err());
    }

    #[test]
    fn assinatura_confere() {
        let id = Identity::generate();
        let sig = id.sign(b"oi");
        assert!(id.public_key().verify(b"oi", &sig));
        assert!(!id.public_key().verify(b"tchau", &sig));
        assert!(!Identity::generate().public_key().verify(b"oi", &sig));
        assert!(!id.public_key().verify(b"oi", &sig[..10]));
    }

    #[test]
    fn salvar_carregar_e_esquecer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/identity.key");
        assert!(Identity::load(&path).unwrap().is_none());
        let mut a = Identity::create("marina", SENHA).unwrap();
        a.save(&path).unwrap();
        let b = Identity::load(&path).unwrap().unwrap();
        assert_eq!(a.public_key(), b.public_key());
        // Depois de reabrir, ainda gera o arquivo sem pedir a senha
        let file = b.export_profile(b"x").unwrap();
        assert_eq!(Identity::import_profile(&file, SENHA).unwrap().0.public_key(), a.public_key());
        assert_eq!(b.username(), "marina");
        assert!(!b.backed_up());
        a.set_backed_up(true);
        a.save(&path).unwrap();
        assert!(Identity::load(&path).unwrap().unwrap().backed_up());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        Identity::forget(&path).unwrap();
        assert!(Identity::load(&path).unwrap().is_none());
    }

    #[test]
    fn arquivo_corrompido_da_erro() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.key");
        std::fs::write(&path, "entropy=00112233\n").unwrap();
        assert!(Identity::load(&path).is_err());
    }

    #[test]
    fn fingerprint_tem_formato_estavel() {
        let fp = Identity::generate().public_key().fingerprint();
        assert!(fp.starts_with("npc:"));
        assert_eq!(fp.len(), 4 + 8 * 4 + 7);
    }
}
