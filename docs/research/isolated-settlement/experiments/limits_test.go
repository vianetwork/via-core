package settlement

import (
	"math"
	"testing"
)

func TestNoUndefinedCoverageOrDelay(t *testing.T) {
	if (Ratio{1, 0}).AtLeastOne() || (Ratio{0, 0}).AtLeastOne() {
		t.Fatal("missing denominator treated as covered")
	}
	tx := []Tx{{Gas: 100000}, {ArriveMs: 48 * hourMs, Gas: 100000, CapWei: 1}}
	r := run(t, env(), baseline, tx)
	if r.Deferred != 1 || r.Included != 1 || r.DrainMs != 0 {
		t.Fatal("completed work still counted as backlog")
	}
	tx[0].CapWei = 1
	r = run(t, env(), baseline, tx)
	if r.Included != 0 || r.MinPrice != 0 || r.Deferred != 2 {
		t.Fatal("empty demand misreported")
	}
}

func TestRejectInvalidWorkload(t *testing.T) {
	for _, edit := range []func(*Env, *Policy){
		func(e *Env, p *Policy) { p.PriceGas = 0 },
		func(e *Env, p *Policy) { p.InFlight = 0 },
		func(e *Env, p *Policy) { p.SoftMs = p.CapMs + 1 },
		func(e *Env, p *Policy) { e.Slots = 0 },
		func(e *Env, p *Policy) { e.NextBlock = nil },
		func(e *Env, p *Policy) { e.NextBlock = func(u uint64) uint64 { return u } },
	} {
		e, p := env(), baseline
		edit(&e, &p)
		if _, err := Simulate(e, p, []Tx{{Gas: 1}}); err == nil {
			t.Fatal("invalid replay accepted")
		}
	}
	var c Checked
	PairSat(&c, 1, 1, math.MaxUint64)
	if c.Err == nil {
		t.Fatal("overflow in pending-pair multiplier")
	}
	c = Checked{}
	if BreakEvenGas(&c, 50, 0) != 0 || c.Err == nil {
		t.Fatal("no break-even at zero price")
	}
}

func TestTwoVotingSenders(t *testing.T) {
	e := env()
	e.Verifiers = 2
	for _, row := range []struct {
		name string
		txs  []Tx
	}{
		{"isolated", []Tx{{Gas: 100000}, {ArriveMs: 2 * hourMs, Gas: 100000}}},
		{"sparse", every(240, minuteMs, 100000)},
		{"steady", every(14400, 250, 100000)},
		{"slot-full", every(180000, 20, 100000)},
	} {
		for _, idx := range []int{0, 1, 3, 4} {
			p := policies()[idx]
			r := run(t, e, p, row.txs)
			seq, err := r.coverage(r.SeqSat)
			if err != nil {
				t.Fatal(err)
			}
			all, err := r.coverage(r.SeqSat + r.VoteSat)
			if err != nil || all.Den <= seq.Den || seq.Num != all.Num || r.Included != len(row.txs) {
				t.Fatal("credit or vote denominator changed")
			}
			t.Logf("%s / %s: included=%d batches=%d user_sat=%d credit_sat=%d publication_sat=%d vote_sat=%d p50_seal_ms=%d p50_final_ms=%d", row.name, p.Name, r.Included, len(r.Batches), r.L2Wei/uint64(r.Included)/WeiPerSat, r.L2Wei/WeiPerSat, r.SeqSat, r.VoteSat, r.Seal.P50, r.Final.P50)
		}
	}
}

func TestArrivalJustAfterDeadline(t *testing.T) {
	e := env()
	e.Verifiers = 2
	p := policies()[3]
	at := run(t, e, p, every(240, minuteMs, 100_000))
	late := run(t, e, p, every(240, minuteMs+1, 100_000))
	if len(at.Batches) != 120 || len(late.Batches) != 240 || at.L2Wei != late.L2Wei || late.SeqSat != 2*at.SeqSat || late.VoteSat != 2*at.VoteSat {
		t.Fatal("strict time boundary or cost changed")
	}
}
