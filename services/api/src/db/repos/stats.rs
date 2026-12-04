use std::collections::{BTreeMap, HashMap};

use chrono::Datelike;
use sqlx::{PgPool, Row};

use crate::db::repos::books::BOOK_SELECT_COLS;
use crate::error::AppResult;
use crate::http::dto::book_dto::{BookDto, public_cover_url};

pub struct DashboardAgg {
    pub total_books: i64,
    pub total_authors: i64,
    pub inbox_count: i64,
    pub processing_count: i64,
    pub top_genre: Option<String>,
    pub total_file_size: i64,
    pub recently_added: Vec<BookDto>,
    pub currently_reading: Vec<CurrentlyReadingRow>,
    pub pipeline: HashMap<String, (i64, i64, i64, i64)>,
}

pub struct CurrentlyReadingRow {
    pub id: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub cover_path: Option<String>,
    pub percentage: f64,
    pub device: String,
    pub last_read: i64,
}

const PIPELINE_QUEUES: &[&str] = &[
    "book-detected",
    "book-parse-file",
    "book-fetch-metadata",
    "book-organize",
];

pub async fn fetch_dashboard(pool: &PgPool, user_id: i64, is_admin: bool) -> AppResult<DashboardAgg> {
    let agg_row = sqlx::query(
        "SELECT
            count(*) FILTER (WHERE status = 'organized') AS total_books,
            count(DISTINCT author) FILTER (WHERE status = 'organized' AND author IS NOT NULL AND author <> '') AS total_authors,
            count(*) FILTER (WHERE status IN ('inbox', 'review') AND ($1 OR created_by = $2)) AS inbox_count,
            count(*) FILTER (WHERE status = 'inbox' AND ($1 OR created_by = $2)) AS processing_count
         FROM books",
    )
    .bind(is_admin)
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    let total_books: i64 = agg_row.try_get("total_books")?;
    let total_authors: i64 = agg_row.try_get("total_authors")?;
    let inbox_count: i64 = agg_row.try_get("inbox_count")?;
    let processing_count: i64 = agg_row.try_get("processing_count")?;

    let total_file_size: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(bf.file_size), 0)::bigint
         FROM book_files bf
         JOIN books b ON b.id = bf.book_id
         WHERE b.status = 'organized'",
    )
    .fetch_one(pool)
    .await?;

    let top_genre: Option<String> = sqlx::query_scalar(
        "SELECT g AS genre
         FROM books, unnest(genres) AS g
         WHERE status = 'organized'
         GROUP BY g
         ORDER BY count(*) DESC
         LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    let recent_sql = format!(
        "SELECT {BOOK_SELECT_COLS}
         FROM books b
         JOIN users u ON u.id = b.created_by
         WHERE b.status = 'organized'
         ORDER BY b.approved_at DESC NULLS LAST, b.created_at DESC
         LIMIT 8"
    );
    let recent_rows = sqlx::query(&recent_sql).fetch_all(pool).await?;
    let mut recently_added = Vec::with_capacity(recent_rows.len());
    for r in recent_rows {
        recently_added.push(BookDto::from_row(&r)?);
    }

    let current_rows = sqlx::query(
        "WITH latest_prog AS (
            SELECT DISTINCT ON (rp.book_id)
                   rp.book_id,
                   rp.device,
                   rp.timestamp,
                   rp.updated_at
            FROM reading_progress rp
            WHERE rp.user_id = $1 AND rp.book_id IS NOT NULL
            ORDER BY rp.book_id, rp.updated_at DESC
         ),
         agg_prog AS (
            SELECT rp.book_id,
                   MAX(rp.percentage::float8) AS max_pct,
                   MAX(rp.updated_at) AS last_prog_at
            FROM reading_progress rp
            WHERE rp.user_id = $1 AND rp.book_id IS NOT NULL
            GROUP BY rp.book_id
         )
         SELECT b.id::text AS id,
                b.title,
                b.author,
                (b.cover_path IS NOT NULL) AS has_cover,
                COALESCE(ap.max_pct, 0)::float8 AS percentage,
                COALESCE(lp.device, 'Manual') AS device,
                COALESCE(lp.timestamp, EXTRACT(EPOCH FROM COALESCE(ra.updated_at, b.updated_at))::bigint) AS last_read
         FROM books b
         LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
         LEFT JOIN agg_prog ap ON ap.book_id = b.id
         LEFT JOIN latest_prog lp ON lp.book_id = b.id
         WHERE b.status = 'organized'
           AND (
               ra.manual_status = 'reading'
               OR (
                   ra.manual_status IS NULL
                   AND (
                       (
                           COALESCE(ap.max_pct, 0) > 0
                           AND COALESCE(ap.max_pct, 0) < 0.95
                           AND (ap.last_prog_at IS NULL OR ap.last_prog_at >= now() - interval '30 days')
                       )
                       OR (
                           COALESCE(ap.max_pct, 0) = 0
                           AND ra.external_status = 'reading'
                       )
                   )
               )
           )
         ORDER BY COALESCE(ap.last_prog_at, ra.updated_at, b.updated_at) DESC
         LIMIT 6",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut currently_reading = Vec::with_capacity(current_rows.len());
    for r in current_rows {
        let id: String = r.try_get("id")?;
        let has_cover: bool = r.try_get("has_cover")?;
        currently_reading.push(CurrentlyReadingRow {
            cover_path: public_cover_url(&id, "organized", has_cover),
            id,
            title: r.try_get("title")?,
            author: r.try_get("author")?,
            percentage: r.try_get("percentage")?,
            device: r.try_get("device")?,
            last_read: r.try_get("last_read")?,
        });
    }

    let mut pipeline = HashMap::new();
    if is_admin {
        let queues_vec: Vec<String> = PIPELINE_QUEUES.iter().map(|s| (*s).to_owned()).collect();
        let (q_rows, f_rows) = tokio::try_join!(
            sqlx::query(
                "SELECT queue,
                        count(*) FILTER (WHERE reserved_at IS NULL AND available_at <= now()) AS waiting,
                        count(*) FILTER (WHERE reserved_at IS NOT NULL) AS active,
                        count(*) FILTER (WHERE reserved_at IS NULL AND available_at > now()) AS delayed
                 FROM jobs
                 WHERE queue = ANY($1)
                 GROUP BY queue",
            )
            .bind(&queues_vec)
            .fetch_all(pool),
            sqlx::query("SELECT queue, count(*) AS cnt FROM failed_jobs WHERE queue = ANY($1) GROUP BY queue")
                .bind(&queues_vec)
                .fetch_all(pool),
        )?;

        let mut f_map: HashMap<String, i64> = HashMap::new();
        for r in f_rows {
            let q: String = r.try_get("queue")?;
            let c: i64 = r.try_get("cnt")?;
            f_map.insert(q, c);
        }
        let mut q_map: HashMap<String, (i64, i64, i64)> = HashMap::new();
        for r in q_rows {
            let q: String = r.try_get("queue")?;
            let w: i64 = r.try_get("waiting")?;
            let a: i64 = r.try_get("active")?;
            let d: i64 = r.try_get("delayed")?;
            q_map.insert(q, (w, a, d));
        }
        for &q in PIPELINE_QUEUES {
            let (waiting, active, delayed) = q_map.get(q).copied().unwrap_or((0, 0, 0));
            let failed = f_map.get(q).copied().unwrap_or(0);
            pipeline.insert(q.to_owned(), (waiting, active, failed, delayed));
        }
    }

    Ok(DashboardAgg {
        total_books,
        total_authors,
        inbox_count,
        processing_count,
        top_genre,
        total_file_size,
        recently_added,
        currently_reading,
        pipeline,
    })
}

const BOOK_STATE_CTE: &str = "
    WITH user_hist AS (
        SELECT book_id,
               MAX(percentage) AS max_pct,
               MIN(created_at) AS first_activity,
               MAX(created_at) AS last_activity
        FROM reading_progress_history
        WHERE user_id = $1 AND book_id IS NOT NULL
        GROUP BY book_id
    ),
    user_prog AS (
        SELECT book_id,
               MAX(percentage) AS max_pct,
               MAX(updated_at) AS last_prog_at
        FROM reading_progress
        WHERE user_id = $1 AND book_id IS NOT NULL
        GROUP BY book_id
    ),
    touched_books AS (
        SELECT book_id FROM reading_aggregate WHERE user_id = $1
        UNION
        SELECT book_id FROM user_prog
    ),
    book_state AS (
        SELECT b.id,
               b.genres,
               b.author,
               b.page_count,
               COALESCE(
                   ra.manual_status::text,
                   CASE
                       WHEN COALESCE(up.max_pct, 0) >= 0.95 THEN 'finished'
                       WHEN COALESCE(up.max_pct, 0) > 0
                            AND up.last_prog_at IS NOT NULL
                            AND up.last_prog_at < now() - interval '30 days' THEN 'paused'
                       WHEN COALESCE(up.max_pct, 0) > 0 THEN 'reading'
                       WHEN ra.external_status IS NOT NULL THEN ra.external_status::text
                       ELSE 'unread'
                   END
               ) AS effective_status,
               COALESCE(ra.manual_started_at, ra.started_at, uh.first_activity) AS started_at,
               COALESCE(
                   ra.manual_finished_at,
                   ra.finished_at,
                   CASE WHEN COALESCE(up.max_pct, 0) >= 0.95 THEN COALESCE(up.last_prog_at, uh.last_activity) END
               ) AS finished_at
        FROM touched_books tb
        JOIN books b ON b.id = tb.book_id
        LEFT JOIN reading_aggregate ra ON ra.book_id = b.id AND ra.user_id = $1
        LEFT JOIN user_prog up ON up.book_id = b.id
        LEFT JOIN user_hist uh ON uh.book_id = b.id
        WHERE b.status = 'organized'
    )
";

fn compute_streaks(days: &[chrono::NaiveDate], today: chrono::NaiveDate) -> (i64, i64) {
    let Some(&last) = days.last() else {
        return (0, 0);
    };
    let mut longest = 1i64;
    let mut run = 1i64;
    for i in 1..days.len() {
        if (days[i] - days[i - 1]).num_days() == 1 {
            run += 1;
            if run > longest {
                longest = run;
            }
        } else if days[i] != days[i - 1] {
            run = 1;
        }
    }

    let mut current = 0i64;
    if (0..=1).contains(&(today - last).num_days()) {
        current = 1;
        for i in (1..days.len()).rev() {
            if (days[i] - days[i - 1]).num_days() == 1 {
                current += 1;
            } else if days[i] != days[i - 1] {
                break;
            }
        }
    }
    (current, longest)
}

pub struct RawStatsData {
    pub all_time: i64,
    pub this_year: i64,
    pub this_month: i64,
    pub avg_days: i64,
    pub genres: Vec<(String, i64)>,
    pub current_streak: i64,
    pub longest_streak: i64,
    pub heatmap_days: Vec<(String, i64)>,
    pub finished_per_month: Vec<(String, i64)>,
    pub reading_velocity: Vec<(String, f64)>,
    pub top_authors: Vec<(String, i64)>,
    pub days_buckets: Vec<(String, i64)>,
    pub library_growth: Vec<(String, i64)>,
}

pub async fn fetch_stats(pool: &PgPool, user_id: i64, year: i32) -> AppResult<RawStatsData> {
    let now_utc = chrono::Utc::now();
    let current_year = now_utc.year();

    let finished_sql = format!(
        "{BOOK_STATE_CTE}
         SELECT
             count(*) FILTER (WHERE effective_status = 'finished') AS all_time,
             count(*) FILTER (
                 WHERE effective_status = 'finished'
                   AND finished_at IS NOT NULL
                   AND EXTRACT(YEAR FROM finished_at AT TIME ZONE 'UTC') = $2
             ) AS this_year,
             count(*) FILTER (
                 WHERE effective_status = 'finished'
                   AND finished_at IS NOT NULL
                   AND DATE_TRUNC('month', finished_at AT TIME ZONE 'UTC') = DATE_TRUNC('month', now() AT TIME ZONE 'UTC')
             ) AS this_month,
             COALESCE(ROUND(AVG(EXTRACT(EPOCH FROM (finished_at - started_at)) / 86400.0) FILTER (
                 WHERE effective_status = 'finished' AND finished_at IS NOT NULL AND started_at IS NOT NULL AND finished_at > started_at
             )), 0)::bigint AS avg_days
         FROM book_state"
    );

    let genres_sql = format!(
        "{BOOK_STATE_CTE}
         SELECT g AS genre, count(*) AS cnt
         FROM book_state, unnest(genres) AS g
         WHERE effective_status = 'finished'
         GROUP BY g
         ORDER BY cnt DESC, g ASC
         LIMIT 10"
    );

    let monthly_sql = format!(
        "{BOOK_STATE_CTE}
         SELECT to_char(finished_at AT TIME ZONE 'UTC', 'YYYY-MM') AS month, count(*) AS cnt
         FROM book_state
         WHERE effective_status = 'finished'
           AND finished_at IS NOT NULL
           AND EXTRACT(YEAR FROM finished_at AT TIME ZONE 'UTC') = $2
         GROUP BY month
         ORDER BY month ASC"
    );

    let buckets_sql = format!(
        "{BOOK_STATE_CTE},
         diffs AS (
             SELECT EXTRACT(EPOCH FROM (finished_at - started_at)) / 86400.0 AS days
             FROM book_state
             WHERE effective_status = 'finished' AND finished_at IS NOT NULL AND started_at IS NOT NULL AND finished_at > started_at
         )
         SELECT
             CASE
                 WHEN days <= 7 THEN '0-7'
                 WHEN days <= 14 THEN '8-14'
                 WHEN days <= 30 THEN '15-30'
                 WHEN days <= 60 THEN '31-60'
                 WHEN days <= 90 THEN '61-90'
                 ELSE '91+'
             END AS bucket,
             count(*) AS cnt
         FROM diffs
         GROUP BY bucket"
    );

    let year_start = format!("{year:04}-01-01");
    let year_end = format!("{:04}-01-01", year + 1);
    let heatmap_sql = "
        WITH pre AS (
            SELECT DISTINCT ON (document, device)
                   book_id, document, device, percentage, created_at, false AS in_period
            FROM reading_progress_history
            WHERE user_id = $1 AND created_at < ($2::date AT TIME ZONE 'UTC')
            ORDER BY document, device, created_at DESC
        ),
        win AS (
            SELECT book_id, document, device, percentage, created_at, true AS in_period
            FROM reading_progress_history
            WHERE user_id = $1
              AND created_at >= ($2::date AT TIME ZONE 'UTC')
              AND created_at < ($3::date AT TIME ZONE 'UTC')
        ),
        combined AS (
            SELECT * FROM pre
            UNION ALL
            SELECT * FROM win
        ),
        deltas AS (
            SELECT created_at,
                   in_period,
                   book_id,
                   document,
                   GREATEST(0::double precision, percentage::float8 - COALESCE(
                       LAG(percentage::float8) OVER (PARTITION BY document, device ORDER BY created_at),
                       0
                   )) AS delta_pct
            FROM combined
        )
        SELECT to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day,
               ROUND(SUM(d.delta_pct * COALESCE(bk_direct.page_count, b.page_count, 250)))::bigint AS pages
        FROM deltas d
        LEFT JOIN books bk_direct ON bk_direct.id = d.book_id
        LEFT JOIN LATERAL (
            SELECT bk.page_count
            FROM book_files bf
            JOIN books bk ON bk.id = bf.book_id
            WHERE d.book_id IS NULL
              AND (bf.content_hash = d.document OR bf.original_content_hash = d.document OR bf.checksum = d.document)
            LIMIT 1
        ) b ON true
        WHERE d.in_period AND d.delta_pct > 0
        GROUP BY day
        HAVING ROUND(SUM(d.delta_pct * COALESCE(bk_direct.page_count, b.page_count, 250))) > 0
        ORDER BY day ASC
    ";

    let velocity_sql = "
        WITH cutoff AS (
            SELECT ((date_trunc('day', now() AT TIME ZONE 'UTC') - interval '95 days') AT TIME ZONE 'UTC') AS ts
        ),
        pre AS (
            SELECT DISTINCT ON (h.document, h.device)
                   h.book_id, h.document, h.device, h.percentage, h.created_at, false AS in_period
            FROM reading_progress_history h, cutoff c
            WHERE h.user_id = $1 AND h.created_at < c.ts
            ORDER BY h.document, h.device, h.created_at DESC
        ),
        win AS (
            SELECT h.book_id, h.document, h.device, h.percentage, h.created_at, true AS in_period
            FROM reading_progress_history h, cutoff c
            WHERE h.user_id = $1 AND h.created_at >= c.ts
        ),
        combined AS (
            SELECT * FROM pre
            UNION ALL
            SELECT * FROM win
        ),
        deltas AS (
            SELECT created_at,
                   in_period,
                   book_id,
                   document,
                   GREATEST(0::double precision, percentage::float8 - COALESCE(
                       LAG(percentage::float8) OVER (PARTITION BY document, device ORDER BY created_at),
                       0
                   )) AS delta_pct
            FROM combined
        )
        SELECT to_char(d.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day,
               ROUND(SUM(d.delta_pct * COALESCE(bk_direct.page_count, b.page_count, 250)))::bigint AS pages
        FROM deltas d
        LEFT JOIN books bk_direct ON bk_direct.id = d.book_id
        LEFT JOIN LATERAL (
            SELECT bk.page_count
            FROM book_files bf
            JOIN books bk ON bk.id = bf.book_id
            WHERE d.book_id IS NULL
              AND (bf.content_hash = d.document OR bf.original_content_hash = d.document OR bf.checksum = d.document)
            LIMIT 1
        ) b ON true
        WHERE d.in_period
        GROUP BY day
        ORDER BY day ASC
    ";

    // Run in bounded batches of 3 to avoid pool starvation under concurrent requests.
    let (fr, genre_rows, monthly_rows) = tokio::try_join!(
        sqlx::query(&finished_sql)
            .bind(user_id)
            .bind(current_year)
            .fetch_one(pool),
        sqlx::query(&genres_sql).bind(user_id).fetch_all(pool),
        sqlx::query(&monthly_sql)
            .bind(user_id)
            .bind(current_year)
            .fetch_all(pool),
    )?;
    let (bucket_rows, streak_days_raw, heatmap_rows) = tokio::try_join!(
        sqlx::query(&buckets_sql).bind(user_id).fetch_all(pool),
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day
             FROM reading_progress_history
             WHERE user_id = $1
             ORDER BY day ASC",
        )
        .bind(user_id)
        .fetch_all(pool),
        sqlx::query(heatmap_sql)
            .bind(user_id)
            .bind(&year_start)
            .bind(&year_end)
            .fetch_all(pool),
    )?;
    let (velocity_rows, author_rows, growth_rows) = tokio::try_join!(
        sqlx::query(velocity_sql).bind(user_id).fetch_all(pool),
        sqlx::query(
            "SELECT COALESCE(NULLIF(trim(author), ''), 'Unknown') AS author, count(*) AS cnt
             FROM books
             WHERE status = 'organized'
             GROUP BY 1
             ORDER BY cnt DESC, 1 ASC
             LIMIT 10",
        )
        .fetch_all(pool),
        sqlx::query(
            "SELECT to_char(DATE_TRUNC('month', created_at AT TIME ZONE 'UTC'), 'YYYY-MM') AS month,
                    SUM(count(*)) OVER (ORDER BY DATE_TRUNC('month', created_at AT TIME ZONE 'UTC'))::bigint AS cumulative
             FROM books
             WHERE status = 'organized'
             GROUP BY DATE_TRUNC('month', created_at AT TIME ZONE 'UTC')
             ORDER BY 1 ASC",
        )
        .fetch_all(pool),
    )?;

    let streak_dates: Vec<chrono::NaiveDate> = streak_days_raw
        .iter()
        .filter_map(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .collect();
    let (current_streak, longest_streak) = compute_streaks(&streak_dates, now_utc.date_naive());

    let mut monthly_map: HashMap<String, i64> = HashMap::new();
    for r in monthly_rows {
        let m: String = r.try_get("month")?;
        let c: i64 = r.try_get("cnt")?;
        monthly_map.insert(m, c);
    }
    let finished_per_month = (1..=12)
        .map(|m| {
            let month = format!("{current_year:04}-{m:02}");
            let count = monthly_map.get(&month).copied().unwrap_or(0);
            (month, count)
        })
        .collect();

    let mut vel_map: BTreeMap<chrono::NaiveDate, i64> = BTreeMap::new();
    for r in velocity_rows {
        let day_s: String = r.try_get("day")?;
        let pages: i64 = r.try_get("pages")?;
        if let Ok(d) = chrono::NaiveDate::parse_from_str(&day_s, "%Y-%m-%d") {
            vel_map.insert(d, pages);
        }
    }
    let reading_velocity = if vel_map.is_empty() {
        Vec::new()
    } else {
        let today = now_utc.date_naive();
        let start = today - chrono::Duration::days(89);
        let mut out = Vec::with_capacity(90);
        for i in 0..90 {
            let d = start + chrono::Duration::days(i);
            let mut sum = 0i64;
            for j in 0..7 {
                let win_d = d - chrono::Duration::days(j);
                sum += vel_map.get(&win_d).copied().unwrap_or(0);
            }
            let avg = ((sum as f64) / 7.0 * 10.0).round() / 10.0;
            out.push((d.format("%Y-%m-%d").to_string(), avg));
        }
        out
    };

    let mut bucket_map: HashMap<String, i64> = HashMap::new();
    for r in bucket_rows {
        let b: String = r.try_get("bucket")?;
        let c: i64 = r.try_get("cnt")?;
        bucket_map.insert(b, c);
    }
    let days_buckets = ["0-7", "8-14", "15-30", "31-60", "61-90", "91+"]
        .into_iter()
        .map(|b| (b.to_owned(), bucket_map.get(b).copied().unwrap_or(0)))
        .collect();

    let mut genres = Vec::with_capacity(genre_rows.len());
    for r in genre_rows {
        genres.push((r.try_get("genre")?, r.try_get("cnt")?));
    }
    let mut heatmap_days = Vec::with_capacity(heatmap_rows.len());
    for r in heatmap_rows {
        heatmap_days.push((r.try_get("day")?, r.try_get("pages")?));
    }
    let mut top_authors = Vec::with_capacity(author_rows.len());
    for r in author_rows {
        top_authors.push((r.try_get("author")?, r.try_get("cnt")?));
    }
    let mut library_growth = Vec::with_capacity(growth_rows.len());
    for r in growth_rows {
        library_growth.push((r.try_get("month")?, r.try_get("cumulative")?));
    }

    Ok(RawStatsData {
        all_time: fr.try_get("all_time")?,
        this_year: fr.try_get("this_year")?,
        this_month: fr.try_get("this_month")?,
        avg_days: fr.try_get("avg_days")?,
        genres,
        current_streak,
        longest_streak,
        heatmap_days,
        finished_per_month,
        reading_velocity,
        top_authors,
        days_buckets,
        library_growth,
    })
}
