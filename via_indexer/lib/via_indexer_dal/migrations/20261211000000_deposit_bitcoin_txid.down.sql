DROP INDEX deposits_receiver;
DROP INDEX deposits_sender;
ALTER TABLE deposits DROP COLUMN bitcoin_txid;
