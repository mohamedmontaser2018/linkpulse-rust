use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::hll;
use crate::state::AppState;

const VISITOR_COOKIE: &str = "lp_vid";

/// Figure out who's clicking, for the purposes of the unique-visitor HLL
/// sketch. Resolution order:
///   1. `X-Visitor-Id` request header -- lets tests (and any programmatic
///      caller) supply a stable, known visitor id deterministically instead
///      of depending on cookies, so concurrency/accuracy tests aren't at the
///      mercy of a cookie jar.
///   2. `lp_vid` cookie from a previous visit.
///   3. Otherwise: a fresh random UUID, which we ask the browser to
///      remember via `Set-Cookie` so repeat visits from the same browser
///      count as the same unique visitor.
fn resolve_visitor_id(headers: &HeaderMap) -> (String, Option<String>) {
    if let Some(v) = headers
        .get("x-visitor-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    {
        return (v.to_string(), None);
    }

    if let Some(cookie_header) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_header.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k == VISITOR_COOKIE && !v.is_empty() {
                    return (v.to_string(), None);
                }
            }
        }
    }

    let fresh = Uuid::new_v4().to_string();
    (fresh.clone(), Some(fresh))
}

/// `GET /:code` -- resolve a short code to its target URL, record the
/// click (exact count) and merge the visitor into the HLL sketch
/// (approximate unique count), then 302-redirect.
///
/// The row is locked with `SELECT ... FOR UPDATE` because merging into the
/// HLL sketch is a genuine read-modify-write of the whole register array
/// (unlike `click_count`, which Postgres can increment atomically in a
/// single `UPDATE` statement). The lock serializes concurrent clicks on the
/// *same* link -- clicks on different links proceed fully in parallel,
/// since each is a different row/lock.
pub async fn redirect(
    State(state): State<AppState>,
    Path(code): Path<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let (visitor_id, new_cookie) = resolve_visitor_id(&headers);

    let mut tx = state.pool.begin().await?;

    let link = sqlx::query!(
        r#"SELECT id, target_url, hll_registers FROM links WHERE code = $1 FOR UPDATE"#,
        code
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound)?;

    let mut registers = link.hll_registers;
    hll::add(&mut registers, &visitor_id);

    sqlx::query!(
        r#"UPDATE links SET click_count = click_count + 1, hll_registers = $1 WHERE id = $2"#,
        registers,
        link.id
    )
    .execute(&mut *tx)
    .await?;

    sqlx::query!(
        r#"INSERT INTO click_events (link_id) VALUES ($1)"#,
        link.id
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // axum 0.7's `Redirect` type only offers 303/307/308 constructors, so
    // the 302 Found this project's spec calls for is built by hand.
    let location = HeaderValue::from_str(&link.target_url)
        .map_err(|_| AppError::Internal(anyhow::anyhow!("target_url is not a valid header value")))?;
    let mut response = (StatusCode::FOUND, [(header::LOCATION, location)]).into_response();
    if let Some(vid) = new_cookie {
        let cookie = format!("{VISITOR_COOKIE}={vid}; Path=/; Max-Age=31536000; SameSite=Lax");
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().insert(header::SET_COOKIE, value);
        }
    }
    Ok(response)
}
