//! Identidade do usuário: um par de chaves Ed25519 calculado a partir de
//! **usuário + senha**.
//!
//! - `semente = Argon2id(senha, salt = SHA-256("npc-login-v1" || usuário))`
//! - O mesmo usuário e senha geram sempre a mesma chave, em qualquer PC.
//!   Esse é o "backup": não existe arquivo nem frase para guardar.
//! - O Argon2id é lento e gasta memória de propósito (64 MiB, ~0,5 s), para
//!   dificultar quem tentar adivinhar a senha a partir da chave pública.
//! - Depois do primeiro login, a semente fica salva em `identity.key`
//!   (permissão 600) e o app não pede a senha de novo neste PC.
//! - Trocar a senha = virar outra identidade (outra chave).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

const SALT_DOMAIN: &[u8] = b"npc-login-v1";
const FILE_HEADER: &str = "# NPC identity v2 - NAO compartilhe este arquivo";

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

/// Regras da senha. Devolve a lista do que falta (vazia = senha aceita).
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
}

impl Identity {
    /// Calcula a identidade a partir de usuário + senha (demora ~0,5 s de propósito).
    pub fn from_login(username: &str, password: &str) -> Result<Self> {
        check_username(username).map_err(|e| anyhow!(e))?;
        let problems = password_problems(username, password);
        if !problems.is_empty() {
            bail!("a senha precisa ter: {}", problems.join(", "));
        }
        let username = normalize_username(username);
        let salt: [u8; 32] =
            Sha256::new().chain_update(SALT_DOMAIN).chain_update(username.as_bytes()).finalize().into();
        let mut seed = Zeroizing::new([0u8; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, kdf_params())
            .hash_password_into(password.as_bytes(), &salt, seed.as_mut_slice())
            .map_err(|e| anyhow!("falha ao calcular a chave: {e}"))?;
        Ok(Self::from_seed(username, seed))
    }

    /// Identidade aleatória, sem usuário (testes e modo de demonstração).
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(seed.as_mut_slice()).expect("o sistema não forneceu números aleatórios");
        Self::from_seed("demo".into(), seed)
    }

    fn from_seed(username: String, seed: Zeroizing<[u8; 32]>) -> Self {
        let signing = SigningKey::from_bytes(&seed);
        Self { username, seed, signing }
    }

    pub fn username(&self) -> &str {
        &self.username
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
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("user=") {
                user = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("seed=") {
                seed_hex = Some(v.trim());
            }
        }
        let (Some(user), Some(seed_hex)) = (user, seed_hex) else {
            bail!("arquivo de identidade em formato antigo ou corrompido: {}", path.display());
        };
        let raw = Zeroizing::new(hex::decode(seed_hex).context("semente inválida")?);
        let mut seed = Zeroizing::new([0u8; 32]);
        if raw.len() != 32 {
            bail!("semente com tamanho inválido");
        }
        seed.copy_from_slice(&raw);
        Ok(Some(Self::from_seed(user, seed)))
    }

    /// Salva com permissão 600, de forma atômica.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut hex = hex::encode(self.seed.as_slice());
        let content = Zeroizing::new(format!("{FILE_HEADER}\nuser={}\nseed={hex}\n", self.username));
        hex.zeroize();
        write_private(path, content.as_bytes())
    }

    /// "Sair da conta" neste PC: apaga a chave local (dá para entrar de novo com usuário + senha).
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
    fn mesmo_login_gera_a_mesma_chave() {
        let a = Identity::from_login("marina", SENHA).unwrap();
        let b = Identity::from_login("  MARINA ", SENHA).unwrap();
        assert_eq!(a.public_key(), b.public_key(), "usuário é normalizado");
        assert_eq!(b.username(), "marina");
    }

    #[test]
    fn senha_ou_usuario_diferente_gera_outra_chave() {
        let a = Identity::from_login("marina", SENHA).unwrap();
        assert_ne!(a.public_key(), Identity::from_login("marina", "Pato_Verde_43").unwrap().public_key());
        assert_ne!(a.public_key(), Identity::from_login("lucas", SENHA).unwrap().public_key());
    }

    #[test]
    fn regras_da_senha() {
        assert!(password_problems("marina", SENHA).is_empty());
        assert!(password_problems("marina", "Letra_17").contains(&"pelo menos 10 caracteres"));
        assert!(password_problems("marina", "semnumero_!!").contains(&"um número"));
        assert!(password_problems("marina", "SemSimbolo123").iter().any(|p| p.starts_with("um símbolo")));
        assert!(password_problems("marina", "1234567890_").contains(&"uma letra"));
        assert!(password_problems("marina", "Marina_2024!").contains(&"não conter o nome de usuário"));
        assert!(Identity::from_login("marina", "fraca").is_err());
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
        let a = Identity::from_login("marina", SENHA).unwrap();
        a.save(&path).unwrap();
        let b = Identity::load(&path).unwrap().unwrap();
        assert_eq!(a.public_key(), b.public_key());
        assert_eq!(b.username(), "marina");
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
