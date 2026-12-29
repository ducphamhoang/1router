-- Per-request prompt/cache facts extracted from dataset logs by the prune
-- (telemetry::dataset_prune) before it drops the raw lines, so cache hit
-- rates can still be analysed after the raw JSONL is gone.
--
-- `request_id` is the dataset-log record id (INSERT OR IGNORE keeps a re-run
-- idempotent). `*_tokens` come from the response's own `usage` block and are
-- NULL when the response carried none; `input_tokens` includes cached tokens.
-- `prefix_messages`/`prefix_bytes` are how much of this prompt repeats the
-- start of an earlier request of the same (user, provider, model) in the same
-- file - the part a prefix cache could have served. `chain_id` is the first
-- request of the conversation this one extends.
CREATE TABLE dataset_cache_stats (
    request_id      TEXT PRIMARY KEY,
    created_at      TEXT NOT NULL,
    provider_id     TEXT,
    pool_id         TEXT,
    model           TEXT,
    user_id         TEXT,
    wire_format     TEXT,
    stream          INTEGER NOT NULL DEFAULT 0,
    complete        INTEGER NOT NULL DEFAULT 1,
    input_bytes     INTEGER NOT NULL DEFAULT 0,
    n_messages      INTEGER NOT NULL DEFAULT 0,
    prefix_messages INTEGER NOT NULL DEFAULT 0,
    prefix_bytes    INTEGER NOT NULL DEFAULT 0,
    chain_id        TEXT,
    input_tokens    INTEGER,
    cached_tokens   INTEGER,
    output_tokens   INTEGER,
    ttfb_ms         INTEGER,
    total_ms        INTEGER
);
CREATE INDEX idx_dataset_cache_stats_time ON dataset_cache_stats(created_at);
CREATE INDEX idx_dataset_cache_stats_model ON dataset_cache_stats(model, created_at);
