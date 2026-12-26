CREATE TABLE IF NOT EXISTS unresolved_orders (
    kind TEXT NOT NULL CHECK (kind IN ('intent', 'position')),
    client_id TEXT NOT NULL,
    PRIMARY KEY (kind, client_id)
) STRICT;

DROP TRIGGER IF EXISTS unresolved_intent_event;
DROP TRIGGER IF EXISTS unresolved_position_attempt;
DROP TRIGGER IF EXISTS unresolved_position_event;

CREATE TRIGGER unresolved_intent_event AFTER INSERT ON events BEGIN
    DELETE FROM unresolved_orders WHERE kind = 'intent' AND client_id = NEW.client_id;
    INSERT INTO unresolved_orders
    SELECT 'intent', NEW.client_id
    WHERE (SELECT state FROM events WHERE client_id = NEW.client_id
           ORDER BY seq DESC LIMIT 1) IN ('pending', 'accepted', 'unknown', 'open');
END;

CREATE TRIGGER unresolved_position_attempt AFTER INSERT ON position_attempts BEGIN
    INSERT INTO unresolved_orders VALUES ('position', NEW.client);
END;

CREATE TRIGGER unresolved_position_event AFTER INSERT ON position_events BEGIN
    DELETE FROM unresolved_orders WHERE kind = 'position' AND client_id = NEW.client;
    INSERT INTO unresolved_orders
    SELECT 'position', NEW.client
    WHERE (SELECT state FROM position_events WHERE client = NEW.client
           ORDER BY sequence DESC LIMIT 1) IN ('pending', 'accepted', 'partial', 'unknown')
       OR (SELECT count(*) <> max(sequence) FROM position_events WHERE client = NEW.client);
END;
