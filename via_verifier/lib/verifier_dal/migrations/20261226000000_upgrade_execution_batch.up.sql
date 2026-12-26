-- Old stores do not identify the batch that executed each upgrade.
-- Leave those entries unknown until their evidence can be reconciled.
ALTER TABLE protocol_versions
    ADD COLUMN executed_l1_batch_number BIGINT,
    ADD CONSTRAINT upgrade_execution_batch CHECK (
        executed_l1_batch_number IS NULL OR (
            executed AND executed_l1_batch_number >= 0
            AND (executed_l1_batch_number = 0) = (upgrade_tx_hash = decode(repeat('00', 32), 'hex'))
        )
    );
