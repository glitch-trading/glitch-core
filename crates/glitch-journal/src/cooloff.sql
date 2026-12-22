CREATE TABLE IF NOT EXISTS cooloff (
 version TEXT PRIMARY KEY,
 losses INTEGER NOT NULL CHECK(losses>0), hours INTEGER NOT NULL CHECK(hours>0),
 probation_cap TEXT NOT NULL, operators TEXT NOT NULL,
 reset_seq INTEGER NOT NULL CHECK(reset_seq>=0), latch INTEGER, until_ms INTEGER,
 CHECK((latch IS NULL)=(until_ms IS NULL))
) STRICT;
CREATE TABLE IF NOT EXISTS cooloff_closes (
 seq INTEGER PRIMARY KEY,
 run TEXT NOT NULL, version TEXT NOT NULL REFERENCES cooloff(version),
 group_key TEXT NOT NULL, instance INTEGER NOT NULL,
 known INTEGER NOT NULL CHECK(known IN (0,1)), closed_ms INTEGER NOT NULL CHECK(closed_ms>=0),
 gross TEXT, fees TEXT, funding TEXT, impact TEXT, net TEXT,
 CHECK((known=1)=(net IS NOT NULL)),
 FOREIGN KEY(run,version,group_key,instance) REFERENCES position_instances(run,version,group_key,instance),
 UNIQUE(run,version,group_key,instance,known)
) STRICT;
CREATE TABLE IF NOT EXISTS cooloff_audit (
 seq INTEGER PRIMARY KEY,
 version TEXT NOT NULL, at_ms INTEGER NOT NULL,
 action TEXT NOT NULL CHECK(action IN ('declare','tighten','loosen','latch','reset','denied')),
 operator TEXT, detail TEXT NOT NULL
) STRICT;
