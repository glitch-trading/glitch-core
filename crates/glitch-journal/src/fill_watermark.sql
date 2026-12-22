CREATE TABLE IF NOT EXISTS fill_watermark (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    through_ms INTEGER NOT NULL CHECK (through_ms >= 0)
) STRICT;
