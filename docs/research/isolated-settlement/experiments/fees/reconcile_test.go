// Package fees compares synthetic, already decoded observations in one immutable snapshot.
// It has no reader, persistence, network calls or sender hooks.
package fees

import (
	"errors"
	"fmt"
	"math"
	"strings"
)

type sat int64

const maxMoney sat = 21_000_000 * 100_000_000

type amount struct {
	value sat
	known bool
}

func known(n sat) amount { return amount{n, true} }

type txID uint64
type blockID uint64
type outpoint struct {
	parent txID
	vout   uint32
}
type role uint8

const (
	unknownRole role = iota
	sequencer
	coordinator
	verifier
	roleCount
)

type kind uint8

const (
	unclassified kind = iota
	publication
	proof
	voting
	kindCount
)

type funding uint8

const (
	unresolved funding = iota
	operator
	recipient
	internalTransfer
)

type leg uint8

const (
	other leg = iota
	commit
	reveal
)

// Counts come from the original transaction, independently of the supplied lists.
// The wallet and funding evidence is independent of the history link.
type transaction struct {
	inputs    []outpoint
	outputs   []sat
	nIn, nOut int
	wallet    role
	payer     funding
	stage     leg
}

type state uint8

const (
	mined state = iota
	pending
	replaced
)

type position struct {
	height, index uint32
	block         blockID
}
type observation struct {
	id txID
	position
	state state
}
type pair struct{ commit, reveal txID }
type record struct {
	pair
	sent    uint32
	wallet  role
	purpose kind
	fee     amount
	linked  bool
}

type evidence struct {
	first, last                     uint32
	chain                           map[uint32]blockID
	walletComplete, historyComplete bool
	transactions                    map[txID]transaction
	observations                    []observation
	previous                        map[outpoint]sat
	records                         []record
}

type total struct {
	sats            sat
	priced, missing int
}

var errMoney = errors.New("amount or total out of range")
var errConflict = errors.New("inconsistent evidence")
var errSpend = errors.New("invalid or repeated spend")

func (t *total) add(a amount) error {
	if !a.known {
		t.missing++
		return nil
	}
	if a.value < 0 || a.value > maxMoney || a.value > math.MaxInt64-t.sats {
		return errMoney
	}
	t.sats += a.value
	t.priced++
	return nil
}

type comparison struct{ recorded, verified total }
type report struct {
	byRole                                                    [roleCount]comparison
	byKind                                                    [kindCount]comparison
	chainPairs                                                int
	by                                                        [roleCount][kindCount]comparison
	recorded, verified, miner                                 total
	allocated, unallocated, payouts, transfers, uncertain     total
	pending, replaced, detached                               total
	matchedRecorded                                           total
	missingBlocks                                             uint64
	incompleteScan, incompleteHistory                         bool
	missingInputs, missingBodies, missingChain                int
	matched, pricedPairs, unmatched, badLinks, duplicateLinks int
	noRecord, unlinked, loneCommits, loneReveals              int
}

func (r report) minerComplete() bool {
	return !r.incompleteScan && r.missingBlocks == 0 && r.miner.missing == 0
}
func (r report) comparisonComplete() bool {
	return r.minerComplete() && !r.incompleteHistory && r.recorded.missing == 0 &&
		r.unmatched == 0 && r.unallocated == (total{}) && r.uncertain == (total{}) &&
		r.pricedPairs == r.matched && r.unlinked == 0
}

// Inactive observations retain their own candidate fees, outside current totals.
// The archived body and any external prevouts must come from the same frozen evidence.
func (e evidence) price(id txID, active map[txID]spend, spent map[outpoint]bool) (amount, int, error) {
	tx, ok := e.transactions[id]
	if !ok {
		return amount{}, 0, nil
	}
	if tx.wallet >= roleCount || tx.stage > reveal || tx.payer > internalTransfer ||
		tx.nIn == 0 || tx.nOut == 0 || len(tx.inputs) != tx.nIn || len(tx.outputs) != tx.nOut {
		return amount{}, 0, errConflict
	}
	var in, out sat
	for _, n := range tx.outputs {
		if n < 0 || n > maxMoney-out {
			return amount{}, 0, errMoney
		}
		out += n
	}
	missing := 0
	for _, p := range tx.inputs {
		if p.parent == 0 || p.parent == id || spent[p] {
			return amount{}, 0, errSpend
		}
		spent[p] = true
		n, found := e.previous[p]
		pos, inside := active[p.parent]
		if inside {
			child := active[id]
			if pos.height > child.height || pos.height == child.height && pos.index >= child.index {
				return amount{}, 0, errSpend
			}
		}
		// Only the active view or explicit opening evidence can price a current input.
		// An archived or pending body alone cannot supply its value.
		if active != nil && !inside && !found {
			missing++
			continue
		}
		if parent, exists := e.transactions[p.parent]; exists {
			if uint64(p.vout) >= uint64(len(parent.outputs)) || parent.nOut != len(parent.outputs) {
				return amount{}, 0, errSpend
			}
			if found && n != parent.outputs[p.vout] {
				return amount{}, 0, errConflict
			}
			n, found = parent.outputs[p.vout], true
		}
		if !found {
			missing++
			continue
		}
		if n < 0 || n > maxMoney-in {
			return amount{}, 0, errMoney
		}
		in += n
	}
	if missing != 0 {
		return amount{}, missing, nil
	}
	if out > in {
		return amount{}, 0, errMoney
	}
	return known(in - out), 0, nil
}

func (e evidence) contains(h uint32) bool { return h >= e.first && h <= e.last }

// A transaction can have several block observations, but only one active position.
func (e evidence) selectChain(r *report) (map[txID]spend, error) {
	if e.first > e.last {
		return nil, errConflict
	}
	r.missingBlocks = uint64(e.last) - uint64(e.first) + 1
	blocks := make(map[blockID]bool)
	for h, b := range e.chain {
		if b == 0 || blocks[b] {
			return nil, errConflict
		}
		blocks[b] = true
		if e.contains(h) {
			r.missingBlocks--
		}
	}
	capacity := min(len(e.observations), len(e.transactions))
	active := make(map[txID]spend, capacity)
	occupied := make(map[position]txID, capacity)
	type inclusion struct {
		id    txID
		block blockID
	}
	archived := make(map[inclusion]position)
	inputs := 0
	statuses := make(map[txID]state)
	for _, o := range e.observations {
		if !e.contains(o.height) {
			continue
		}
		if o.id == 0 || o.state > replaced || (o.state == mined) != (o.block != 0) {
			return nil, errConflict
		}
		if o.state != mined {
			if old, ok := statuses[o.id]; ok && old != o.state {
				return nil, errConflict
			}
			statuses[o.id] = o.state
			continue
		}
		if e.chain[o.height] != o.block {
			if blocks[o.block] {
				return nil, errConflict
			}
			key := inclusion{o.id, o.block}
			if old, ok := archived[key]; ok {
				if old != o.position {
					return nil, errConflict
				}
				continue
			}
			archived[key] = o.position
			if e.chain[o.height] == 0 {
				r.missingChain++
				continue
			}
			a, _, err := e.price(o.id, nil, make(map[outpoint]bool))
			if err != nil {
				return nil, err
			}
			if err := r.detached.add(a); err != nil {
				return nil, err
			}
			continue
		}
		if old, ok := active[o.id]; ok {
			if old.position != o.position {
				return nil, errConflict
			}
			continue
		}
		if old, ok := occupied[o.position]; ok && old != o.id {
			return nil, errConflict
		}
		active[o.id], occupied[o.position] = spend{position: o.position}, o.id
		inputs += len(e.transactions[o.id].inputs)
	}
	for id, s := range statuses {
		if _, ok := active[id]; ok {
			continue
		}
		a, _, err := e.price(id, nil, make(map[outpoint]bool))
		if err != nil {
			return nil, err
		}
		dest := &r.pending
		if s == replaced {
			dest = &r.replaced
		}
		if err := dest.add(a); err != nil {
			return nil, err
		}
	}
	spent := make(map[outpoint]bool, inputs)
	for id, s := range active {
		a, missing, err := e.price(id, active, spent)
		if err != nil {
			return nil, err
		}
		r.missingInputs += missing
		if _, ok := e.transactions[id]; !ok {
			r.missingBodies++
		}
		if err := r.miner.add(a); err != nil {
			return nil, err
		}
		s.fee = a
		tx := e.transactions[id]
		if tx.stage == reveal && len(tx.inputs) == 2 {
			parent := tx.inputs[0].parent
			if c, ok := active[parent]; ok && e.spendsPair(parent, id) {
				c.paired, s.paired = true, true
				active[parent] = c
				r.chainPairs++
			}
		}
		active[id] = s
	}
	return active, nil
}

type spend struct {
	position
	fee                                               amount
	referenced, linked, paired, allocated, linkedPair bool
	purpose                                           kind
}

// For these Via senders the two reveal inputs spend change and commitment in that order.
// A history link alone establishes neither the spend nor the fee payer.
func (e evidence) spendsPair(parent, child txID) bool {
	c, r := e.transactions[parent], e.transactions[child]
	return c.stage == commit && r.stage == reveal && len(c.outputs) == 2 &&
		len(r.inputs) == 2 && r.inputs[0] == (outpoint{parent, 0}) && r.inputs[1] == (outpoint{parent, 1})
}

func (e evidence) matches(row record) bool {
	c, r := e.transactions[row.commit], e.transactions[row.reveal]
	return e.spendsPair(row.commit, row.reveal) && row.wallet != unknownRole &&
		c.wallet == row.wallet && r.wallet == row.wallet && c.payer == operator && r.payer == operator
}

func (e evidence) reconcile(r *report, current map[txID]spend) error {
	// Repeated joins can produce many rows per pair.
	// Use the active pair count as a size hint and let unmatched attempts grow the map.
	rows := make(map[pair]int, min(len(e.records), r.chainPairs))
	for i, row := range e.records {
		if !e.contains(row.sent) {
			continue
		}
		if row.wallet >= roleCount || row.purpose >= kindCount || row.commit == 0 ||
			row.reveal == 0 || row.commit == row.reveal || !row.fee.known && row.fee.value != 0 {
			return errConflict
		}
		if prev, ok := rows[row.pair]; ok {
			old := e.records[prev]
			old.linked = row.linked
			if old != row {
				return errConflict
			}
			r.duplicateLinks++
			if !row.linked {
				continue
			}
		}
		rows[row.pair] = i
	}
	for _, idx := range rows {
		row := e.records[idx]
		if err := r.recorded.add(row.fee); err != nil {
			return err
		}
		for _, dest := range [...]*comparison{&r.by[row.wallet][row.purpose], &r.byRole[row.wallet], &r.byKind[row.purpose]} {
			if err := dest.recorded.add(row.fee); err != nil {
				return err
			}
		}
		for _, id := range [...]txID{row.commit, row.reveal} {
			if t, ok := current[id]; ok {
				t.referenced = true
				t.linked = t.linked || row.linked
				current[id] = t
			}
		}
		c, hasC := current[row.commit]
		v, hasV := current[row.reveal]
		if !hasC || !hasV || !e.matches(row) {
			r.unmatched++
			if hasC && hasV {
				r.badLinks++
			}
			continue
		}
		c.purpose, v.purpose = row.purpose, row.purpose
		// A link to one leg of a different attempt cannot link this complete pair.
		c.linkedPair, v.linkedPair = row.linked, row.linked
		r.matched++
		if c.fee.known && v.fee.known {
			r.pricedPairs++
			if err := r.matchedRecorded.add(row.fee); err != nil {
				return err
			}
			c.allocated = row.purpose != unclassified
			v.allocated = c.allocated
		}
		current[row.commit], current[row.reveal] = c, v
	}
	return nil
}

func (e evidence) compare() (report, error) {
	r, _, err := e.comparison()
	return r, err
}

// Batch attribution needs the exact same active set and fees used for the range report.
func (e evidence) comparison() (report, map[txID]spend, error) {
	r := report{incompleteScan: !e.walletComplete, incompleteHistory: !e.historyComplete}
	current, err := e.selectChain(&r)
	if err != nil {
		return report{}, nil, err
	}
	if err := e.reconcile(&r, current); err != nil {
		return report{}, nil, err
	}
	for id, s := range current {
		tx := e.transactions[id]
		if !s.referenced {
			r.noRecord++
		} else if !s.linked {
			r.unlinked++
		}
		if !s.paired {
			if tx.stage == commit {
				r.loneCommits++
			}
			if tx.stage == reveal {
				r.loneReveals++
			}
		}
		dest := &r.uncertain
		switch tx.payer {
		case recipient:
			dest = &r.payouts
		case internalTransfer:
			dest = &r.transfers
		case operator:
			if err := r.verified.add(s.fee); err != nil {
				return report{}, nil, err
			}
			for _, dest := range [...]*comparison{&r.by[tx.wallet][s.purpose], &r.byRole[tx.wallet], &r.byKind[s.purpose]} {
				if err := dest.verified.add(s.fee); err != nil {
					return report{}, nil, err
				}
			}
			dest = &r.unallocated
			if s.allocated {
				dest = &r.allocated
			}
		}
		if err := dest.add(s.fee); err != nil {
			return report{}, nil, err
		}
	}
	return r, current, nil
}

func (t total) String() string {
	if t == (total{}) {
		return "no observations"
	}
	if t.priced == 0 && t.missing > 0 {
		return fmt.Sprintf("unknown (0/%d)", t.missing)
	}
	label := ""
	if t.missing != 0 {
		label = "partial "
	}
	return fmt.Sprintf("%s%d.%08d BTC (%d/%d)", label, t.sats/100_000_000, t.sats%100_000_000, t.priced, t.priced+t.missing)
}

// Only bounded categories and aggregate counts or amounts leave the comparison.
func (r report) String() string {
	var b strings.Builder
	fmt.Fprintf(&b, "miner complete=%t comparison complete=%t scan gap=%t history gap=%t missing blocks=%d unanchored=%d\n",
		r.minerComplete(), r.comparisonComplete(), r.incompleteScan, r.incompleteHistory, r.missingBlocks, r.missingChain)
	fmt.Fprintf(&b, "recorded attempts %s | verified operator transactions %s | all miners %s\n", r.recorded, r.verified, r.miner)
	purposes := [...]string{"unclassified", "publication", "proof", "voting"}
	for i, wallet := range [...]string{"unknown", "sequencer", "coordinator", "verifier"} {
		c := r.byRole[i]
		if c == (comparison{}) && i == int(unknownRole) {
			continue
		}
		fmt.Fprintf(&b, "%s total | recorded %s | verified %s\n", wallet, c.recorded, c.verified)
		for j, purpose := range purposes {
			cell := r.by[i][j]
			if cell != (comparison{}) {
				fmt.Fprintf(&b, "  %s | recorded %s | verified %s\n", purpose, cell.recorded, cell.verified)
			}
		}
	}
	for j, purpose := range purposes {
		c := r.byKind[j]
		if c != (comparison{}) {
			fmt.Fprintf(&b, "%s total | recorded %s | verified %s\n", purpose, c.recorded, c.verified)
		}
	}
	fmt.Fprintf(&b, "chain pairs %d | priced matches %d/%d | matched records %s | allocated %s | unallocated %s\n", r.chainPairs, r.pricedPairs, r.matched, r.matchedRecorded, r.allocated, r.unallocated)
	fmt.Fprintf(&b, "recipient %s | transfers %s | unresolved %s\n", r.payouts, r.transfers, r.uncertain)
	fmt.Fprintf(&b, "pending %s | replaced %s | detached %s\n", r.pending, r.replaced, r.detached)
	fmt.Fprintf(&b, "unmatched=%d bad links=%d duplicate links=%d no in-range record=%d unlinked=%d lone commits=%d lone reveals=%d missing inputs=%d missing bodies=%d",
		r.unmatched, r.badLinks, r.duplicateLinks, r.noRecord, r.unlinked, r.loneCommits, r.loneReveals, r.missingInputs, r.missingBodies)
	return b.String()
}
