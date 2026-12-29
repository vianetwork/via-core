-- Height zero preserves existing rows, but a new update at zero would sort behind older updates.
ALTER TABLE via_wallets ALTER COLUMN l1_block_number DROP DEFAULT;
