ALTER TABLE indexer_metadata
    DROP CONSTRAINT bitcoin_checkpoint_has_hash,
    DROP COLUMN stopped,
    DROP COLUMN required_l1_hash,
    DROP COLUMN required_l1_block,
    DROP COLUMN last_indexer_l1_hash;
