# VIA L1 indexer

- Index the deposits and compute the L2 hash.

User should be able to find his deposit transaction User should be able to find his withdraw transaction and the current
status Index the Bitcoin node fee Index the withdrawal fee

Index the L1 deposit transaction and map it with the L2 hash.

The Bitcoin Core node needs `txindex=1`: the indexer fetches each Deposit's parent transaction by txid.
