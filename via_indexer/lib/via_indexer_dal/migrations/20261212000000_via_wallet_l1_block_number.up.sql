-- Older rows get height 0 until restart_indexing rewrites them.
-- Copied from main node wallet height migration, minus BEGIN/COMMIT that would end sqlx's transaction:
-- https://github.com/vianetwork/via-core/blob/3694bf7e2712a3ff1530f98d420cba1b262457f1/core/lib/dal/migrations/20250905110631_via_l1_blocks.up.sql#L1-L7
ALTER TABLE via_wallets
ADD COLUMN l1_block_number BIGINT NOT NULL DEFAULT 0;

CREATE INDEX idx_via_wallets_l1_block_number
ON via_wallets(l1_block_number);
