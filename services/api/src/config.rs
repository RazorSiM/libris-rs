use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use ipnet::IpNet;

use crate::error::AppError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppEnv {
    Local,
    Testing,
    Production,
}

impl AppEnv {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "production" | "prod" => Ok(Self::Production),
            "testing" | "test" => Ok(Self::Testing),
            "local" | "development" | "dev" => Ok(Self::Local),
            other => Err(AppError::Internal(format!(
                "Invalid APP_ENV value `{other}` (expected local, testing, or production)"
            ))),
        }
    }

    pub fn is_production(self) -> bool {
        matches!(self, Self::Production)
    }

    pub fn is_testing(self) -> bool {
        matches!(self, Self::Testing)
    }
}

#[derive(Clone)]
pub struct AppConfig {
    pub app_name: String,
    pub app_env: AppEnv,
    pub app_debug: bool,
    pub app_url: String,
    pub app_host: String,
    pub app_port: u16,
    pub master_key: [u8; 32],
    pub database_url: String,
    pub db_max_connections: u32,
    pub db_statement_timeout_secs: u64,
    pub shutdown_drain_timeout_secs: u64,
    pub session_lifetime: Duration,
    pub session_cookie_secure: bool,
    pub public_path: String,
    pub inbox_path: String,
    pub library_path: String,
    pub cover_fetch_allowlist: String,
    pub docs_url: String,
    pub trust_proxy_headers: bool,
    pub trusted_proxies: Vec<IpNet>,
    pub cors_allowed_origins: Vec<String>,
    pub log_level: String,
}

impl AppConfig {
    pub fn from_env() -> Result<Self, AppError> {
        let _ = dotenvy::dotenv();

        let app_name = env_or("APP_NAME", "Libris");
        let app_env = AppEnv::parse(&env_or("APP_ENV", "local"))?;
        let app_debug = env_bool("APP_DEBUG", !app_env.is_production());
        let app_url = env_or("APP_URL", "http://127.0.0.1:3000");
        let app_host = env_or("APP_HOST", "0.0.0.0");
        let app_port: u16 = std::env::var("APP_PORT")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(3000);

        let master_key = parse_master_key(std::env::var("APP_KEY").ok().as_deref(), app_env)?;
        let database_url = resolve_database_url()?;
        let db_max_connections: u32 = std::env::var("DB_MAX_CONNECTIONS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(20);
        let db_statement_timeout_secs: u64 = std::env::var("DB_STATEMENT_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(30);
        let shutdown_drain_timeout_secs: u64 = std::env::var("SHUTDOWN_DRAIN_TIMEOUT_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(20);

        let session_lifetime_mins: u64 = std::env::var("SESSION_LIFETIME")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(120)
            .clamp(1, 525_600);
        let session_lifetime = Duration::from_secs(session_lifetime_mins.saturating_mul(60));

        let default_secure = app_env.is_production() && app_url.to_ascii_lowercase().starts_with("https://");
        let session_cookie_secure = env_bool("SESSION_COOKIE_SECURE", default_secure);

        let public_path = env_or("LIBRIS_PUBLIC_PATH", "./public");
        let inbox_path = env_or("LIBRIS_INBOX_PATH", "./tmp/inbox");
        let library_path = env_or("LIBRIS_LIBRARY_PATH", "./tmp/library");
        let cover_fetch_allowlist = env_or("LIBRIS_COVER_FETCH_ALLOWLIST", "");
        let docs_url = env_or("LIBRIS_DOCS_URL", "https://docs.libris.raz.wtf");

        let trust_proxy_headers = env_bool("TRUST_PROXY_HEADERS", false);
        let trusted_proxies = parse_trusted_proxies(&env_or("TRUSTED_PROXIES", ""))?;
        let cors_allowed_origins = parse_cors_allowed_origins(&env_or("CORS_ALLOWED_ORIGINS", ""))?;

        let log_level = env_or("LOG_LEVEL", "info");

        Ok(Self {
            app_name,
            app_env,
            app_debug,
            app_url,
            app_host,
            app_port,
            master_key,
            database_url,
            db_max_connections,
            db_statement_timeout_secs,
            shutdown_drain_timeout_secs,
            session_lifetime,
            session_cookie_secure,
            public_path,
            inbox_path,
            library_path,
            cover_fetch_allowlist,
            docs_url,
            trust_proxy_headers,
            trusted_proxies,
            cors_allowed_origins,
            log_level,
        })
    }

    pub fn docs_disabled(&self) -> bool {
        self.app_env.is_production() && !self.app_debug
    }
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("app_name", &self.app_name)
            .field("app_env", &self.app_env)
            .field("app_debug", &self.app_debug)
            .field("app_url", &self.app_url)
            .field("app_host", &self.app_host)
            .field("app_port", &self.app_port)
            .field("master_key", &"[REDACTED]")
            .field("database_url", &redact_database_url(&self.database_url))
            .field("db_max_connections", &self.db_max_connections)
            .field("db_statement_timeout_secs", &self.db_statement_timeout_secs)
            .field("shutdown_drain_timeout_secs", &self.shutdown_drain_timeout_secs)
            .field("session_lifetime", &self.session_lifetime)
            .field("session_cookie_secure", &self.session_cookie_secure)
            .field("public_path", &self.public_path)
            .field("inbox_path", &self.inbox_path)
            .field("library_path", &self.library_path)
            .field("cover_fetch_allowlist", &self.cover_fetch_allowlist)
            .field("docs_url", &self.docs_url)
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("log_level", &self.log_level)
            .finish()
    }
}

fn redact_database_url(raw: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(raw) {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("***"));
        }
        return parsed.to_string();
    }
    "[REDACTED]".to_owned()
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

pub fn parse_master_key(raw: Option<&str>, app_env: AppEnv) -> Result<[u8; 32], AppError> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    let Some(val) = trimmed else {
        if app_env.is_production() {
            return Err(AppError::Internal(
                "APP_KEY must be set to a 32-byte key in production (run `api key-generate`)".into(),
            ));
        }
        // Deterministic dev/testing fallback key when APP_KEY is unset outside production.
        return Ok(*b"libris-dev-master-key-32-bytes!!");
    };

    if let Some(b64) = val.strip_prefix("base64:") {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| AppError::Internal(format!("Invalid base64 APP_KEY: {e}")))?;
        return decoded
            .try_into()
            .map_err(|_| AppError::Internal("APP_KEY base64 payload must decode to exactly 32 bytes".into()));
    }

    if val.len() == 64 && val.chars().all(|c| c.is_ascii_hexdigit()) {
        let decoded = hex::decode(val).map_err(|e| AppError::Internal(format!("Invalid hex APP_KEY: {e}")))?;
        return decoded
            .try_into()
            .map_err(|_| AppError::Internal("APP_KEY hex payload must decode to 32 bytes".into()));
    }

    if val.len() == 32 {
        let bytes: [u8; 32] = val.as_bytes().try_into().expect("length checked");
        return Ok(bytes);
    }

    Err(AppError::Internal(
        "APP_KEY must be `base64:<32-byte-key>`, 64 hex chars, or 32 raw bytes".into(),
    ))
}

fn resolve_database_url() -> Result<String, AppError> {
    if let Ok(url) = std::env::var("DATABASE_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }

    let host = env_or("DB_HOST", "127.0.0.1");
    let port: u16 = env_or("DB_PORT", "5432")
        .parse()
        .map_err(|_| AppError::Internal("Invalid DB_PORT".into()))?;
    let db = env_or("DB_DATABASE", "libris");
    let user = env_or("DB_USERNAME", "libris");
    let pass = std::env::var("DB_PASSWORD").unwrap_or_default();

    let mut parsed =
        url::Url::parse("postgres://localhost").map_err(|e| AppError::Internal(format!("Invalid base DB URL: {e}")))?;
    parsed
        .set_host(Some(&host))
        .map_err(|_| AppError::Internal("Invalid DB_HOST".into()))?;
    parsed
        .set_port(Some(port))
        .map_err(|_| AppError::Internal("Invalid DB_PORT".into()))?;
    parsed
        .set_username(&user)
        .map_err(|_| AppError::Internal("Invalid DB_USERNAME".into()))?;
    if !pass.is_empty() {
        parsed
            .set_password(Some(&pass))
            .map_err(|_| AppError::Internal("Invalid DB_PASSWORD".into()))?;
    }
    parsed.set_path(&format!("/{db}"));
    Ok(parsed.to_string())
}

fn parse_cors_allowed_origins(raw: &str) -> Result<Vec<String>, AppError> {
    let mut out = Vec::new();
    for part in raw
        .split(',')
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        if part == "*" {
            return Err(AppError::Internal(
                "CORS_ALLOWED_ORIGINS cannot contain wildcard `*`".into(),
            ));
        }
        let parsed = url::Url::parse(part)
            .map_err(|e| AppError::Internal(format!("Invalid CORS_ALLOWED_ORIGINS entry `{part}`: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(AppError::Internal(format!(
                "Invalid CORS_ALLOWED_ORIGINS entry `{part}` (must be http/https origin)"
            )));
        }
        axum::http::HeaderValue::from_str(part)
            .map_err(|e| AppError::Internal(format!("Invalid CORS_ALLOWED_ORIGINS header `{part}`: {e}")))?;
        out.push(part.to_owned());
    }
    Ok(out)
}

fn parse_trusted_proxies(raw: &str) -> Result<Vec<IpNet>, AppError> {
    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(net) = part.parse::<IpNet>() {
            out.push(net);
        } else if let Ok(ip) = part.parse::<IpAddr>() {
            out.push(IpNet::from(ip));
        } else {
            return Err(AppError::Internal(format!("Invalid TRUSTED_PROXIES entry: {part}")));
        }
    }
    Ok(out)
}
