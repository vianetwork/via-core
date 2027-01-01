package settlement

import (
	"fmt"
	"testing"
)

// Test the quoted sizes under their stated layout assumptions, never an actual transaction.
// Only count bytes. No secrets, signature implementation, or live relay.
func TestOneRecordSizeAndLimits(t *testing.T) {
	for _, r := range []struct{ payload, weight, vb, max102, max125 int64 }{{154, 1108, 277, 368, 451}, {78, 804, 201, 507, 621}} {
		stripped := int64(10+41+43+9+3) + r.payload
		weight := 4*stripped + 2 + 66
		size := (weight + 3) / 4
		if weight != r.weight || size != r.vb {
			t.Fatal(r, size)
		}
		for _, c := range []struct{ credit, kvb int64 }{{102, r.max102}, {125, r.max125}} {
			if fee(size, c.kvb) > c.credit || fee(size, c.kvb+1) <= c.credit {
				t.Fatal(r, c)
			}
		}
		fmt.Printf("single_record payload=%d vb=%d sat_at_half=%d sat_at_ten=%d budget102_max_sat_kvb=%d budget125_max_sat_kvb=%d\n", r.payload, size, fee(size, 500), fee(size, 10000), r.max102, r.max125)
	}
	if fee(201, 500) != 101 || fee(277, 500) != 139 || compact(500, 500).total() != 300 {
		t.Fatal("half-rate comparison")
	}
	if compact(206, 206) != (bill{57, 68}) || compact(207, 207) != (bill{58, 68}) {
		t.Fatal("publisher hits the 125 limit")
	}
	if compact(167, 167) != (bill{47, 54}) || compact(168, 168) != (bill{47, 56}) {
		t.Fatal("voters hit the 102 limit")
	}
}

func TestMaximumAddedFixedExpense(t *testing.T) {
	// Savings are not a budget for new fixed contracts until the traffic actually occurs.
	existing := pairBill(10)
	for _, n := range []int64{0, 1, 12, 365} {
		for _, alt := range []int64{5980, 3360, 2770, 2010} {
			limit := n * (existing.total() - alt)
			if limit+n*alt != n*existing.total() || limit+1+n*alt <= n*existing.total() {
				t.Fatal(n, alt)
			}
			if n == 12 && alt == 2010 && limit != 162108 {
				t.Fatal("monthly action")
			}
			fmt.Printf("actions_per_year=%d alternative=%d largest_annual_new_overhead_at_parity=%d\n", n, alt, limit)
		}
	}
	if 12*(existing.publisher-2010) != 72276 || 12*existing.publisher != 96396 {
		t.Fatal("sequencer incidence")
	}
}

func TestLastPayerCannotCountAnIOU(t *testing.T) {
	// A deliberately pessimistic conversion scenario, with only the modeled withdrawal route.
	// It is not a forecast of the price of an L2 asset or a claim that no other buyer exists.
	const payout = 2540
	close := pairBill(10)
	out := close.total() + payout
	for _, credit := range []int64{125, 3600} {
		k := (out + credit - 1) / credit
		if k*credit < out || (k-1)*credit >= out || k != map[int64]int64{125: 145, 3600: 6}[credit] {
			t.Fatal(credit, k)
		}
		fmt.Printf("credit=%d gross_close_and_cashout=%d one_credit_gap=%d credits_to_cover_cashout_only=%d\n", credit, out, out-credit, k)
	}
	// Delaying each separate round until an exit simply moves the liability.
	const n = 3 * 365
	if (n+1)*close.total() != 17008824 {
		t.Fatal("deferred proof debt")
	}
	if n*close.total() != 16993305 {
		t.Fatal("standalone rounds")
	}
	fmt.Printf("deferred_separate_rounds=%d plus_exit_round=%d payout_excluded=true\n", n, (n+1)*close.total())
}
