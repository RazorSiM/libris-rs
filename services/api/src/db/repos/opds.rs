use sqlx::{PgPool, Row};

use crate::error::AppResult;

pub struct OpdsBookRow {
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub has_cover: bool,
    pub file_id: Option<String>,
}

pub async fn query_acquisition_books(
    pool: &PgPool,
    where_sql: &str,
    bind_val: Option<&str>,
    order_sql: &str,
) -> AppResult<Vec<OpdsBookRow>> {
    let sql = format!(
        "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                (b.cover_path IS NOT NULL) AS has_cover,
                (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
         FROM books b
         WHERE b.status = 'organized' AND ({where_sql})
         ORDER BY {order_sql}
         LIMIT 100"
    );
    let mut q = sqlx::query(&sql);
    if let Some(v) = bind_val {
        q = q.bind(v);
    }
    let rows = q.fetch_all(pool).await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(OpdsBookRow {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            author: row.try_get("author")?,
            description: row.try_get("description")?,
            has_cover: row.try_get("has_cover")?,
            file_id: row.try_get("file_id")?,
        });
    }
    Ok(out)
}

pub async fn list_distinct_genres(pool: &PgPool) -> AppResult<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT unnest(genres) AS genre FROM books WHERE status = 'organized' ORDER BY genre ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_distinct_series(pool: &PgPool) -> AppResult<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT series FROM books WHERE status = 'organized' AND series IS NOT NULL AND series <> '' ORDER BY series ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_distinct_languages(pool: &PgPool) -> AppResult<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT language FROM books WHERE status = 'organized' AND language IS NOT NULL ORDER BY language ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
