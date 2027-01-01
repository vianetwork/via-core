package fees

import (
	"math/big"
	"reflect"
	"slices"
	"testing"
)

func compareBatches(t *testing.T, e evidence, bs []batch, a []assignment) rollup {
	t.Helper()
	v, err := coverage(e, bs, a)
	if err != nil {
		t.Fatal(err)
	}
	w, err := coverage(e, bs, a)
	if err != nil || !reflect.DeepEqual(v, w) {
		t.Fatal("non-reproducible cohort")
	}
	return v
}

func TestWalletRangeAndBatchCut(t *testing.T) {
	e := sample()
	links := attach(&e, 1)
	bs := []batch{l2(1, 2_500_000)}
	links = append(links, links[0])
	e.records = append(e.records, e.records[0])
	r := compareBatches(t, e, bs, links)
	if r.partial || r.publicationOnly.ratio().Cmp(big.NewRat(2500, 8936)) != 0 || r.withVotes.ratio().Cmp(big.NewRat(2500, 17872)) != 0 || r.unallocated.Sign() != 0 {
		t.Fatal("pair or credit multiplied")
	}
	t.Logf("publication and proof %s / %s, with two votes %s / %s in sat equivalents", "2500", r.publicationOnly.cost.String(), "2500", r.withVotes.cost.String())
	e.addPair(6500, sequencer, publication)
	e.records = e.records[:len(e.records)-1]
	e.observations = e.observations[:len(e.observations)-1]
	x := compareBatches(t, e, bs, links)
	if !x.partial || x.unallocated.Int64() != 1256 || x.attributed.Int64() != 17872 || r.publicationOnly.ratio().Cmp(x.publicationOnly.ratio()) != 0 {
		t.Fatal("unknown commit attributed")
	}
	if x.publicationOnly.cost.Int64()+x.unallocated.Int64() != 10192 {
		t.Fatal("sequencer range reconciliation")
	}
	for _, bad := range [][]assignment{
		{links[0], {links[0].pair, 2, 9002}}, {{links[0].pair, 1, 1}},
	} {
		if _, err := coverage(e, append(bs, l2(2, 70)), bad); err == nil {
			t.Fatal("conflicting assignment accepted")
		}
	}
}

func TestExclusionIsSymmetric(t *testing.T) {
	for _, tc := range []struct {
		reason  string
		edit    func(*evidence, []batch)
		keepSeq bool
	}{
		{"absent proof reveal", func(e *evidence, _ []batch) { e.observations = slices.Delete(e.observations, 3, 4) }, false},
		{"absent proof input", func(e *evidence, _ []batch) { delete(e.previous, outpoint{1100, 0}) }, false},
		{"unlinked proof", func(e *evidence, _ []batch) { e.records[1].linked = false }, false},
		{"absent vote", func(e *evidence, _ []batch) { e.observations = slices.Delete(e.observations, 6, 8) }, true},
		{"unknown vote amount", func(e *evidence, _ []batch) { delete(e.previous, outpoint{1300, 0}) }, true},
		{"missing closing transfer", func(_ *evidence, b []batch) { b[0].transfers = nil }, false},
		{"missing history", func(e *evidence, _ []batch) { e.historyComplete = false }, false},
		{"incomplete wallet", func(e *evidence, _ []batch) { e.walletComplete = false }, false},
		{"missing block", func(e *evidence, _ []batch) { delete(e.chain, 12) }, false},
	} {
		t.Run(tc.reason, func(t *testing.T) {
			e := sample()
			a := attach(&e, 1)
			bs := []batch{l2(1, 2_500_000)}
			tc.edit(&e, bs)
			g := compareBatches(t, e, bs, a)
			if !g.partial || g.withVotes.matched != 0 || g.withVotes.excluded != 1 || g.withVotes.ratio() != nil || g.withVotes.units.Sign() != 0 || g.withVotes.cost.Sign() != 0 {
				t.Fatal("excluded batch entered ratio")
			}
			if !tc.keepSeq && (g.publicationOnly.matched != 0 || g.publicationOnly.ratio() != nil) {
				t.Fatal("invalid publication comparison")
			}
			if tc.keepSeq && (g.publicationOnly.matched != 1 || g.publicationOnly.ratio().Cmp(big.NewRat(2500, 8936)) != 0) {
				t.Fatal("vote changed publication cost")
			}
			if len(bs[0].transfers) > 0 && g.withVotes.excludedUnits.Int64() != 2500*unitsPerSat {
				t.Fatal("unmatched credit disappeared")
			}
			if len(bs[0].transfers) == 0 && g.withVotes.missingCredit != 1 {
				t.Fatal("missing became zero")
			}
		})
	}
}

func TestCohortsAndBreakEven(t *testing.T) {
	e := sample()
	a := append(attach(&e, 1), attach(&e, 2)...)
	bs := []batch{l2(1, 8_935_999), l2(2, 8_936_000)}
	x := compareBatches(t, e, bs, a)
	if x.publicationOnly.covered != 1 || x.withVotes.covered != 0 {
		t.Fatal("break-even boundary")
	}
	bs[0] = l2(1, 100_000)
	bs[0].txs = append(bs[0].txs, execution{block: 40, complete: true, index: 2, limit: 300000, price: 120000000, deposit: true, principal: 100000})
	bs[0].expected++
	bs[0].transfers[0].value = big.NewInt(3700 * unitsPerSat)
	bs[1] = l2(2, 200_000_000)
	tx := e.transactions[2102]
	tx.outputs[0] -= 1000
	e.transactions[2102] = tx
	y := compareBatches(t, e, bs, a)
	if y.depositBatches.transactions != 2 || y.depositBatches.cost.Int64() != 8936 || y.otherBatches.gas.Cmp(&y.otherBatches.capacity) != 0 || y.otherBatches.cost.Int64() != 9936 {
		t.Fatal("mixed or full batch")
	}
	if y.publicationOnly.ratio().Cmp(big.NewRat(203700, 18872)) != 0 || y.withVotes.ratio().Cmp(big.NewRat(203700, 36744)) != 0 {
		t.Fatal("wrong weighted ratio")
	}
	slices.Reverse(a)
	slices.Reverse(bs)
	slices.Reverse(e.observations)
	slices.Reverse(e.records)
	z := compareBatches(t, e, bs, a)
	if !reflect.DeepEqual(y, z) {
		t.Fatal("ordering affected coverage")
	}
}

func TestZeroCostAndLargeGas(t *testing.T) {
	e := sample()
	a := attach(&e, 1)
	for _, x := range a {
		e.transactions[x.commit].outputs[0] = 99670
		e.transactions[x.reveal].outputs[0] = 100000
	}
	r := compareBatches(t, e, []batch{l2(1, 1)}, a)
	if r.publicationOnly.zeroCost != 1 || r.publicationOnly.ratio() != nil || r.withVotes.matched != 1 || r.partial || r.publicationOnly.excluded != 0 {
		t.Fatal("zero-cost case")
	}
	b := l2(2, 100_000_000)
	b.txs[0].price = 10_000_000_000_000
	b.transfers[0].value, _ = new(big.Int).SetString("1000000000000000000000", 10)
	if c, ok := b.reconcileCredit(); !ok || c.units.IsUint64() {
		t.Fatal("overflow in fee credit")
	}
}

func TestBlockScopedExecutionAndMissingRefund(t *testing.T) {
	b := l2(1, 100000)
	b.block++
	b.transfers[0].block = b.block
	x := b.txs[0]
	x.block++
	b.txs = append(b.txs, x)
	b.expected++
	b.transfers[0].value.Mul(b.transfers[0].value, big.NewInt(2))
	if _, ok := b.reconcileCredit(); !ok {
		t.Fatal("same index in separate blocks was lost")
	}
	b.txs[0].complete = false
	if _, ok := b.reconcileCredit(); ok {
		t.Fatal("incomplete execution equated with zero")
	}
}

func TestRepeatedAttemptRetainsRangeCost(t *testing.T) {
	e := sample()
	links := attach(&e, 1)
	e.addPair(2000, sequencer, proof)
	links = append(links, assignment{pair{2001, 2002}, 1, 9001})
	u := compareBatches(t, e, []batch{l2(1, 1_000_000)}, links)
	if !u.partial || u.withVotes.ratio() != nil || u.publicationOnly.ratio() != nil || u.excludedAssignments.Int64() != 5*4468 || u.unallocated.Sign() != 0 {
		t.Fatal("repeated attempt hidden")
	}
}

func TestAdditionalUnresolvedAttempt(t *testing.T) {
	for _, tc := range []struct {
		wallet    role
		purpose   kind
		retainSeq bool
	}{
		{sequencer, proof, false}, {coordinator, voting, true}, {unknownRole, unclassified, false},
	} {
		e := sample()
		links := attach(&e, 1)
		e.addPair(2000, tc.wallet, tc.purpose)
		delete(e.previous, outpoint{2000, 0})
		links = append(links, assignment{pair{2001, 2002}, 1, 9001})
		g := compareBatches(t, e, []batch{l2(1, 2_500_000)}, links)
		if !g.partial || g.withVotes.matched != 0 || g.withVotes.ratio() != nil || (g.publicationOnly.ratio() != nil) != tc.retainSeq || g.unallocated.Int64() != 3212 || g.missingFees != 1 {
			t.Errorf("additional attempt for role %d left coverage %v / %v", tc.wallet, g.publicationOnly.ratio(), g.withVotes.ratio())
		}
	}
}

func TestCrossedLinksDoNotReconstructAnAssignment(t *testing.T) {
	e := sample()
	links := attach(&e, 1)
	e.records[1].linked = false
	// Two crossed records each point to one real leg. Neither proves a link to the complete pair.
	e.records = append(e.records, record{pair{1101, 2502}, 10, sequencer, proof, known(4782), true}, record{pair{2501, 1102}, 10, sequencer, proof, known(4782), true})
	g := compareBatches(t, e, []batch{l2(1, 2_500_000)}, links)
	if !g.partial || g.publicationOnly.ratio() != nil || g.withVotes.ratio() != nil || g.unallocated.Int64() != 4468 {
		t.Fatal("two unrelated links inflated coverage")
	}
}
