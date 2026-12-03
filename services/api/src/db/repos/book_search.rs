use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::AppResult;

pub struct SearchSuggestionRow {
    pub id: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub status: String,
    pub cover_url: Option<String>,
}

fn build_prefix_tsquery(raw: &str) -> Option<String> {
    let cleaned = raw.replace(['\'', '’'], "");
    let tokens: Vec<String> = cleaned
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_owned)
        .collect();

    let last = tokens.len().checked_sub(1)?;
    let query = tokens
        .into_iter()
        .enumerate()
        .map(|(i, tok)| if i == last { format!("{tok}:*") } else { tok })
        .collect::<Vec<_>>()
        .join(" & ");
    Some(query)
}

fn prefix_upper_bound(lower_prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = lower_prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next_u32 = if last as u32 == 0xD7FF { 0xE000 } else { last as u32 + 1 };
        if let Some(next) = char::from_u32(next_u32) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn map_rows(rows: Vec<sqlx::postgres::PgRow>) -> AppResult<Vec<SearchSuggestionRow>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(SearchSuggestionRow {
            id: row.try_get::<Uuid, _>("id")?.to_string(),
            title: row.try_get("title")?,
            author: row.try_get("author")?,
            status: row.try_get("status")?,
            cover_url: row.try_get("cover_url")?,
        });
    }
    Ok(out)
}

pub async fn query_title_prefix(
    pool: &PgPool,
    user_id: i64,
    is_admin: bool,
    term: &str,
    limit: i64,
) -> AppResult<Vec<SearchSuggestionRow>> {
    let lower_term = term.to_lowercase();
    let Some(upper_bound) = prefix_upper_bound(&lower_term) else {
        return Ok(Vec::new());
    };

    let rows = if is_admin {
        sqlx::query(
            "SELECT id, title, author, status::text AS status, cover_url
             FROM books
             WHERE status IN ('organized', 'review')
               AND lower(title) COLLATE \"C\" >= $1
               AND lower(title) COLLATE \"C\" < $2
             ORDER BY lower(title) COLLATE \"C\" ASC
             LIMIT $3",
        )
        .bind(&lower_term)
        .bind(&upper_bound)
        .bind(limit)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            "SELECT id, title, author, status::text AS status, cover_url
             FROM books
             WHERE (status = 'organized' OR (status = 'review' AND created_by = $3))
               AND lower(title) COLLATE \"C\" >= $1
               AND lower(title) COLLATE \"C\" < $2
             ORDER BY lower(title) COLLATE \"C\" ASC
             LIMIT $4",
        )
        .bind(&lower_term)
        .bind(&upper_bound)
        .bind(user_id)
        .bind(limit)
        .fetch_all(pool)
        .await?
    };

    map_rows(rows)
}

pub async fn query_fts(
    pool: &PgPool,
    user_id: i64,
    is_admin: bool,
    term: &str,
    limit: i64,
) -> AppResult<Vec<SearchSuggestionRow>> {
    let Some(tsquery) = build_prefix_tsquery(term) else {
        return Ok(Vec::new());
    };

    // MATERIALIZED prevents Postgres from inlining to_tsquery() into the generic plan's
    // recheck and sort nodes, avoiding ~20k redundant parses per query.
    let rows = if is_admin {
        sqlx::query(
            "WITH q AS MATERIALIZED (SELECT to_tsquery('english', $1) AS tsq)
             SELECT b.id, b.title, b.author, b.status::text AS status, b.cover_url
             FROM books b, q
             WHERE b.status IN ('organized', 'review')
               AND b.search_vector @@ q.tsq
             ORDER BY ts_rank(b.search_vector, q.tsq) DESC
             LIMIT $2",
        )
        .bind(&tsquery)
        .bind(limit)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            "WITH q AS MATERIALIZED (SELECT to_tsquery('english', $1) AS tsq)
             SELECT b.id, b.title, b.author, b.status::text AS status, b.cover_url
             FROM books b, q
             WHERE (b.status = 'organized' OR (b.status = 'review' AND b.created_by = $2))
               AND b.search_vector @@ q.tsq
             ORDER BY ts_rank(b.search_vector, q.tsq) DESC
             LIMIT $3",
        )
        .bind(&tsquery)
        .bind(user_id)
        .bind(limit)
        .fetch_all(pool)
        .await?
    };

    map_rows(rows)
}
