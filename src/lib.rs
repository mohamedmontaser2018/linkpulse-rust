pub mod auth;
pub mod base62;
pub mod error;
pub mod handlers;
pub mod hll;
pub mod state;

use axum::{
    middleware,
    response::Html,
    routing::{get, post},
    Router,
};
use sqlx::PgPool;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use state::AppState;

/// Build the axum `Router` for the app. Split out from `main.rs` so
/// integration tests can spin up the exact same router against a real test
/// database instead of re-implementing routing.
pub fn build_router(pool: PgPool) -> Router {
    let state = AppState { pool };

    // Routes that require a valid `Authorization: Bearer <api_key>` header.
    // `require_auth` looks the key up once and stashes the resulting
    // `AuthedUser` in the request extensions for handlers to pull out.
    let protected = Router::new()
        .route(
            "/api/links",
            post(handlers::links::create_link).get(handlers::links::list_links),
        )
        .route(
            "/api/links/:code/analytics",
            get(handlers::analytics::analytics),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    Router::new()
        .route("/", get(index))
        .route("/api/register", post(handlers::users::register))
        .merge(protected)
        .route("/:code", get(handlers::redirect::redirect))
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

/// Run pending migrations against `pool`. Exposed so both `main.rs` and the
/// integration test suite migrate the same way.
pub async fn run_migrations(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("./migrations").run(pool).await
}
