#![allow(dead_code)]

use std::path::PathBuf;
use std::time::Duration;

use app::auth::extractors::SESSION_COOKIE_NAME;
use app::config::{AppConfig, AppEnv};
use app::crypto::hash_password;
use app::db::models::User;
use app::db::repos::users;
use app::http::build_router;
use app::state::AppState;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum_extra::extract::cookie::{Cookie, SignedCookieJar};
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

pub struct TestApp {
    pub pool: PgPool,
    pub state: AppState,
    pub router: Router,
    pub temp_root: PathBuf,
    pub inbox_dir: PathBuf,
    pub library_dir: PathBuf,
    pub public_dir: PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

impl TestApp {
    pub fn new(pool: PgPool) -> Self {
        let temp_root = std::env::temp_dir().join(format!("libris-test-{}", Uuid::new_v4()));
        let inbox_dir = temp_root.join("inbox");
        let library_dir = temp_root.join("library");
        let public_dir = temp_root.join("public");
        std::fs::create_dir_all(&inbox_dir).expect("create test inbox dir");
        std::fs::create_dir_all(&library_dir).expect("create test library dir");
        std::fs::create_dir_all(&public_dir).expect("create test public dir");

        let config = AppConfig {
            app_name: "Libris Test".to_owned(),
            app_env: AppEnv::Testing,
            app_debug: true,
            app_url: "http://127.0.0.1:3000".to_owned(),
            app_host: "127.0.0.1".to_owned(),
            app_port: 3000,
            master_key: *b"libris-test-master-key-32-bytes!",
            database_url: String::new(),
            db_max_connections: 10,
            db_statement_timeout_secs: 30,
            shutdown_drain_timeout_secs: 20,
            session_lifetime: Duration::from_secs(7200),
            session_cookie_secure: false,
            public_path: public_dir.to_string_lossy().into_owned(),
            inbox_path: inbox_dir.to_string_lossy().into_owned(),
            library_path: library_dir.to_string_lossy().into_owned(),
            cover_fetch_allowlist: String::new(),
            docs_url: "https://docs.libris.raz.wtf".to_owned(),
            trust_proxy_headers: false,
            trusted_proxies: Vec::new(),
            cors_allowed_origins: Vec::new(),
            log_level: "warn".to_owned(),
        };

        let state = AppState::new(pool.clone(), config).expect("create AppState");
        let router = build_router(state.clone());

        Self {
            pool,
            state,
            router,
            temp_root,
            inbox_dir,
            library_dir,
            public_dir,
        }
    }

    pub async fn create_user(&self, name: &str, email: &str, password: &str, role: &str, banned: bool) -> User {
        let hash = hash_password(password.to_owned(), self.state.keys.argon2_params.clone())
            .await
            .expect("hash test password");
        sqlx::query_as::<_, User>(
            "INSERT INTO users (name, email, password, role, banned)
             VALUES ($1, $2, $3, $4, $5)
             RETURNING *",
        )
        .bind(name)
        .bind(email.to_lowercase())
        .bind(hash)
        .bind(role)
        .bind(banned)
        .fetch_one(&self.pool)
        .await
        .expect("insert test user")
    }

    pub async fn create_reader(&self) -> User {
        let email = format!("reader-{}@example.com", Uuid::new_v4().simple());
        self.create_user("Reader", &email, "password", "user", false).await
    }

    pub async fn create_admin(&self) -> User {
        let email = format!("admin-{}@example.com", Uuid::new_v4().simple());
        self.create_user("Admin", &email, "password", "admin", false).await
    }

    pub fn cookie_for_sid(&self, sid: &str) -> String {
        let jar = SignedCookieJar::new(self.state.keys.cookie_key.clone());
        let jar = jar.add(Cookie::new(SESSION_COOKIE_NAME, sid.to_owned()));
        let resp = axum::response::IntoResponse::into_response(jar);
        resp.headers()
            .get(header::SET_COOKIE)
            .expect("set-cookie")
            .to_str()
            .expect("utf8 set-cookie")
            .split(';')
            .next()
            .expect("cookie pair")
            .to_owned()
    }

    pub async fn session_cookie_for(&self, user: &User) -> String {
        let sid = self
            .state
            .sessions
            .create(user.id, Some("127.0.0.1"), Some("test-agent"))
            .await
            .expect("create test session");
        self.cookie_for_sid(&sid)
    }

    pub async fn reload_user(&self, id: i64) -> User {
        users::find_by_id(&self.pool, id)
            .await
            .expect("query user")
            .expect("user exists")
    }

    pub fn get(&self, uri: impl AsRef<str>) -> TestRequest<'_> {
        TestRequest::new(self, Method::GET, uri.as_ref().to_owned())
    }

    pub fn post(&self, uri: impl AsRef<str>) -> TestRequest<'_> {
        TestRequest::new(self, Method::POST, uri.as_ref().to_owned())
    }

    pub fn put(&self, uri: impl AsRef<str>) -> TestRequest<'_> {
        TestRequest::new(self, Method::PUT, uri.as_ref().to_owned())
    }

    pub fn patch(&self, uri: impl AsRef<str>) -> TestRequest<'_> {
        TestRequest::new(self, Method::PATCH, uri.as_ref().to_owned())
    }

    pub fn delete(&self, uri: impl AsRef<str>) -> TestRequest<'_> {
        TestRequest::new(self, Method::DELETE, uri.as_ref().to_owned())
    }
}

pub struct TestRequest<'a> {
    app: &'a TestApp,
    method: Method,
    uri: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    acting_user: Option<User>,
}

impl<'a> TestRequest<'a> {
    fn new(app: &'a TestApp, method: Method, uri: String) -> Self {
        Self {
            app,
            method,
            uri,
            headers: Vec::new(),
            body: None,
            acting_user: None,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn cookie(self, cookie_pair: impl Into<String>) -> Self {
        self.header("cookie", cookie_pair.into())
    }

    pub fn json(mut self, value: Value) -> Self {
        self.headers
            .push(("content-type".to_owned(), "application/json".to_owned()));
        self.body = Some(serde_json::to_vec(&value).expect("serialize json"));
        self
    }

    pub fn acting_as(mut self, user: &User) -> Self {
        self.acting_user = Some(user.clone());
        self
    }

    pub async fn send(self) -> TestResponse {
        let mut builder = Request::builder().method(self.method).uri(&self.uri);
        for (k, v) in self.headers {
            builder = builder.header(
                HeaderName::try_from(k.as_str()).expect("valid header name"),
                HeaderValue::try_from(v.as_str()).expect("valid header value"),
            );
        }
        if let Some(user) = self.acting_user {
            let cookie = self.app.session_cookie_for(&user).await;
            builder = builder.header(header::COOKIE, cookie);
        }
        let body = Body::from(self.body.unwrap_or_default());
        let req = builder.body(body).expect("build request");
        let resp = self.app.router.clone().oneshot(req).await.expect("oneshot response");

        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect response body")
            .to_bytes()
            .to_vec();

        TestResponse { status, headers, bytes }
    }
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub bytes: Vec<u8>,
}

impl TestResponse {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or_else(|e| {
            panic!(
                "invalid JSON response ({}): {}\nbody: {}",
                self.status,
                e,
                String::from_utf8_lossy(&self.bytes)
            )
        })
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    pub fn assert_status(&self, code: u16) -> &Self {
        assert_eq!(
            self.status.as_u16(),
            code,
            "expected status {code}, got {} with body: {}",
            self.status,
            self.text()
        );
        self
    }

    pub fn assert_ok(&self) -> &Self {
        self.assert_status(200)
    }

    pub fn assert_created(&self) -> &Self {
        self.assert_status(201)
    }

    pub fn assert_unauthorized(&self) -> &Self {
        self.assert_status(401)
    }

    pub fn assert_forbidden(&self) -> &Self {
        self.assert_status(403)
    }

    pub fn assert_not_found(&self) -> &Self {
        self.assert_status(404)
    }

    pub fn assert_json(&self, expected: Value) -> &Self {
        let actual = self.json();
        assert_json_subset(&actual, &expected);
        self
    }
}

fn assert_json_subset(actual: &Value, expected: &Value) {
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            for (k, ev) in e {
                let av = a
                    .get(k)
                    .unwrap_or_else(|| panic!("missing key '{k}' in JSON: {actual}"));
                assert_json_subset(av, ev);
            }
        }
        _ => assert_eq!(actual, expected, "JSON mismatch: actual={actual}, expected={expected}"),
    }
}
