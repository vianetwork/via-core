-- Removing evidence could let an older reader publish a copy that the current reader refused.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM history_repairs WHERE repair_token IS NOT NULL OR published_at IS NULL)
        OR EXISTS (SELECT 1 FROM indexer_metadata WHERE stopped OR repair_token IS NOT NULL)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.indexer_metadata)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.history_blocks)
        OR EXISTS (SELECT 1 FROM via_history_rebuild.history_effects)
        OR EXISTS (SELECT 1 FROM history_blocks WHERE effect_hash IS NOT NULL)
        OR EXISTS (SELECT 1 FROM archived_blocks WHERE effect_hash IS NOT NULL) THEN
        RAISE EXCEPTION 'Preserve payment history and its recovery evidence before downgrading';
    END IF;
END $$;

DROP VIEW history_effects, via_history_rebuild.history_effects;
DROP INDEX deposits_height, withdrawals_height, via_history_rebuild.deposits_height, via_history_rebuild.withdrawals_height;
ALTER TABLE history_blocks DROP COLUMN effect_hash;
ALTER TABLE via_history_rebuild.history_blocks DROP COLUMN effect_hash;
ALTER TABLE archived_blocks DROP COLUMN effect_hash;
ALTER TABLE via_history_rebuild.indexer_metadata DROP COLUMN repair_token, DROP COLUMN replay_from;
ALTER TABLE history_repairs DROP COLUMN repair_token;
ALTER TABLE indexer_metadata DROP COLUMN repair_token;
