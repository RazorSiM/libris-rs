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

#[derive(Debug, Clone)]
pub struct HardcoverUserBook {
    pub book_id: i32,
    pub status_id: i32,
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

async fn graphql_post(token: &str, query: &str, variables: Value) -> AppResult<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("libris/1.0")
        .build()
        .map_err(|e| AppError::msg(format!("Failed to build Hardcover HTTP client: {e}")))?;

    let resp = client
        .post(HARDCOVER_ENDPOINT)
        .bearer_auth(token)
        .json(&json!({
            "query": query,
            "variables": variables,
        }))
        .send()
        .await
        .map_err(|e| AppError::msg(format!("Hardcover request error: {e}")))?;

    let status = resp.status();
    if status.as_u16() == 429 {
        return Err(AppError::msg("Hardcover rate limited (429)"));
    }
    if !status.is_success() {
        return Err(AppError::msg(format!("Hardcover API error: {status}")));
    }
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| AppError::msg(format!("Hardcover JSON decode error: {e}")))?;
    if let Some(errors) = payload.get("errors").and_then(|e| e.as_array())
        && let Some(first) = errors.first()
    {
        let msg = first["message"].as_str().unwrap_or("GraphQL error");
        return Err(AppError::msg(format!("Hardcover GraphQL error: {msg}")));
    }
    Ok(payload)
}

pub async fn verify_token(token: &str) -> AppResult<HardcoverMe> {
    let payload = graphql_post(token, "query { me { id username } }", json!({})).await?;
    let me = payload["data"]["me"]
        .as_array()
        .and_then(|a| a.first())
        .or_else(|| payload["data"]["me"].as_object().map(|_| &payload["data"]["me"]))
        .ok_or_else(|| AppError::msg("Hardcover returned empty me"))?;

    let id = me["id"]
        .as_i64()
        .ok_or_else(|| AppError::msg("Hardcover me.id missing"))? as i32;
    let username = me["username"].as_str().unwrap_or("hardcover").to_owned();
    Ok(HardcoverMe { id, username })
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
        let Some(book_id) = doc["id"].as_i64().map(|v| v as i32) else {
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
            published_year: doc["release_year"].as_i64().map(|y| y as i32),
            language: None,
            description: doc["description"].as_str().map(ToOwned::to_owned),
            cover_url: doc["image"]["url"].as_str().map(ToOwned::to_owned),
            page_count: doc["pages"].as_i64().map(|p| p as i32),
            series: doc["featured_series"]["series"]["name"].as_str().map(ToOwned::to_owned),
            series_index: doc["featured_series"]["position"].as_f64().map(|p| p as f32),
            genres,
        });
    }

    Ok(out)
}

pub async fn find_edition_by_isbn(
    token: &str,
    isbn_13: Option<&str>,
    isbn_10: Option<&str>,
) -> AppResult<Option<HardcoverSearchHit>> {
    let Some(isbn) = isbn_13.or(isbn_10) else {
        return Ok(None);
    };
    let mut hits = search_books(token, isbn, 3).await?;
    Ok(hits.drain(..).next())
}

pub async fn find_edition_exact(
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
        let payload = graphql_post(token, &gql, json!({ "isbn": val })).await?;
        if let Some(ed) = payload["data"]["editions"].as_array().and_then(|a| a.first())
            && let Some(edition_id) = ed["id"].as_i64().map(|v| v as i32)
            && let Some(book_id) = ed["book"]["id"].as_i64().map(|v| v as i32)
        {
            let pages = ed["pages"].as_i64().map(|v| v as i32);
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

pub async fn get_edition_pages(token: &str, edition_id: i32) -> AppResult<Option<i32>> {
    let gql = "query GetEditionPages($id: Int!) { editions(where: { id: { _eq: $id } }, limit: 1) { id pages } }";
    let payload = graphql_post(token, gql, json!({ "id": edition_id })).await?;
    Ok(payload["data"]["editions"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|ed| ed["pages"].as_i64())
        .map(|p| p as i32))
}

pub async fn get_user_books(token: &str) -> AppResult<Vec<HardcoverUserBook>> {
    let gql = "query GetUserBooks($limit: Int!, $offset: Int!) { me { user_books(limit: $limit, offset: $offset) { book_id status_id } } }";
    let limit = 100usize;
    let mut offset = 0usize;
    let mut out = Vec::new();
    loop {
        let payload = graphql_post(token, gql, json!({ "limit": limit, "offset": offset })).await?;
        let batch = payload["data"]["me"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|m| m["user_books"].as_array())
            .or_else(|| payload["data"]["me"]["user_books"].as_array())
            .cloned()
            .unwrap_or_default();
        let batch_len = batch.len();
        for item in batch {
            if let (Some(book_id), Some(status_id)) = (item["book_id"].as_i64(), item["status_id"].as_i64()) {
                out.push(HardcoverUserBook {
                    book_id: book_id as i32,
                    status_id: status_id as i32,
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

pub async fn upsert_user_book(token: &str, book_id: i32, status_id: i32) -> AppResult<i32> {
    let gql =
        "mutation UpsertUserBook($object: UserBookCreateInput!) { insert_user_book(object: $object) { id error } }";
    let payload = graphql_post(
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
        .map(|v| v as i32)
        .ok_or_else(|| AppError::msg("Hardcover insert_user_book returned no id"))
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
    let gql = "mutation UpsertUserBookRead($user_book_id: Int!, $user_book_read: DatesReadInput!) { insert_user_book_read(user_book_id: $user_book_id, user_book_read: $user_book_read) { id } }";
    let input = build_read_input(edition_id, progress_pages, started_at, finished_at);
    let payload = graphql_post(
        token,
        gql,
        json!({ "user_book_id": user_book_id, "user_book_read": input }),
    )
    .await?;
    payload["data"]["insert_user_book_read"]["id"]
        .as_i64()
        .map(|v| v as i32)
        .ok_or_else(|| AppError::msg("Hardcover insert_user_book_read returned no id"))
}

pub async fn update_user_book_read(
    token: &str,
    read_id: i32,
    edition_id: Option<i32>,
    progress_pages: Option<i32>,
    started_at: Option<&str>,
    finished_at: Option<&str>,
) -> AppResult<()> {
    let gql = "mutation UpdateUserBookRead($id: Int!, $object: DatesReadInput!) { update_user_book_read(id: $id, object: $object) { id } }";
    let object = build_read_input(edition_id, progress_pages, started_at, finished_at);
    graphql_post(token, gql, json!({ "id": read_id, "object": object })).await?;
    Ok(())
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
