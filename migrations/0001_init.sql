-- LinkPulse initial schema.
--
-- Design notes:
--   * links.id is a BIGSERIAL (backed by a Postgres sequence). Every INSERT
--     atomically consumes the next sequence value -- two concurrent inserts
--     can NEVER receive the same id. The short code is derived from that id
--     via a deterministic base62 encoding, so uniqueness is guaranteed by
--     construction, not by random-and-hope-no-collision.
--   * click_count is incremented with `UPDATE links SET click_count =
--     click_count + 1` which Postgres executes as a single atomic
--     read-modify-write under the row lock -- no lost updates under
--     concurrency, no read-then-write race in application code.
--   * hll_registers is a hand-rolled HyperLogLog sketch (4096 single-byte
--     registers = 4KB) used to estimate the number of *distinct* visitors
--     without storing a per-visitor row. Because merging a value into the
--     sketch requires read-modify-write of the whole register array, we lock
--     the link row with `SELECT ... FOR UPDATE` before merging, which
--     serializes concurrent HLL merges on the same link (this is the one
--     place we trade some parallelism for correctness).

CREATE TABLE users (
    id          BIGSERIAL PRIMARY KEY,
    username    TEXT NOT NULL UNIQUE,
    api_key     TEXT NOT NULL UNIQUE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE links (
    id              BIGSERIAL PRIMARY KEY,
    code            TEXT NOT NULL UNIQUE,
    target_url      TEXT NOT NULL,
    owner_id        BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    is_custom_alias BOOLEAN NOT NULL DEFAULT FALSE,
    click_count     BIGINT NOT NULL DEFAULT 0,
    hll_registers   BYTEA NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_links_owner ON links(owner_id);
CREATE INDEX idx_links_code ON links(code);

CREATE TABLE click_events (
    id          BIGSERIAL PRIMARY KEY,
    link_id     BIGINT NOT NULL REFERENCES links(id) ON DELETE CASCADE,
    clicked_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX idx_click_events_link_day ON click_events(link_id, clicked_at);
