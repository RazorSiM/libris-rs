pub mod dto;
pub mod handlers;
pub mod middleware;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post, put};
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::auth::csrf::verify_browser_origin;
use crate::http::handlers::{
    admin_users, app_passwords, auth, books, credentials, dashboard, hardcover, health, inbox, jobs, kosync, library,
    opds, openapi, reading_status, search, series, settings, setup, spa, stats,
};
use crate::http::middleware::{
    RateLimiterRegistry, cors_layer, nosniff_layer, with_rate_limit, with_router_rate_limit,
};
use crate::realtime::sse;
use crate::state::AppState;

const UPLOAD_BODY_LIMIT: usize = 500 * 1024 * 1024;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Libris API",
        version = "2.0.0",
        description = "Self-hosted book management API (Pure Rust: Axum + Tokio + SQLx)"
    ),
    tags(
        (name = "health", description = "Health and liveness probes"),
        (name = "setup", description = "First-run installation bootstrap"),
        (name = "auth", description = "Session authentication and account management"),
        (name = "admin", description = "Admin user management"),
        (name = "app-passwords", description = "App password credentials"),
        (name = "credentials", description = "External service credentials"),
        (name = "settings", description = "Application settings and diagnostics"),
        (name = "dashboard", description = "Home dashboard"),
        (name = "inbox", description = "Book upload and metadata review inbox"),
        (name = "books", description = "Book approval and deletion"),
        (name = "library", description = "Organized book library"),
        (name = "series", description = "Book series"),
        (name = "search", description = "Quick search"),
        (name = "reading-status", description = "Reading shelves"),
        (name = "hardcover", description = "Hardcover metadata and sync"),
        (name = "stats", description = "Reading analytics"),
        (name = "jobs", description = "Queue and failed-job management"),
    )
)]
struct ApiDocTemplate;

fn base_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::with_openapi(ApiDocTemplate::openapi())
        .routes(routes!(health::live))
        .routes(routes!(health::check))
        .routes(routes!(setup::status))
        .routes(routes!(auth::sign_out))
        .routes(routes!(auth::session))
        .routes(routes!(auth::update_profile))
        .routes(routes!(auth::list_sessions, auth::revoke_other_sessions))
        .routes(routes!(auth::revoke_session))
        .routes(routes!(app_passwords::index))
        .routes(routes!(app_passwords::destroy))
        .routes(routes!(credentials::show, credentials::update, credentials::destroy))
        .routes(routes!(settings::show, settings::update))
        .routes(routes!(settings::status))
        .routes(routes!(admin_users::index, admin_users::store))
        .routes(routes!(admin_users::update_user, admin_users::destroy))
        .routes(routes!(admin_users::set_role))
        .routes(routes!(admin_users::ban))
        .routes(routes!(admin_users::unban))
        .routes(routes!(admin_users::set_password))
        .routes(routes!(jobs::status))
        .routes(routes!(jobs::failed))
        .routes(routes!(jobs::index))
        .routes(routes!(jobs::retry))
        .routes(routes!(jobs::forget_failed))
        .routes(routes!(jobs::pause))
        .routes(routes!(jobs::resume))
        .routes(routes!(jobs::clear))
        .routes(routes!(dashboard::show))
        .routes(routes!(stats::show))
        .routes(routes!(inbox::index))
        .routes(routes!(inbox::count))
        .routes(routes!(inbox::processing))
        .routes(routes!(inbox::show))
        .routes(routes!(inbox::rescan))
        .routes(routes!(inbox::cover))
        .routes(routes!(books::candidates))
        .routes(routes!(books::approve))
        .routes(routes!(books::destroy))
        .routes(routes!(library::index))
        .routes(routes!(library::facets))
        .routes(routes!(library::sync))
        .routes(routes!(library::show, library::update))
        .routes(routes!(library::progress))
        .routes(routes!(library::refetch))
        .routes(routes!(library::reorganize))
        .routes(routes!(library::apply_metadata))
        .routes(routes!(library::set_reading_status, library::clear_reading_status))
        .routes(routes!(library::cover))
        .routes(routes!(library::download))
        .routes(routes!(series::index))
        .routes(routes!(series::show))
        .routes(routes!(search::suggest))
        .routes(routes!(reading_status::counts))
        .routes(routes!(reading_status::by_status))
        .routes(routes!(hardcover::status))
        .routes(routes!(hardcover::search))
        .routes(routes!(hardcover::sync))
        .routes(routes!(hardcover::sync_log))
}

fn build_openapi_router(state: &AppState, registry: &mut RateLimiterRegistry) -> OpenApiRouter<AppState> {
    let trust_proxy = state.config.trust_proxy_headers;
    let trusted_proxies = Arc::new(state.config.trusted_proxies.clone());
    let is_testing = state.config.app_env.is_testing() || cfg!(test);

    let setup_post_router = OpenApiRouter::new().routes(routes!(setup::store));
    let setup_post_router = if is_testing {
        setup_post_router
    } else {
        with_rate_limit(
            setup_post_router,
            30,
            Duration::from_secs(3600),
            trust_proxy,
            Arc::clone(&trusted_proxies),
            registry,
        )
    };

    let sign_in_router = OpenApiRouter::new().routes(routes!(auth::sign_in));
    let sign_in_router = if is_testing {
        sign_in_router
    } else {
        with_rate_limit(
            sign_in_router,
            30,
            Duration::from_secs(60),
            trust_proxy,
            Arc::clone(&trusted_proxies),
            registry,
        )
    };

    let change_pw_router = OpenApiRouter::new().routes(routes!(auth::change_password));
    let change_pw_router = if is_testing {
        change_pw_router
    } else {
        with_rate_limit(
            change_pw_router,
            10,
            Duration::from_secs(60),
            trust_proxy,
            Arc::clone(&trusted_proxies),
            registry,
        )
    };

    let app_pw_post_router = OpenApiRouter::new().routes(routes!(app_passwords::store));
    let app_pw_post_router = if is_testing {
        app_pw_post_router
    } else {
        with_rate_limit(
            app_pw_post_router,
            30,
            Duration::from_secs(3600),
            trust_proxy,
            trusted_proxies,
            registry,
        )
    };

    let upload_router = OpenApiRouter::new()
        .routes(routes!(inbox::upload))
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT));
    let cover_upload_router = OpenApiRouter::new()
        .routes(routes!(library::upload_cover))
        .layer(DefaultBodyLimit::max(library::COVER_BODY_LIMIT));

    base_openapi_router()
        .merge(setup_post_router)
        .merge(sign_in_router)
        .merge(change_pw_router)
        .merge(app_pw_post_router)
        .merge(upload_router)
        .merge(cover_upload_router)
}

pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    let (_, spec) = base_openapi_router()
        .routes(routes!(setup::store))
        .routes(routes!(auth::sign_in))
        .routes(routes!(auth::change_password))
        .routes(routes!(app_passwords::store))
        .routes(routes!(inbox::upload))
        .routes(routes!(library::upload_cover))
        .split_for_parts();
    spec
}

pub fn build_router(state: AppState) -> Router {
    build_router_with_cleanup(state).0
}

pub fn build_router_with_cleanup(state: AppState) -> (Router, RateLimiterRegistry) {
    let mut registry = RateLimiterRegistry::default();
    let (api_router, _openapi) = build_openapi_router(&state, &mut registry).split_for_parts();
    let trust_proxy = state.config.trust_proxy_headers;
    let trusted_proxies = Arc::new(state.config.trusted_proxies.clone());
    let is_testing = state.config.app_env.is_testing() || cfg!(test);

    // SSE realtime stream + CSRF-protected /api routes.
    let api_with_sse = api_router
        .route("/api/events", get(sse::events_handler))
        .layer(from_fn_with_state(state.clone(), verify_browser_origin));

    // OPDS 1.2 catalog (Basic Auth with app password, stateless)
    let opds_router = Router::new()
        .route("/", get(opds::root))
        .route("/new", get(opds::new_arrivals))
        .route("/books", get(opds::books))
        .route("/books/{id}", get(opds::book_detail))
        .route("/genres", get(opds::genres))
        .route("/genres/{slug}", get(opds::genre_books))
        .route("/series", get(opds::series_list))
        .route("/series/{name}", get(opds::series_books))
        .route("/languages", get(opds::languages))
        .route("/languages/{code}", get(opds::language_books))
        .route("/authors/{slug}", get(opds::author_books))
        .route("/search", get(opds::search))
        .route("/covers/{id}", get(opds::cover))
        .route("/download/{fileId}", get(opds::download));

    // KOReader KoSync protocol (stateless, rate-limited across all routes to prevent password brute-force)
    let kosync_router = Router::new()
        .route("/users/auth", get(kosync::auth_get).post(kosync::auth_post))
        .route("/users/create", post(kosync::create_disabled))
        .route("/syncs/progress/{document}", get(kosync::get_progress))
        .route("/syncs/progress", put(kosync::put_progress));
    let kosync_router = if is_testing {
        kosync_router
    } else {
        with_router_rate_limit(
            kosync_router,
            60,
            Duration::from_secs(60),
            trust_proxy,
            trusted_proxies,
            &mut registry,
        )
    };

    let stateless = Router::new()
        .route("/up", get(health::live))
        .route("/config.json", get(spa::runtime_config))
        .route("/_docs/openapi.json", get(openapi::spec))
        .route("/_docs/scalar", get(openapi::scalar))
        .nest("/opds", opds_router)
        .nest("/kosync", kosync_router);

    let router = Router::new()
        .merge(api_with_sse)
        .merge(stateless)
        .fallback(spa::serve)
        .layer(cors_layer(&state.config))
        .layer(nosniff_layer())
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    (router, registry)
}
