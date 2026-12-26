CREATE INDEX transactions_via_deposit_id_idx ON transactions (signature)
    WHERE octet_length(signature) = 32;

CREATE INDEX transactions_via_executed_height_idx ON transactions ((GREATEST(l1_block_number, 0)), l1_batch_number)
    WHERE is_priority AND (miniblock_number IS NOT NULL OR l1_batch_number IS NOT NULL);
