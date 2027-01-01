package settlement

import (
	"fmt"
	"testing"
)

// A transfer can leave an additional holder with an independent claim.
// The sponsor has one protected prior exit and no refill. Each new job is
// separately settled before the next offer. This favors admission.
// Only three Bitcoin payers are simulated. No claim follows for other services.
type balances [3]int64

func costs(b bill) balances {
	if b.votes%2 != 0 {
		panic("unequal voter bill")
	}
	return balances{b.publisher, b.votes / 2, b.votes / 2}
}

func campaign(offers int, stress, actual bill, newExits, retries int64, available balances, ready bool) (int, balances) {
	if offers < 0 || offers > 2000 || newExits < 0 || newExits > 1 || retries < 0 || retries > 1 {
		panic("outside experiment")
	}
	ceil, paid := costs(stress), costs(actual)
	var n int
	for range offers {
		can := ready
		for j := range available {
			if paid[j] > ceil[j] {
				can = false
			}
			need := (1 + newExits) * (1 + retries) * ceil[j]
			if available[j] < need {
				can = false
			}
		}
		if !can {
			continue
		}
		n++
		for j := range available {
			// The immediate job cleared once. Preserve all new exit and retry commitments.
			available[j] -= paid[j] + newExits*(1+retries)*ceil[j]
		}
	}
	return n, available
}

func TestReserveBeforeReturnOfDemand(t *testing.T) {
	stress := pairBill(50)
	// The sequencer has 105,000 after standby. Both voters have 50,000 after their own standby.
	// Protect a previously accepted independent exit for which no retry is assumed.
	free := balances{105000, 50000, 50000}
	for j, k := range costs(stress) {
		free[j] -= k
	}
	if free != (balances{64835, 31283, 31283}) {
		t.Fatal(free)
	}
	for _, x := range []struct {
		rate           uint64
		split, retries int64
		ready          bool
		want           int
	}{
		{10, 0, 0, true, 4}, {50, 0, 0, true, 1}, {100, 0, 0, true, 0},
		{10, 1, 0, true, 0}, {10, 0, 1, true, 0}, {10, 0, 0, false, 0},
	} {
		n, left := campaign(1000, stress, pairBill(x.rate), x.split, x.retries, free, x.ready)
		if n != x.want {
			t.Fatal(x, n, left)
		}
		if n == 0 && left != free {
			t.Fatal("refusal moved money")
		}
		fmt.Printf("return_of_1000 paid_rate=%d extra_exit=%d retry_allowance=%d ready=%v admitted=%d refused=%d free_after_old_hold=%v\n", x.rate, x.split, x.retries, x.ready, n, 1000-n, left)
	}
	// A fee jump above the stress limit blocks optional offers. It does not pay, cancel, or expire the old exit.
	old := costs(stress)
	atSpike := costs(pairBill(100))
	if atSpike[0]-old[0] != 40165 || atSpike[1]-old[1] != 18718 {
		t.Fatal(atSpike, old)
	}
}

func TestExactLimitByPayer(t *testing.T) {
	// Probe 14,400 balance boundaries and independently solve the arithmetic for a fixed rate.
	const count = 1000
	for rate := uint64(1); rate <= 50; rate++ {
		caps := costs(pairBill(50))
		paid := costs(pairBill(rate))
		for _, split := range []int64{0, 1} {
			for _, retry := range []int64{0, 1} {
				for _, payer := range []int{0, 1, 2} {
					for k := int64(0); k < 8; k++ {
						spend := paid[payer] + split*(1+retry)*caps[payer]
						initial := (1 + split) * (1 + retry) * caps[payer]
						for _, delta := range []int64{-1, 0, 1} {
							free := balances{1000000000, 1000000000, 1000000000}
							free[payer] = initial + k*spend + delta
							n, after := campaign(count, pairBill(50), pairBill(rate), split, retry, free, true)
							want := int(k) + 1
							if delta < 0 {
								want--
							}
							if n != want || after[payer] != free[payer]-int64(n)*spend {
								t.Fatal(rate, split, retry, payer, k, delta, n, want)
							}
						}
					}
				}
			}
		}
	}
}

func TestTimeAndFeeCannotBothBeGuaranteed(t *testing.T) {
	// Same 36 cheap days. Deadlines are 30 complete days from arrival.
	// Periodic calendar removes start and end effects.
	count := func(open func(int) bool) int {
		missed := 0
		for start := range 365 {
			paid := false
			for day := range 30 {
				if open((start + day) % 365) {
					paid = true
					break
				}
			}
			if !paid {
				missed++
			}
		}
		return missed
	}
	clustered := count(func(i int) bool { return i < 36 })
	spaced := count(func(i int) bool { return i%10 == 0 && i < 360 })
	if clustered != 300 || spaced != 0 {
		t.Fatal(clustered, spaced)
	}
	fmt.Printf("periodic_calendar days=365 cheap=36 deadline=30d misses_clustered=%d misses_evenly_spaced=%d\n", clustered, spaced)
}

func TestAlternativeBillForMinimumReadability(t *testing.T) {
	// Small OP_RETURN byte estimates, using the same assumed witness as the size model.
	size := func(payload int) int {
		if payload <= 0 || payload > 255 {
			panic("outside payload range")
		}
		push := 1
		if payload > 75 {
			push = 2
		}
		base := 10 + 41 + 31 + 9 + 1 + push + payload
		return (4*base + 2 + 108 + 3) / 4
	}
	for n, want := range map[int]int{40: 161, 47: 168, 79: 201, 151: 273, 154: 276} {
		if size(n) != want {
			t.Fatal(n, size(n))
		}
	}
	// Two votes with a pointer and a third vote after a membership change.
	// A direct record remains a separate bill in the comparison.
	for v := 2; v <= 3; v++ {
		separate := 10 * (size(154) + v*size(40))
		pointer := 10 * v * size(47)
		full := 10 * v * size(151)
		if (v == 2 && full >= separate) || (v == 3 && full <= separate) {
			t.Fatal(v, full, separate)
		}
		fmt.Printf("votes=%d direct=%d pointer_only=%d repeated_full=%d publisher_increment_pointer=%d\n", v, separate, pointer, full, pointer-10*v*size(40))
	}
	// A full first record with both a publisher and voter input and change.
	// Remaining voters can act separately. This models size only, not endorsement or order.
	first := size(154) + 41 + 31 + 108/4
	if first != 375 || (first+size(40))*10 != 5360 {
		t.Fatal(first)
	}
	fmt.Printf("coauthored_first=%d later_vote=%d two_vote_total=%d\n", first, size(40), 10*(first+size(40)))
}
