-- When a lease ended (unix milliseconds), for the history of a unit. Null on
-- a live lease, and on leases that ended before this column existed.
ALTER TABLE leases ADD COLUMN ended_at INTEGER;
