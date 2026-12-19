-- 18c: provenance for media_variants owned by media.processing.
-- The legacy media scope 1..12 is frozen and never appended to.
CREATE TABLE media_variant_provenance (
    variant_id INTEGER PRIMARY KEY,
    media_id INTEGER NOT NULL,
    file_size INTEGER NOT NULL,
    modified_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    FOREIGN KEY (variant_id) REFERENCES media_variants(id) ON DELETE CASCADE
);

CREATE INDEX idx_media_variant_provenance_media
    ON media_variant_provenance(media_id);
