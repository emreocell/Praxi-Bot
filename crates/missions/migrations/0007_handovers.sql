-- A CAPTCHA a mission session parked for the owner on the live page (one row per tool call).
-- While a row is open (`settled_at_ms` NULL) the bot's whole browser is locked for everything
-- but the owner's live view. The row outlives the session and a restart; its deadline
-- (`expires_at_ms`) is absolute and never moves.
--
-- An owner answer takes a bounded lease (`lease_until_ms`) fenced by `lease_token`, bumped on
-- every claim: only the holder of the current token can settle the row, and only before the
-- deadline. Settled rows stay (outcome and time) so the per-item, per-mission and daily
-- hand-over budgets survive restarts.

CREATE TABLE mission_handovers (
    call_id        TEXT PRIMARY KEY,
    mission_id     TEXT NOT NULL REFERENCES missions(id),
    item_key       TEXT NOT NULL,
    bot_id         TEXT NOT NULL,
    run_id         TEXT NOT NULL,
    kind           TEXT NOT NULL,
    created_at_ms  INTEGER NOT NULL,
    expires_at_ms  INTEGER NOT NULL,
    lease_token    INTEGER NOT NULL DEFAULT 0,
    lease_until_ms INTEGER,
    settled_at_ms  INTEGER,
    outcome        TEXT
);

CREATE INDEX mission_handovers_open ON mission_handovers(settled_at_ms, expires_at_ms);
CREATE INDEX mission_handovers_item ON mission_handovers(mission_id, item_key);
CREATE INDEX mission_handovers_created ON mission_handovers(created_at_ms);

-- A step only the owner can do on the site (`live_only`: a code, a phone or SMS check, a
-- CAPTCHA) waits at most until this time; then the item fails. NULL when not parked live.
ALTER TABLE mission_items ADD COLUMN live_until_ms INTEGER;

-- Items parked live before this column existed get a deadline from now.
UPDATE mission_items
   SET live_until_ms = CAST(strftime('%s', 'now') AS INTEGER) * 1000 + 8 * 3600 * 1000
 WHERE status = 'blocked' AND live_only = 1;
