//! Standalone migration runner. Applies `./migrations` to both
//! DATABASE_URL and DATABASE_URL_TEST via the real sqlx `Migrator` (the
//! same mechanism `sqlx-cli migrate run` uses), so the resulting
//! `_sqlx_migrations` bookkeeping table is exactly what `sqlx::migrate!`
//! expects on every subsequent run (in `main.rs` and in the test suite).
//!
//! This binary deliberately has zero `sqlx::query!` macro usage, so it can
//! be compiled with no schema present in the target database yet -- it's
//! the thing that *creates* the schema the rest of the crate's
//! compile-time-checked queries are validated against.

use sqlx::postgres::PgPoolOptions;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let mut urls = vec![std::env::var("DATABASE_URL")?];
    if let Ok(test_url) = std::env::var("DATABASE_URL_TEST") {
        urls.push(test_url);
    }

    for url in urls {
        println!("applying migrations to {url}");
        let pool = PgPoolOptions::new().max_connections(5).connect(&url).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        println!("  done");
    }

    Ok(())
}
