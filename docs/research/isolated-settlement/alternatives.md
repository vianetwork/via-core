# Settlement alternatives and failure cases

Start with [one funded account and no later traffic](README.md). Evaluate each design against the same job, the same
paid fee rate and a withdrawal after three years. The examples below are synthetic. Real operator costs, effective
settings and peer margins remain unknown.

## The budget for one customer

The sequencer spends 8,033 sat in the [separate-message model](reproduce.md). Even a **98.2%** reduction would leave a
budget of 144 whole sat. At 10 sat/vB that buys 14 whole vB. The
[standard transaction policy](https://github.com/bitcoin/bitcoin/blob/v32.0/src/policy/policy.h) in Bitcoin Core 32
alone requires 65 non-witness bytes. One ordinary signed input with change takes more. This rules out that target for a
**dedicated** standard Bitcoin transaction at the same rate. It says nothing about a partner absorbing the cost.

At most 125 sat of fee credit is available in the transfer example. Sequencer break-even needs a 98.444% reduction if
every unit converts at par, or 99.689% if execution needs the 100 sat floor. Those thresholds still omit the verifiers.
Raising the quote can fund a bill without reducing it.

### Compare who pays

All figures are sat at 10 sat/vB with two voters. The sequencer column includes any modeled voter reimbursement. The
unreimbursed portion appears under voters. These are possible designs, with different evidence and timing. None has
demonstrated equivalent service.

| Transfer settlement                           | Sequencer | Voters |  Total | What changes                                                             |
| --------------------------------------------- | --------: | -----: | -----: | ------------------------------------------------------------------------ |
| Separate publication, proof and votes         |     8,033 |  7,486 | 15,519 | Reference case                                                           |
| Combined record and short votes               |     2,760 |  3,220 |  5,980 | Batch first appears with proof                                           |
| Each vote carries the full record             |     2,240 |  3,220 |  5,460 | Each voter republishes the evidence                                      |
| Three parties contribute inputs to one record |     4,740 |      0 |  4,740 | Publisher funds a joint decision before inclusion                        |
| Each vote carries a short pointer             |       140 |  3,220 |  3,360 | Root moves off Bitcoin and voters need another way to discover the batch |
| Joint record using a shared output            |     2,770 |      0 |  2,770 | Changes approval, rotation and recovery                                  |
| Joint record, one combined blob               |     2,010 |      0 |  2,010 | Also changes data framing and how readers find the parent                |

The pointer case attributes only two extra 7-vB increments to the sequencer. The system still spends 3,360 sat. A third
168-vB vote raises that to 5,040. A third full-record vote reverses the ranking against a combined record and three
short votes, 8,190 versus 7,590. See [the payer tests](experiments/isolated_test.go) and
[the alternate layouts](experiments/threshold_test.go).

Charge the first user for any dedicated setup. The 201-vB joint case costs 2,010 sat with a ready output, 3,120 with a
new 111-vB funding transaction, or 4,380 if a separate 126-vB release is also necessary. Funds locked in an output
reduce liquidity separately from miner fees. [Setup cases](experiments/setup_test.go) include low rates and
per-transaction rounding.

### First experiment and rejection criteria

Try the 276-vB combined record with independent 161-vB votes first. It aims to keep both DA locations and a public
record before voting. A bare 32-byte root, including a commitment hidden in a key, leaves a new reader without an
explicit location, ordering or batch identity. The smaller joint designs also change who has to be online at the same
instant.

For the combined case, specify how the proof binds to a batch without referring to a separate earlier Bitcoin
transaction. Preserve the parent, state, sequence, sender and both exact blob identifiers. The size estimate sets a
budget. Whether the fields and existing checks fit remains open. Require old and new readers to agree on the transition,
including a replaced publication, a vote on the old branch and a verifier change around the proof's inclusion height.
Keep the existing rules for [maturity](../../adr/0009-observe-at-the-tip-and-act-behind-maturity-depth.md),
[who may vote](../../adr/0015-verifier-set-at-proof-inclusion-decides-finalization.md),
[completed verdicts](../../adr/0016-record-only-completed-proof-verdicts.md),
[blob identity](../../adr/0018-require-exact-celestia-blob-ids.md) and
[proof binding](../../adr/0022-bind-proofs-to-inscribed-batches.md) as checks on the proposal. An accepted rule is not
proof of implementation. Stop the experiment if equivalent checks require new authority, unrecoverable private state or
an unapproved change in guarantees.

## When volume stays low

**An absolute deadline must survive restarts.** Keep it with the oldest obligation and close at the earliest of
capacity, a mandatory deadline or the promised age. A sliding timer lets a stream of arrivals postpone the first one. A
funded early close can offer earlier submission. It cannot promise a Bitcoin confirmation time. A receipt must say what
is still provisional and who can finish the job if the operator stops.

The [batching cases](experiments/batching_test.go) close before an arrival exactly at the deadline. Holding the 15,519
sat round constant gives these results.

| Traffic                                              | Five seconds | Four hours | 72 hours | Seven days |
| ---------------------------------------------------- | -----------: | ---------: | -------: | ---------: |
| No actions in 90 days                                |            0 |          0 |        0 |          0 |
| One action a day, exactly 24 hours apart for 90 days |           90 |         90 |       30 |         13 |
| One action a minute for one day, 250 slots           |        1,440 |          6 |        6 |          6 |

Entries count rounds. At one action a day, 90 rounds cost 1,396,710 sat against 11,250 sat-equivalent of credit. Even 13
cost 201,747. The saving comes from other arrivals and longer exposure. [Service tests](experiments/service_test.go)
also vary arrival spacing and check the boundary against the millisecond replay, which admits a transaction at the exact
deadline.

**Keep a fee target as a diagnostic.** A target of 1.25 times 15,519 requires 156 transfers at 125 sat. With 157
arrivals, closing at 156 leaves one waiting forever or forces a second round at the deadline. All 157 fit together. A
1.20 target still needs 149. An idle interval before closing can miss a second burst just outside that interval. Paying
for acceleration should cover the incremental cost of another round, with a stated maximum and refund rule. No future
buyer belongs in the funding plan.

**Quote only future work.** A [bounded price experiment](experiments/quote_test.go) uses a fresh, complete,
non-overlapping window of observed fees and charged gas. It caps the settlement term at twice its starting basis and
moves by at most 10% per update. It holds prices still on missing evidence or zero gas. This cannot repay a deficit if
nobody returns. Dividing by active users also fails at zero and would charge one customer the entire bill. The wider
[pricing replay](experiments/pricing_test.go) varies the gas divisor, old user ceilings, deposits and outstanding
requests. Its default sensitivity case uses **three** votes. The primary comparison explicitly uses two. Deposit credit
can hide the cost of serving ordinary transfers.

**Rate and coin selection have limits.** At 167 sat per 1,000 vB the compact round costs 101 sat. At 168 it costs 103. A
102 sat budget covers only the former. A cheap publication does not lock in later vote fees. Use exact units, round each
transaction separately, test relay constraints and reserve the ceiling for subsequent steps. A single available input
leaves no selection gain. Combining four extra inputs of 68 vB each at 5 sat/vB costs 1,360 sat to avoid only 444 sat at
a later 1.63 sat/vB. Splitting coins for parallel publication also incurs a first-use cost. Waiting for low fees has no
upper time bound.

## How to stay funded through silence

For each payer and each asset, start with the smaller of spendable balance and authorized budget. Deduct outstanding
commitments and standby over the promised period. Before accepting optional work, reserve its remaining steps, any
additional independent exit and a bounded retry. Count posted spend once. Carry unsettled holds through budget renewal.
A fee quote, user balance or another party's positive balance cannot make an unavailable input spendable.

At 50 sat/vB one round costs 40,165 for the sequencer and 18,717 per voter. A transfer plus one independent exit needs
155,198 across three payers before the payout. With 1,200,000 sat and 1,000 per day in standby, the sequencer has 24,670
left after those two rounds in three years. A third independently paid round exceeds its budget by 15,495. An unmined
replacement alone does not count as a third round. At five years standby alone exceeds the budget. See
[the funding ledger](experiments/funding_test.go), [return of demand](experiments/reserve_test.go) and
[offer limits](experiments/offers_test.go). A retrospective affordable window cannot fund a promise by itself.

An accepted deposit cannot be declined retroactively. A proposed prepaid entry needs an enforceable gate and a reclaim
path for underfunded sends, including a decision for old addresses. Keeping an exit reserve per initial depositor fails
if a transfer creates another independent holder. Charging the full exit to a departing user can strand a small balance.
Preserve existing obligations and distinguish
[expected and observed payouts](../../adr/0004-separate-expected-withdrawals-from-observed-payments.md). A finite
reserve and a wind-down date cannot guarantee an unlimited number of withdrawals.

### Putting the checkpoint in a payout

The existing path selects finalized requests. A payout authorizing its own finalization would reverse that order. Adding
32 bytes to a hypothetical 183-vB payout increases its price from 1,830 to 2,150 sat. Comparing it only to the 2,540
quote would hide that increase. A frozen-state exit from an already final balance might avoid another round, but
preventing a second claim and debiting the balance on restart would require new rules. One dedicated restoration round
brings the 2,540 example back to 18,059 sat. Check both the passive recipient and an unavailable signer, and preserve
[approval-block checks](../../adr/0023-check-bridge-proposals-at-the-approval-block.md). An advance from a liquidity
provider buys speed and leaves the underlying settlement obligation.

## If traffic returns

A [burst replay](experiments/priority_test.go) sends 43,200 actions over three hours, with 1,000 seeded block sequences,
one sender slot and six-block waits. Prioritizing the oldest ready proof changes the 95th percentile from first seal to
first vote from 108.19 to 4.29 hours. Both schedules still use 173 rounds and take about 345 hours after the burst to
drain at the median. A hypothetical 2,000-slot limit yields 22 rounds. Gas, proof circuits, data limits and restart time
may prevent that size. These are queue simulations. They do not measure service performance.

One hundred rounds at two sequential six-block waits and ten minutes per block take 200 hours on average. That exceeds
the [169-hour DA window](https://cips.celestia.org/cip-034.html) if the data is posted at the start and first read only
at settlement. Measure each blob's age at its first verified read. Retain checked copies and demonstrate recovery with
the original operator absent. Data retention alone does not supply a missing pointer or the authority to pay. Range
checkpoints can help a backlog, but one isolated batch provides no range to share. Moving the list off Bitcoin creates
another archive and discovery requirement.

The [DA calculation](experiments/sizes_test.go) gives 320 shares for ten 1,000-byte data blobs and ten 13,786-byte proof
blobs. Submitting all twenty together removes 19 fixed charges, or 5,700 micro-TIA at the assumed gas price. A single
customer whose data and proof become ready at different times cannot assume that discount. A combined blob changes the
reader contract.

Finally, price a prover wake-up, retained disk, verified backups, restart drills and signer standby. Even an
illustrative 3,660 sat per proof already exceeds 125 sat of credit with free Bitcoin posting. Scale-to-zero helps only
if the bill actually falls. Delaying proofs until a challenge changes the validity guarantee. A future engine could
change proving costs without eliminating Bitcoin settlement.
