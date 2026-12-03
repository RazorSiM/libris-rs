use std::path::Path;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde::Deserialize;
use uuid::Uuid;

use crate::auth::extractors::{ApiCaller, OpdsUser};
use crate::db::repos::{books as books_repo, escape_like, opds as opds_repo};
use crate::domain::paths::{assert_path_within_root, sanitize_filename};
use crate::error::{AppError, AppResult};
use crate::http::handlers::library::stream_epub_download;
use crate::state::AppState;

const OPDS_MIME_NAVIGATION: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
const OPDS_MIME_ACQUISITION: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";
const OPDS_MIME_OPENSEARCH: &str = "application/opensearchdescription+xml";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn percent_encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn base_url(headers: &HeaderMap, state: &AppState) -> String {
    if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let host = host.trim();
        if !host.is_empty() && !host.contains(['<', '>', '"', '\'', '&']) {
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|p| *p == "http" || *p == "https")
                .unwrap_or_else(|| {
                    if state.config.app_url.starts_with("https://") {
                        "https"
                    } else {
                        "http"
                    }
                });
            return format!("{proto}://{host}");
        }
    }
    state.config.app_url.trim_end_matches('/').to_owned()
}

fn wrap_feed(
    id: &str,
    title: &str,
    self_href: &str,
    start_href: &str,
    self_type: &str,
    extra_links: &str,
    entries: &[String],
) -> String {
    let entries_xml = entries.join("\n");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:dc="http://purl.org/dc/terms/" xmlns:opds="http://opds-spec.org/2010/catalog">
  <id>{id}</id>
  <title>{title}</title>
  <link rel="self" href="{self_href}" type="{self_type}"/>
  <link rel="start" href="{start}" type="{nav}"/>
{extra_links}
{entries_xml}
</feed>"#,
        id = xml_escape(id),
        title = xml_escape(title),
        self_href = xml_escape(self_href),
        self_type = xml_escape(self_type),
        start = xml_escape(start_href),
        nav = OPDS_MIME_NAVIGATION,
    )
}

fn nav_entry(id: &str, title: &str, summary: &str, href: &str, mime: &str) -> String {
    format!(
        r#"  <entry>
    <id>{id}</id>
    <title>{title}</title>
    <summary>{summary}</summary>
    <link rel="subsection" href="{href}" type="{mime}"/>
  </entry>"#,
        id = xml_escape(id),
        title = xml_escape(title),
        summary = xml_escape(summary),
        href = xml_escape(href),
        mime = xml_escape(mime),
    )
}

fn book_entry(
    base: &str,
    id: &str,
    title: &str,
    author: Option<&str>,
    summary: Option<&str>,
    has_cover: bool,
    file_id: Option<&str>,
) -> String {
    let author_xml = author
        .map(|a| format!("\n    <author><name>{}</name></author>", xml_escape(a)))
        .unwrap_or_default();
    let summary_xml = summary
        .map(|s| format!("\n    <summary>{}</summary>", xml_escape(s)))
        .unwrap_or_default();
    let cover_xml = if has_cover {
        format!(
            "\n    <link rel=\"http://opds-spec.org/image\" href=\"{}/opds/covers/{}\" type=\"image/jpeg\"/>",
            xml_escape(base),
            xml_escape(id)
        )
    } else {
        String::new()
    };
    let acq_xml = file_id
        .map(|fid| {
            format!(
                "\n    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}/opds/download/{}\" type=\"application/epub+zip\"/>",
                xml_escape(base),
                xml_escape(fid)
            )
        })
        .unwrap_or_default();

    format!(
        r#"  <entry>
    <id>urn:libris:book:{id}</id>
    <title>{title}</title>{author_xml}{summary_xml}{cover_xml}{acq_xml}
  </entry>"#,
        id = xml_escape(id),
        title = xml_escape(title),
    )
}

async fn cached_xml(
    state: &AppState,
    user_id: i64,
    base: &str,
    cache_path: &str,
    mime: &'static str,
    build: impl std::future::Future<Output = AppResult<String>>,
) -> AppResult<Response> {
    let key = state
        .cache
        .opds_cache_key(user_id, &format!("{base}{cache_path}"))
        .await;
    if let Some(cached) = state.cache.get_bytes(&key).await {
        return Ok(([(header::CONTENT_TYPE, mime)], cached).into_response());
    }
    let body = Bytes::from(build.await?);
    state.cache.put_bytes(key, body.clone()).await;
    Ok(([(header::CONTENT_TYPE, mime)], body).into_response())
}

async fn query_entries(
    state: &AppState,
    base: &str,
    where_sql: &str,
    bind_val: Option<&str>,
    order_sql: &str,
) -> AppResult<Vec<String>> {
    let rows = opds_repo::query_acquisition_books(&state.pool, where_sql, bind_val, order_sql).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            book_entry(
                base,
                &r.id,
                &r.title,
                r.author.as_deref(),
                r.description.as_deref(),
                r.has_cover,
                r.file_id.as_deref(),
            )
        })
        .collect())
}

pub async fn root(OpdsUser(user): OpdsUser, State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    cached_xml(&state, user.id, &base, "/opds", OPDS_MIME_NAVIGATION, async move {
        let entries = vec![
            nav_entry(
                "urn:libris:opds:new",
                "New Arrivals",
                "Recently added books",
                &format!("{b}/opds/new"),
                OPDS_MIME_ACQUISITION,
            ),
            nav_entry(
                "urn:libris:opds:books",
                "All Books",
                "Browse all books",
                &format!("{b}/opds/books"),
                OPDS_MIME_ACQUISITION,
            ),
            nav_entry(
                "urn:libris:opds:genres",
                "Genres",
                "Browse by genre",
                &format!("{b}/opds/genres"),
                OPDS_MIME_NAVIGATION,
            ),
            nav_entry(
                "urn:libris:opds:series",
                "Series",
                "Browse by series",
                &format!("{b}/opds/series"),
                OPDS_MIME_NAVIGATION,
            ),
            nav_entry(
                "urn:libris:opds:languages",
                "Languages",
                "Browse by language",
                &format!("{b}/opds/languages"),
                OPDS_MIME_NAVIGATION,
            ),
        ];
        let search_link = format!(
            "  <link rel=\"search\" type=\"{OPDS_MIME_OPENSEARCH}\" href=\"{}/opds/search\"/>",
            xml_escape(&b)
        );
        let root_href = format!("{b}/opds");
        Ok(wrap_feed(
            "urn:libris:opds:root",
            "Libris",
            &root_href,
            &root_href,
            OPDS_MIME_NAVIGATION,
            &search_link,
            &entries,
        ))
    })
    .await
}

pub async fn new_arrivals(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    cached_xml(&state, user.id, &base, "/opds/new", OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(
            &st,
            &b,
            "true",
            None,
            "b.approved_at DESC NULLS LAST, b.created_at DESC",
        )
        .await?;
        Ok(wrap_feed(
            "urn:libris:opds:new",
            "New Arrivals",
            &format!("{b}/opds/new"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn books(OpdsUser(user): OpdsUser, State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    cached_xml(
        &state,
        user.id,
        &base,
        "/opds/books",
        OPDS_MIME_ACQUISITION,
        async move {
            let entries = query_entries(&st, &b, "true", None, "b.title ASC NULLS LAST").await?;
            Ok(wrap_feed(
                "urn:libris:opds:books",
                "All Books",
                &format!("{b}/opds/books"),
                &format!("{b}/opds"),
                OPDS_MIME_ACQUISITION,
                "",
                &entries,
            ))
        },
    )
    .await
}

pub async fn book_detail(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let Ok(_) = Uuid::parse_str(&id) else {
        return Err(AppError::NotFound("Book not found".into()));
    };
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    let path_key = format!("/opds/books/{id}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(&st, &b, "b.id::text = $1", Some(&id), "b.created_at DESC").await?;
        Ok(wrap_feed(
            &format!("urn:libris:opds:book:{id}"),
            "Book",
            &format!("{b}/opds/books/{id}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn genres(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    cached_xml(
        &state,
        user.id,
        &base,
        "/opds/genres",
        OPDS_MIME_NAVIGATION,
        async move {
            let list = opds_repo::list_distinct_genres(&st.pool).await?;
            let entries: Vec<String> = list
                .into_iter()
                .map(|g| {
                    let enc = percent_encode_segment(&g);
                    nav_entry(
                        &format!("urn:libris:opds:genre:{g}"),
                        &g,
                        "Genre",
                        &format!("{b}/opds/genres/{enc}"),
                        OPDS_MIME_ACQUISITION,
                    )
                })
                .collect();
            Ok(wrap_feed(
                "urn:libris:opds:genres",
                "Genres",
                &format!("{b}/opds/genres"),
                &format!("{b}/opds"),
                OPDS_MIME_NAVIGATION,
                "",
                &entries,
            ))
        },
    )
    .await
}

pub async fn genre_books(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    let enc = percent_encode_segment(&slug);
    let path_key = format!("/opds/genres/{enc}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(&st, &b, "$1 = ANY(b.genres)", Some(&slug), "b.title ASC NULLS LAST").await?;
        Ok(wrap_feed(
            &format!("urn:libris:opds:genre:{slug}"),
            &slug,
            &format!("{b}/opds/genres/{enc}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn series_list(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    cached_xml(
        &state,
        user.id,
        &base,
        "/opds/series",
        OPDS_MIME_NAVIGATION,
        async move {
            let list = opds_repo::list_distinct_series(&st.pool).await?;
            let entries: Vec<String> = list
                .into_iter()
                .map(|s| {
                    let enc = percent_encode_segment(&s);
                    nav_entry(
                        &format!("urn:libris:opds:series:{s}"),
                        &s,
                        "Series",
                        &format!("{b}/opds/series/{enc}"),
                        OPDS_MIME_ACQUISITION,
                    )
                })
                .collect();
            Ok(wrap_feed(
                "urn:libris:opds:series",
                "Series",
                &format!("{b}/opds/series"),
                &format!("{b}/opds"),
                OPDS_MIME_NAVIGATION,
                "",
                &entries,
            ))
        },
    )
    .await
}

pub async fn series_books(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    let enc = percent_encode_segment(&name);
    let path_key = format!("/opds/series/{enc}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(&st, &b, "b.series = $1", Some(&name), "b.series_index ASC NULLS LAST").await?;
        Ok(wrap_feed(
            &format!("urn:libris:opds:series:{name}"),
            &name,
            &format!("{b}/opds/series/{enc}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn languages(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    cached_xml(
        &state,
        user.id,
        &base,
        "/opds/languages",
        OPDS_MIME_NAVIGATION,
        async move {
            let list = opds_repo::list_distinct_languages(&st.pool).await?;
            let entries: Vec<String> = list
                .into_iter()
                .map(|code| {
                    let enc = percent_encode_segment(&code);
                    nav_entry(
                        &format!("urn:libris:opds:lang:{code}"),
                        &code,
                        "Language",
                        &format!("{b}/opds/languages/{enc}"),
                        OPDS_MIME_ACQUISITION,
                    )
                })
                .collect();
            Ok(wrap_feed(
                "urn:libris:opds:languages",
                "Languages",
                &format!("{b}/opds/languages"),
                &format!("{b}/opds"),
                OPDS_MIME_NAVIGATION,
                "",
                &entries,
            ))
        },
    )
    .await
}

pub async fn language_books(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    AxumPath(code): AxumPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    let enc = percent_encode_segment(&code);
    let path_key = format!("/opds/languages/{enc}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(&st, &b, "b.language = $1", Some(&code), "b.title ASC NULLS LAST").await?;
        Ok(wrap_feed(
            &format!("urn:libris:opds:lang:{code}"),
            &code,
            &format!("{b}/opds/languages/{enc}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn author_books(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let b = base.clone();
    let st = state.clone();
    let enc = percent_encode_segment(&slug);
    let path_key = format!("/opds/authors/{enc}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let entries = query_entries(&st, &b, "b.author = $1", Some(&slug), "b.title ASC NULLS LAST").await?;
        Ok(wrap_feed(
            &format!("urn:libris:opds:author:{slug}"),
            &slug,
            &format!("{b}/opds/authors/{enc}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

#[derive(Debug, Deserialize)]
pub struct OpdsSearchQuery {
    pub q: Option<String>,
}

pub async fn search(
    OpdsUser(user): OpdsUser,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<OpdsSearchQuery>,
) -> AppResult<Response> {
    let base = base_url(&headers, &state);
    let trimmed = query.q.as_deref().map(str::trim).unwrap_or_default().to_owned();
    if trimmed.is_empty() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>Libris</ShortName>
  <Description>Search Libris library</Description>
  <Url type="{OPDS_MIME_ACQUISITION}" template="{}/opds/search?q={{searchTerms}}"/>
</OpenSearchDescription>"#,
            xml_escape(&base)
        );
        return Ok(([(header::CONTENT_TYPE, OPDS_MIME_OPENSEARCH)], xml).into_response());
    }

    let b = base.clone();
    let st = state.clone();
    let enc_q = percent_encode_segment(&trimmed);
    let path_key = format!("/opds/search?q={enc_q}");
    cached_xml(&state, user.id, &base, &path_key, OPDS_MIME_ACQUISITION, async move {
        let mut entries = query_entries(
            &st,
            &b,
            "b.search_vector @@ websearch_to_tsquery('english', $1)",
            Some(&trimmed),
            "b.title ASC NULLS LAST",
        )
        .await?;
        if entries.is_empty() {
            let escaped = escape_like(&trimmed);
            let like_term = format!("%{escaped}%");
            entries = query_entries(
                &st,
                &b,
                "b.title ILIKE $1 ESCAPE '\\' OR b.author ILIKE $1 ESCAPE '\\'",
                Some(&like_term),
                "b.title ASC NULLS LAST",
            )
            .await?;
        }
        Ok(wrap_feed(
            "urn:libris:opds:search",
            "Search Results",
            &format!("{b}/opds/search?q={enc_q}"),
            &format!("{b}/opds"),
            OPDS_MIME_ACQUISITION,
            "",
            &entries,
        ))
    })
    .await
}

pub async fn cover(OpdsUser(user): OpdsUser, state: State<AppState>, id: AxumPath<String>) -> AppResult<Response> {
    crate::http::handlers::library::cover(ApiCaller(user), state, id).await
}

pub async fn download(
    _user: OpdsUser,
    State(state): State<AppState>,
    AxumPath(file_id): AxumPath<String>,
) -> AppResult<Response> {
    let Ok(file_uuid) = Uuid::parse_str(&file_id) else {
        return Err(AppError::NotFound("File not found".into()));
    };
    let Some((storage_path_opt, original_name)) =
        books_repo::get_organized_file_for_download(&state.pool, file_uuid, None).await?
    else {
        return Err(AppError::NotFound("File not found".into()));
    };
    let Some(storage_path) = storage_path_opt else {
        return Err(AppError::NotFound("File not organized".into()));
    };

    let library_path = state.config.library_path.clone();
    let Ok(Ok(valid_path)) = tokio::task::spawn_blocking(move || {
        assert_path_within_root(Path::new(&library_path), Path::new(&storage_path))
    })
    .await
    else {
        return Err(AppError::NotFound("File not found".into()));
    };

    let safe_name = sanitize_filename(&original_name);
    stream_epub_download(&valid_path, &safe_name).await
}
