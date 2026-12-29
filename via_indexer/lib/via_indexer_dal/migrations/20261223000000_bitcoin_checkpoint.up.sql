-- A height-only row cannot prove which branch its payments came from.
-- Keep it for reconciliation and require a hash on new checkpoints.
ALTER TABLE indexer_metadata
    ADD COLUMN last_indexer_l1_hash TEXT,
    ADD COLUMN required_l1_block BIGINT,
    ADD COLUMN required_l1_hash TEXT,
    ADD COLUMN stopped BOOLEAN NOT NULL DEFAULT FALSE,
    ADD CONSTRAINT bitcoin_checkpoint_has_hash CHECK (
        last_indexer_l1_hash IS NOT NULL AND
        ((required_l1_block IS NULL AND required_l1_hash IS NULL) OR
         (required_l1_block IS NOT NULL AND required_l1_block > last_indexer_l1_block AND required_l1_hash IS NOT NULL))
    ) NOT VALID;
