package fees

import (
	"math"
	"math/rand"
	"slices"
	"strings"
	"testing"
)

func sample() evidence {
	return evidence{
		first: 10, last: 12, chain: map[uint32]blockID{10: 110, 11: 111, 12: 112},
		walletComplete: true, historyComplete: true,
		transactions: make(map[txID]transaction), previous: make(map[outpoint]sat),
	}
}

func (e *evidence) include(id txID, h, index uint32, tx transaction) {
	tx.nIn, tx.nOut = len(tx.inputs), len(tx.outputs)
	e.transactions[id] = tx
	e.observations = append(e.observations, observation{id, position{h, index, e.chain[h]}, mined})
}

// Synthetic reference pair for both fee and batch comparisons.
// Each base reserves a funding output, a commit and a reveal.
func (e *evidence) addPair(base txID, wallet role, purpose kind) {
	c, v := base+1, base+2
	fund := outpoint{base, 0}
	e.previous[fund] = 100000
	e.include(c, 10, uint32(base), transaction{
		inputs: []outpoint{fund}, outputs: []sat{98414, 330}, wallet: wallet, payer: operator, stage: commit})
	e.include(v, 11, uint32(base), transaction{
		inputs: []outpoint{{c, 0}, {c, 1}}, outputs: []sat{95532}, wallet: wallet, payer: operator, stage: reveal})
	e.records = append(e.records, record{pair{c, v}, 10, wallet, purpose, known(4782), true})
}

func singlePair() evidence {
	e := sample()
	e.addPair(100, sequencer, publication)
	return e
}

func (e *evidence) payment(base txID, h uint32, payer funding, outputs ...sat) {
	p := outpoint{base, 0}
	e.previous[p] = 100000
	e.include(base+1, h, uint32(base), transaction{
		inputs: []outpoint{p}, outputs: outputs, wallet: coordinator, payer: payer})
}

func check(t *testing.T, e evidence) report {
	t.Helper()
	r, err := e.compare()
	if err != nil {
		t.Fatal(err)
	}
	if r.miner.sats != r.verified.sats+r.payouts.sats+r.transfers.sats+r.uncertain.sats ||
		r.verified.sats != r.allocated.sats+r.unallocated.sats {
		t.Fatal("fees do not reconcile")
	}
	var recorded, verified sat
	for _, cells := range r.by {
		for _, c := range cells {
			recorded += c.recorded.sats
			verified += c.verified.sats
		}
	}
	if recorded != r.recorded.sats || verified != r.verified.sats {
		t.Fatal("role totals do not reconcile")
	}
	return r
}

func TestSplitAndDuplicate(t *testing.T) {
	e := singlePair()
	e.records = append(e.records, e.records[0])
	e.observations = append(e.observations, e.observations...)
	r := check(t, e)
	if r.duplicateLinks != 1 || r.miner != (total{4468, 2, 0}) || r.recorded != (total{4782, 1, 0}) ||
		r.pricedPairs != 1 || !r.comparisonComplete() || r.recorded.sats-r.verified.sats != 314 ||
		r.by[sequencer][publication] != (comparison{r.recorded, r.verified}) {
		t.Fatal(r)
	}
	t.Log(r.String())
}

func TestCommitOnlyAndStaleLink(t *testing.T) {
	e := singlePair()
	e.observations = e.observations[:1]
	e.records = nil
	r := check(t, e)
	if r.unallocated != (total{1256, 1, 0}) || r.noRecord != 1 || r.loneCommits != 1 ||
		!r.minerComplete() || r.comparisonComplete() || r.by[sequencer][unclassified].verified != r.miner {
		t.Fatal(r)
	}

	e = singlePair()
	e.chain[11] = 511
	r = check(t, e)
	if r.unmatched != 1 || r.recorded.sats != 4782 || r.verified.sats != 1256 ||
		r.detached.sats != 3212 || r.pricedPairs != 0 || r.comparisonComplete() {
		t.Fatal(r)
	}
	e.observations = append(e.observations, observation{102, position{12, 1, 112}, mined})
	r = check(t, e)
	if r.verified.sats != 4468 || r.detached != (total{3212, 1, 0}) || !r.comparisonComplete() {
		t.Fatal(r)
	}
}

func TestRetriesReplacementAndUnlinked(t *testing.T) {
	e := singlePair()
	e.observations[1] = observation{102, position{height: 11}, replaced}
	e.records[0].linked = false
	e.include(103, 12, 101, transaction{inputs: []outpoint{{101, 0}, {101, 1}}, outputs: []sat{95000}, wallet: sequencer, payer: operator, stage: reveal})
	e.records = append(e.records, record{pair{101, 103}, 11, sequencer, publication, known(5314), true})
	r := check(t, e)
	if r.replaced != (total{3212, 1, 0}) || r.unmatched != 1 || r.recorded != (total{10096, 2, 0}) ||
		r.matchedRecorded.sats != 5314 || r.allocated != (total{5000, 2, 0}) || r.comparisonComplete() {
		t.Fatal(r)
	}

	e = singlePair()
	e.records[0].linked = false
	r = check(t, e)
	if r.unlinked != 2 || r.noRecord != 0 || r.verified.sats != 4468 || r.comparisonComplete() {
		t.Fatal(r)
	}
	e.observations[1] = observation{102, position{height: 11}, pending}
	r = check(t, e)
	if r.pending.sats != 3212 || r.verified.sats != 1256 || r.unmatched != 1 || r.loneCommits != 1 {
		t.Fatal(r)
	}
}

func TestRoleKindAndExclusions(t *testing.T) {
	e := singlePair()
	e.addPair(200, sequencer, proof)
	e.addPair(300, verifier, voting)
	e.payment(400, 10, operator, 99000)
	e.payment(500, 11, recipient, 29700, 29700, 29700, 10000)
	e.payment(600, 12, internalTransfer, 60000, 39800)
	e.payment(700, 12, unresolved, 98900)
	r := check(t, e)
	if r.by[sequencer][proof].verified.sats != 4468 || r.by[verifier][voting].recorded.sats != 4782 ||
		r.by[coordinator][unclassified].verified != (total{1000, 1, 0}) || r.recorded.sats != 14346 ||
		r.payouts.sats != 900 || r.transfers.sats != 200 || r.uncertain.sats != 1100 ||
		r.verified.sats != 14404 || r.miner.sats != 16604 || r.noRecord != 4 ||
		r.unallocated.sats != 1000 || r.comparisonComplete() {
		t.Fatal(r)
	}
	t.Log(r.String())
}

func TestPayoutReorgAndRemining(t *testing.T) {
	e := sample()
	e.payment(100, 10, recipient, 29100, 70000)
	e.payment(200, 11, unresolved, 28900, 70000)
	r := check(t, e)
	if r.miner.sats != 2000 || r.verified != (total{}) || r.uncertain.sats != 1100 {
		t.Fatal(r)
	}
	e.chain[11] = 411
	r = check(t, e)
	if r.miner.sats != 900 || r.detached.sats != 1100 {
		t.Fatal(r)
	}
	e.observations = append(e.observations, observation{201, position{12, 1, 112}, mined})
	r = check(t, e)
	if r.miner != (total{2000, 2, 0}) || r.detached.sats != 1100 || r.verified != (total{}) {
		t.Fatal(r)
	}
}

func TestMissingAndZero(t *testing.T) {
	e := sample()
	e.payment(100, 10, operator, 100000)
	r := check(t, e)
	if !r.minerComplete() || r.miner != (total{0, 1, 0}) || r.miner.String() != "0.00000000 BTC (1/1)" {
		t.Fatal(r)
	}
	e.previous = nil
	r = check(t, e)
	if r.minerComplete() || r.miner != (total{0, 0, 1}) || r.missingInputs != 1 ||
		r.miner.String() != "unknown (0/1)" {
		t.Fatal(r)
	}
	e = singlePair()
	e.records[0].fee = amount{}
	r = check(t, e)
	if !r.minerComplete() || r.recorded.missing != 1 || r.comparisonComplete() || r.verified.sats != 4468 {
		t.Fatal(r)
	}
	e = singlePair()
	e.transactions[101] = transaction{inputs: []outpoint{{100, 0}, {999, 1}}, outputs: []sat{98414, 330},
		nIn: 2, nOut: 2, wallet: sequencer, payer: operator, stage: commit}
	r = check(t, e)
	if r.missingInputs != 1 || r.verified != (total{3212, 1, 1}) || r.allocated != (total{}) ||
		r.pricedPairs != 0 || r.minerComplete() || r.comparisonComplete() {
		t.Fatal(r)
	}
	e.previous[outpoint{999, 1}] = 200
	r = check(t, e)
	if !r.comparisonComplete() || r.verified.sats != 4668 {
		t.Fatal(r)
	}
}

func TestBatchInputs(t *testing.T) {
	e := singlePair()
	e.addPair(200, sequencer, proof)
	r := check(t, e)
	if r.pricedPairs != 2 || r.allocated.sats != 8936 || !r.comparisonComplete() {
		t.Fatal(r)
	}
	e.addPair(300, sequencer, publication)
	e.records = e.records[:2]
	e.observations = e.observations[:5]
	r = check(t, e)
	if r.allocated.sats != 8936 || r.unallocated.sats != 1256 || r.verified.sats != 10192 ||
		r.comparisonComplete() || !r.minerComplete() {
		t.Fatal(r)
	}
	e.observations = e.observations[:3]
	r = check(t, e)
	if r.pricedPairs != 1 || r.allocated.sats != 4468 || r.verified.sats != 5724 ||
		r.unmatched != 1 || r.comparisonComplete() {
		t.Fatal(r)
	}
}

func TestWrongParentAndWrongVout(t *testing.T) {
	for _, inputs := range [][]outpoint{
		{{101, 0}, {900, 1}}, {{900, 0}, {101, 1}}, {{101, 1}, {101, 0}},
	} {
		e := singlePair()
		e.previous[outpoint{900, 1}] = 330
		e.previous[outpoint{900, 0}] = 98414
		tx := e.transactions[102]
		tx.inputs = inputs
		e.transactions[102] = tx
		r := check(t, e)
		if r.verified.sats != 4468 || r.unallocated != r.verified || r.badLinks != 1 ||
			r.unmatched != 1 || r.pricedPairs != 0 || r.comparisonComplete() {
			t.Fatal(r)
		}
	}
}

func TestCoverageAndRange(t *testing.T) {
	e := singlePair()
	e.historyComplete = false
	r := check(t, e)
	if !r.incompleteHistory || !r.minerComplete() || r.comparisonComplete() {
		t.Fatal(r)
	}
	e.historyComplete, e.walletComplete = true, false
	r = check(t, e)
	if !r.incompleteScan || r.minerComplete() || r.comparisonComplete() {
		t.Fatal(r)
	}
	e = singlePair()
	e.chain = map[uint32]blockID{10: 110, 12: 112}
	r = check(t, e)
	if r.missingBlocks != 1 || r.missingChain != 1 || r.miner.sats != 1256 || r.minerComplete() {
		t.Fatal(r)
	}
	e = singlePair()
	e.first = 11
	r = check(t, e)
	if r.missingInputs != 2 || r.minerComplete() {
		t.Fatal(r)
	}
	e.previous[outpoint{101, 0}], e.previous[outpoint{101, 1}] = 98414, 330
	r = check(t, e)
	if r.recorded != (total{}) || r.verified != (total{3212, 1, 0}) || r.loneReveals != 1 || r.comparisonComplete() {
		t.Fatal(r)
	}
	e = singlePair()
	e.last = 10
	r = check(t, e)
	if r.miner.sats != 1256 || r.recorded.sats != 4782 || r.unmatched != 1 {
		t.Fatal(r)
	}
	e = singlePair()
	e.transactions = map[txID]transaction{101: e.transactions[101]}
	r = check(t, e)
	if r.missingBodies != 1 || r.miner != (total{1256, 1, 1}) || r.minerComplete() {
		t.Fatal(r)
	}
}

func TestInvalidEvidence(t *testing.T) {
	cases := []struct {
		change func(*evidence)
		want   error
	}{
		{func(e *evidence) { e.previous[outpoint{100, 0}] = -1 }, errMoney},
		{func(e *evidence) { e.previous[outpoint{100, 0}] = maxMoney + 1 }, errMoney},
		{func(e *evidence) { e.transactions[101].outputs[0] = -1 }, errMoney},
		{func(e *evidence) { e.transactions[101].outputs[0] = maxMoney }, errMoney},
		{func(e *evidence) { e.transactions[102].outputs[0] = 100001 }, errMoney},
		{func(e *evidence) { e.transactions[102].inputs[1].vout = 2 }, errSpend},
		{func(e *evidence) { e.transactions[102].inputs[1].vout = 0 }, errSpend},
		{func(e *evidence) { e.transactions[101].inputs[0].parent = 102 }, errSpend},
		{func(e *evidence) { e.include(103, 11, 2, e.transactions[102]) }, errSpend},
		{func(e *evidence) { e.previous[outpoint{101, 1}] = 329 }, errConflict},
		{func(e *evidence) { tx := e.transactions[102]; tx.nOut++; e.transactions[102] = tx }, errConflict},
		{func(e *evidence) { tx := e.transactions[102]; tx.nIn++; e.transactions[102] = tx }, errConflict},
		{func(e *evidence) { e.records = append(e.records, e.records[0]); e.records[1].fee = known(123) }, errConflict},
		{func(e *evidence) {
			e.observations = append(e.observations, observation{101, position{12, 2, 112}, mined})
		}, errConflict},
		{func(e *evidence) { e.first = 13 }, errConflict},
	}
	for _, tc := range cases {
		e := singlePair()
		tc.change(&e)
		if r, err := e.compare(); err != tc.want || r != (report{}) {
			t.Fatalf("rejected evidence gave %v, want %v", err, tc.want)
		}
	}
}

func TestRangeOverflow(t *testing.T) {
	e := sample()
	for i := 1; i <= math.MaxInt64/int(maxMoney)+1; i++ {
		e.payment(txID(i*2), 10, operator, 0)
		e.previous[outpoint{txID(i * 2), 0}] = maxMoney
	}
	if r, err := e.compare(); err != errMoney || r != (report{}) {
		t.Fatal("range overflow was not rejected")
	}
}

func TestRepeatabilityAndPrivacy(t *testing.T) {
	e := singlePair()
	e.addPair(200, sequencer, proof)
	e.addPair(300, verifier, voting)
	e.records = append(e.records, e.records[0])
	e.records[0].linked = false
	e.observations = append(e.observations, e.observations...)
	e.payment(987654321, 12, unresolved, 99900)
	want := check(t, e)
	if strings.Contains(want.String(), "98765432") || !strings.Contains(want.String(), "0.00004782 BTC") {
		t.Fatal("unsafe or imprecise output")
	}
	rng := rand.New(rand.NewSource(42))
	for i := 0; i < 100; i++ {
		if i%2 == 0 {
			slices.Reverse(e.observations)
			rng.Shuffle(len(e.records), func(i, j int) { e.records[i], e.records[j] = e.records[j], e.records[i] })
		}
		got := check(t, e)
		if got != want || got.String() != want.String() {
			t.Fatal("snapshot changed across repetitions")
		}
	}
}

func BenchmarkCompare(b *testing.B) {
	for _, tc := range []struct {
		name          string
		pairs, copies int
	}{{"1000", 1000, 1}, {"10000", 10000, 1}, {"1000x8", 1000, 8}} {
		b.Run(tc.name, func(b *testing.B) {
			e := sample()
			for i := 1; i <= tc.pairs; i++ {
				e.addPair(txID(i*3), sequencer, publication)
			}
			e.records = slices.Repeat(e.records, tc.copies)
			b.ReportAllocs()
			for b.Loop() {
				r, err := e.compare()
				if err != nil || r.verified.sats != sat(tc.pairs)*4468 || r.recorded.sats != sat(tc.pairs)*4782 ||
					r.pricedPairs != tc.pairs || r.duplicateLinks != tc.pairs*(tc.copies-1) || !r.comparisonComplete() {
					b.Fatal("benchmark comparison failed")
				}
			}
		})
	}
}

func TestRoundingAndMultipleInputs(t *testing.T) {
	for _, tc := range []struct {
		n                                       int
		change, returned, recorded, paid, shift sat
	}{
		{1, 99544, 99554, 477, 446, 31},
		{5, 96206, 92772, 8094, 7228, 866},
	} {
		e := singlePair()
		c := e.transactions[101]
		c.nIn = tc.n
		c.inputs = nil
		for i := 0; i < tc.n; i++ {
			p := outpoint{100, uint32(i)}
			e.previous[p] = 100000 / sat(tc.n)
			c.inputs = append(c.inputs, p)
		}
		c.outputs[0] = tc.change
		e.transactions[101] = c
		e.transactions[102].outputs[0] = tc.returned
		e.records[0].fee = known(tc.recorded)
		r := check(t, e)
		if !r.comparisonComplete() || r.verified.sats != tc.paid || r.recorded.sats-r.verified.sats != tc.shift {
			t.Fatal(r)
		}
	}
}

func TestIndependentChainPairAndHistory(t *testing.T) {
	e := singlePair()
	e.records = nil
	r := check(t, e)
	if r.chainPairs != 1 || r.matched != 0 || r.noRecord != 2 || r.loneCommits != 0 ||
		r.loneReveals != 0 || r.unallocated.sats != 4468 || r.comparisonComplete() {
		t.Fatal(r)
	}
	e = singlePair()
	e.records[0].wallet = coordinator
	r = check(t, e)
	if r.chainPairs != 1 || r.matched != 0 || r.badLinks != 1 || r.unallocated.sats != 4468 ||
		r.byRole[coordinator].recorded.sats != 4782 || r.byRole[sequencer].verified.sats != 4468 {
		t.Fatal(r)
	}
	e = singlePair()
	e.chain[10] = 410
	r = check(t, e)
	if r.missingInputs != 2 || r.pricedPairs != 0 || r.minerComplete() || r.miner.sats != 0 || r.miner.missing != 1 {
		t.Fatal(r)
	}
}

func TestRoleTotalsAndRecipientOutput(t *testing.T) {
	e := singlePair()
	e.addPair(200, sequencer, proof)
	e.addPair(300, verifier, voting)
	v := e.transactions[102]
	v.outputs = []sat{65532, 30000}
	v.nOut = 2
	e.transactions[102] = v
	r := check(t, e)
	if r.byRole[sequencer] != (comparison{total{9564, 2, 0}, total{8936, 4, 0}}) ||
		r.byKind[voting] != (comparison{total{4782, 1, 0}, total{4468, 2, 0}}) ||
		r.byKind[publication].verified.sats != 4468 ||
		!strings.Contains(r.String(), "sequencer total | recorded 0.00009564 BTC (2/2) | verified 0.00008936 BTC (4/4)") {
		t.Fatal(r)
	}
}

func TestSameBlockAndArchivedIdentity(t *testing.T) {
	e := singlePair()
	e.observations[1].position = position{10, 101, 110}
	if r := check(t, e); !r.comparisonComplete() || r.chainPairs != 1 {
		t.Fatal(r)
	}
	e.observations[1].index = 99
	if _, err := e.compare(); err != errSpend {
		t.Fatal("child preceded parent")
	}
	e = singlePair()
	e.chain[11] = 411
	e.observations = append(e.observations, e.observations[1])
	if r := check(t, e); r.detached != (total{3212, 1, 0}) {
		t.Fatal(r)
	}
	e.observations[2].index++
	if _, err := e.compare(); err != errConflict {
		t.Fatal("conflicting archived position")
	}
}

func TestRecordCannotPriceMissingParent(t *testing.T) {
	e := singlePair()
	e.records[0].fee = known(4882)
	r := check(t, e)
	if r.verified.sats != 4468 || r.recorded.sats != 4882 {
		t.Fatal(r)
	}
	e.previous = nil
	r = check(t, e)
	if r.miner != (total{3212, 1, 1}) || r.missingInputs != 1 || r.pricedPairs != 0 ||
		r.allocated != (total{}) || r.comparisonComplete() || r.unallocated.String() != "partial 0.00003212 BTC (1/2)" {
		t.Fatal(r)
	}
}
