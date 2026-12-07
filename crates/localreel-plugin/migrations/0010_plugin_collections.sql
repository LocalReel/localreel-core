-- Plugin-proposed category shelves. The plugin never writes the browsing
-- tables directly: the host validates the batch, stores it here, and the
-- consumer API only exposes enabled rows.
CREATE TABLE IF NOT EXISTS plugin_collections (
    plugin_id TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    title TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (plugin_id, collection_id)
);

CREATE TABLE IF NOT EXISTS plugin_collection_items (
    plugin_id TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    series_key TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (plugin_id, collection_id, series_key)
);

CREATE INDEX IF NOT EXISTS plugin_collection_items_lookup
    ON plugin_collection_items (plugin_id, collection_id, position);
