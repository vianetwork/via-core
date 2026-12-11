-- Txid in display byte order, as tx_id. Indexer fills rows stored before this column at startup.
ALTER TABLE deposits ADD COLUMN bitcoin_txid BYTEA;
CREATE INDEX deposits_sender ON deposits (sender);
CREATE INDEX deposits_receiver ON deposits (receiver);
