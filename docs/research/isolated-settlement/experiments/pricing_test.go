package settlement

import (
	"errors"
	"fmt"
	"math/big"
	"math/rand/v2"
	"slices"
	"strings"
	"testing"
)

const (
	secondMs = 1000
	minuteMs = 60 * secondMs
	hourMs   = 60 * minuteMs
)

// everyTenMinutes puts blocks at 5, 15, 25 minutes and so on.
func everyTenMinutes(prev uint64) uint64 {
	const first, step = 5 * minuteMs, 10 * minuteMs
	if prev < first {
		return first
	}
	return prev + step - (prev-first)%step
}

// randomBlocks draws exponential gaps with a ten-minute mean from a fixed seed.
func randomBlocks(seed uint64) func(uint64) uint64 {
	rng := rand.New(rand.NewPCG(seed, 492))
	var times []uint64
	return func(prev uint64) uint64 {
		for len(times) == 0 || times[len(times)-1] <= prev {
			var last uint64
			if len(times) > 0 {
				last = times[len(times)-1]
			}
			times = append(times, last+1+uint64(rng.ExpFloat64()*10*minuteMs))
		}
		i, _ := slices.BinarySearch(times, prev+1)
		return times[i]
	}
}

func env() Env {
	return Env{
		RateSatVB: 10, EstimateVB: 5000, FloorWei: 10_000_000, DepositWei: 120_000_000,
		Slots: 250, Verifiers: 3, SendMs: 10 * secondMs, NextBlock: everyTenMinutes,
	}
}

var baseline = Policy{Name: "model 5 s", PriceGas: 200_000_000, SoftMs: 5 * secondMs, CapMs: 5 * secondMs, InFlight: 1}

func with(name string, change func(*Policy)) Policy {
	p := baseline
	p.Name = name
	change(&p)
	return p
}

func policies() []Policy {
	price := func(p *Policy) { p.PriceGas = 20_000_000 }
	deadline := func(ms uint64) func(*Policy) { return func(p *Policy) { p.SoftMs, p.CapMs = ms, ms } }
	covered := func(p *Policy) { p.CapMs = 20 * minuteMs }
	return []Policy{
		baseline,
		with("price: divisor 20M gas", price),
		with("price: carry deficit, cap 10x", func(p *Policy) { p.CarryGas, p.CarryCapWei = 20_000_000, 112_500_000 }),
		with("deadline 60 s", deadline(minuteMs)),
		with("deadline 20 min", deadline(20*minuteMs)),
		with("seal when covered, cap 20 min", covered),
		with("divisor 20M + covered/20 min", func(p *Policy) { price(p); covered(p) }),
		with("5 s, 12 pairs in flight", func(p *Policy) { p.InFlight = 12 }),
	}
}

func every(count int, gap, gas uint64) []Tx {
	txs := make([]Tx, count)
	for i := range txs {
		txs[i] = Tx{ArriveMs: uint64(i) * gap, Gas: gas}
	}
	return txs
}

func bursts(count, size int) []Tx {
	var txs []Tx
	for b := range count {
		for _, tx := range every(size, 200, 100_000) {
			tx.ArriveMs += uint64(b) * hourMs
			txs = append(txs, tx)
		}
	}
	return txs
}

type scenario struct {
	name string
	txs  []Tx
}

func scenarios() []scenario {
	return []scenario{
		{"isolated: 4 tx, one per hour", every(4, hourMs, 100_000)},
		{"sparse: 1 tx/min for 4 h", every(240, minuteMs, 100_000)},
		{"bursty: 300 tx in 60 s, hourly x4", bursts(4, 300)},
		{"busy: 4 tx/s for 1 h", every(14_400, 250, 100_000)},
		{"full: 50 tx/s for 1 h", every(180_000, 20, 100_000)},
	}
}

func run(t testing.TB, e Env, p Policy, txs []Tx) Result {
	t.Helper()
	r, err := Simulate(e, p, txs)
	if err != nil {
		t.Fatalf("%s: %v", p.Name, err)
	}
	return r
}

func equal[T comparable](t *testing.T, what string, got, want T) {
	t.Helper()
	if got != want {
		t.Errorf("%s = %v, want %v", what, got, want)
	}
}

func TestConfiguredCostAndScriptSizes(t *testing.T) {
	var c Checked
	price := PriceWei(&c, env(), 200_000_000)
	equal(t, "base fee", price, 12_500_000)
	equal(t, "break-even gas", BreakEvenGas(&c, 50_000, price), 40_000_000)
	equal(t, "break-even rounds up", BreakEvenGas(&c, 1, 3), 3_333_333_334)
	equal(t, "one 200000 gas tx", Ratio{200_000 * price, 50_000 * WeiPerSat}.String(), "0.5%")
	equal(t, "250 tx", Ratio{25_000_000 * price, 50_000 * WeiPerSat}.String(), "62.5%")
	equal(t, "deposit at its limit", Ratio{300_000 * 120_000_000, 50_000 * WeiPerSat}.String(), "7.2%")
	equal(t, "400-byte pair", PairSat(&c, 400, 10, 0), 4468)
	equal(t, "arithmetic", c.Err, nil)
}

func TestBreakEvenDependsOnTheCostBasis(t *testing.T) {
	var c Checked
	e := env()
	price := PriceWei(&c, e, 200_000_000)
	publication := PairSat(&c, PublicationScript, 10, 0)
	proof := PairSat(&c, ProofScript, 10, 0)
	vote := PairSat(&c, VoteScript, 10, 0)
	t.Logf("script bytes: publication %d, proof %d, vote %d", PublicationScript, ProofScript, VoteScript)
	t.Logf("pair sat at 10 sat/vB: publication %d, proof %d, vote %d", publication, proof, vote)
	for _, row := range []struct {
		name string
		sat  uint64
	}{{"configured estimate", 50_000}, {"two sequencer pairs", publication + proof}, {"plus three votes", publication + proof + 3*vote}} {
		gas := BreakEvenGas(&c, row.sat, price)
		t.Logf("%-20s %6d sat, break-even %9d gas = %d tx of 100000", row.name, row.sat, gas, ceilDiv(gas, 100_000))
		if gas*price < row.sat*WeiPerSat || (gas-1)*price >= row.sat*WeiPerSat {
			t.Errorf("%s: %d gas is not the least that covers the cost", row.name, gas)
		}
		// The floor may already be spent on execution and proving, so show the Bitcoin part alone.
		alone := BreakEvenGas(&c, row.sat, price-e.FloorWei)
		t.Logf("%-20s without the floor, break-even %9d gas = %d tx of 100000", "", alone, ceilDiv(alone, 100_000))
	}
	for _, gas := range []uint64{100_000, 200_000} {
		need := ceilDiv((publication+proof)*WeiPerSat, gas)
		t.Logf("lone %d gas tx needs %d wei per gas, %d times the base fee", gas, need, need/price)
	}
	equal(t, "arithmetic", c.Err, nil)
}

func TestPricedRateUsesScaledInput(t *testing.T) {
	for _, row := range [][2]uint64{{1, 1}, {2, 2}, {5, 4}, {10, 8}, {20, 16}, {50, 40}, {100, 80}} {
		// The checked-in multiplier is 0.8 after adding 1, and the float result is truncated.
		priced := uint64(0.8 * float64(row[0]+1))
		equal(t, fmt.Sprintf("priced rate at %d sat/vB", row[0]), priced, row[1])
	}
}

func TestDepositPriceIgnoresTheBitcoinRate(t *testing.T) {
	var c Checked
	e := env()
	for _, rate := range []uint64{1, 10, 100, 440, 1000} {
		e.RateSatVB = rate
		price := PriceWei(&c, e, 200_000_000)
		t.Logf("%4d sat/vB: L2 %9d wei, deposit %d wei, deposit/L2 %s", rate, price, e.DepositWei, Ratio{e.DepositWei, price})
		equal(t, "deposit pays at least the L2 price", e.DepositWei >= price, rate <= 440)
	}
	lone := run(t, env(), baseline, []Tx{{Gas: 300_000, Deposit: true}})
	ordinary := run(t, env(), baseline, []Tx{{Gas: 300_000}})
	equal(t, "deposit sat", lone.DepositWei/WeiPerSat, 3600)
	equal(t, "ordinary sat", ordinary.L2Wei/WeiPerSat, 375)
	equal(t, "same Bitcoin cost", lone.SeqSat, ordinary.SeqSat)
	raised := policies()[1]
	equal(t, "a new divisor leaves deposits unchanged", run(t, env(), raised, []Tx{{Gas: 300_000, Deposit: true}}).DepositWei, lone.DepositWei)
}

func TestLongerDeadlineDelaysBothIsolatedUsers(t *testing.T) {
	txs := every(2, 600*secondMs, 200_000)
	short := run(t, env(), baseline, txs)
	long := run(t, env(), policies()[3], txs)
	equal(t, "batches", len(long.Batches), len(short.Batches))
	equal(t, "cost", long.SeqSat, short.SeqSat)
	equal(t, "credit", long.L2Wei, short.L2Wei)
	for i := range txs {
		equal(t, "extra seal delay", long.Batches[i].SealMs-short.Batches[i].SealMs, 55*secondMs)
		equal(t, "publication block", long.Batches[i].PublishedMs, short.Batches[i].PublishedMs)
	}
}

// The expected times are worked out by hand from blocks at 5, 15, 25, 35 and 45 minutes.
func TestProofQueuesBehindLaterPublications(t *testing.T) {
	r := run(t, env(), baseline, every(2, 10*secondMs, 100_000))
	equal(t, "batches", len(r.Batches), 2)
	a, b := r.Batches[0], r.Batches[1]
	equal(t, "A published", a.PublishedMs, 5*minuteMs)
	equal(t, "B published", b.PublishedMs, 15*minuteMs)
	equal(t, "A proven", a.ProvenMs, 25*minuteMs)
	equal(t, "B proven", b.ProvenMs, 35*minuteMs)
	equal(t, "A final", a.FinalMs, 35*minuteMs)
	equal(t, "B final", b.FinalMs, 45*minuteMs)
}

// One pair per block and two pairs per batch allow one batch every 20 minutes.
func TestQueueStabilityBoundary(t *testing.T) {
	last := func(gap uint64, count int) uint64 {
		b := run(t, env(), baseline, every(count, gap, 100_000)).Batches
		return b[len(b)-1].FinalMs - b[len(b)-1].OpenMs
	}
	if a, b := last(20*minuteMs, 20), last(20*minuteMs, 200); b > a {
		t.Errorf("one batch per 20 min should be stable, delay grew from %d to %d", a, b)
	}
	if a, b := last(19*minuteMs, 20), last(19*minuteMs, 200); b <= a {
		t.Errorf("one batch per 19 min should build a backlog, delay went from %d to %d", a, b)
	}
}

func TestVotesBoundParallelPublication(t *testing.T) {
	txs := every(720, 5001, 100_000) // One batch every five seconds for an hour.
	p := policies()[7]
	p.InFlight = 1000
	r := run(t, env(), p, txs)
	equal(t, "batches", len(r.Batches), 720)
	proven, final := r.Batches[719].ProvenMs, r.Batches[719].FinalMs
	t.Logf("last batch proven at %d min, final at %d min", proven/minuteMs, final/minuteMs)
	if final < 719*10*minuteMs {
		t.Errorf("finality beat one batch per block: %d", final)
	}
}

func TestPriceIncreaseDefersOldQuotes(t *testing.T) {
	txs := every(100, 100, 100_000)
	for i := range txs {
		switch {
		case i%10 == 0:
			txs[i].Deposit, txs[i].Gas, txs[i].CapWei = true, 300_000, 1
		case i%10 < 4:
			txs[i].CapWei = 13_000_000 // The baseline price quoted with a 1.2 rate factor.
		default:
			txs[i].CapWei = 40_000_000
		}
	}
	before := run(t, env(), baseline, txs)
	after := run(t, env(), policies()[1], txs)
	equal(t, "deferred before", before.Deferred, 0)
	equal(t, "deferred after", after.Deferred, 30)
	equal(t, "deposits", after.DepositWei, before.DepositWei)
	if after.L2Wei >= before.L2Wei*28/10 {
		t.Errorf("credit rose by the full price ratio despite deferrals")
	}
	t.Logf("L2 credit %d to %d sat, price ratio 2.8, 30 of 90 ordinary tx deferred", before.L2Wei/WeiPerSat, after.L2Wei/WeiPerSat)
}

func TestOverflowIsAnError(t *testing.T) {
	e := env()
	for rate, want := range map[uint64]error{368_934: nil, 368_935: ErrOverflow} {
		var c Checked
		e.RateSatVB = rate
		PriceWei(&c, e, 200_000_000)
		equal(t, fmt.Sprint("rate ", rate), errors.Is(c.Err, want), true)
	}
}

func TestMatrix(t *testing.T) {
	var out strings.Builder
	for _, s := range scenarios() {
		base := run(t, env(), baseline, s.txs)
		fmt.Fprintf(&out, "\n%s\n%-31s %7s %6s %9s %9s %8s %8s %8s | %14s %15s %15s %15s %8s %7s\n", s.name, "policy", "batches", "pairs",
			"seq sat", "credit", "cov seq", "+votes", "vs est", "fee sat lo-hi", "seal p50/max", "publ p50/max", "final p50/max", "drain h", "open tx")
		for _, p := range policies() {
			r := run(t, env(), p, s.txs)
			checkAccounting(t, s, p, base, r)
			seq, _ := r.coverage(r.SeqSat)
			all, _ := r.coverage(r.SeqSat + r.VoteSat)
			est, err := r.coverage(r.EstimateSat)
			if err != nil {
				t.Fatal(err)
			}
			fmt.Fprintf(&out, "%-31s %7d %6d %9d %9d %8s %8s %8s | %6d-%-7d %7s/%-7s %7s/%-7s %7s/%-7s %8.1f %7d\n", p.Name, len(r.Batches), 2*len(r.Batches),
				r.SeqSat, r.L2Wei/WeiPerSat, seq, all, est, r.MinPrice*100_000/WeiPerSat, r.MaxPrice*100_000/WeiPerSat,
				span(r.Seal.P50), span(r.Seal.Max), span(r.Published.P50), span(r.Published.Max), span(r.Final.P50), span(r.Final.Max), float64(r.DrainMs)/hourMs, r.MaxOpenTxs)
		}
	}
	t.Log(out.String())
}

func span(ms uint64) string {
	if ms < 10*minuteMs {
		return fmt.Sprintf("%.0fs", float64(ms)/secondMs)
	}
	return fmt.Sprintf("%.1fh", float64(ms)/hourMs)
}

// checkAccounting recomputes totals from the raw traffic with big integers, without using the simulator's sums.
func checkAccounting(t *testing.T, s scenario, p Policy, base, r Result) {
	t.Helper()
	where := s.name + " / " + p.Name
	equal(t, where+" included", r.Included, len(s.txs))
	want, seen := new(big.Int), 0
	for i, b := range r.Batches {
		for _, tx := range s.txs[seen : seen+b.Txs] {
			if tx.ArriveMs < b.OpenMs || tx.ArriveMs > b.SealMs {
				t.Fatalf("%s: batch %d holds a transaction from outside its window", where, i)
			}
			want.Add(want, new(big.Int).Mul(new(big.Int).SetUint64(tx.Gas), new(big.Int).SetUint64(b.PriceWei)))
		}
		seen += b.Txs
		if b.SealMs-b.OpenMs > p.CapMs || b.Txs > env().Slots {
			t.Errorf("%s: batch %d broke its deadline or slot limit", where, i)
		}
		if !(b.SealMs < b.PublishedMs && b.PublishedMs < b.ProvenMs && b.ProvenMs < b.FinalMs) {
			t.Errorf("%s: batch %d has stages out of order", where, i)
		}
	}
	equal(t, where+" transactions in batches", seen, len(s.txs))
	equal(t, where+" credit", want.Cmp(new(big.Int).SetUint64(r.L2Wei)), 0)
	if p.PriceGas == baseline.PriceGas && p.CarryGas == 0 {
		equal(t, where+" credit without a price change", r.L2Wei, base.L2Wei)
	}
	if p.SoftMs == baseline.SoftMs && p.CapMs == baseline.CapMs {
		equal(t, where+" batches without a deadline change", len(r.Batches), len(base.Batches))
	}
}

// Deposits arrive as every tenth transaction and use their full gas limit.
func TestDepositMix(t *testing.T) {
	for _, s := range []scenario{scenarios()[1], scenarios()[3]} {
		mixed := slices.Clone(s.txs)
		for i := range mixed {
			if i%10 == 5 {
				mixed[i].Deposit, mixed[i].Gas = true, 300_000
			}
		}
		for _, p := range []Policy{baseline, policies()[1], policies()[4]} {
			r := run(t, env(), p, mixed)
			with, without := 0, 0
			for _, b := range r.Batches {
				if b.DepositWei > 0 {
					with++
				} else {
					without++
				}
			}
			ratio, err := r.coverage(r.SeqSat)
			if err != nil {
				t.Fatal(err)
			}
			t.Logf("%-26s %-24s batches with/without deposits %d/%d, L2 %d sat, deposits %d sat, coverage %s",
				s.name, p.Name, with, without, r.L2Wei/WeiPerSat, r.DepositWei/WeiPerSat, ratio)
			if r.DepositWei <= r.L2Wei && p.PriceGas == baseline.PriceGas {
				t.Errorf("a tenth of the transactions should bring in most of the credit at the baseline price")
			}
		}
	}
}

// Regular blocks hide variance, so repeat the main comparison with random gaps.
func TestQueueResultHoldsWithRandomBlocks(t *testing.T) {
	txs := scenarios()[1].txs
	for seed := uint64(1); seed <= 20; seed++ {
		e := env()
		e.NextBlock = randomBlocks(seed)
		short, long := run(t, e, baseline, txs), run(t, e, policies()[4], txs)
		if long.Final.P50 >= short.Final.P50 || long.SeqSat >= short.SeqSat {
			t.Errorf("seed %d: 20 min median %d ms, 5 s median %d ms", seed, long.Final.P50, short.Final.P50)
		}
	}
}

func BenchmarkSimulate(b *testing.B) {
	for _, s := range scenarios() {
		b.Run(strings.SplitN(s.name, ":", 2)[0], func(b *testing.B) {
			b.ReportAllocs()
			for b.Loop() {
				run(b, env(), baseline, s.txs)
			}
			b.ReportMetric(float64(len(s.txs)), "tx")
		})
	}
}

// Both benchmarks price the same transactions and must reach the same total.
func BenchmarkAccounting(b *testing.B) {
	txs := scenarios()[4].txs
	const price, want = 12_500_000, 180_000 * 100_000 * 12_500_000
	b.Run("checked-uint64", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			var c Checked
			var sum uint64
			for _, tx := range txs {
				sum = c.Add(sum, c.Mul(tx.Gas, price))
			}
			if c.Err != nil || sum != want {
				b.Fatal(sum, c.Err)
			}
		}
	})
	b.Run("big-int", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			sum, term, p := new(big.Int), new(big.Int), big.NewInt(price)
			for _, tx := range txs {
				sum.Add(sum, term.Mul(term.SetUint64(tx.Gas), p))
			}
			if sum.Uint64() != want {
				b.Fatal(sum)
			}
		}
	})
}

// A deeper queue raises the reveal fee by five percentage points for each unconfirmed pair.
func TestQueueDepthRaisesPairCost(t *testing.T) {
	var c Checked
	equal(t, "first pair", PairSat(&c, PublicationScript, 10, 0), 4069)
	equal(t, "twelfth pair", PairSat(&c, PublicationScript, 10, 11), 5378)
	txs := scenarios()[1].txs
	one, twelve := run(t, env(), baseline, txs), run(t, env(), policies()[7], txs)
	equal(t, "pairs", len(twelve.Batches), len(one.Batches))
	t.Logf("same 480 pairs: %d sat one at a time, %d sat twelve at a time, %s", one.SeqSat, twelve.SeqSat, Ratio{twelve.SeqSat, one.SeqSat})
}

// Pricing truncates 0.8 x (rate + 1), while the sender adds one and stops at 100.
func TestSpendingRateAbovePricedRate(t *testing.T) {
	for _, row := range []struct{ market, priced, spent, shared, separate uint64 }{
		{10, 8, 11, 65, 74},
		{100, 80, 100, 230, 268},
	} {
		var c Checked
		breakEven := func(priced, spent uint64) uint64 {
			e := env()
			e.RateSatVB = priced
			cost := PairSat(&c, PublicationScript, spent, 0) + PairSat(&c, ProofScript, spent, 0)
			return ceilDiv(BreakEvenGas(&c, cost, PriceWei(&c, e, 200_000_000)), 100_000)
		}
		equal(t, "transactions at one shared rate", breakEven(row.market, row.market), row.shared)
		equal(t, "transactions at the separate rates", breakEven(row.priced, row.spent), row.separate)
		equal(t, "arithmetic", c.Err, nil)
	}
}
