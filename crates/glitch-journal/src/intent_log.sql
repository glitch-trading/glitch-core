CREATE TABLE IF NOT EXISTS intent_log (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    log_id BLOB NOT NULL CHECK (length(log_id) = 16)
) STRICT;
