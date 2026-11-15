-- The state the last holder left a unit in: free text with its writer and
-- time. The three columns are set together or all null.
ALTER TABLE units ADD COLUMN note TEXT;
ALTER TABLE units ADD COLUMN note_by TEXT;
ALTER TABLE units ADD COLUMN note_at INTEGER;
