DO $$
BEGIN
    -- Any scan position means the earlier reader may have stopped, and that record is gone.
    IF EXISTS (SELECT 1 FROM indexer_metadata) OR EXISTS (SELECT 1 FROM history_blocks)
        OR EXISTS (SELECT 1 FROM history_repairs) THEN
        RAISE EXCEPTION 'Payment history exists. Restore the backup from before this migration instead.';
    END IF;
END $$;
ALTER TABLE indexer_metadata ADD COLUMN stopped BOOLEAN NOT NULL DEFAULT FALSE;
DROP TABLE archived_deposits, archived_withdrawals, archived_wallets, archived_blocks, history_repairs;
DROP VIEW history_effects;
DROP TABLE history_blocks;
DROP INDEX deposits_height, withdrawals_height;
