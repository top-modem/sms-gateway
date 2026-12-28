-- UK 12-28: 77,000 SIM cards (every SIM a pool presented); lookups by number scanned them all.
CREATE INDEX IF NOT EXISTS idx_sim_cards_phone_number ON sim_cards (phone_number);
