# One transfer followed by three quiet years

An account already holds funds on Via. It sends one ordinary L2 transfer. Nobody else arrives to share the cost. Can the
recipient withdraw three years later, even if this is the last customer Via ever serves?

**Waiting four hours buys no Bitcoin fee reduction in this example.** The same transactions still go to Bitcoin. A
smaller record could reduce the bill, but it changes when a verifier can first see the batch. The first experiment worth
running is a combined batch and proof reference with separate verifier votes. Keep the existing withdrawal path as a
control.

This is research for [issue #497](https://github.com/vianetwork/via-core/issues/497). All Via amounts below are
synthetic. **Production savings unknown.** There is no matched deployment measurement, implementation of the proposed
format or decision to change the protocol.

## What one customer costs

Each row starts with funded wallets, one wallet input per publisher, two voting verifiers and a fixed 10 satoshis per
virtual byte (sat/vB). The transfer consumes 100,000 gas. The last column sums modeled Bitcoin fees across payers. The
votes column covers both verifiers.

| Scenario                                                   | Sequencer (sat) | Votes (sat) | Recipient payout fee (sat) | Bitcoin total (sat) |
| ---------------------------------------------------------- | --------------: | ----------: | -------------------------: | ------------------: |
| No activity for three years                                |               0 |           0 |                          0 |                   0 |
| Transfer, separate batch and proof messages                |           8,033 |       7,486 |                          0 |              15,519 |
| Same transfer, four-hour seal timer                        |           8,033 |       7,486 |                          0 |              15,519 |
| Transfer, combined record and short votes                  |           2,760 |       3,220 |                          0 |               5,980 |
| Separate messages, then a withdrawal after three years     |          16,066 |      14,972 |                      2,540 |              33,578 |
| Combined record for the transfer, then the same withdrawal |          10,793 |      10,706 |                      2,540 |              24,039 |

The last two rows include the transfer. Each adds one unchanged 15,519 sat settlement round and a 2,540 sat payout. That
payout is a quote for a specified shape. Actual transaction fees require
[previous outputs and payer evidence](evidence.md). The 9,539 sat difference combines a different layout with a
different fee calculation. [Holding the fee calculation fixed](reproduce.md#separate-size-from-price) isolates the
effect of bytes.

The transfer earns 125 sat-equivalent of L2 fee credit under the fixture's pricing inputs. Even if all of it could be
spent on Bitcoin, the combined round would still be short 5,855 sat. The credit does not establish spendable BTC in any
party's wallet. The customer's principal stays outside revenue.

## Withdrawal after three years

An ordinary transfer creates settlement work even without a bridge deposit. A withdrawal adds a new request that needs
to become final before the signers pay it. No accounting change or historic pull request alone identifies which activity
drove an operator's losses.

The experiment assumes the original wallets need no new funding transaction. Add a dedicated setup or release to the
only customer who needs it. At an illustrative 1,000 sat a day for the sequencer alone, 1,095 idle days add 1,095,000
sat even with zero users. The two withdrawal cases then reach 1,128,578 and 1,119,039 sat respectively. Actual standby,
data availability, proving, archive, recovery and liquidity costs remain unknown. Neither figure is a full operating
budget.

A later withdrawal still needs recoverable evidence, an operator able to execute the request, funded Bitcoin payers, a
verifier quorum and the bridge signers. A missing signer or archive can prevent payment even with sufficient funds.
Preserve existing obligations through a restart, a fee spike and a funding period change. An unfunded obligation remains
open.

## What to try and what would rule it out

1. Replay [the fixed cases](reproduce.md) and independently serialize the proposed record. Confirm which fields readers
   need before voting. Reject the design if removing the earlier publication prevents independent discovery, proof
   verification, ordering or recovery.
2. Exercise the [other designs and failure cases](alternatives.md), including a passive recipient and no next user.
   Separate a smaller fee from a subsidy, delayed settlement or reduced service.
3. Use [the peer evidence](precedents.md) to identify who pays during silence. Require a supported way to recover after
   three years, even when the ordinary data window has passed.

Keep the traffic, fees by payer, evidence states and expected decisions portable. The
[re-fork guidance](../refork-target-and-upstream-direction.md#what-current-via-core-work-does-meanwhile) and
[prior art](../refork-preparation-prior-art.md) leave Era scheduling, database wiring and prover adapters outside those
cases. A future ZKsync OS implementation would need to pass the same cases with its own measured inputs. No re-fork is
approved here.
