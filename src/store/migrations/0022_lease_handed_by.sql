-- Who handed a lease to the process that holds it (`clerk hand`, `acquire
-- --held-by`): the holder JSON of that agent session or user. Null on every
-- other lease. A lease with it set is process-held: it never expires while
-- its process runs.
ALTER TABLE leases ADD COLUMN handed_by TEXT;
-- A process-held lease past its end: the handing session was told that
-- someone waits for the unit. Re-armed when the lease is extended.
ALTER TABLE leases ADD COLUMN overdue_told INTEGER NOT NULL DEFAULT 0;
