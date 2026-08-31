//! Simple API-key based auth: each user has a random opaque `api_key`
//! generated at registration; requests authenticate with
//! `Authorization: Bearer <api_key>`. This is a common, idiomatic pattern
//! for service-to-service / CLI-style API auth in Rust and avoids pulling
//! in a JWT library + secret-rotation story for a project whose interesting
//! problems live elsewhere (collision-free ids, HLL, concurrency).
//!
//! Implemented as `axum::middleware` rather than a custom `FromRequestParts`
//! extractor: it's applied selectively to the routes that need it
//! (`route_layer`), looks up the user once, and stashes the result in the
//! request's extensions for handlers to pull out with `Extension<AuthedUser>`.

use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use rand::{distributions::Alphanumeric, Rng};

use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug, Clone)]
pub struct AuthedUser {
    pub id: i64,
    #[allow(dead_code)]
    pub username: String,
}

pub fn generate_api_key() -> String {
    let random: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    format!("lp_{random}")
}

/// Middleware: resolve the bearer API key to a user, or reject with 401.
/// On success, inserts `AuthedUser` into the request's extensions so
/// downstream handlers can extract it with `Extension<AuthedUser>`.
pub async fn require_auth(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let api_key = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(AppError::Unauthorized)?
        .to_string();

    let user = sqlx::query!(
        r#"SELECT id, username FROM users WHERE api_key = $1"#,
        api_key
    )
    .fetch_optional(&state.pool)
    .await?
    .ok_or(AppError::Unauthorized)?;

    req.extensions_mut().insert(AuthedUser {
        id: user.id,
        username: user.username,
    });

    Ok(next.run(req).await)
}
