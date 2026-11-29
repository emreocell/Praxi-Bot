-- Audit log hash chain. Each new row stores the hash of the row before it
-- (`prev_hash`) and its own hash over its content, and `audit_head` stores the
-- newest hash. An edited row, a removed row and a removed tail then show up in
-- `GET /v1/audit/verify` even when the append-only triggers were dropped and
-- put back. Rows written before this migration keep NULL hashes ("legacy").
ALTER TABLE audit_log ADD COLUMN prev_hash TEXT;
ALTER TABLE audit_log ADD COLUMN hash TEXT;

CREATE TABLE audit_head (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    last_id        INTEGER NOT NULL,
    last_hash      TEXT NOT NULL,
    chain_start_id INTEGER NOT NULL
);
