-- Numbers can be on several platforms at once: which SIM is uploaded where, under which country.
CREATE TABLE IF NOT EXISTS sim_platforms (
    sim_id      TEXT NOT NULL,
    platform    TEXT NOT NULL,
    country_id  TEXT NOT NULL,
    uploaded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (sim_id, platform)
);

-- Until now sim_cards.country_code marked the upload on the single active platform.
INSERT OR IGNORE INTO sim_platforms (sim_id, platform, country_id)
SELECT id,
       COALESCE((SELECT value FROM app_settings WHERE key = 'platform_active'), 'worldcode'),
       country_code
FROM sim_cards
WHERE country_code IS NOT NULL AND TRIM(country_code) <> '';

INSERT OR IGNORE INTO app_settings (key, value)
SELECT 'platform_enabled', COALESCE((SELECT value FROM app_settings WHERE key = 'platform_active'), 'worldcode');

ALTER TABLE firefox_batch_uploads ADD COLUMN platform TEXT NOT NULL DEFAULT 'worldcode';
-- WorldCode batch ids start with BATCHADD; the others came from RedLine while it was active.
UPDATE firefox_batch_uploads SET platform = 'redline'
WHERE batch_id NOT LIKE 'BATCHADD%'
  AND (SELECT value FROM app_settings WHERE key = 'platform_active') = 'redline';

ALTER TABLE firefox_platform_items ADD COLUMN platform TEXT NOT NULL DEFAULT 'worldcode';
