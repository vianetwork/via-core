-- The original tables and their constraint names stay untouched in both directions.
DO $$
DECLARE
    rule RECORD;
BEGIN
    FOR rule IN
        SELECT conrelid::regclass AS target, conname
        FROM pg_constraint
        WHERE contype = 'n' AND starts_with(conname, 'via_copy_')
          AND conrelid::regclass IN ('archived_blocks', 'archived_deposits', 'archived_withdrawals',
                                    'archived_wallets', 'history_repairs')
    LOOP
        EXECUTE format('ALTER TABLE %s RENAME CONSTRAINT %I TO %I',
                       rule.target, rule.conname, substr(rule.conname, length('via_copy_') + 1));
    END LOOP;
END $$;
