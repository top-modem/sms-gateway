-- Phone number known to be stored in the SIM's own-number phonebook (per ICCID), so the
-- background writer touches each remote SIM once.
CREATE TABLE IF NOT EXISTS sim_number_written (
    iccid TEXT PRIMARY KEY NOT NULL,
    phone_number TEXT NOT NULL,
    written_at TEXT NOT NULL DEFAULT (datetime('now'))
);
