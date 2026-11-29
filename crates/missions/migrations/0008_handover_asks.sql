-- Every hand-over the owner was asked for, without its bot, mission or item: the daily budget
-- (all missions together) counts these rows, so deleting a bot or a mission (which deletes its
-- `mission_handovers` rows) gives no hand-over of the day back. Rows are pruned once they are
-- well past the 24-hour window.

CREATE TABLE handover_asks (
    id            INTEGER PRIMARY KEY,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX handover_asks_created ON handover_asks(created_at_ms);

-- The hand-overs already recorded count from the start.
INSERT INTO handover_asks (created_at_ms) SELECT created_at_ms FROM mission_handovers;
