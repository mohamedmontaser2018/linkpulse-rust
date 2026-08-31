use axum::{
    extract::{Extension, Path, State},
    Json,
};
use chrono::NaiveDate;
use serde::Serialize;

use crate::auth::AuthedUser;
use crate::error::{AppError, AppResult};
use crate::hll;
use crate::state::AppState;

#[derive(Serialize)]
pub struct DailyClicks {
    pub day: NaiveDate,
    pub count: i64,
}

#[derive(Serialize)]
pub struct AnalyticsResponse {
    pub code: String,
    pub target_url: String,
    /// Exact click count -- every click is counted via an atomic
    /// `click_count = click_count + 1` UPDATE, so this number is always
    /// precisely correct, never approximated.
    pub click_count: i64,
    /// Approximate distinct-visitor count from the HyperLogLog sketch. See
    /// `src/hll.rs` for the accuracy tradeoff.
    pub unique_visitors_estimate: i64,
    pub clicks_by_day: Vec<DailyClicks>,
}

pub async fn analytics(
    State(state): State<AppState>,
    Extension(user): Extension<AuthedUser>,
    Path(code): Path<String>,
) -> AppResult<Json<AnalyticsResponse>> {
    let link = sqlx::query!(
        r#"SELECT id, target_url, click_count, hll_registers, owner_id
           FROM links WHERE code = $1"#,
        code
    )
    .fetch_optional(&state.pool)
    .await?
    .ok_or(AppError::NotFound)?;

    // Don't distinguish "doesn't exist" from "exists but isn't yours" --
    // avoids leaking which codes are registered to other users.
    if link.owner_id != user.id {
        return Err(AppError::NotFound);
    }

    let estimate = hll::estimate(&link.hll_registers).round() as i64;

    let daily = sqlx::query!(
        r#"SELECT date_trunc('day', clicked_at)::date AS "day!", COUNT(*) AS "count!"
           FROM click_events
           WHERE link_id = $1
           GROUP BY 1
           ORDER BY 1"#,
        link.id
    )
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(AnalyticsResponse {
        code,
        target_url: link.target_url,
        click_count: link.click_count,
        unique_visitors_estimate: estimate,
        clicks_by_day: daily
            .into_iter()
            .map(|r| DailyClicks {
                day: r.day,
                count: r.count,
            })
            .collect(),
    }))
}
