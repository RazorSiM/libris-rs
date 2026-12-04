use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::AppResult;

pub struct OpdsBookRow {
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub cover_path: Option<String>,
    pub file_id: Option<String>,
}

pub enum OpdsFilter<'a> {
    All,
    ById(Uuid),
    Genre(&'a str),
    Series(&'a str),
    Language(&'a str),
    Author(&'a str),
    Search { query: &'a str, like_query: String },
}

#[derive(Debug, Clone, Copy)]
pub enum OpdsSort {
    TitleAsc,
    ApprovedDesc,
    SeriesIndexAsc,
}

impl OpdsSort {
    fn order_sql(self) -> &'static str {
        match self {
            Self::TitleAsc => "b.title ASC NULLS LAST",
            Self::ApprovedDesc => "b.approved_at DESC NULLS LAST, b.created_at DESC",
            Self::SeriesIndexAsc => "b.series_index ASC NULLS LAST, b.title ASC NULLS LAST",
        }
    }
}

pub async fn query_acquisition_books(
    pool: &PgPool,
    filter: OpdsFilter<'_>,
    sort: OpdsSort,
) -> AppResult<Vec<OpdsBookRow>> {
    let order_sql = sort.order_sql();
    let rows = match filter {
        OpdsFilter::All => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized'
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).fetch_all(pool).await?
        }
        OpdsFilter::ById(id) => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized' AND b.id = $1
                 ORDER BY {order_sql}
                 LIMIT 1"
            );
            sqlx::query(&sql).bind(id).fetch_all(pool).await?
        }
        OpdsFilter::Genre(g) => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized' AND $1 = ANY(b.genres)
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).bind(g).fetch_all(pool).await?
        }
        OpdsFilter::Series(s) => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized' AND b.series = $1
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).bind(s).fetch_all(pool).await?
        }
        OpdsFilter::Language(l) => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized' AND b.language = $1
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).bind(l).fetch_all(pool).await?
        }
        OpdsFilter::Author(a) => {
            let sql = format!(
                "SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 WHERE b.status = 'organized' AND b.author = $1
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).bind(a).fetch_all(pool).await?
        }
        OpdsFilter::Search { query, like_query } => {
            let sql = format!(
                "WITH q AS MATERIALIZED (SELECT websearch_to_tsquery('english', $1) AS tsq)
                 SELECT b.id::text AS id, coalesce(b.title, 'Untitled') AS title, b.author, b.description,
                        b.cover_path,
                        (SELECT bf.id::text FROM book_files bf WHERE bf.book_id = b.id ORDER BY bf.created_at ASC LIMIT 1) AS file_id
                 FROM books b
                 CROSS JOIN q
                 WHERE b.status = 'organized'
                   AND (b.search_vector @@ q.tsq OR b.title ILIKE $2 ESCAPE '\\' OR b.author ILIKE $2 ESCAPE '\\')
                 ORDER BY {order_sql}
                 LIMIT 100"
            );
            sqlx::query(&sql).bind(query).bind(like_query).fetch_all(pool).await?
        }
    };

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(OpdsBookRow {
            id: row.try_get("id")?,
            title: row.try_get("title")?,
            author: row.try_get("author")?,
            description: row.try_get("description")?,
            cover_path: row.try_get("cover_path")?,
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
        "SELECT DISTINCT language FROM books WHERE status = 'organized' AND language IS NOT NULL AND language <> '' ORDER BY language ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
