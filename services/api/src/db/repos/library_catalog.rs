use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::db::repos::books::{BOOK_SELECT_COLS, attach_files_to_books};
use crate::db::repos::escape_like;
use crate::error::AppResult;
use crate::http::dto::book_dto::{BookDto, UploaderDto};

#[derive(Debug, Clone, Copy)]
pub enum InboxSort {
    CreatedDesc,
    CreatedAsc,
    TitleAsc,
    TitleDesc,
}

impl InboxSort {
    fn order_sql(self) -> &'static str {
        match self {
            Self::CreatedDesc => "b.created_at DESC",
            Self::CreatedAsc => "b.created_at ASC",
            Self::TitleAsc => "b.title ASC NULLS LAST, b.created_at DESC",
            Self::TitleDesc => "b.title DESC NULLS LAST, b.created_at DESC",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum LibrarySort {
    TitleAsc,
    TitleDesc,
    AuthorAsc,
    AuthorDesc,
    SeriesAsc,
    CreatedDesc,
    ApprovedDesc,
}

impl LibrarySort {
    fn order_sql(self) -> &'static str {
        match self {
            Self::TitleAsc => "b.title ASC NULLS LAST, b.created_at DESC",
            Self::TitleDesc => "b.title DESC NULLS LAST, b.created_at DESC",
            Self::AuthorAsc => "b.author ASC NULLS LAST, b.title ASC NULLS LAST",
            Self::AuthorDesc => "b.author DESC NULLS LAST, b.title ASC NULLS LAST",
            Self::SeriesAsc => "b.series ASC NULLS LAST, b.series_index ASC NULLS LAST, b.title ASC NULLS LAST",
            Self::CreatedDesc => "b.created_at ASC",
            Self::ApprovedDesc => "b.created_at DESC",
        }
    }
}

pub async fn list_inbox(
    pool: &PgPool,
    is_admin: bool,
    user_id: i64,
    search: Option<&str>,
    sort: InboxSort,
    limit: i64,
    offset: i64,
) -> AppResult<(Vec<BookDto>, i64)> {
    let like_search = search.map(|s| format!("%{}%", escape_like(s)));
    let order_clause = sort.order_sql();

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
    pub sort: LibrarySort,
    pub limit: i64,
    pub offset: i64,
}

fn push_library_filters<'a>(
    qb: &mut QueryBuilder<'a, Postgres>,
    f: &LibraryFilters<'a>,
    ilike_search: Option<&'a str>,
) {
    qb.push("b.status = 'organized'");
    if f.search.is_some()
        && let Some(ilike) = ilike_search
    {
        qb.push(" AND (b.search_vector @@ q.tsq OR b.title ILIKE ")
            .push_bind(ilike)
            .push(" ESCAPE '\\' OR b.author ILIKE ")
            .push_bind(ilike)
            .push(" ESCAPE '\\')");
    }
    if let Some(author) = f.author {
        qb.push(" AND b.author = ").push_bind(author);
    }
    if let Some(genre) = f.genre {
        qb.push(" AND ").push_bind(genre).push(" = ANY(b.genres)");
    }
    if let Some(language) = f.language {
        qb.push(" AND b.language = ").push_bind(language);
    }
    if let Some(series) = f.series {
        qb.push(" AND b.series = ").push_bind(series);
    }
    if let Some(uploader) = f.uploader {
        qb.push(" AND b.created_by = ").push_bind(uploader);
    }
}

pub async fn list_library(pool: &PgPool, f: LibraryFilters<'_>) -> AppResult<(Vec<BookDto>, i64)> {
    let order_clause = f.sort.order_sql();
    let ilike_search = f.search.map(|s| format!("%{}%", escape_like(s)));

    let mut count_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    if let Some(search) = f.search {
        count_qb
            .push("WITH q AS MATERIALIZED (SELECT websearch_to_tsquery('english', ")
            .push_bind(search)
            .push(") AS tsq) SELECT count(*) FROM books b CROSS JOIN q WHERE ");
    } else {
        count_qb.push("SELECT count(*) FROM books b WHERE ");
    }
    push_library_filters(&mut count_qb, &f, ilike_search.as_deref());

    let mut list_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    if let Some(search) = f.search {
        list_qb
            .push("WITH q AS MATERIALIZED (SELECT websearch_to_tsquery('english', ")
            .push_bind(search)
            .push(") AS tsq) SELECT ")
            .push(BOOK_SELECT_COLS)
            .push(" FROM books b JOIN users u ON u.id = b.created_by CROSS JOIN q WHERE ");
    } else {
        list_qb
            .push("SELECT ")
            .push(BOOK_SELECT_COLS)
            .push(" FROM books b JOIN users u ON u.id = b.created_by WHERE ");
    }
    push_library_filters(&mut list_qb, &f, ilike_search.as_deref());
    list_qb
        .push(" ORDER BY ")
        .push(order_clause)
        .push(" LIMIT ")
        .push_bind(f.limit)
        .push(" OFFSET ")
        .push_bind(f.offset);

    let count_fut = count_qb.build_query_scalar::<i64>().fetch_one(pool);
    let list_fut = list_qb.build().fetch_all(pool);
    let (total, rows) = tokio::try_join!(count_fut, list_fut)?;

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

    let mut uploaders = Vec::with_capacity(uploader_rows.len());
    for r in uploader_rows {
        let id: i64 = r.try_get("id")?;
        let label: String = r.try_get("name")?;
        uploaders.push(UploaderDto {
            id: id.to_string(),
            label,
        });
    }

    Ok((authors, genres, languages, series, uploaders))
}

pub async fn list_sync_batch(
    pool: &PgPool,
    cursor: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> AppResult<(Vec<BookDto>, Option<(DateTime<Utc>, Uuid)>)> {
    let sql = format!(
        "SELECT {BOOK_SELECT_COLS}, b.updated_at AS raw_updated_at, b.id AS raw_id
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.status = 'organized'
           AND ($1::timestamptz IS NULL OR (b.updated_at, b.id) < ($1, $2))
         ORDER BY b.updated_at DESC, b.id DESC
         LIMIT $3"
    );
    let rows = sqlx::query(&sql)
        .bind(cursor.map(|(ts, _)| ts))
        .bind(cursor.map(|(_, id)| id))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    let mut books = Vec::with_capacity(rows.len());
    let mut last_cursor = None;
    for row in &rows {
        books.push(BookDto::from_row(row)?);
    }
    if let Some(last) = rows.last() {
        let ts: DateTime<Utc> = last.try_get("raw_updated_at")?;
        let id: Uuid = last.try_get("raw_id")?;
        last_cursor = Some((ts, id));
    }
    Ok((books, last_cursor))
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
