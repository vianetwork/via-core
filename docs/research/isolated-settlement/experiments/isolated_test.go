package settlement

import (
	"fmt"
	"sort"
	"testing"
)

// Each action buys a separate settlement. All quantities are synthetic.
// The pair model rounds each reveal separately.
type bill struct{ publisher, votes int64 }

func (b bill) total() int64 { return b.publisher + b.votes }

func pairBill(rate uint64) bill {
	if rate < 1 || rate > 100 {
		panic("small fixture rate outside 1..100")
	}
	seq, votes := cost(rate, 2)
	return bill{int64(seq), int64(votes)}
}

// Round up each transaction separately at the given sat per 1,000 virtual bytes.
func fee(vb, rate int64) int64 {
	if vb < 1 || vb > 100000 || rate < 1 || rate > 100000 {
		panic("outside size experiment")
	}
	return (vb*rate + 999) / 1000
}

func compact(pub, votes int64) bill { return bill{fee(276, pub), 2 * fee(161, votes)} }

func TestRoundingAndStress(t *testing.T) {
	for _, r := range []struct {
		rate uint64
		want bill
	}{{1, bill{802, 748}}, {10, bill{8033, 7486}}, {50, bill{40165, 37434}}, {100, bill{80330, 74870}}} {
		b := pairBill(r.rate)
		if b != r.want {
			t.Fatalf("rate %d, got %v, want %v", r.rate, b, r.want)
		}
		fmt.Printf("pair_model paid_sat_vB=%d publisher=%d votes=%d total=%d\n", r.rate, b.publisher, b.votes, b.total())
	}
	if pairBill(50).total() == 5*pairBill(10).total() {
		t.Fatal("scaled rounded vote")
	}
}

func TestSamePriceBoundary(t *testing.T) {
	base := pairBill(10)
	for _, r := range []struct{ bps, cap int64 }{{9800, 160}, {9820, 144}, {9844, 125}, {9845, 124}} {
		k := base.publisher * (10000 - r.bps) / 10000
		if k != r.cap || (k+1)*10000 <= base.publisher*(10000-r.bps) {
			t.Fatal(r, k)
		}
	}
	if fee(65, 10000) != 650 || fee(43, 10000) != 430 || fee(65, 10000) <= 160 {
		t.Fatal("standard policy floor or marginal data output")
	}
	if base.total()+2540 != 18059 || 2*base.total()+2540 != 33578 {
		t.Fatal("exit counted incorrectly")
	}
	for _, available := range []int64{160, 125, 102, 25} {
		for _, rule := range []string{"compact_publisher", "compact_total", "joint_total", "dedicated_lower_bound"} {
			cost := func(k int64) int64 {
				switch rule {
				case "compact_publisher":
					return compact(k, k).publisher
				case "compact_total":
					return compact(k, k).total()
				case "joint_total":
					return fee(474, k)
				default:
					return fee(65, k)
				}
			}
			i := int64(sort.Search(100000, func(i int) bool { return cost(int64(i)+1) > available }))
			if i < 1 || cost(i) > available || cost(i+1) <= available {
				t.Fatal(available, rule, i)
			}
			if rule == "compact_total" && i != map[int64]int64{160: 267, 125: 206, 102: 167, 25: 39}[available] {
				t.Fatal("rounded frontier", i)
			}
			fmt.Printf("budget=%d layout=%s last_sat_kvB=%d cost=%d next=%d\n", available, rule, i, cost(i), cost(i+1))
		}
	}
}

func TestLowRateCannotFundFutureSteps(t *testing.T) {
	for _, r := range []struct{ first, later, want int64 }{{160, 160, 97}, {160, 1000, 367}, {160, 10000, 3265}, {210, 210, 126}, {1000, 1000, 598}, {10000, 10000, 5980}, {50000, 50000, 29900}} {
		if got := compact(r.first, r.later).total(); got != r.want {
			t.Fatal(r, got)
		}
	}
	// A check at the first bid is insufficient when the vote clears later.
	if compact(160, 160).total() > 102 || compact(160, 1000).total() <= 102 {
		t.Fatal("vote rate shock")
	}
	for k := int64(1); k <= 100000; k++ {
		extra := compact(k, k).total() - fee(598, k)
		if extra < 0 || extra > 2 {
			t.Fatal(k, extra)
		}
	}
}

// Across these comparisons the service is one complete settlement for each action.
// Potential L2 credit is an upper bound and never goes into a payer's wallet.
func TestSilenceAndIsolatedActions(t *testing.T) {
	b := pairBill(10)
	for _, s := range []struct{ n, seqNet, totalNet int64 }{{0, 0, 0}, {1, 7908, 15394}, {12, 94896, 184728}, {36, 284688, 554184}, {365, 2886420, 5618810}, {1095, 8659260, 16856430}, {1825, 14432100, 28094050}} {
		credit := 125 * s.n
		if s.n*b.publisher-credit != s.seqNet || s.n*b.total()-credit != s.totalNet {
			t.Fatal(s)
		}
		fmt.Printf("actions=%d publisher=%d votes=%d credit_max=%d publisher_gap_min=%d btc_gap_min=%d\n", s.n, s.n*b.publisher, s.n*b.votes, credit, s.seqNet, s.totalNet)
	}
	// A user going back and forth once per month needs two rounds even with no transfers.
	if 24*b.total() != 372456 || 24*pairBill(50).total() != 1862376 {
		t.Fatal("round-trip annual cost")
	}
}

// A speculative settlement service charges all users even on failure.
// A backstop incurs the separate cost of the same single failed delivery.
func TestCostOfOneUnavailableCarrier(t *testing.T) {
	for _, r := range []struct {
		rate        uint64
		tail, group int64
	}{{10, 8083, 13033}, {50, 40215, 45165}, {100, 80380, 85330}} {
		tail := 50 + pairBill(r.rate).publisher
		done := 99*50 + tail
		if tail != r.tail || done != r.group || done <= 100*125 {
			t.Fatal(r, done)
		}
		fmt.Printf("carrier_fee=50 miss_rate_paid=%d one_fallback=%d total_with_99_other_successes=%d\n", r.rate, tail, done)
	}
	// Use exactly the same rate observations and number of misses, changing only the failed action.
	if 100*50+pairBill(10).publisher >= 100*160 || 100*50+pairBill(50).publisher <= 100*160 {
		t.Fatal("correlated fallback")
	}
}

func TestOutsideServiceFixedCost(t *testing.T) {
	// A hypothetical outside service quotes in units of 1/100,000 sat.
	// A 0.0313 gwei bid corresponds to 0.00313 sat per unit at assumed parity.
	const scale int64 = 100000
	const added int64 = 745000 * scale
	const price int64 = 313
	const one = (21000 + 16*154) * price
	const all = one + 2*(21000+16*40)*price
	if one != 7344232 || all != 20890872 || all <= 125*scale || added+12*all != 74750690464 {
		t.Fatal(one, all, added+12*all)
	}
	for _, x := range []struct{ base, first int64 }{{pairBill(10).total(), 49}, {compact(10000, 10000).total(), 130}, {fee(474, 10000), 165}, {2 * fee(168, 10000), 237}} {
		saved := x.base*scale - all
		if saved <= 0 || x.first*saved <= added || (x.first-1)*saved > added {
			t.Fatal(x)
		}
		fmt.Printf("shared_proxy_annual_fixed=745000 variable=208.90872 reference=%d cheaper_from=%d\n", x.base, x.first)
	}
}

func TestPayerAndExit(t *testing.T) {
	base := pairBill(10)
	const rate = 10000
	// Votes are still required. A 7-vB marginal extension is not the price of an entire vote.
	voters := 2 * fee(161, rate)
	carrier := 2 * fee(168, rate)
	shifted := bill{carrier - voters, voters}
	if shifted.publisher != 140 || shifted.votes != 3220 || shifted.total() != 3360 || shifted.total()-125 != 3235 {
		t.Fatal(shifted)
	}
	if shifted.publisher*10000 > 200*base.publisher || shifted.total()*10000 <= 200*base.total() {
		t.Fatal("wrong payer")
	}
	if shifted.publisher+fee(168, rate) <= 160 {
		t.Fatal("one repeat already exceeds publisher cap if reimbursed")
	}
	// All rates here are paid rates. A proposed rotation repeats one vote.
	if fee(168, rate)*3 != 5040 || 3*fee(168, rate)-3*fee(161, rate) != 210 {
		t.Fatal("third vote")
	}
	fmt.Printf("vote_carrier publisher=%d voters=%d system=%d one_extra_full_vote=%d\n", shifted.publisher, shifted.votes, shifted.total(), carrier+fee(168, rate))
	const quotedPayout = 2540
	const equalPayout = 1830
	if equalPayout+fee(32, rate) != 2150 || 2150 >= quotedPayout || 2150 <= equalPayout {
		t.Fatal("changing payout basis")
	}
	if base.total()+quotedPayout != 18059 || base.total()+equalPayout != 17349 {
		t.Fatal("exit accounting")
	}
	// In the hypothetical frozen-state exit, another action may still be needed to resume.
	for _, wake := range []int64{0, 1} {
		gross := quotedPayout + wake*base.total()
		if (wake == 0 && gross != 2540) || (wake == 1 && gross != 18059) {
			t.Fatal("deferred restoration")
		}
		fmt.Printf("frozen_exit later_dedicated_restore=%d cost_including_payout=%d\n", wake, gross)
	}
}

// Tiny bounded admission fixture. Balances are gross spendable coins before holds.
// Existing reserves survive operational budget periods and must not be added twice.
type leg struct {
	cash, authorization, oldHolds, standby, added int64
	known, ready                                  bool
}

func (p leg) allows() bool {
	if !p.known || !p.ready {
		return false
	}
	for _, n := range []int64{p.cash, p.authorization, p.oldHolds, p.standby, p.added} {
		if n < 0 || n > 1000000000 {
			return false
		}
	}
	return min(p.cash, p.authorization)-p.oldHolds-p.standby >= p.added
}

func TestNoFutureCustomers(t *testing.T) {
	b := pairBill(50)
	const cash = 1200000
	const days = 3 * 365
	p := leg{cash, cash, 0, days * 1000, b.publisher, true, true}
	v := leg{b.votes, b.votes, 0, 0, b.votes / 2, true, true}
	// A transfer can create an additional exit. Each voter needs two full vote fees.
	p.added *= 2
	v.added *= 2
	if !p.allows() || !v.allows() || p.cash-p.standby-p.added != 24670 || v.added != 37434 || p.added+2*v.added != 155198 {
		t.Fatal(p, v)
	}
	poor := v
	poor.cash--
	rich := v
	rich.cash++
	if poor.cash+rich.cash != 2*v.cash || poor.allows() || !rich.allows() {
		t.Fatal("cross-wallet offset")
	}
	paused := v
	paused.ready = false
	unknown := p
	unknown.known = false
	unauthorized := p
	unauthorized.authorization = p.added + p.standby - 1
	if paused.allows() || unknown.allows() || unauthorized.allows() {
		t.Fatal("availability, evidence and spending authority matter")
	}
	// A third independently mined round for an already paid attempt breaks the reserve.
	p.added += b.publisher
	if p.allows() || p.cash-p.standby-p.added != -15495 {
		t.Fatal("retry")
	}
	if cash/(1000+b.publisher) != 29 || cash/1000 != 1200 {
		t.Fatal("runway")
	}
	p.added = b.publisher
	p.oldHolds = b.publisher
	if !p.allows() {
		t.Fatal("old exit held exactly once")
	}
	p.oldHolds += b.publisher
	if p.allows() {
		t.Fatal("cannot release old obligations at renewal")
	}
	p.standby = 5 * 365 * 1000
	p.added = 0
	p.oldHolds = 0
	if p.allows() {
		t.Fatal("even free settlement cannot finance standby")
	}
	fmt.Printf("stress_50 one_round=%d two_rounds=%d three_year_cash_after_two=24670 after_three=-15495\n", b.total(), 2*b.total())
}

func TestStandbyAndWake(t *testing.T) {
	// No other customer exists in the primary case. This probes an abrupt return of demand.
	// Assume 1 slot, 2 sequential waits per batch, d confirmations and 10 min per block.
	const reserveHours = 169
	for _, s := range []struct{ d, minutes, max int }{{1, 2000, 507}, {6, 12000, 84}, {100, 200000, 5}} {
		step := 2 * s.d * 10
		if 100*step != s.minutes || 60*reserveHours/step != s.max {
			t.Fatal(s)
		}
		fmt.Printf("depth=%d one_hundred_rounds_minutes=%d mean_rounds_in_window=%d\n", s.d, s.minutes, s.max)
	}
	// Backstop scans every day can lose several attempts and still fetch within 169 h.
	// A weekly schedule plus a two-hour pause can already exceed that minimum.
	if 7*24+2 <= reserveHours || 6*24+2 >= reserveHours {
		t.Fatal("archive deadline")
	}
}

func TestCombinedSavingsStillLeaveAGap(t *testing.T) {
	const all = 15519
	const available = 125
	const proof = 3660
	layouts := []struct {
		name              string
		publisher, others int
		short             int
	}{
		{"unchanged", 8033, 7486, 15394},
		{"compact", 2760, 3220, 5855},
		{"joint_publisher_pays", 4740, 0, 4615},
		{"votes_with_pointer", 140, 3220, 3235},
		{"votes_with_root", 800, 3220, 3895},
		{"votes_with_full_record", 2240, 3220, 5335},
	}
	for _, r := range layouts {
		total := r.publisher + r.others
		if total-available != r.short || total <= available || total > all {
			t.Fatal(r)
		}
		fmt.Printf("route=%s publisher=%d others=%d combined=%d shortfall=%d with_assumed_proof=%d\n", r.name, r.publisher, r.others, total, r.short, r.short+proof)
	}
	if all*200/10000 != 310 || proof-available != 3535 {
		t.Fatal("scope")
	}
}
