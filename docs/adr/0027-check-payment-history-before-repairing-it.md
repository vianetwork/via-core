---
status: accepted
date: 2026-12-27
---

# Check payment history against its ledger before repairing it

A block hash and row counts cannot distinguish two payments in the same block. A restore can also combine tables from
different backups. Repairing such a history would archive the evidence and keep the gap.

Store one ledger row per block with its hash, its parent and the number of payments and wallet changes. When a block
changes payments or wallets, also store a checksum of the Bitcoin-derived fields. Include the transaction and output
identities, payment values and wallet order. Exclude local insertion times and generated IDs.

An approval in block 2 can depend on a proposal in 3 without changing a wallet or payment. Once the reader reaches 3,
the checkpoint no longer records that dependency. Losing it from block 2 could let a fork skip the approval. For each
processed block with a dependency, store SHA-256 of the block height, required height, required block hash and any
payment and wallet checksum, in that order. Heights are eight bytes each, most significant byte first. Use the 32 hash
bytes in Bitcoin wire order and append the 32 checksum bytes only when present.

Compare every row with the ledger at startup and before each [repair](0024-repair-only-verified-payment-history.md).
Startup also compares the configured bootstrap transaction, start height and wallets. On any difference, write nothing
and report it on every attempt. Never infer a missing checksum from the rows being checked. A store written before the
ledger existed has nothing to compare and needs an explicit reset.

Treat the checksum encoding as stored data. A change to the fields, their order or their encoding must explain how to
verify older evidence before upgrading it.

The checks cost storage and verification time. They help detect accidentally mixed copies. They cannot authenticate a
backup or protect against replacing the data and its evidence together. They do not authorize changes to balances,
votes, withdrawals or signing.
