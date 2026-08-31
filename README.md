# LinkPulse

A URL shortener with real-time click analytics, written in Rust
(axum + sqlx + PostgreSQL). The interesting part of this project isn't the
CRUD around links -- it's two correctness problems that are easy to get
subtly wrong under concurrency, and that this project solves properly:

1. **Generating unique short codes without random-and-retry.**
2. **Counting exact clicks and estimating unique visitors, both correctly, under concurrent load.**

## 1. Collision-free short codes -- by construction, not by luck

The common approach to short-code generation is: generate a random string,
try to INSERT it, and if it collides (another row already has that code),
generate a new random string and retry. This works, but it is fundamentally
probabilistic -- as the number of existing codes grows, collisions become
more likely, and the retry loop adds latency and a whole error-handling
path that only exists to paper over the possibility of collision. It's also
a source of subtle bugs: infinite retry loops under pathological load,
non-deterministic behavior in tests, etc.

LinkPulse does not do this. Instead:

* `links.id` is a Postgres `BIGSERIAL`, backed by a real database sequence
  (`links_id_seq`). Every call to `nextval('links_id_seq')` is an atomic
  operation at the database level -- Postgres guarantees that two
  concurrent callers, even thousands of them hitting the sequence at the
  same instant, can never receive the same value. This is not an
  application-level lock or a hope; it's how sequences are implemented.
* The short code is a deterministic, **injective** base62 encoding of that
  id (`src/base62.rs`): id `7` becomes `"7"`, id `12345` becomes a short
  alphanumeric string, and critically, two different ids can *never*
  encode to the same string (see the `is_injective_over_a_range` unit
  test, which checks this holds over 20,000 consecutive ids).

Put together: **uniqueness of the id implies uniqueness of the code**, full
stop. There is no retry path in `create_link` for the sequence-based case
because there is nothing that can go wrong to retry. The only place a
"conflict" is even possible is when a user supplies a **custom alias**
(arbitrary text they chose) -- and there, a collision is a legitimate,
expected outcome of two humans wanting the same word, correctly surfaced
as `409 Conflict` via Postgres's `UNIQUE` constraint on `code`.

The `collision_free_concurrent_link_creation` integration test
(`tests/api.rs`) fires 250 concurrent link-creation requests with no custom
alias and asserts the resulting set of codes has exactly 250 unique
members -- proving the property holds under real concurrent load, not just
in theory.

## 2. Exact clicks + approximate unique visitors, both correct under concurrency

Every visit to a short link updates two independent pieces of state:

* **`click_count`** -- an exact integer, always precisely correct.
* **A HyperLogLog sketch** -- an approximate count of *distinct* visitors.

These need different concurrency strategies because they have different
shapes:

**`click_count`** is incremented with a single SQL statement:
`UPDATE links SET click_count = click_count + 1 WHERE id = $1`. Postgres
executes the read-modify-write of that column atomically under the row's
lock -- there is no "read the count in application code, add one, write it
back" race, so no update can ever be lost, no matter how many clicks land
on the same link at the same instant. `concurrent_clicks_are_counted_exactly`
fires 300 concurrent redirect requests at one link and asserts the final
`click_count` is exactly 300.

**The HLL sketch** can't be updated with a single atomic SQL expression --
merging a new visitor into it requires reading the current 4096-byte
register array, computing a new max-of-two-values per register in Rust,
and writing the whole array back. That's a genuine read-modify-write, so
naively doing it from multiple concurrent requests would lose updates (two
requests could both read the same old sketch, merge independently, and the
second write would clobber the first). LinkPulse avoids this by wrapping
the merge in a transaction that takes `SELECT ... FOR UPDATE` on the link's
row first -- this serializes concurrent HLL merges *on that one link*
(other links are completely unaffected; each has its own row/lock), which
is the right place to pay a small concurrency cost for correctness, since
click-through rates on any single link are nowhere near a bottleneck for a
per-row lock.

### Why a hand-rolled HyperLogLog, not the Postgres `hll` extension

The well-known `hll` Postgres extension (citusdata/postgresql-hll) is a
mature, production-grade option -- but it's a native extension that has to
be compiled and installed into the Postgres cluster, which is an extra
moving part this project doesn't need, and it would mean delegating the
one piece of this project that's most worth demonstrating understanding
of. So LinkPulse implements HyperLogLog itself in `src/hll.rs`, stores the
register array as a `BYTEA` column, and does the merge/estimate math in
Rust. This is a deliberate choice to show the actual algorithm, not to
avoid a dependency for its own sake.

**How it works:** hash the visitor id with a 64-bit hash (FNV-1a, chosen
for being simple, dependency-free, and -- crucially -- *deterministic
across process restarts*, since the sketch is persisted and merged into
across many separate connections and server restarts over the link's
lifetime). The low 12 bits of the hash select one of `m = 4096` registers;
the position of the leftmost 1-bit in the remaining 52 bits ("how rare was
this hash") is stored in that register if it's larger than what's already
there. Estimating cardinality from the harmonic mean of `2^register` across
all 4096 registers (with the standard Flajolet et al. bias-correction
constant, and a linear-counting correction for small cardinalities) gives
a strikingly accurate estimate of how many *distinct* visitor ids have ever
been merged in -- using a fixed 4KB of storage per link, regardless of
whether that link has had 10 or 10,000,000 visitors.

**Accuracy tradeoff:** the theoretical relative standard error of HLL is
`1.04 / sqrt(m)`. With `m = 4096` that's about **1.6%**. The unit tests in
`src/hll.rs` (`estimate_within_tolerance_for_known_cardinality`) assert a
10% tolerance rather than ~1.6%, because HLL's error is a *standard
deviation*, not a hard ceiling -- it's a statistical estimate, and for
cardinalities in the thousands an unlucky draw can land a few sigma out.
10% gives comfortable headroom so the test is a genuine correctness check
without being flaky. The integration test
`hll_unique_visitor_estimate_within_tolerance` repeats this at the HTTP
level with 2000 known-unique visitor ids plus 500 repeat visits from
already-counted visitors, and asserts: (a) the exact click count is
2500 (500 + 2000, no repeats lost), and (b) the HLL estimate stays within
10% of 2000 -- proving repeat visits do not inflate the unique estimate.

## Architecture

```
Client
  |
  v
axum router (src/lib.rs)
  |-- POST /api/register            create a user, get an API key
  |-- POST /api/links               create a short link (auth required)
  |-- GET  /api/links                list my links (auth required)
  |-- GET  /api/links/:code/analytics  exact clicks + HLL estimate + daily series (auth + ownership required)
  |-- GET  /:code                   redirect + record click + merge HLL
  |-- GET  /                        minimal static HTML/JS UI
  |
  v
PostgreSQL (users, links, click_events tables + links_id_seq sequence)
```

* **Auth**: simple API-key bearer auth (`Authorization: Bearer lp_...`).
  No passwords, no JWT -- the key itself is the credential, generated
  server-side at registration. This is a standard, idiomatic pattern for
  service/API auth in Rust and keeps the interesting complexity where it
  belongs (the two problems above), not in a token/refresh story.
* **Visitor identity** for the HLL sketch: an `X-Visitor-Id` header if
  present (used by the test suite and any programmatic caller that wants
  deterministic, known visitor ids), else a persistent `lp_vid` cookie the
  server sets on first visit and reads back on subsequent visits.
* **sqlx** is used with compile-time-checked queries (`sqlx::query!` /
  `query_scalar!`) -- every SQL query in this codebase is checked against
  the real Postgres schema at `cargo build` time, so a typo'd column name
  or a type mismatch is a compile error, not a runtime surprise.
* **Migrations** live in `migrations/` and are embedded at compile time via
  `sqlx::migrate!`, applied at startup (`main.rs`) and at the start of the
  integration test suite (`tests/api.rs`) against a completely separate
  `linkpulse_test` database.

## Running it

```bash
# 1. Postgres: create a role + two databases (linkpulse, linkpulse_test)
#    -- see setup_db.sql for the role-creation statement used in dev.

# 2. Copy .env.example to .env and adjust DATABASE_URL / DATABASE_URL_TEST
#    if your Postgres credentials differ.

cargo build --release
cargo test              # runs unit tests (base62, hll) + integration tests against linkpulse_test
./target/release/linkpulse   # serves on :3000 by default
```

Then open `http://localhost:3000/` for the minimal UI, or drive it directly:

```bash
curl -s -X POST localhost:3000/api/register -H 'content-type: application/json' \
  -d '{"username":"alice"}'
# => {"username":"alice","api_key":"lp_..."}

curl -s -X POST localhost:3000/api/links \
  -H "authorization: Bearer lp_..." -H 'content-type: application/json' \
  -d '{"target_url":"https://example.com"}'
# => {"code":"7","target_url":"https://example.com","click_count":0,...}

curl -i localhost:3000/7   # 302 redirect, records a click

curl -s localhost:3000/api/links/7/analytics -H "authorization: Bearer lp_..."
# => {"code":"7","click_count":1,"unique_visitors_estimate":1,"clicks_by_day":[...]}
```

## What was simplified, and why

* **Auth** is API-key based rather than JWT -- see above; this keeps the
  project's complexity budget spent on the two genuinely interesting
  correctness problems (collision-free ids, HLL) rather than on a
  token-refresh/expiry story that wouldn't add to the portfolio narrative.
* **HLL implementation is hand-rolled**, not the Postgres `hll` extension
  -- explained above; this was a deliberate choice to demonstrate the
  algorithm, not a fallback because something was unavailable.
* **Visitor identity** is a simple header-or-cookie scheme rather than a
  fingerprinting/analytics-vendor-grade identity system, which is out of
  scope for what this project is demonstrating.
