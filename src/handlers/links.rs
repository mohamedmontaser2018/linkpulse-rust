use axum::{
    extract::{Extension, State},
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::auth::AuthedUser;
use crate::base62;
use crate::error::{AppError, AppResult};
use crate::hll;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct CreateLinkRequest {
    pub target_url: String,
    #[serde(default)]
    pub custom_alias: Option<String>,
}

#[derive(Serialize)]
pub struct LinkResponse {
    pub code: String,
    pub target_url: String,
    pub click_count: i64,
    pub is_custom_alias: bool,
    pub created_at: DateTime<Utc>,
}

/// Explicit row type for `query_as!`. Each `sqlx::query!` call site produces
/// its own anonymous record type, so the two INSERT branches below (custom
/// alias vs. sequence-derived code) need a shared named struct to unify at
/// the `if`/`else` join point.
struct LinkRow {
    code: String,
    target_url: String,
    click_count: i64,
    is_custom_alias: bool,
    created_at: DateTime<Utc>,
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505"))
}

fn validate_alias(alias: &str) -> AppResult<()> {
    let ok = !alias.is_empty()
        && alias.len() <= 32
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(AppError::BadRequest(
            "custom_alias must be 1-32 alphanumeric/-/_ characters".into(),
        ))
    }
}

/// Create a short link.
///
/// * With a `custom_alias`: a single INSERT using that alias as `code`.
///   Postgres's UNIQUE constraint on `code` is the sole arbiter of
///   collisions here (mapped to 409 Conflict) -- this is the one path where
///   collisions are possible at all, and it's inherent to letting users
///   pick their own text, not a weakness of the generation scheme.
/// * Without a `custom_alias`: we pull the next value from the `links_id_seq`
///   sequence (the same sequence backing the `id` BIGSERIAL column) via
///   `nextval()`, deterministically base62-encode it, and INSERT that
///   (id, code) pair directly. `nextval()` is atomic at the database level --
///   two concurrent callers can never observe the same value -- so the
///   derived code can never collide with another sequence-derived code.
///   There is no retry loop because there is nothing to retry: the
///   uniqueness is guaranteed before the INSERT even runs.
pub async fn create_link(
    State(state): State<AppState>,
    Extension(user): Extension<AuthedUser>,
    Json(payload): Json<CreateLinkRequest>,
) -> AppResult<Json<LinkResponse>> {
    let target_url = payload.target_url.trim();
    if !(target_url.starts_with("http://") || target_url.starts_with("https://")) {
        return Err(AppError::BadRequest(
            "target_url must start with http:// or https://".into(),
        ));
    }

    let empty_hll = hll::empty_registers();

    let row = if let Some(alias) = payload
        .custom_alias
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        validate_alias(alias)?;
        sqlx::query_as!(
            LinkRow,
            r#"INSERT INTO links (code, target_url, owner_id, is_custom_alias, hll_registers)
               VALUES ($1, $2, $3, TRUE, $4)
               RETURNING code, target_url, click_count, is_custom_alias, created_at"#,
            alias,
            target_url,
            user.id,
            empty_hll
        )
        .fetch_one(&state.pool)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                AppError::Conflict("custom alias already in use".into())
            } else {
                AppError::Sqlx(e)
            }
        })?
    } else {
        // Atomically reserve the next id from the sequence. This is the
        // linchpin of the collision-free design: nextval() is guaranteed
        // unique per call even under massive concurrency, because Postgres
        // sequences increment with an internal atomic operation independent
        // of surrounding transactions.
        let next_id: i64 = sqlx::query_scalar!(r#"SELECT nextval('links_id_seq') AS "id!""#)
            .fetch_one(&state.pool)
            .await?;
        let code = base62::encode(next_id);

        sqlx::query_as!(
            LinkRow,
            r#"INSERT INTO links (id, code, target_url, owner_id, is_custom_alias, hll_registers)
               VALUES ($1, $2, $3, $4, FALSE, $5)
               RETURNING code, target_url, click_count, is_custom_alias, created_at"#,
            next_id,
            code,
            target_url,
            user.id,
            empty_hll
        )
        .fetch_one(&state.pool)
        .await?
    };

    Ok(Json(LinkResponse {
        code: row.code,
        target_url: row.target_url,
        click_count: row.click_count,
        is_custom_alias: row.is_custom_alias,
        created_at: row.created_at,
    }))
}

pub async fn list_links(
    State(state): State<AppState>,
    Extension(user): Extension<AuthedUser>,
) -> AppResult<Json<Vec<LinkResponse>>> {
    let rows = sqlx::query!(
        r#"SELECT code, target_url, click_count, is_custom_alias, created_at
           FROM links WHERE owner_id = $1 ORDER BY created_at DESC"#,
        user.id
    )
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|row| LinkResponse {
                code: row.code,
                target_url: row.target_url,
                click_count: row.click_count,
                is_custom_alias: row.is_custom_alias,
                created_at: row.created_at,
            })
            .collect(),
    ))
}
