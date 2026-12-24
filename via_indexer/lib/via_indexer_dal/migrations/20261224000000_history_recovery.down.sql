-- Do not remove published evidence or an unfinished recovery during a downgrade.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM history_blocks) OR EXISTS (SELECT 1 FROM history_repairs)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.indexer_metadata)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.history_blocks)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.via_wallets)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.deposits)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.withdrawals) THEN
        RAISE EXCEPTION 'Preserve the history database and reconcile before downgrading';
    END IF;
END $$;

DROP TABLE via_history_rebuild.history_blocks, via_history_rebuild.indexer_metadata,
    via_history_rebuild.deposits, via_history_rebuild.withdrawals, via_history_rebuild.via_wallets;
DROP SCHEMA via_history_rebuild;
DROP TABLE archived_deposits, archived_withdrawals, archived_wallets, archived_blocks;
DROP TABLE history_repairs, history_blocks;
