use sqlx::{PgPool, Row};

use crate::db::repos::books::{BOOK_SELECT_COLS, attach_files_to_books};
use crate::db::repos::escape_like;
use crate::error::AppResult;
use crate::http::dto::book_dto::{BookDto, UploaderDto};

pub async fn list_inbox(
    pool: &PgPool,
    is_admin: bool,
    user_id: i64,
    search: Option<&str>,
    order_clause: &str,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<BookDto>, i64)> {
    let like_search = search.map(|s| format!("%{}%", escape_like(s)));

    let count_fut = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)
         FROM books b
         WHERE b.status IN ('inbox', 'review')
           AND ($1 OR b.created_by = $2)
           AND ($3::text IS NULL OR b.title ILIKE $3 ESCAPE '\\' OR b.author ILIKE $3 ESCAPE '\\')",
    )
    .bind(is_admin)
    .bind(user_id)
    .bind(&like_search)
    .fetch_one(pool);

    let list_sql = format!(
        "SELECT {BOOK_SELECT_COLS}
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.status IN ('inbox', 'review')
           AND ($1 OR b.created_by = $2)
           AND ($3::text IS NULL OR b.title ILIKE $3 ESCAPE '\\' OR b.author ILIKE $3 ESCAPE '\\')
         ORDER BY {order_clause}
         LIMIT $4 OFFSET $5"
    );
    let list_fut = sqlx::query(&list_sql)
        .bind(is_admin)
        .bind(user_id)
        .bind(&like_search)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool);

    let (total, rows) = tokio::try_join!(count_fut, list_fut)?;
    let mut data = Vec::with_capacity(rows.len());
    for row in rows {
        data.push(BookDto::from_row(&row)?);
    }
    attach_files_to_books(pool, &mut data).await?;
    Ok((data, total))
}

pub async fn count_inbox(pool: &PgPool, is_admin: bool, user_id: i64) -> AppResult<i64> {
    let cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM books
         WHERE status IN ('inbox', 'review') AND ($1 OR created_by = $2)",
    )
    .bind(is_admin)
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(cnt)
}

pub async fn list_inbox_processing_ids(pool: &PgPool, is_admin: bool, user_id: i64) -> AppResult<Vec<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id::text
         FROM books
         WHERE status = 'inbox' AND ($1 OR created_by = $2)
         ORDER BY created_at DESC",
    )
    .bind(is_admin)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

pub struct LibraryFilters<'a> {
    pub search: Option<&'a str>,
    pub author: Option<&'a str>,
    pub genre: Option<&'a str>,
    pub language: Option<&'a str>,
    pub series: Option<&'a str>,
    pub uploader: Option<i64>,
    pub order_clause: &'a str,
    pub limit: i64,
    pub offset: i64,
}

pub async fn list_library(pool: &PgPool, f: LibraryFilters<'_>) -> AppResult<(Vec<BookDto>, i64)> {
    let has_filters = f.search.is_some()
        || f.author.is_some()
        || f.genre.is_some()
        || f.language.is_some()
        || f.series.is_some()
        || f.uploader.is_some();

    let (total, rows) = if !has_filters {
        let count_fut =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM books b WHERE b.status = 'organized'").fetch_one(pool);
        let list_sql = format!(
            "SELECT {BOOK_SELECT_COLS}
             FROM books b
             JOIN users u ON u.id = b.created_by
             WHERE b.status = 'organized'
             ORDER BY {}
             LIMIT $1 OFFSET $2",
            f.order_clause
        );
        let list_fut = sqlx::query(&list_sql).bind(f.limit).bind(f.offset).fetch_all(pool);
        tokio::try_join!(count_fut, list_fut)?
    } else {
        let ilike_search = f.search.map(|s| format!("%{}%", escape_like(s)));
        let where_sql = "
            b.status = 'organized'
            AND ($1::text IS NULL OR b.search_vector @@ websearch_to_tsquery('english', $1)
                 OR b.title ILIKE $2 ESCAPE '\\' OR b.author ILIKE $2 ESCAPE '\\')
            AND ($3::text IS NULL OR b.author = $3)
            AND ($4::text IS NULL OR $4 = ANY(b.genres))
            AND ($5::text IS NULL OR b.language = $5)
            AND ($6::text IS NULL OR b.series = $6)
            AND ($7::bigint IS NULL OR b.created_by = $7)
        ";

        let count_sql = format!("SELECT count(*) FROM books b WHERE {where_sql}");
        let count_fut = sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(f.search)
            .bind(&ilike_search)
            .bind(f.author)
            .bind(f.genre)
            .bind(f.language)
            .bind(f.series)
            .bind(f.uploader)
            .fetch_one(pool);

        let list_sql = format!(
            "SELECT {BOOK_SELECT_COLS}
             FROM books b
             JOIN users u ON u.id = b.created_by
             WHERE {where_sql}
             ORDER BY {}
             LIMIT $8 OFFSET $9",
            f.order_clause
        );
        let list_fut = sqlx::query(&list_sql)
            .bind(f.search)
            .bind(&ilike_search)
            .bind(f.author)
            .bind(f.genre)
            .bind(f.language)
            .bind(f.series)
            .bind(f.uploader)
            .bind(f.limit)
            .bind(f.offset)
            .fetch_all(pool);

        tokio::try_join!(count_fut, list_fut)?
    };

    let mut data = Vec::with_capacity(rows.len());
    for row in rows {
        data.push(BookDto::from_row(&row)?);
    }
    attach_files_to_books(pool, &mut data).await?;
    Ok((data, total))
}

pub async fn fetch_facets(
    pool: &PgPool,
) -> AppResult<(Vec<String>, Vec<String>, Vec<String>, Vec<String>, Vec<UploaderDto>)> {
    let (authors, genres, languages, series, uploader_rows) = tokio::try_join!(
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT author FROM books
             WHERE status = 'organized' AND author IS NOT NULL AND author <> ''
             ORDER BY author ASC",
        )
        .fetch_all(pool),
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT unnest(genres) AS genre FROM books
             WHERE status = 'organized'
             ORDER BY genre ASC",
        )
        .fetch_all(pool),
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT language FROM books
             WHERE status = 'organized' AND language IS NOT NULL AND language <> ''
             ORDER BY language ASC",
        )
        .fetch_all(pool),
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT series FROM books
             WHERE status = 'organized' AND series IS NOT NULL AND series <> ''
             ORDER BY series ASC",
        )
        .fetch_all(pool),
        sqlx::query(
            "SELECT DISTINCT u.id, u.name
             FROM books b
             JOIN users u ON u.id = b.created_by
             WHERE b.status = 'organized'
             ORDER BY u.name ASC",
        )
        .fetch_all(pool),
    )?;

    let uploaders = uploader_rows
        .into_iter()
        .filter_map(|r| {
            let id: i64 = r.try_get("id").ok()?;
            let label: String = r.try_get("name").ok()?;
            Some(UploaderDto {
                id: id.to_string(),
                label,
            })
        })
        .collect();

    Ok((authors, genres, languages, series, uploaders))
}

pub async fn list_sync_batch(pool: &PgPool, cursor: Option<&str>, limit: i64) -> AppResult<Vec<BookDto>> {
    let sql = format!(
        "SELECT {BOOK_SELECT_COLS}
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.status = 'organized'
           AND ($1::text IS NULL OR b.updated_at < $1::timestamptz)
         ORDER BY b.updated_at DESC
         LIMIT $2"
    );
    let rows = sqlx::query(&sql).bind(cursor).bind(limit).fetch_all(pool).await?;
    let mut books = Vec::with_capacity(rows.len());
    for row in rows {
        books.push(BookDto::from_row(&row)?);
    }
    Ok(books)
}

pub struct SeriesRow {
    pub name: String,
    pub book_count: i64,
    pub cover_book_id: Option<String>,
    pub cover_path_book_id: Option<String>,
    pub cover_url: Option<String>,
}

pub async fn list_series(pool: &PgPool, search: Option<&str>) -> AppResult<Vec<SeriesRow>> {
    let like_search = search.map(|s| format!("%{}%", escape_like(s)));
    let rows = sqlx::query(
        "SELECT series AS name,
                count(*) AS book_count,
                (array_agg(id::text ORDER BY series_index ASC NULLS LAST, created_at ASC))[1] AS cover_book_id,
                (array_agg(cover_url ORDER BY series_index ASC NULLS LAST, created_at ASC) FILTER (WHERE cover_url IS NOT NULL))[1] AS cover_url,
                (array_agg(id::text ORDER BY series_index ASC NULLS LAST, created_at ASC) FILTER (WHERE cover_path IS NOT NULL))[1] AS cover_path_book_id
         FROM books
         WHERE status = 'organized' AND series IS NOT NULL AND series <> ''
           AND ($1::text IS NULL OR series ILIKE $1 ESCAPE '\\')
         GROUP BY series
         ORDER BY series ASC",
    )
    .bind(like_search)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(SeriesRow {
            name: r.try_get("name")?,
            book_count: r.try_get("book_count")?,
            cover_book_id: r.try_get("cover_book_id")?,
            cover_path_book_id: r.try_get("cover_path_book_id")?,
            cover_url: r.try_get("cover_url")?,
        });
    }
    Ok(out)
}

pub async fn get_series_books(pool: &PgPool, name: &str) -> AppResult<Vec<BookDto>> {
    let sql = format!(
        "SELECT {BOOK_SELECT_COLS}
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.status = 'organized' AND b.series = $1
         ORDER BY b.series_index ASC NULLS LAST, b.title ASC NULLS LAST"
    );
    let rows = sqlx::query(&sql).bind(name).fetch_all(pool).await?;
    let mut books = Vec::with_capacity(rows.len());
    for row in rows {
        books.push(BookDto::from_row(&row)?);
    }
    attach_files_to_books(pool, &mut books).await?;
    Ok(books)
}
