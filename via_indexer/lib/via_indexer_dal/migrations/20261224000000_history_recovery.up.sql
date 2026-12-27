-- Block hashes use the 32 bytes from Bitcoin headers, in wire order.
-- A verified later proposal can extend the path past the last processed payment block.
-- Only processed blocks have payment counts, including zero for empty blocks.
-- Only processed blocks with payments, wallet changes or a later dependency need a digest.
CREATE TABLE history_blocks (
    height BIGINT PRIMARY KEY CHECK (height BETWEEN 1 AND 4294967295),
    hash BYTEA NOT NULL CHECK (octet_length(hash) = 32),
    parent_hash BYTEA NOT NULL CHECK (octet_length(parent_hash) = 32),
    required_height BIGINT,
    required_hash BYTEA CHECK (octet_length(required_hash) = 32),
    deposits INTEGER,
    withdrawals INTEGER,
    wallets INTEGER,
    effect_hash BYTEA CHECK (octet_length(effect_hash) = 32),
    CHECK ((required_height IS NULL) = (required_hash IS NULL)),
    CHECK (required_height > height),
    CHECK (num_nonnulls(deposits, withdrawals, wallets) IN (0, 3)),
    CHECK (deposits >= 0 AND withdrawals >= 0 AND wallets >= 0)
);
CREATE INDEX history_wallet_dependencies ON history_blocks (required_height, height)
    WHERE required_height IS NOT NULL;
CREATE INDEX deposits_height ON deposits (block_number);
CREATE INDEX withdrawals_height ON withdrawals (block_number);

-- The reader compares its position with Bitcoin on every poll, so it no longer records a stop.
-- A store the earlier reader stopped has no blocks to compare and stays refused until an explicit reset.
ALTER TABLE indexer_metadata DROP COLUMN stopped;

-- One row per rewind, written in the transaction that also replaces the payments.
CREATE TABLE history_repairs (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    replaced_height BIGINT NOT NULL,
    replaced_hash TEXT NOT NULL,
    anchor_height BIGINT NOT NULL,
    repaired_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Each archived row keeps its original fields, including row IDs and database timestamps.
-- LIKE also copies NOT NULL names, and a restore would then rename those of the original tables.
CREATE TABLE archived_deposits AS SELECT r.id AS repair_id, a.* FROM history_repairs r, deposits a WITH NO DATA;
CREATE TABLE archived_withdrawals AS SELECT r.id AS repair_id, a.* FROM history_repairs r, withdrawals a WITH NO DATA;
CREATE TABLE archived_wallets AS SELECT r.id AS repair_id, a.* FROM history_repairs r, via_wallets a WITH NO DATA;
CREATE TABLE archived_blocks AS SELECT r.id AS repair_id, a.* FROM history_repairs r, history_blocks a WITH NO DATA;
ALTER TABLE archived_deposits ALTER repair_id SET NOT NULL, ADD FOREIGN KEY (repair_id) REFERENCES history_repairs;
ALTER TABLE archived_withdrawals ALTER repair_id SET NOT NULL, ADD FOREIGN KEY (repair_id) REFERENCES history_repairs;
ALTER TABLE archived_wallets ALTER repair_id SET NOT NULL, ADD FOREIGN KEY (repair_id) REFERENCES history_repairs;
ALTER TABLE archived_blocks ALTER repair_id SET NOT NULL, ADD FOREIGN KEY (repair_id) REFERENCES history_repairs;

-- Hash Bitcoin-derived values with explicit byte order and stable field boundaries.
-- Wallet order breaks ties within a role and height, but generated IDs and local write times can change.
CREATE VIEW history_effects AS
WITH effects AS (
    SELECT block_number AS height, 1 AS kind,
           jsonb_build_array(1, block_number, priority_id, encode(tx_id, 'hex'), sender, receiver,
                             value, encode(calldata, 'hex'), encode(canonical_tx_hash, 'hex'), created_at) AS data
    FROM deposits
    UNION ALL
    SELECT block_number, 2,
           jsonb_build_array(2, block_number, encode(tx_id, 'hex'), vout, id, receiver,
                             l2_tx_log_index, value, timestamp)
    FROM withdrawals
    UNION ALL
    SELECT l1_block_number, 3,
           jsonb_build_array(3, l1_block_number, role, address, tx_hash,
                             row_number() OVER (PARTITION BY l1_block_number, role ORDER BY id))
    FROM via_wallets
)
SELECT height, count(*) FILTER (WHERE kind = 1) AS deposits,
       count(*) FILTER (WHERE kind = 2) AS withdrawals,
       count(*) FILTER (WHERE kind = 3) AS wallets,
       sha256(convert_to(jsonb_agg(data ORDER BY data::text COLLATE "C")::text, 'UTF8')) AS effect_hash
FROM effects GROUP BY height;
