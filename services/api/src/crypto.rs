use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::password_hash::SaltString;
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use axum_extra::extract::cookie::Key;
use base64::Engine as _;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::AppEnv;
use crate::error::{AppError, AppResult};

type HmacSha256 = Hmac<Sha256>;

// Precomputed valid Argon2id PHC string used for constant-time dummy checks on unknown emails.
const DUMMY_ARGON2_HASH: &str =
    "$argon2id$v=19$m=4096,t=1,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[derive(Clone)]
pub struct AppKeys {
    pub cookie_key: Key,
    pub credentials_aead_key: [u8; 32],
    pub kosync_pepper: [u8; 32],
    pub argon2_params: Params,
}

impl AppKeys {
    pub fn derive(master_key: &[u8; 32], app_env: AppEnv) -> AppResult<Self> {
        let hk = Hkdf::<Sha256>::new(None, master_key);

        let mut cookie_bytes = [0u8; 64];
        hk.expand(b"libris-session-cookie-v1", &mut cookie_bytes)
            .map_err(|e| AppError::Internal(format!("HKDF cookie key expand failed: {e}")))?;

        let mut credentials_aead_key = [0u8; 32];
        hk.expand(b"libris-credentials-aead-v1", &mut credentials_aead_key)
            .map_err(|e| AppError::Internal(format!("HKDF credentials key expand failed: {e}")))?;

        let mut kosync_pepper = [0u8; 32];
        hk.expand(b"libris-kosync-pepper-v1", &mut kosync_pepper)
            .map_err(|e| AppError::Internal(format!("HKDF kosync pepper expand failed: {e}")))?;

        let argon2_params = if app_env.is_testing() || cfg!(test) {
            Params::new(4096, 1, 1, None)
        } else {
            // OWASP Argon2id baseline: 19 MiB, 2 iterations, 1 lane.
            Params::new(19_456, 2, 1, None)
        }
        .map_err(|e| AppError::Internal(format!("Invalid Argon2 params: {e}")))?;

        Ok(Self {
            cookie_key: Key::from(&cookie_bytes),
            credentials_aead_key,
            kosync_pepper,
            argon2_params,
        })
    }

    pub fn encrypt_secret(&self, plaintext: &str) -> AppResult<String> {
        let cipher = Aes256Gcm::new_from_slice(&self.credentials_aead_key)
            .map_err(|e| AppError::Internal(format!("AEAD init failed: {e}")))?;
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        #[allow(deprecated)]
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|e| AppError::Internal(format!("AEAD encrypt failed: {e}")))?;

        let mut combined = Vec::with_capacity(12 + ciphertext.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ciphertext);
        Ok(format!(
            "v1:{}",
            base64::engine::general_purpose::STANDARD.encode(combined)
        ))
    }

    pub fn decrypt_secret(&self, sealed: &str) -> AppResult<String> {
        let encoded = sealed
            .strip_prefix("v1:")
            .ok_or_else(|| AppError::Internal("Unsupported encrypted secret format".into()))?;
        let combined = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| AppError::Internal(format!("Invalid sealed secret base64: {e}")))?;
        if combined.len() < 12 + 16 {
            return Err(AppError::Internal("Truncated sealed secret".into()));
        }
        let (nonce_bytes, ciphertext) = combined.split_at(12);
        let cipher = Aes256Gcm::new_from_slice(&self.credentials_aead_key)
            .map_err(|e| AppError::Internal(format!("AEAD init failed: {e}")))?;
        #[allow(deprecated)]
        let plaintext = cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
            .map_err(|e| AppError::Internal(format!("AEAD decrypt failed: {e}")))?;
        String::from_utf8(plaintext).map_err(|e| AppError::Internal(format!("Decrypted secret not UTF-8: {e}")))
    }

    pub fn hash_kosync_secret(&self, wire_value: &str) -> AppResult<String> {
        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        let salt_hex = hex::encode(salt);
        let mac = self.kosync_v1_mac(wire_value, &salt_hex)?;
        Ok(format!("v1${salt_hex}${mac}"))
    }

    pub fn verify_kosync_secret(&self, wire_value: &str, stored: &str) -> AppResult<bool> {
        let Some(rest) = stored.strip_prefix("v1$") else {
            return Ok(false);
        };
        let Some((salt_hex, expected_mac)) = rest.split_once('$') else {
            return Ok(false);
        };
        let actual = self.kosync_v1_mac(wire_value, salt_hex)?;
        Ok(actual.as_bytes().ct_eq(expected_mac.as_bytes()).into())
    }

    fn kosync_v1_mac(&self, wire_value: &str, salt_hex: &str) -> AppResult<String> {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.kosync_pepper)
            .map_err(|e| AppError::Internal(format!("HMAC init failed: {e}")))?;
        mac.update(salt_hex.as_bytes());
        mac.update(b":");
        mac.update(wire_value.as_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()))
    }
}

pub async fn hash_password(password: String, params: Params) -> AppResult<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        argon2
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| AppError::Internal(format!("Password hash error: {e}")))
    })
    .await
    .map_err(|e| AppError::Internal(format!("Argon2 join error: {e}")))?
}

pub async fn verify_password(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let Ok(parsed) = PasswordHash::new(&hash) else {
            return false;
        };
        Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok()
    })
    .await
    .unwrap_or(false)
}

pub async fn verify_dummy_password(password: String) {
    let _ = verify_password(password, DUMMY_ARGON2_HASH.to_owned()).await;
}

pub fn hash_api_key(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

pub fn session_tag(session_id: &str) -> String {
    let digest = Sha256::digest(session_id.as_bytes());
    hex::encode(&digest[..8])
}

pub fn generate_app_key() -> String {
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    format!("base64:{}", base64::engine::general_purpose::STANDARD.encode(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn password_and_aead_and_kosync_roundtrip() {
        let keys = AppKeys::derive(&[7u8; 32], AppEnv::Testing).unwrap();

        let hash = hash_password("super-secret-pw".into(), keys.argon2_params.clone())
            .await
            .unwrap();
        assert!(verify_password("super-secret-pw".into(), hash.clone()).await);
        assert!(!verify_password("wrong-pw".into(), hash).await);

        let sealed = keys.encrypt_secret("hardcover-token-123").unwrap();
        assert!(sealed.starts_with("v1:"));
        assert_eq!(keys.decrypt_secret(&sealed).unwrap(), "hardcover-token-123");

        let ko_hash = keys.hash_kosync_secret("md5wirevalue").unwrap();
        assert!(keys.verify_kosync_secret("md5wirevalue", &ko_hash).unwrap());
        assert!(!keys.verify_kosync_secret("other", &ko_hash).unwrap());
    }
}
