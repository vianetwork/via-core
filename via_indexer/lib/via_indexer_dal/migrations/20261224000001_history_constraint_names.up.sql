-- PostgreSQL 18 copies NOT NULL names with LIKE.
-- A restore can then rename the original constraint if its copy is restored first.
-- Give only the colliding copies distinct names so a restored catalog still matches.
DO $$
DECLARE
    rule RECORD;
BEGIN
    FOR rule IN
        SELECT copied.conrelid::regclass AS target, copied.conname
        FROM (VALUES
            ('archived_blocks'::regclass, 'history_blocks'::regclass),
            ('archived_deposits', 'deposits'),
            ('archived_withdrawals', 'withdrawals'),
            ('archived_wallets', 'via_wallets'),
            ('history_repairs', 'indexer_metadata')
        ) AS tables(target, source)
        JOIN pg_constraint copied ON copied.conrelid = tables.target
        JOIN pg_constraint original ON original.conrelid = tables.source AND original.conname = copied.conname
        WHERE copied.contype = 'n' AND original.contype = 'n'
    LOOP
        EXECUTE format('ALTER TABLE %s RENAME CONSTRAINT %I TO %I',
                       rule.target, rule.conname, 'via_copy_' || rule.conname);
    END LOOP;
END $$;
