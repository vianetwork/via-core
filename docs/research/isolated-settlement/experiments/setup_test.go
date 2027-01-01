package settlement

import (
	"fmt"
	"testing"
)

// Charge setup to the only user unless the correct settlement output already exists.
// A separate recovery is conditional. The capital held in an output is not counted as a fee.
func TestFirstAndLastCustomer(t *testing.T) {
	for _, r := range []struct{ record, setup, release, half, ten, limit102, limit125 int64 }{
		{201, 0, 0, 101, 2010, 507, 621},
		{201, 111, 0, 157, 3120, 324, 398},
		{201, 111, 126, 220, 4380, 230, 283},
		{277, 111, 0, 195, 3880, 261, 321},
		{277, 111, 126, 258, 5140, 198, 241},
	} {
		bill := func(k int64) int64 {
			total := fee(r.record, k)
			if r.setup > 0 {
				total += fee(r.setup, k)
			}
			if r.release > 0 {
				total += fee(r.release, k)
			}
			return total
		}
		if bill(500) != r.half || bill(10000) != r.ten {
			t.Fatal(r)
		}
		for _, point := range []struct{ cap, k int64 }{{102, r.limit102}, {125, r.limit125}} {
			if bill(point.k) > point.cap || bill(point.k+1) <= point.cap {
				t.Fatal(r, point)
			}
		}
		fmt.Printf("single record=%d setup=%d release=%d cost_at_0.5=%d cost_at_10=%d limit102=%d limit125=%d\n", r.record, r.setup, r.release, bill(500), bill(10000), r.limit102, r.limit125)
	}
	// Holding future funds or quoting before settlement is not evidence that the route was available.
	if fee(201, 500)+fee(111, 500) <= 102 {
		t.Fatal("unfunded setup")
	}
}
