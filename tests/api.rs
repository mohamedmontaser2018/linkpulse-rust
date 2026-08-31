//! Integration tests against a real Postgres database (`DATABASE_URL_TEST`)
//! and a real, fully-routed axum server bound to an ephemeral localhost
//! port. These are the tests that matter for this project's two
//! correctness claims:
//!
//!   * `collision_free_concurrent_link_creation` -- fires many concurrent
//!     "create link" requests and proves, by construction, zero short-code
//!     collisions (no retry loop involved at all).
//!   * `concurrent_clicks_are_counted_exactly` -- fires many concurrent
//!     clicks at one link and proves the exact click counter never loses an
//!     update.
//!   * `hll_unique_visitor_estimate_within_tolerance` -- proves the
//!     HyperLogLog-estimated unique-visitor count lands within a sane error
//!     bound of a known ground truth, and that repeat visits from the same
//!     visitor id do not inflate the estimate.

use std::collections::HashSet;

use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

async fn spawn_app() -> String {
    dotenvy::dotenv().ok();
    let db_url = std::env::var("DATABASE_URL_TEST")
        .expect("DATABASE_URL_TEST must be set (see .env.example)");

    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(&db_url)
        .await
        .expect("failed to connect to linkpulse_test database");

    linkpulse::run_migrations(&pool)
        .await
        .expect("failed to run migrations against test database");

    let app = linkpulse::build_router(pool);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind ephemeral port");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("http://{addr}")
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn register_user(client: &reqwest::Client, base_url: &str) -> String {
    let username = format!("user_{}", Uuid::new_v4());
    let res = client
        .post(format!("{base_url}/api/register"))
        .json(&json!({ "username": username }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "registration should succeed");
    let body: Value = res.json().await.unwrap();
    body["api_key"].as_str().unwrap().to_string()
}

async fn create_link(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    target_url: &str,
    custom_alias: Option<&str>,
) -> reqwest::Response {
    let mut body = json!({ "target_url": target_url });
    if let Some(alias) = custom_alias {
        body["custom_alias"] = json!(alias);
    }
    client
        .post(format!("{base_url}/api/links"))
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// Prove short-code generation is collision-free BY CONSTRUCTION under real
/// concurrency: fire N concurrent create-link requests (no custom alias, so
/// every one takes the sequence-based `nextval()` + base62 path) and assert
/// every resulting code is unique -- zero collisions, and there is no
/// retry-on-conflict code path to even exercise.
#[tokio::test]
async fn collision_free_concurrent_link_creation() {
    let base_url = spawn_app().await;
    let client = reqwest::Client::new();
    let api_key = register_user(&client, &base_url).await;

    const N: usize = 250;
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let client = client.clone();
        let base_url = base_url.clone();
        let api_key = api_key.clone();
        handles.push(tokio::spawn(async move {
            let res = create_link(
                &client,
                &base_url,
                &api_key,
                &format!("https://example.com/item/{i}"),
                None,
            )
            .await;
            let status = res.status();
            let body: Value = res.json().await.unwrap();
            (status, body["code"].as_str().unwrap().to_string())
        }));
    }

    let mut codes = HashSet::with_capacity(N);
    for h in handles {
        let (status, code) = h.await.unwrap();
        assert_eq!(status, 200, "every concurrent link creation should succeed");
        assert!(
            codes.insert(code.clone()),
            "collision detected: short code {code} was produced more than once"
        );
    }
    assert_eq!(
        codes.len(),
        N,
        "expected exactly {N} unique short codes with zero collisions"
    );
}

/// Prove that concurrent clicks on the *same* link never lose an update:
/// fire N concurrent redirect requests and assert the exact click_count
/// afterward is precisely N.
#[tokio::test]
async fn concurrent_clicks_are_counted_exactly() {
    let base_url = spawn_app().await;
    let client = no_redirect_client();
    let api_key = register_user(&client, &base_url).await;

    let res = create_link(&client, &base_url, &api_key, "https://example.com/hot-link", None).await;
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let code = body["code"].as_str().unwrap().to_string();

    const N: usize = 300;
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let client = client.clone();
        let base_url = base_url.clone();
        let code = code.clone();
        handles.push(tokio::spawn(async move {
            client
                .get(format!("{base_url}/{code}"))
                .header("X-Visitor-Id", format!("clicker-{i}"))
                .send()
                .await
                .unwrap()
                .status()
        }));
    }
    for h in handles {
        let status = h.await.unwrap();
        assert_eq!(status, 302, "redirect should respond with 302 Found");
    }

    let res = client
        .get(format!("{base_url}/api/links/{code}/analytics"))
        .bearer_auth(&api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(
        body["click_count"].as_i64().unwrap(),
        N as i64,
        "click_count must exactly equal the number of clicks fired, no lost updates"
    );
}

/// Prove the HyperLogLog unique-visitor estimate is close to a known
/// ground truth, and that repeat visits from an already-seen visitor id do
/// not inflate the estimate (only the exact click_count should grow).
#[tokio::test]
async fn hll_unique_visitor_estimate_within_tolerance() {
    let base_url = spawn_app().await;
    let client = no_redirect_client();
    let api_key = register_user(&client, &base_url).await;

    let res = create_link(&client, &base_url, &api_key, "https://example.com/viral", None).await;
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let code = body["code"].as_str().unwrap().to_string();

    const UNIQUE_VISITORS: usize = 2000;
    const REPEAT_VISITS: usize = 500; // repeats of visitor-0..REPEAT_VISITS

    // Bounded concurrency (buffer_unordered), not one tokio::spawn + one TCP
    // connection per request: firing thousands of fully-unbounded concurrent
    // connections at once runs into Windows' ephemeral-port/socket limits
    // long before it says anything about HLL accuracy (that's what
    // `concurrent_clicks_are_counted_exactly` already covers, at a
    // concurrency level -- 300 -- that stays well under those limits). This
    // test's job is accuracy against a known ground truth, so requests are
    // pipelined with a sane cap on in-flight connections instead.
    use futures::stream::{self, StreamExt};

    let visitor_ids: Vec<String> = (0..UNIQUE_VISITORS)
        .map(|i| format!("visitor-{i}"))
        .chain((0..REPEAT_VISITS).map(|i| format!("visitor-{i}"))) // repeats
        .collect();

    let statuses: Vec<reqwest::StatusCode> = stream::iter(visitor_ids)
        .map(|vid| {
            let client = client.clone();
            let base_url = base_url.clone();
            let code = code.clone();
            async move {
                client
                    .get(format!("{base_url}/{code}"))
                    .header("X-Visitor-Id", vid)
                    .send()
                    .await
                    .unwrap()
                    .status()
            }
        })
        .buffer_unordered(64)
        .collect()
        .await;

    for status in statuses {
        assert_eq!(status, 302);
    }

    let res = client
        .get(format!("{base_url}/api/links/{code}/analytics"))
        .bearer_auth(&api_key)
        .send()
        .await
        .unwrap();
    let body: Value = res.json().await.unwrap();

    let exact_clicks = body["click_count"].as_i64().unwrap();
    assert_eq!(
        exact_clicks,
        (UNIQUE_VISITORS + REPEAT_VISITS) as i64,
        "exact click count must count every request, including repeats"
    );

    let estimate = body["unique_visitors_estimate"].as_i64().unwrap();
    let rel_err = (estimate - UNIQUE_VISITORS as i64).unsigned_abs() as f64 / UNIQUE_VISITORS as f64;
    assert!(
        rel_err < 0.10,
        "HLL estimate {estimate} is {:.2}% off from the true {UNIQUE_VISITORS} unique visitors (want < 10%)",
        rel_err * 100.0
    );
}

/// Custom aliases collide via the database UNIQUE constraint (this is
/// expected and desired -- text a human picks can legitimately collide;
/// unlike sequence-based codes, this is the one place where a "conflict"
/// response is the correct behavior).
#[tokio::test]
async fn duplicate_custom_alias_is_rejected() {
    let base_url = spawn_app().await;
    let client = reqwest::Client::new();
    let api_key = register_user(&client, &base_url).await;

    let alias = format!("alias-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let res1 = create_link(&client, &base_url, &api_key, "https://example.com/a", Some(&alias)).await;
    assert_eq!(res1.status(), 200);

    let res2 = create_link(&client, &base_url, &api_key, "https://example.com/b", Some(&alias)).await;
    assert_eq!(res2.status(), 409, "duplicate custom alias should be rejected with 409 Conflict");
}

/// Unauthenticated requests to owner-only endpoints are rejected.
#[tokio::test]
async fn unauthenticated_requests_are_rejected() {
    let base_url = spawn_app().await;
    let client = reqwest::Client::new();

    let res = client
        .post(format!("{base_url}/api/links"))
        .json(&json!({ "target_url": "https://example.com" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
}

/// A link's analytics are only visible to its owner.
#[tokio::test]
async fn analytics_are_scoped_to_the_owner() {
    let base_url = spawn_app().await;
    let client = reqwest::Client::new();
    let owner_key = register_user(&client, &base_url).await;
    let other_key = register_user(&client, &base_url).await;

    let res = create_link(&client, &base_url, &owner_key, "https://example.com/private", None).await;
    let body: Value = res.json().await.unwrap();
    let code = body["code"].as_str().unwrap().to_string();

    let res = client
        .get(format!("{base_url}/api/links/{code}/analytics"))
        .bearer_auth(&other_key)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404, "another user must not see this link's analytics");
}

/// Redirect actually redirects to the stored target URL.
#[tokio::test]
async fn redirect_targets_the_stored_url() {
    let base_url = spawn_app().await;
    let client = no_redirect_client();
    let api_key = register_user(&client, &base_url).await;

    let target = "https://example.com/somewhere-specific";
    let res = create_link(&client, &base_url, &api_key, target, None).await;
    let body: Value = res.json().await.unwrap();
    let code = body["code"].as_str().unwrap().to_string();

    let res = client.get(format!("{base_url}/{code}")).send().await.unwrap();
    assert_eq!(res.status(), 302);
    let location = res.headers().get("location").unwrap().to_str().unwrap();
    assert_eq!(location, target);
}
