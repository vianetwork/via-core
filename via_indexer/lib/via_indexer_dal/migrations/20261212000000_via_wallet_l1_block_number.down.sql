DROP INDEX IF EXISTS idx_via_wallets_l1_block_number;
ALTER TABLE via_wallets
DROP COLUMN IF EXISTS l1_block_number;
