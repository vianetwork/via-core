-- An older copy has no independent evidence of its contents or which stop began a replay.
-- Leave these fields empty until a verified scan or a new repair supplies them.
ALTER TABLE indexer_metadata ADD COLUMN repair_token UUID;
ALTER TABLE history_repairs ADD COLUMN repair_token UUID;
ALTER TABLE via_history_rebuild.indexer_metadata
    ADD COLUMN repair_token UUID,
    ADD COLUMN replay_from BIGINT;
ALTER TABLE archived_blocks ADD COLUMN effect_hash BYTEA CHECK (octet_length(effect_hash) = 32);

-- Use one definition for the visible history and the isolated writer.
-- Only scanned heights with payments or wallet changes need a digest.
DO $$
DECLARE
    store TEXT;
BEGIN
    FOREACH store IN ARRAY ARRAY['public', 'via_history_rebuild'] LOOP
        EXECUTE format('ALTER TABLE %I.history_blocks ADD COLUMN effect_hash BYTEA CHECK (octet_length(effect_hash) = 32)', store);
        EXECUTE format('CREATE INDEX deposits_height ON %I.deposits (block_number)', store);
        EXECUTE format('CREATE INDEX withdrawals_height ON %I.withdrawals (block_number)', store);

        -- Hash Bitcoin-derived values with explicit byte order and stable field boundaries.
        -- Wallet order breaks ties within a role and height, but generated IDs and local write times can change.
        EXECUTE format($view$
            CREATE VIEW %1$I.history_effects AS
            WITH effects AS (
                SELECT block_number AS height, 1 AS kind,
                       jsonb_build_array(1, block_number, priority_id, encode(tx_id, 'hex'), sender, receiver,
                                         value, encode(calldata, 'hex'), encode(canonical_tx_hash, 'hex'), created_at) AS data
                FROM %1$I.deposits
                UNION ALL
                SELECT block_number, 2,
                       jsonb_build_array(2, block_number, encode(tx_id, 'hex'), vout, id, receiver,
                                         l2_tx_log_index, value, timestamp)
                FROM %1$I.withdrawals
                UNION ALL
                SELECT l1_block_number, 3,
                       jsonb_build_array(3, l1_block_number, role, address, tx_hash,
                                         row_number() OVER (PARTITION BY l1_block_number, role ORDER BY id))
                FROM %1$I.via_wallets
            )
            SELECT height, count(*) FILTER (WHERE kind = 1) AS deposits,
                   count(*) FILTER (WHERE kind = 2) AS withdrawals,
                   count(*) FILTER (WHERE kind = 3) AS wallets,
                   sha256(convert_to(jsonb_agg(data ORDER BY data::text COLLATE "C")::text, 'UTF8')) AS effect_hash
            FROM effects GROUP BY height
        $view$, store);
    END LOOP;
END $$;
