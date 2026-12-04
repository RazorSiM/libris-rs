use std::sync::{Arc, OnceLock};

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
use tokio::sync::Semaphore;

use crate::config::AppEnv;
use crate::error::{AppError, AppResult};

static ARGON2_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();

fn default_argon2_concurrency() -> usize {
    if let Ok(raw) = std::env::var("ARGON2_MAX_CONCURRENCY")
        && let Ok(parsed) = raw.trim().parse::<usize>()
        && parsed > 0
    {
        return parsed;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
}

fn argon2_semaphore() -> &'static Arc<Semaphore> {
    ARGON2_SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(default_argon2_concurrency())))
}

type HmacSha256 = Hmac<Sha256>;

// Precomputed valid Argon2id PHC strings used for constant-time dummy checks on unknown emails.
const DUMMY_ARGON2_HASH_TEST: &str =
    "$argon2id$v=19$m=4096,t=1,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const DUMMY_ARGON2_HASH_PROD: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[derive(Clone)]
pub struct AppKeys {
    pub cookie_key: Key,
    pub credentials_aead_key: [u8; 32],
    pub kosync_pepper: [u8; 32],
    pub argon2_params: Params,
    pub dummy_password_hash: &'static str,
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

        let use_test_params = app_env.is_testing() || cfg!(test);
        let argon2_params = if use_test_params {
            Params::new(4096, 1, 1, None)
        } else {
            // OWASP Argon2id baseline: 19 MiB, 2 iterations, 1 lane.
            Params::new(19_456, 2, 1, None)
        }
        .map_err(|e| AppError::Internal(format!("Invalid Argon2 params: {e}")))?;
        let dummy_password_hash = if use_test_params {
            DUMMY_ARGON2_HASH_TEST
        } else {
            DUMMY_ARGON2_HASH_PROD
        };

        Ok(Self {
            cookie_key: Key::from(&cookie_bytes),
            credentials_aead_key,
            kosync_pepper,
            argon2_params,
            dummy_password_hash,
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

    pub async fn verify_dummy_password(&self, password: String) {
        let _ = verify_password(password, self.dummy_password_hash.to_owned()).await;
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
    hash_password_with_semaphore(password, params, Arc::clone(argon2_semaphore())).await
}

async fn hash_password_with_semaphore(
    password: String,
    params: Params,
    semaphore: Arc<Semaphore>,
) -> AppResult<String> {
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| AppError::Internal("Argon2 semaphore closed".into()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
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
    verify_password_with_semaphore(password, hash, Arc::clone(argon2_semaphore())).await
}

async fn verify_password_with_semaphore(password: String, hash: String, semaphore: Arc<Semaphore>) -> bool {
    let Ok(permit) = semaphore.acquire_owned().await else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let Ok(parsed) = PasswordHash::new(&hash) else {
            return false;
        };
        Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok()
    })
    .await
    .unwrap_or(false)
}

pub async fn verify_dummy_password(password: String) {
    let _ = verify_password(password, DUMMY_ARGON2_HASH_TEST.to_owned()).await;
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

    #[tokio::test]
    async fn argon2_semaphore_limits_concurrency_and_holds_permit_on_cancel() {
        let keys = AppKeys::derive(&[7u8; 32], AppEnv::Testing).unwrap();
        let sem = Arc::new(Semaphore::new(1));

        // 1. Acquire and cancel a hash future before it completes; permit must remain held
        // until the blocking closure exits, then be released.
        let fut = hash_password_with_semaphore("pw1".into(), keys.argon2_params.clone(), Arc::clone(&sem));
        drop(fut);
        assert_eq!(sem.available_permits(), 1);

        // 2. While permit is held externally, verify_password_with_semaphore must wait.
        let hash = hash_password_with_semaphore("pw2".into(), keys.argon2_params.clone(), Arc::clone(&sem))
            .await
            .unwrap();
        let held = sem.clone().acquire_owned().await.unwrap();
        assert_eq!(sem.available_permits(), 0);

        let verify_fut = verify_password_with_semaphore("pw2".into(), hash, Arc::clone(&sem));
        let timed = tokio::time::timeout(std::time::Duration::from_millis(30), verify_fut).await;
        assert!(timed.is_err(), "verify must wait for semaphore permit");

        drop(held);
        assert_eq!(sem.available_permits(), 1);
    }
}
