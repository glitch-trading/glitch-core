-- Maintained set of unresolved client IDs, so send checks do not scan history.
-- Each trigger recomputes membership for one client from its own indexed events.
CREATE TABLE unresolved_orders (
    source TEXT NOT NULL CHECK (source IN ('intent', 'attempt')),
    client_id TEXT NOT NULL,
    PRIMARY KEY (source, client_id)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER unresolved_intent AFTER INSERT ON events BEGIN
    DELETE FROM unresolved_orders WHERE source = 'intent' AND client_id = NEW.client_id;
    INSERT INTO unresolved_orders SELECT 'intent', NEW.client_id WHERE (
        SELECT state FROM events WHERE client_id = NEW.client_id ORDER BY seq DESC LIMIT 1
    ) IN ('pending', 'accepted', 'unknown', 'open');
END;

CREATE TRIGGER unresolved_attempt AFTER INSERT ON position_attempts BEGIN
    INSERT INTO unresolved_orders VALUES ('attempt', NEW.client);
END;

CREATE TRIGGER unresolved_attempt_event AFTER INSERT ON position_events BEGIN
    DELETE FROM unresolved_orders WHERE source = 'attempt' AND client_id = NEW.client;
    INSERT INTO unresolved_orders SELECT 'attempt', NEW.client WHERE
        coalesce((SELECT state FROM position_events WHERE client = NEW.client
                  ORDER BY sequence DESC LIMIT 1), 'pending')
            IN ('pending', 'accepted', 'partial', 'unknown')
        OR EXISTS(SELECT 1 FROM position_events WHERE client = NEW.client
                  GROUP BY client HAVING count(*) <> max(sequence));
END;

-- Backfill journals created before this table existed.
INSERT INTO unresolved_orders SELECT 'intent', client_id FROM intents AS intent WHERE (
    SELECT state FROM events WHERE client_id = intent.client_id ORDER BY seq DESC LIMIT 1
) IN ('pending', 'accepted', 'unknown', 'open');

INSERT INTO unresolved_orders SELECT 'attempt', client FROM position_attempts AS a WHERE
    coalesce((SELECT state FROM position_events WHERE client = a.client
              ORDER BY sequence DESC LIMIT 1), 'pending')
        IN ('pending', 'accepted', 'partial', 'unknown')
    OR EXISTS(SELECT 1 FROM position_events WHERE client = a.client
              GROUP BY client HAVING count(*) <> max(sequence));
