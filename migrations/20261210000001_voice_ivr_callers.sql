-- Callers whose calls were IVRs reading a voice code (WhatsApp, Dola, ...): such a caller is
-- never a Viber flash call, whose code would be its number.
CREATE TABLE IF NOT EXISTS voice_ivr_callers (
    phone TEXT PRIMARY KEY NOT NULL,
    app TEXT,
    calls INTEGER NOT NULL DEFAULT 1,
    last_seen TEXT NOT NULL DEFAULT (datetime('now'))
);
