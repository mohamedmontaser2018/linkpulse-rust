use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};

use crate::auth::generate_api_key;
use crate::error::{AppError, AppResult};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct RegisterRequest {
    pub username: String,
}

#[derive(Serialize)]
pub struct RegisterResponse {
    pub username: String,
    pub api_key: String,
}

/// Create a new user and hand back an API key. There is no password: the
/// key itself is the bearer credential (standard "API key" auth, as
/// opposed to a login-session model).
pub async fn register(
    State(state): State<AppState>,
    Json(payload): Json<RegisterRequest>,
) -> AppResult<Json<RegisterResponse>> {
    let username = payload.username.trim();
    if username.is_empty() || username.len() > 64 {
        return Err(AppError::BadRequest(
            "username must be 1-64 characters".into(),
        ));
    }

    let api_key = generate_api_key();

    let result = sqlx::query!(
        r#"INSERT INTO users (username, api_key) VALUES ($1, $2)"#,
        username,
        api_key
    )
    .execute(&state.pool)
    .await;

    match result {
        Ok(_) => Ok(Json(RegisterResponse {
            username: username.to_string(),
            api_key,
        })),
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => {
            Err(AppError::Conflict("username already taken".into()))
        }
        Err(e) => Err(e.into()),
    }
}
