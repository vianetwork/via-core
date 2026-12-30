package settlement

import (
	"fmt"
	"maps"
	"testing"
)

// Test-only balance sheet for one payer in one currency, reduced from independent evidence.
// A hold is the unspent maximum, including open quotes and unresolved sends.
type book struct {
	cash, ceiling int
	held, posted  map[string]int
	blocked       bool
}

func sum(m map[string]int) int {
	total := 0
	for _, v := range m {
		if v < 0 || v > 1_000_000_000 {
			panic("outside fixture range")
		}
		total += v
	}
	return total
}
func (b book) free() int { return min(b.cash, b.ceiling) - sum(b.posted) - sum(b.held) }
func (b *book) bind(leg string, n int) bool {
	if b.blocked || n <= 0 {
		return false
	}
	if old, ok := b.held[leg]; ok {
		return n == old
	}
	if _, ok := b.posted[leg]; ok || n > b.free() {
		return false
	}
	b.held[leg] = n
	return true
}
func (b *book) recognize(leg string, n int) bool {
	if old, ok := b.posted[leg]; ok {
		if old != n {
			b.blocked = true
		}
		return old == n
	}
	if expected, ok := b.held[leg]; !ok || n > expected || n < 0 {
		b.blocked = true
		return false
	}
	b.posted[leg] = n
	delete(b.held, leg)
	return true
}

func TestMonthAndPartialSettlement(t *testing.T) {
	b := book{cash: 50000, ceiling: 40000, held: map[string]int{}, posted: map[string]int{}}
	for leg, v := range map[string]int{"quoteB": 16000, "publishA": 4069, "proofA": 3964, "voteA1": 3743, "voteA2": 3743, "reserveA": 481} {
		if !b.bind(leg, v) {
			t.Fatal(leg)
		}
	}
	if b.free() != 8000 || !b.bind("quoteB", 16000) {
		t.Fatal(b)
	}
	if !b.recognize("publishA", 4069) || !b.recognize("proofA", 3964) || b.free() != 8000 || b.bind("extra", 15519) {
		t.Fatal(b)
	}
	next := book{b.cash, b.ceiling, maps.Clone(b.held), maps.Clone(b.posted), false}
	if !next.recognize("proofA", 3964) || next.free() != 8000 {
		t.Fatal(next)
	}
	if !next.recognize("voteA1", 3743) || !next.recognize("voteA2", 3743) || next.free() != 8000 {
		t.Fatal(next)
	}
	if !next.recognize("reserveA", 0) || next.free() != 8481 {
		t.Fatal(next)
	}
	if !next.bind("new", 5000) || next.bind("another", 5000) {
		t.Fatal(next)
	}
	if next.recognize("proofA", 3965) || !next.blocked || next.bind("more", 1) {
		t.Fatal(next)
	}
	// Roll forward only after prior posted spend is reflected in actual spendable cash.
	future := book{b.cash - sum(b.posted), 40000, maps.Clone(b.held), map[string]int{}, false}
	if future.free() != 16033 || future.cash != 41967 {
		t.Fatal(future)
	}
	future.ceiling = 20000
	if future.free() >= 0 || future.bind("overflow", 1) || sum(future.held) != 23967 {
		t.Fatal(future)
	}
}

func TestNativeLiquidityAndExposure(t *testing.T) {
	// Large L2 credits cannot fund an empty Bitcoin or DA wallet.
	btc := book{cash: 16000, ceiling: 40000, held: map[string]int{}, posted: map[string]int{}}
	da := book{cash: 0, ceiling: 10000, held: map[string]int{}, posted: map[string]int{}}
	if btc.free() != 16000 || da.bind("missing", 1) {
		t.Fail()
	}
	// A removed inclusion retains its full exposure until the status is resolved.
	if !btc.bind("all", 15519) || !btc.recognize("all", 15519) {
		t.Fatal(btc)
	}
	before := btc.free()
	reverted := book{btc.cash, btc.ceiling, map[string]int{"all": 15519}, map[string]int{}, true}
	if before != 481 || reverted.free() != before || reverted.bind("new", 1) {
		t.Fatal(reverted)
	}
}

func TestIsolationFrontier(t *testing.T) {
	// No future revenue or conversions are needed to bound acceptable single-batch quotes.
	for _, q := range []struct {
		name        string
		amount, seq int
	}{{"original", 15519, 8033}, {"compact", 5980, 2760}} {
		for _, bursts := range []int{90, 45, 30, 13, 1} {
			paid := 90 * 125
			fmt.Printf("isolated %-8s closes=%2d seq=%d all=%d credit=%d gross_gap=%d\n", q.name, bursts, q.seq*bursts, q.amount*bursts, paid, q.amount*bursts-paid)
			if bursts == 90 && q.name == "original" && (q.amount*bursts-paid != 1385460 || q.seq*bursts-paid != 711720) {
				t.Fail()
			}
			if bursts == 13 && q.name == "compact" && q.amount*bursts-paid != 66490 {
				t.Fail()
			}
		}
	}
}

func TestPricingSensitivity(t *testing.T) {
	// Assuming a separately funded 100 sat execution allowance per 100k gas.
	for _, k := range []int{15519, 5980} {
		for _, capacity := range []int{250, 125, 50, 3, 1} {
			// Round the quote up to 0.001 sat for display only. The calculation uses wei.
			per := 100000 + (1000*k+capacity-1)/capacity
			for _, n := range []int{1, 3, 50, 125, 250} {
				if n > capacity {
					continue
				}
				gap := 1000*k - n*(per-100000)
				if n == capacity && (gap > 0 || gap <= -capacity) {
					t.Fatal(n, gap)
				}
				if capacity == 250 || n == capacity {
					fmt.Printf("price cost=%d divisor=%d actual=%d quote_msat=%d settlement_gap_msat=%d\n", k, capacity, n, per, gap)
				}
			}
		}
	}
	// Uncollected fees remain unknown even if the arithmetic is exact.
	if (15519*125+99)/100 != 19399 || (5980*125+99)/100 != 7475 {
		t.Fatal("threshold")
	}
}
