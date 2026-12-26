-- Keep a concurrent approval from losing its execution evidence during rollback.
LOCK TABLE protocol_versions IN ACCESS EXCLUSIVE MODE;
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM protocol_versions WHERE executed_l1_batch_number > 0) THEN
        RAISE EXCEPTION 'preserve the recorded upgrade execution batches and reconcile before rollback';
    END IF;
END $$;

ALTER TABLE protocol_versions DROP COLUMN executed_l1_batch_number;
