# Via Bitcoin history indexer

The indexer records deposits and withdrawal outputs from Bitcoin. It computes the corresponding Via transaction hash for
each deposit. For withdrawals, the Bitcoin transaction ID and output number identify each payment. Several outputs can
carry the same withdrawal reference.

History follows the Bitcoin tip. A deposit can appear before Via credits the account. A withdrawal output can appear as
soon as the reader sees its Bitcoin block. Neither observation guarantees the block will stay on the active chain.

## Checkpoints and wallet changes

The scan position records the height and hash of the last Bitcoin block the indexer finished. A scan starts with the
wallets in effect after that block. If block 43 changes the bridge, the old wallet still covers every payment in 43. The
indexer saves payments, wallets and the scan position together. Block 44 uses the new wallet. Two eligible changes to
the same role in one block cancel each other, even when they name the same address.

Use a Bitcoin node with full blocks and a synced transaction index (`txindex=1`). On restart the indexer fetches the
configured bootstrap by Bitcoin transaction ID and checks its start height, wallets and normalized ID against history.
Input scripts can make the IDs differ. Restore access or correct a changed configuration before restarting.

During catch-up the reader starts the next batch as soon as it has saved the last one. Allow for sustained Bitcoin RPC
traffic until it catches up.

If a funding transaction is missing, the reader retries from its saved scan position. Unreadable withdrawal metadata on
a bridge spend can also stall deposits. The reader skips an ineligible wallet instruction. In particular, a bridge
proposal needs a nonempty set of distinct
[eligible verifiers](../docs/adr/0023-check-bridge-proposals-at-the-approval-block.md). An invalid proposal cannot
cancel a valid one in the same block.

### Scan stalls with `Cannot verify bridge proposal`

An approval in 43 can use a proposal mined through the end of 43. If the proposal first appears in 44, the indexer keeps
the old bridge and moves past 43. It saves the hash of 44 as evidence until it scans that block. Governance can issue a
new approval.

An unconfirmed proposal, a missing block or inconsistent evidence stalls the scan. The reader retries, so deposits and
withdrawals can fall behind. Check the proposal ID and approval height in the log against Bitcoin Core's active chain.
Check the transaction index and block availability. If the proposal never confirms, escalate to the indexer maintainer.
Only [a new scan from the bootstrap](#move-to-a-new-history-database) can add payments an older reader missed.

## Upgrading the history indexer

An empty database starts at the configured bootstrap. **A store from before `history_blocks` cannot resume**, whether or
not the earlier reader had stopped it. Its rows carry no evidence of the branch they came from. The reader refuses at
startup and changes nothing. Never fill in hashes or heights from today's chain.

Never start an older image on a migrated database, because it can add payments without recording their blocks. The down
migration runs only on an empty history. Otherwise go back by restoring the backup.

### Move to a new history database

Fill a new database while the earlier reader keeps serving the old one, so nobody sees missing payments.

1. Back up the old database. Leave it, its reader and its schema unchanged.
2. Create an empty database, apply every migration and grant the [privileges](#privileges-and-timeouts). Grant the API
   `SELECT` on `deposits` and `withdrawals`.
3. Start one new reader on it with the same bootstrap and `restart_indexing=false`.
4. When the new reader is at the Bitcoin tip, run the query below on each database and compare the results with `diff`.
   Replace 43 with the lower of the two scan positions. An earlier reader that has stopped keeps its last position.
   - A payment only in the new database is one the earlier reader missed. Confirm it in Bitcoin. A repeated row is a
     separate payout. Reverse the byte order of a withdrawal's `tx` before looking it up.
   - A payment only in the old database means stop and look it up in Bitcoin. Continue only if a reorganization moved it
     to the block in the new database or removed it from the active chain.
5. Point the API at the new database. Check one known deposit and one known withdrawal.
6. Keep the old reader and database running until the new history is accepted. To go back, point the API at the old
   database again.

```sql
SELECT 'deposit' AS kind, block_number, encode(tx_id, 'hex') AS tx, priority_id::text AS reference,
       encode(canonical_tx_hash, 'hex') AS via_hash, receiver, value
FROM deposits WHERE block_number <= 43
UNION ALL
SELECT 'withdrawal', block_number, encode(tx_id, 'hex'), id, NULL, receiver, value
FROM withdrawals WHERE block_number <= 43
ORDER BY kind, block_number, tx, reference, receiver, value;
```

The scan makes about two Bitcoin calls per block, one after another. In a rehearsal with nearly empty blocks, 1,000
blocks took 77 seconds at a 15 ms round trip to the Bitcoin node and 384 seconds at 98 ms. Real blocks take longer.

The first start and every reset also walk the Bitcoin headers between the bootstrap's start height and the block that
mined it, two calls per block. The testnet gap is 13,661 blocks. Health answers during the walk, but no payments appear
yet. A restart before the reader has passed that block repeats the walk once on its first poll.

### Replace the history in place

Use this only if a second database is impossible. **Payments disappear and return oldest first, so recent ones are
missing for the entire scan.** At the rates above, 68,000 blocks take at least 1.5 hours at 15 ms and 7 hours at 98 ms.
Stop every reader, back up the entire database including sequences, rehearse the restore, migrate and then
[reindex](#reindexing) once. Going back means restoring that backup.

### Privileges and timeouts

The reader needs `READ COMMITTED`, `USAGE` on the `public` schema and on `via_wallets_id_seq`, `SELECT` on
`history_effects` and these table privileges. It never needs `TRUNCATE`.

| Tables                                                          | Writer privileges                      |
| --------------------------------------------------------------- | -------------------------------------- |
| `history_blocks`, `indexer_metadata`                            | `SELECT`, `INSERT`, `UPDATE`, `DELETE` |
| `deposits`, `withdrawals`, `via_wallets`                        | `SELECT`, `INSERT`, `DELETE`           |
| `history_repairs`, `archived_blocks`                            | `SELECT`, `INSERT`                     |
| `archived_deposits`, `archived_withdrawals`, `archived_wallets` | `INSERT`                               |

Allow `statement_timeout` to cover a read of every payment, wallet and block. The reader does that at startup and before
each repair. The transaction stays open while the reader waits for Bitcoin. Allow `idle_in_transaction_session_timeout`
to cover the reads for 100 blocks plus one header read for each block between a wallet approval and its proposal,
whichever came first. If it is shorter, every poll fails at the same approval. The header walk on a first start or reset
must fit as well.

## When Bitcoin replaces a block

The reader repairs its own records in the same poll. It archives the replaced rows, scans the new branch up to the
height people could already see and switches payments, wallets and scan position in one transaction. Until then everyone
sees the old history. The next poll reads newer blocks. No balance, vote, signature or Bitcoin payout changes. The
[decision record](../docs/adr/0024-repair-only-verified-payment-history.md) explains the design.

If an approval in 43 depended on a proposal in 44, replacing only 44 also replaces 43. The new branch may not have mined
the proposal yet. The old history then stays visible until it does.

After a stop, a crash or a lost connection people see either the complete old history or the complete repaired one. The
next poll reads which one was saved and continues. A branch that returns needs no operator. This read-only query lists
finished repairs.

```sql
SELECT id, anchor_height, replaced_height, replaced_hash, repaired_at
FROM history_repairs
ORDER BY id DESC
LIMIT 20;
```

## If payment history stops updating

Existing records stay visible while new payments are missing. The reader keeps polling and logs
`Failed to process new blocks` with the reason each time. A warning that Bitcoin replaced a block needs no action,
because the next poll repairs it. Nothing in the database records a refusal, so alert on the metrics. Before rollout,
name a responder and a backup and check that both alerts reach a person.

```promql
# For 15 minutes: more than one block behind, or the Bitcoin check fails and reports NaN.
via_verifier_btc_watch_last_indexed_block_number
  unless via_verifier_btc_watch_last_indexed_block_number >= via_verifier_btc_watch_current_block_number - 1

# No poll yet, or no new block because the Bitcoin node or the database lock is stuck.
absent(via_verifier_btc_watch_last_indexed_block_number)
  or changes(via_verifier_btc_watch_last_indexed_block_number[3h]) == 0
```

1. Check service exits and logs. The reader checks its history right after the health endpoint starts, and a refusal
   there ends the process. If a slow `history_owner` query is the last message, another reader holds the database lock.
2. Compare the saved height and hash below with an independent Bitcoin node on the same network. A quiet period without
   payments is normal.
3. Find the logged reason in the table.
4. Confirm the saved hash matches and the reader follows new blocks before clearing the alert.

```sql
SELECT last_indexer_l1_block, last_indexer_l1_hash, required_l1_block, required_l1_hash, updated_at
FROM indexer_metadata
WHERE module = 'l1_indexer';
```

Rebuild means [filling a new database](#move-to-a-new-history-database) while people still see this one. Reindex in
place only if that is impossible, because it hides payments until the scan ends.

| Logged reason                                                                                           | What it means                                                                                            | What to do                                                                    |
| ------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `Retry the scan`, `Check node synchronization`, `replaced by`, `different branches`, an RPC error       | The Bitcoin node is behind, changed branch during the poll or did not answer.                            | The reader retries. Check the node if it persists.                            |
| `Cannot verify bridge proposal`                                                                         | A proposal has no confirmed block.                                                                       | See [above](#scan-stalls-with-cannot-verify-bridge-proposal).                 |
| `Bitcoin fork exceeds the history repair limit`                                                         | More than 100 saved blocks were replaced.                                                                | Confirm the active branch with an independent node, then rebuild.             |
| `Incomplete stored Bitcoin ancestry`, `No retained history`                                             | The fork reaches the bootstrap or a block it depends on.                                                 | Confirm the bootstrap is mined on the active branch, then rebuild.            |
| `Payment history differs from its stored blocks`, `Saved Bitcoin position differs from the stored path` | Rows are missing or changed, tables come from different backups, or the store predates `history_blocks`. | Restore one complete backup. For an older store, rebuild.                     |
| `no block hash`                                                                                         | An older reader wrote this store.                                                                        | Rebuild.                                                                      |
| `Missing or zero history checkpoint`, `Invalid history checkpoint`                                      | Rows exist without a usable scan position.                                                               | Restore one complete backup, or rebuild. Guessing a height can skip payments. |
| `Undated wallet in via_wallets`                                                                         | An older reader saved a wallet without its Bitcoin height.                                               | Rebuild. Do not assign a height from insertion order.                         |
| `History bootstrap transaction changed`, `History bootstrap wallets changed`                            | The configured bootstrap is not the one this history started from.                                       | Correct the configuration.                                                    |

Keep the database and logs until the cause is known. The
[comparison](../docs/adr/0027-check-payment-history-before-repairing-it.md) detects a changed amount even when counts
agree. It cannot authenticate a backup or find a payment the reader never recorded.

## Reindexing

**Every start with `restart_indexing=true` deletes the active history, block records and wallets.** Turn it off again
after one start. A reset keeps earlier archives, restores the bootstrap wallets and scans from the next block. Payments
are missing until the scan reaches them. The reader ignores `start_l1_block_number` because a partial replay could start
with the wrong wallets.

Stop other history readers before a reset. Updated readers take the same database lock for scans and startup, but older
readers can still overwrite the reset checkpoint. If any bootstrap role has no addresses, the reset fails and the
previous history stays intact.
