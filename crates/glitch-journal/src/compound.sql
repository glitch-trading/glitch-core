CREATE TABLE IF NOT EXISTS position_instances (
 run TEXT NOT NULL, version TEXT NOT NULL, group_key TEXT NOT NULL,
 instance INTEGER NOT NULL CHECK(instance>0), plan_hash TEXT NOT NULL,
 PRIMARY KEY(run,version,group_key,instance)
) STRICT;
CREATE TABLE IF NOT EXISTS position_attempts (
 client TEXT PRIMARY KEY,
 schema_version INTEGER NOT NULL CHECK(schema_version=1),
 run TEXT NOT NULL, version TEXT NOT NULL, group_key TEXT NOT NULL,
 instance INTEGER NOT NULL CHECK(instance>0), decision INTEGER NOT NULL CHECK(decision>0),
 leg TEXT NOT NULL, attempt INTEGER NOT NULL CHECK(attempt>0),
 decision_ms INTEGER NOT NULL, instrument TEXT NOT NULL, buy INTEGER NOT NULL,
 price TEXT NOT NULL, quantity TEXT NOT NULL, reduce_only INTEGER NOT NULL,
 quantity_unit TEXT NOT NULL, cash_unit TEXT NOT NULL,
 cause TEXT REFERENCES position_attempts(client), relation TEXT CHECK(relation IN ('replace','cancel','compensate')),
 FOREIGN KEY(run,version,group_key,instance) REFERENCES position_instances(run,version,group_key,instance),
 UNIQUE(run,version,group_key,instance,decision,leg,attempt)
) STRICT;
CREATE TABLE IF NOT EXISTS position_events (
 seq INTEGER PRIMARY KEY,
 client TEXT NOT NULL REFERENCES position_attempts(client),
 sequence INTEGER NOT NULL CHECK(sequence>0),
 state TEXT NOT NULL CHECK(state IN ('accepted','partial','filled','canceled','rejected','unknown')),
 source_ms INTEGER NOT NULL, received_ms INTEGER NOT NULL, effective_ms INTEGER NOT NULL,
 execution TEXT, revision INTEGER, buy INTEGER, quantity TEXT, cash TEXT, fee TEXT, fee_unit TEXT,
 UNIQUE(client,sequence), UNIQUE(execution,revision)
) STRICT;
