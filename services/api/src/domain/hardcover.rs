use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use sqlx::{PgPool, Row};

use crate::crypto::AppKeys;
use crate::domain::epub::NormalizedMetadata;
use crate::domain::languages::normalize_language;
use crate::error::{AppError, AppResult};

const HARDCOVER_ENDPOINT: &str = "https://api.hardcover.app/v1/graphql";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardcoverSearchHit {
    pub book_id: i32,
    pub edition_id: Option<i32>,
    pub title: String,
    pub author: Option<String>,
    pub isbn_10: Option<String>,
    pub isbn_13: Option<String>,
    pub publisher: Option<String>,
    pub published_year: Option<i32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub page_count: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
    pub genres: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardcoverMe {
    pub id: i32,
    pub username: String,
}

#[derive(Debug, Clone)]
pub struct HardcoverEditionMatch {
    pub edition_id: i32,
    pub book_id: i32,
    pub pages: Option<i32>,
    pub series: Option<String>,
    pub series_index: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardcoverUserBookRead {
    pub id: i32,
    pub edition_id: Option<i32>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub progress_pages: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct HardcoverUserBook {
    pub user_book_id: Option<i32>,
    pub book_id: i32,
    pub status_id: i32,
    pub reads: Vec<HardcoverUserBookRead>,
}

impl From<HardcoverSearchHit> for NormalizedMetadata {
    fn from(h: HardcoverSearchHit) -> Self {
        Self {
            title: Some(h.title),
            author: h.author,
            isbn_10: h.isbn_10,
            isbn_13: h.isbn_13,
            publisher: h.publisher,
            published_year: h.published_year,
            language: normalize_language(h.language.as_deref()),
            description: h.description,
            cover_url: h.cover_url,
            page_count: h.page_count,
            series: h.series,
            series_index: h.series_index,
            genres: h.genres,
            tags: Vec::new(),
            hardcover_book_id: Some(h.book_id),
            hardcover_edition_id: h.edition_id,
        }
    }
}

static SHARED_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn shared_http_client() -> &'static reqwest::Client {
    SHARED_HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .user_agent("libris/1.0")
            .build()
            .expect("build shared Hardcover reqwest client")
    })
}

#[derive(Debug, Clone)]
pub struct HardcoverClient {
    client: reqwest::Client,
    endpoint: String,
}

impl Default for HardcoverClient {
    fn default() -> Self {
        Self::shared()
    }
}

impl HardcoverClient {
    pub fn shared() -> Self {
        Self {
            client: shared_http_client().clone(),
            endpoint: HARDCOVER_ENDPOINT.to_owned(),
        }
    }

    pub fn with_endpoint(endpoint: impl Into<String>) -> Self {
        Self {
            client: shared_http_client().clone(),
            endpoint: endpoint.into(),
        }
    }

    async fn graphql_post(&self, token: &str, query: &str, variables: Value) -> AppResult<Value> {
        let mut resp = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .json(&json!({
                "query": query,
                "variables": variables,
            }))
            .send()
            .await
            .map_err(|e| AppError::msg(format!("Hardcover request error: {e}")))?;

        const MAX_GRAPHQL_BYTES: usize = 10 * 1024 * 1024;
        let status = resp.status();
        if status.as_u16() == 429 {
            return Err(AppError::msg("Hardcover rate limited (429)"));
        }
        if !status.is_success() {
            return Err(AppError::msg(format!("Hardcover API error: {status}")));
        }
        if let Some(len) = resp.content_length()
            && len > MAX_GRAPHQL_BYTES as u64
        {
            return Err(AppError::msg("Hardcover response exceeds 10 MiB limit"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| AppError::msg(format!("Hardcover stream error: {e}")))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_GRAPHQL_BYTES {
                return Err(AppError::msg("Hardcover response exceeds 10 MiB limit"));
            }
            body.extend_from_slice(&chunk);
        }
        let payload: Value = serde_json::from_slice(&body)
            .map_err(|e| AppError::msg(format!("Hardcover JSON decode error: {e}")))?;
        if let Some(errors) = payload.get("errors").and_then(|e| e.as_array())
            && let Some(first) = errors.first()
        {
            let msg = first["message"].as_str().unwrap_or("GraphQL error");
            return Err(AppError::msg(format!("Hardcover GraphQL error: {msg}")));
        }
        Ok(payload)
    }

    pub async fn verify_token(&self, token: &str) -> AppResult<HardcoverMe> {
        let payload = self.graphql_post(token, "query { me { id username } }", json!({})).await?;
        let me = payload["data"]["me"]
            .as_array()
            .and_then(|a| a.first())
            .or_else(|| payload["data"]["me"].as_object().map(|_| &payload["data"]["me"]))
            .ok_or_else(|| AppError::msg("Hardcover returned empty me"))?;

        let id = me["id"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| AppError::msg("Hardcover me.id missing"))?;
        let username = me["username"].as_str().unwrap_or("hardcover").to_owned();
        Ok(HardcoverMe { id, username })
    }

    pub async fn find_edition_exact(
        &self,
        token: &str,
        isbn_13: Option<&str>,
        isbn_10: Option<&str>,
    ) -> AppResult<Option<HardcoverEditionMatch>> {
        let queries = [isbn_13.map(|v| ("isbn_13", v)), isbn_10.map(|v| ("isbn_10", v))];
        for (col, val) in queries.into_iter().flatten() {
            let gql = format!(
                "query FindEdition($isbn: String!) {{
                    editions(where: {{ {col}: {{ _eq: $isbn }} }}, limit: 1) {{
                        id
                        pages
                        book {{
                            id
                            featured_book_series {{ position series {{ name }} }}
                            book_series(limit: 1) {{ position series {{ name }} }}
                        }}
                    }}
                }}"
            );
            let payload = self.graphql_post(token, &gql, json!({ "isbn": val })).await?;
            if let Some(ed) = payload["data"]["editions"].as_array().and_then(|a| a.first())
                && let Some(edition_id) = ed["id"].as_i64().and_then(|v| i32::try_from(v).ok())
                && let Some(book_id) = ed["book"]["id"].as_i64().and_then(|v| i32::try_from(v).ok())
            {
                let pages = ed["pages"].as_i64().and_then(|v| i32::try_from(v).ok());
                let feat = &ed["book"]["featured_book_series"];
                let fallback = ed["book"]["book_series"].as_array().and_then(|a| a.first());
                let series = feat["series"]["name"]
                    .as_str()
                    .or_else(|| fallback.and_then(|f| f["series"]["name"].as_str()))
                    .map(ToOwned::to_owned);
                let series_index = feat["position"]
                    .as_f64()
                    .or_else(|| fallback.and_then(|f| f["position"].as_f64()))
                    .map(|v| v as f32);
                return Ok(Some(HardcoverEditionMatch {
                    edition_id,
                    book_id,
                    pages,
                    series,
                    series_index,
                }));
            }
        }
        Ok(None)
    }

    pub async fn get_edition_pages(&self, token: &str, edition_id: i32) -> AppResult<Option<i32>> {
        let gql = "query GetEditionPages($id: Int!) { editions(where: { id: { _eq: $id } }, limit: 1) { id pages } }";
        let payload = self.graphql_post(token, gql, json!({ "id": edition_id })).await?;
        Ok(payload["data"]["editions"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|ed| ed["pages"].as_i64())
            .and_then(|p| i32::try_from(p).ok()))
    }

    pub async fn get_user_books(&self, token: &str) -> AppResult<Vec<HardcoverUserBook>> {
        const MAX_USER_BOOK_PAGES: usize = 200;
        let gql = "query GetUserBooks($limit: Int!, $offset: Int!) { me { user_books(limit: $limit, offset: $offset, order_by: { id: asc }) { id book_id status_id user_book_reads(order_by: { id: desc }, limit: 10) { id edition_id started_at finished_at progress_pages } } } }";
        let limit = 100usize;
        let mut offset = 0usize;
        let mut out = Vec::new();
        for _page in 0..MAX_USER_BOOK_PAGES {
            let payload = self
                .graphql_post(token, gql, json!({ "limit": limit, "offset": offset }))
                .await?;
            let batch = payload["data"]["me"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|m| m["user_books"].as_array())
                .or_else(|| payload["data"]["me"]["user_books"].as_array())
                .ok_or_else(|| AppError::msg("Hardcover get_user_books returned missing user_books"))?;
            let batch_len = batch.len();
            for item in batch {
                if let (Some(book_id), Some(status_id)) = (
                    item["book_id"].as_i64().and_then(|v| i32::try_from(v).ok()),
                    item["status_id"].as_i64().and_then(|v| i32::try_from(v).ok()),
                ) {
                    let user_book_id = item["id"].as_i64().and_then(|v| i32::try_from(v).ok());
                    let reads = parse_user_book_reads(&item["user_book_reads"]);
                    out.push(HardcoverUserBook {
                        user_book_id,
                        book_id,
                        status_id,
                        reads,
                    });
                }
            }
            if batch_len < limit {
                break;
            }
            offset += limit;
        }
        Ok(out)
    }

    pub async fn get_user_book_reads(&self, token: &str, user_book_id: i32) -> AppResult<Vec<HardcoverUserBookRead>> {
        let gql = "query GetUserBookLatestRead($user_book_id: Int!) { user_book_reads(where: { user_book_id: { _eq: $user_book_id } }, order_by: { id: desc }, limit: 10) { id edition_id started_at finished_at progress_pages } }";
        let payload = self
            .graphql_post(token, gql, json!({ "user_book_id": user_book_id }))
            .await?;
        Ok(parse_user_book_reads(&payload["data"]["user_book_reads"]))
    }

    pub async fn upsert_user_book(&self, token: &str, book_id: i32, status_id: i32) -> AppResult<i32> {
        let gql =
            "mutation UpsertUserBook($object: UserBookCreateInput!) { insert_user_book(object: $object) { id error } }";
        let payload = self
            .graphql_post(
                token,
                gql,
                json!({ "object": { "book_id": book_id, "status_id": status_id } }),
            )
            .await?;
        let res = &payload["data"]["insert_user_book"];
        if let Some(err) = res["error"].as_str().filter(|s| !s.is_empty()) {
            return Err(AppError::msg(format!("Hardcover insert_user_book error: {err}")));
        }
        res["id"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| AppError::msg("Hardcover insert_user_book returned no id"))
    }

    pub async fn upsert_user_book_read(
        &self,
        token: &str,
        user_book_id: i32,
        edition_id: Option<i32>,
        progress_pages: Option<i32>,
        started_at: Option<&str>,
        finished_at: Option<&str>,
    ) -> AppResult<i32> {
        let gql = "mutation UpsertUserBookRead($user_book_id: Int!, $user_book_read: DatesReadInput!) { insert_user_book_read(user_book_id: $user_book_id, user_book_read: $user_book_read) { id } }";
        let input = build_read_input(edition_id, progress_pages, started_at, finished_at);
        let payload = self
            .graphql_post(
                token,
                gql,
                json!({ "user_book_id": user_book_id, "user_book_read": input }),
            )
            .await?;
        payload["data"]["insert_user_book_read"]["id"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| AppError::msg("Hardcover insert_user_book_read returned no id"))
    }

    pub async fn update_user_book_read(
        &self,
        token: &str,
        read_id: i32,
        edition_id: Option<i32>,
        progress_pages: Option<i32>,
        started_at: Option<&str>,
        finished_at: Option<&str>,
    ) -> AppResult<i32> {
        let gql = "mutation UpdateUserBookRead($id: Int!, $object: DatesReadInput!) { update_user_book_read(id: $id, object: $object) { id } }";
        let object = build_read_input(edition_id, progress_pages, started_at, finished_at);
        let payload = self
            .graphql_post(token, gql, json!({ "id": read_id, "object": object }))
            .await?;
        let res = &payload["data"]["update_user_book_read"];
        let ack_id = res["id"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| AppError::msg("Hardcover update_user_book_read did not acknowledge read id"))?;
        if ack_id != read_id {
            return Err(AppError::msg(format!(
                "Hardcover update_user_book_read acknowledged unexpected read id {ack_id} (expected {read_id})"
            )));
        }
        Ok(ack_id)
    }
}

fn parse_user_book_reads(val: &Value) -> Vec<HardcoverUserBookRead> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|r| {
            let id = r["id"].as_i64().and_then(|v| i32::try_from(v).ok())?;
            Some(HardcoverUserBookRead {
                id,
                edition_id: r["edition_id"].as_i64().and_then(|v| i32::try_from(v).ok()),
                started_at: r["started_at"].as_str().map(ToOwned::to_owned),
                finished_at: r["finished_at"].as_str().map(ToOwned::to_owned),
                progress_pages: r["progress_pages"].as_i64().and_then(|v| i32::try_from(v).ok()),
            })
        })
        .collect()
}

pub fn is_retryable_hardcover_error(err: &AppError) -> bool {
    match err {
        AppError::Sqlx(_) => true,
        AppError::Internal(msg) => {
            if msg.starts_with("Hardcover request error:")
                || msg.starts_with("Hardcover stream error:")
                || msg.contains("(429)")
                || msg.contains("did not acknowledge")
            {
                return true;
            }
            if let Some(code_str) = msg
                .strip_prefix("Hardcover API error: ")
                .and_then(|s| s.split_whitespace().next())
                && let Ok(code) = code_str.parse::<u16>()
            {
                return code == 408 || code == 429 || code >= 500;
            }
            false
        }
        _ => false,
    }
}

async fn graphql_post(token: &str, query: &str, variables: Value) -> AppResult<Value> {
    HardcoverClient::shared().graphql_post(token, query, variables).await
}

pub async fn verify_token(token: &str) -> AppResult<HardcoverMe> {
    HardcoverClient::shared().verify_token(token).await
}

pub async fn search_books(token: &str, query: &str, limit: usize) -> AppResult<Vec<HardcoverSearchHit>> {
    let gql = r#"
        query SearchBooks($query: String!, $perPage: Int!) {
            search(query: $query, query_type: "Book", per_page: $perPage, page: 1) {
                results
            }
        }
    "#;

    let payload = graphql_post(token, gql, json!({ "query": query, "perPage": limit })).await?;

    let hits = payload["data"]["search"]["results"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for hit in hits {
        let doc = &hit["document"];
        let Some(book_id) = doc["id"]
            .as_i64()
            .or_else(|| doc["id"].as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            .and_then(|v| i32::try_from(v).ok())
        else {
            continue;
        };
        let Some(title) = doc["title"].as_str().map(ToOwned::to_owned) else {
            continue;
        };
        let author = doc["author_names"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let isbns: Vec<String> = doc["isbns"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
            .unwrap_or_default();
        let isbn_13 = isbns.iter().find(|s| s.len() == 13).cloned();
        let isbn_10 = isbns.iter().find(|s| s.len() == 10).cloned();
        let genres: Vec<String> = doc["genres"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
            .unwrap_or_default();

        out.push(HardcoverSearchHit {
            book_id,
            edition_id: None,
            title,
            author,
            isbn_10,
            isbn_13,
            publisher: None,
            published_year: doc["release_year"].as_i64().and_then(|y| i32::try_from(y).ok()),
            language: None,
            description: doc["description"].as_str().map(ToOwned::to_owned),
            cover_url: doc["image"]["url"].as_str().map(ToOwned::to_owned),
            page_count: doc["pages"].as_i64().and_then(|p| i32::try_from(p).ok()),
            series: doc["featured_series"]["series"]["name"].as_str().map(ToOwned::to_owned),
            series_index: doc["featured_series"]["position"].as_f64().map(|p| p as f32),
            genres,
        });
    }

    Ok(out)
}

fn normalize_isbn_digits(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

pub async fn find_edition_by_isbn(
    token: &str,
    isbn_13: Option<&str>,
    isbn_10: Option<&str>,
) -> AppResult<Option<HardcoverSearchHit>> {
    for isbn in [isbn_13, isbn_10].into_iter().flatten() {
        let target = normalize_isbn_digits(isbn);
        if target.is_empty() {
            continue;
        }
        let hits = search_books(token, isbn, 5).await?;
        if let Some(matched) = hits.into_iter().find(|h| {
            h.isbn_13
                .as_deref()
                .is_some_and(|v| normalize_isbn_digits(v) == target)
                || h.isbn_10
                    .as_deref()
                    .is_some_and(|v| normalize_isbn_digits(v) == target)
        }) {
            return Ok(Some(matched));
        }
    }
    Ok(None)
}

pub async fn find_edition_exact(
    token: &str,
    isbn_13: Option<&str>,
    isbn_10: Option<&str>,
) -> AppResult<Option<HardcoverEditionMatch>> {
    HardcoverClient::shared()
        .find_edition_exact(token, isbn_13, isbn_10)
        .await
}

pub async fn get_edition_pages(token: &str, edition_id: i32) -> AppResult<Option<i32>> {
    HardcoverClient::shared().get_edition_pages(token, edition_id).await
}

pub async fn get_user_books(token: &str) -> AppResult<Vec<HardcoverUserBook>> {
    HardcoverClient::shared().get_user_books(token).await
}

pub async fn upsert_user_book(token: &str, book_id: i32, status_id: i32) -> AppResult<i32> {
    HardcoverClient::shared()
        .upsert_user_book(token, book_id, status_id)
        .await
}

fn build_read_input(
    edition_id: Option<i32>,
    progress_pages: Option<i32>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
) -> Value {
    let mut map = Map::new();
    if let Some(p) = progress_pages {
        map.insert("progress_pages".to_owned(), json!(p));
    }
    if let Some(eid) = edition_id {
        map.insert("edition_id".to_owned(), json!(eid));
    }
    if let Some(s) = started_at {
        map.insert("started_at".to_owned(), json!(s));
    }
    if let Some(f) = finished_at {
        map.insert("finished_at".to_owned(), json!(f));
    }
    Value::Object(map)
}

pub async fn upsert_user_book_read(
    token: &str,
    user_book_id: i32,
    edition_id: Option<i32>,
    progress_pages: Option<i32>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
) -> AppResult<i32> {
    HardcoverClient::shared()
        .upsert_user_book_read(token, user_book_id, edition_id, progress_pages, started_at, finished_at)
        .await
}

pub async fn update_user_book_read(
    token: &str,
    read_id: i32,
    edition_id: Option<i32>,
    progress_pages: Option<i32>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
) -> AppResult<i32> {
    HardcoverClient::shared()
        .update_user_book_read(token, read_id, edition_id, progress_pages, started_at, finished_at)
        .await
}

pub async fn get_admin_hardcover_token(pool: &PgPool, keys: &AppKeys) -> AppResult<Option<(i64, String)>> {
    let row = sqlx::query(
        "SELECT sc.user_id, sc.password_hash
         FROM service_credentials sc
         JOIN users u ON u.id = sc.user_id
         WHERE sc.service = 'hardcover' AND u.role = 'admin' AND u.banned = false
         ORDER BY u.id ASC
         LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let user_id: i64 = row.try_get("user_id")?;
    let sealed: String = row.try_get("password_hash")?;
    let token = keys.decrypt_secret(&sealed)?;
    Ok(Some((user_id, token)))
}

pub async fn get_user_hardcover_token(pool: &PgPool, keys: &AppKeys, user_id: i64) -> AppResult<Option<String>> {
    let row = sqlx::query(
        "SELECT password_hash FROM service_credentials
         WHERE service = 'hardcover' AND user_id = $1 LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let sealed: String = row.try_get("password_hash")?;
    let token = keys.decrypt_secret(&sealed)?;
    Ok(Some(token))
}
