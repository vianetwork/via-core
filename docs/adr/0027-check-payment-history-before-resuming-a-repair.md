---
status: accepted
date: 2026-12-26
---

# Check payment history before resuming a repair

A block hash and row counts cannot distinguish two payments in the same block. A restore can also pair a stopped reader
with a replay prepared for a different wallet decision.

Keep the [separate replay and comparison](0024-repair-only-verified-payment-history.md). When a block changes payments
or wallets, store a checksum of the Bitcoin-derived fields with the block. Include the transaction and output
identities, payment values and wallet order. Exclude local insertion times and generated IDs.

An approval in block 2 can depend on a proposal in 3 without changing a wallet or payment. Once the reader reaches 3,
the checkpoint no longer records that dependency. Losing it from block 2 could let a fork skip the approval. For each
processed block with a dependency, store SHA-256 of the block height, required height, required block hash and any
payment and wallet checksum, in that order. Heights are eight bytes each, most significant byte first. Use the 32 hash
bytes in Bitcoin wire order and append the 32 checksum bytes only when present. Other blocks keep their old checksums.

Record one repair identifier with the stop, its plan and the isolated copy. The copy also records its first replayed
height. Save the stop before reading the wallets needed to resume.

Check the original history, earlier dependencies and opening wallets before accepting a fork replay. Compare a restored
history independently from the configured bootstrap transaction. Preserve both copies if they disagree or if a stop
lacks the evidence needed to resume. Never infer a missing checksum from the restored rows alone.

Treat the checksum encoding as stored data. A change to the fields, their order or their encoding must explain how to
verify older evidence before upgrading it. Preserve mismatches for independent replay and reconciliation.

The checks cost storage and verification time. They help detect accidentally mixed copies. They cannot authenticate a
backup or protect against replacing the data and its evidence together. Preserve one consistent recovery point across
both schemas. These checks do not authorize changes to balances, votes, withdrawals or signing.
