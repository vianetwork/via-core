# VIA L1 indexer

- Index the deposits and compute the L2 hash.

User should be able to find his deposit transaction User should be able to find his withdraw transaction and the current
status Index the Bitcoin node fee Index the withdrawal fee

Index the L1 deposit transaction and map it with the L2 hash.

## Reindexing

`restart_indexing` deletes all indexed history and wallets, then replays every block after the bootstrap block.
The indexer ignores `start_l1_block_number`: wallets rotate by block height, so a partial replay would start with the wrong wallets.
