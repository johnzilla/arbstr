-- Dead-letter for pending settlements that exceeded MAX_SETTLEMENT_ATTEMPTS.
--
-- Eviction used to DELETE the row: the operator had already paid the
-- provider for the tokens, but the settlement record — reservation id,
-- amount, metadata — was gone, along with any chance of manual replay
-- or audit. Evicted rows are now moved here instead.
CREATE TABLE IF NOT EXISTS evicted_settlements (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    type TEXT NOT NULL CHECK(type IN ('settle', 'release')),
    reservation_id TEXT NOT NULL UNIQUE,
    amount_msats INTEGER,
    metadata TEXT NOT NULL,
    created_at TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    evicted_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_evicted_settlements_evicted_at
    ON evicted_settlements(evicted_at);
