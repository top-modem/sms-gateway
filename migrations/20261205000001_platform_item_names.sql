-- Item ids are per platform (WhatsApp: WorldCode 1008, RedLine 1000). RedLine's names used to
-- overwrite the shared WorldCode catalog, so names reported by a platform are kept apart.
CREATE TABLE IF NOT EXISTS platform_item_names (
    platform  TEXT NOT NULL,
    item_id   TEXT NOT NULL,
    item_name TEXT NOT NULL,
    PRIMARY KEY (platform, item_id)
);

-- Re-download the WorldCode catalog at the next start to undo the overwritten names.
DELETE FROM app_settings WHERE key = 'worldcode_item_catalog_last_sync_at';

-- One number can wait for item 1000 on both platforms (two different apps): the row key needs
-- the platform, or one platform's order overwrites the other's.
CREATE TABLE firefox_platform_items_new (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id     TEXT NOT NULL,
    country_id  TEXT NOT NULL,
    phone_num   TEXT NOT NULL,
    iccid       TEXT,
    sim_id      TEXT,
    status      TEXT NOT NULL DEFAULT 'waiting',
    created_at  TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    updated_at  TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    platform    TEXT NOT NULL DEFAULT 'worldcode',
    UNIQUE(platform, item_id, country_id, phone_num)
);
INSERT INTO firefox_platform_items_new (id, item_id, country_id, phone_num, iccid, sim_id, status, created_at, updated_at, platform)
SELECT id, item_id, country_id, phone_num, iccid, sim_id, status, created_at, updated_at, platform FROM firefox_platform_items;
DROP TABLE firefox_platform_items;
ALTER TABLE firefox_platform_items_new RENAME TO firefox_platform_items;
CREATE INDEX IF NOT EXISTS idx_firefox_platform_items_item_id ON firefox_platform_items (item_id);
CREATE INDEX IF NOT EXISTS idx_firefox_platform_items_phone ON firefox_platform_items (phone_num, country_id);
CREATE INDEX IF NOT EXISTS idx_firefox_platform_items_status ON firefox_platform_items (status);
