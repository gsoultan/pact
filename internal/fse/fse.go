// Package fse is a table-based asymmetric numeral system coder (tANS), the
// entropy stage of pact's balanced and high engines.
//
// A stream codes symbols below 256 with a table of 1<<tableLog states. The
// table header is the normalised count of each symbol; both ends build the
// same tables from it.
package fse

import (
	"encoding/binary"
	"errors"
	"math/bits"

	"github.com/gsoultan/pact/internal/bitio"
)

// Limits on what a header may ask for.
const (
	MinTableLog = 5
	MaxTableLog = 12
	MaxSymbols  = 256
)

// ErrCorrupt reports a stream or header that cannot have come from Encode.
var ErrCorrupt = errors.New("fse: corrupt stream")

// Modes of a coded section.
const (
	ModeRaw  = 0 // symbols stored as bytes
	ModeRLE  = 1 // one symbol repeated
	ModeTANS = 2
)

// normalize scales counts to sum to 1<<tableLog, keeping every present symbol
// at least 1.
func normalize(counts []uint32, total uint32, tableLog uint) []uint16 {
	size := uint32(1) << tableLog
	norm := make([]uint16, len(counts))
	var sum uint32
	largest, largestVal := 0, uint32(0)
	for s, c := range counts {
		if c == 0 {
			continue
		}
		n := uint32(uint64(c) * uint64(size) / uint64(total))
		if n == 0 {
			n = 1
		}
		norm[s] = uint16(n)
		sum += n
		if c > largestVal {
			largest, largestVal = s, c
		}
	}
	// Fix the total: hand the difference to symbols in proportion, largest first.
	for sum != size {
		if sum < size {
			norm[largest] += uint16(size - sum)
			sum = size
			break
		}
		// Too many: take from the biggest entries that can spare it.
		over := sum - size
		best := -1
		for s, n := range norm {
			if n > 1 && (best < 0 || n > norm[best]) {
				best = s
			}
		}
		take := uint32(norm[best]) - 1
		if take > over {
			take = over
		}
		norm[best] -= uint16(take)
		sum -= take
	}
	return norm
}

// chooseTableLog picks a table size from the number of symbols coded.
func chooseTableLog(n int, maxLog uint) uint {
	l := uint(bits.Len(uint(n))) // about log2(n)+1
	if l > maxLog {
		l = maxLog
	}
	if l < MinTableLog {
		l = MinTableLog
	}
	return l
}

func spread(norm []uint16, tableLog uint) []uint8 {
	size := 1 << tableLog
	mask := size - 1
	step := (size >> 1) + (size >> 3) + 3
	table := make([]uint8, size)
	pos := 0
	for s, n := range norm {
		for i := 0; i < int(n); i++ {
			table[pos] = uint8(s)
			pos = (pos + step) & mask
		}
	}
	return table
}

type encSym struct {
	deltaNbBits    uint32
	deltaFindState int32
}

// Encoder holds tables for one stream.
type Encoder struct {
	tableLog   uint
	stateTable []uint16
	symTT      [MaxSymbols]encSym
	counts     [MaxSymbols]uint32
	w          bitio.Writer
}

func (e *Encoder) build(norm []uint16) {
	size := 1 << e.tableLog
	table := spread(norm, e.tableLog)
	cumul := make([]int, len(norm)+1)
	for s, n := range norm {
		cumul[s+1] = cumul[s] + int(n)
	}
	if cap(e.stateTable) < size {
		e.stateTable = make([]uint16, size)
	}
	e.stateTable = e.stateTable[:size]
	next := append([]int(nil), cumul[:len(norm)]...)
	for u := 0; u < size; u++ {
		s := table[u]
		e.stateTable[next[s]] = uint16(size + u)
		next[s]++
	}
	for s, n := range norm {
		if n == 0 {
			continue
		}
		maxBitsOut := e.tableLog
		if n > 1 {
			maxBitsOut = e.tableLog - uint(bits.Len32(uint32(n)-1)-1)
		}
		minStatePlus := uint32(n) << maxBitsOut
		e.symTT[s] = encSym{
			deltaNbBits:    uint32(maxBitsOut)<<16 - minStatePlus,
			deltaFindState: int32(cumul[s]) - int32(n),
		}
	}
}

// Encode appends a coded section for syms to dst: a mode byte, then for tANS
// the header and the backward bit stream, with its length.
func (e *Encoder) Encode(dst []byte, syms []uint8, maxLog uint) []byte {
	if len(syms) == 0 {
		return append(dst, ModeRaw)
	}
	for i := range e.counts {
		e.counts[i] = 0
	}
	maxSym := 0
	for _, s := range syms {
		e.counts[s]++
		if int(s) > maxSym {
			maxSym = int(s)
		}
	}
	distinct := 0
	for _, c := range e.counts[:maxSym+1] {
		if c > 0 {
			distinct++
		}
	}
	if distinct == 1 {
		return append(dst, ModeRLE, syms[0])
	}
	if len(syms) < 32 {
		return append(append(dst, ModeRaw), syms...)
	}
	e.tableLog = chooseTableLog(len(syms), maxLog)
	norm := normalize(e.counts[:maxSym+1], uint32(len(syms)), e.tableLog)
	e.build(norm)

	start := len(dst)
	dst = append(dst, ModeTANS, byte(e.tableLog), byte(maxSym))
	for _, n := range norm {
		dst = binary.AppendUvarint(dst, uint64(n))
	}
	lenAt := len(dst)
	dst = append(dst, 0, 0, 0, 0) // stream length, filled below

	e.w.Reset(dst)
	// Two interleaved states: symbol i uses state i&1, which lets the decoder
	// overlap table lookups.
	size := uint32(1) << e.tableLog
	st := [2]uint32{size, size}
	for i := len(syms) - 1; i >= 0; i-- {
		tt := e.symTT[syms[i]]
		state := st[i&1]
		nb := (state + tt.deltaNbBits) >> 16
		e.w.Write(uint64(state), uint(nb))
		st[i&1] = uint32(e.stateTable[int32(state>>nb)+tt.deltaFindState])
	}
	e.w.Write(uint64(st[1]-size), e.tableLog)
	e.w.Write(uint64(st[0]-size), e.tableLog)
	dst = e.w.CloseBackward()
	binary.LittleEndian.PutUint32(dst[lenAt:], uint32(len(dst)-lenAt-4))

	// Fall back to raw if coding did not pay.
	if len(dst)-start >= len(syms)+1 {
		dst = append(dst[:start], ModeRaw)
		dst = append(dst, syms...)
	}
	return dst
}

type decEntry struct {
	newState uint16
	sym      uint8
	nbBits   uint8
}

// Decoder holds the tables for one stream.
type Decoder struct {
	table []decEntry
	pad   []byte
}

// Decode reads a section written by Encode holding exactly n symbols, appends
// them to out, and returns the bytes of src it consumed.
func (d *Decoder) Decode(out []uint8, src []byte, n int, maxLog uint) ([]uint8, int, error) {
	if len(src) < 1 {
		return out, 0, ErrCorrupt
	}
	switch src[0] {
	case ModeRaw:
		if n == 0 {
			return out, 1, nil
		}
		if len(src) < 1+n {
			return out, 0, ErrCorrupt
		}
		return append(out, src[1:1+n]...), 1 + n, nil
	case ModeRLE:
		if len(src) < 2 {
			return out, 0, ErrCorrupt
		}
		for i := 0; i < n; i++ {
			out = append(out, src[1])
		}
		return out, 2, nil
	case ModeTANS:
	default:
		return out, 0, ErrCorrupt
	}
	if len(src) < 3 {
		return out, 0, ErrCorrupt
	}
	tableLog := uint(src[1])
	maxSym := int(src[2])
	if tableLog < MinTableLog || tableLog > maxLog {
		return out, 0, ErrCorrupt
	}
	p := 3
	size := 1 << tableLog
	norm := make([]uint16, maxSym+1)
	sum := 0
	for s := range norm {
		v, k := binary.Uvarint(src[p:])
		if k <= 0 || v > uint64(size) {
			return out, 0, ErrCorrupt
		}
		p += k
		norm[s] = uint16(v)
		sum += int(v)
	}
	if sum != size {
		return out, 0, ErrCorrupt
	}
	if len(src) < p+4 {
		return out, 0, ErrCorrupt
	}
	slen := int(binary.LittleEndian.Uint32(src[p:]))
	p += 4
	if slen > len(src)-p {
		return out, 0, ErrCorrupt
	}
	stream := src[p : p+slen]
	p += slen

	// Build the decoding table.
	table := spread(norm, tableLog)
	if cap(d.table) < size {
		d.table = make([]decEntry, size)
	}
	d.table = d.table[:size]
	next := make([]uint32, len(norm))
	for s, c := range norm {
		next[s] = uint32(c)
	}
	for u := 0; u < size; u++ {
		s := table[u]
		x := next[s]
		next[s]++
		nb := tableLog - uint(bits.Len32(x)-1)
		d.table[u] = decEntry{
			sym:      s,
			nbBits:   uint8(nb),
			newState: uint16((x << nb) - uint32(size)),
		}
	}

	// Find the end mark, then read with a padded copy so every load is 8 bytes.
	if len(stream) == 0 || stream[len(stream)-1] == 0 {
		return out, 0, ErrCorrupt
	}
	pos := uint(len(stream)-1)*8 + uint(bits.Len8(stream[len(stream)-1])) - 1
	d.pad = append(append(d.pad[:0], stream...), 0, 0, 0, 0, 0, 0, 0, 0)
	buf := d.pad
	if pos < 2*tableLog {
		return out, 0, ErrCorrupt
	}
	mask := uint32(size - 1)
	pos -= tableLog
	s0 := uint32(binary.LittleEndian.Uint64(buf[pos>>3:])>>(pos&7)) & mask
	pos -= tableLog
	s1 := uint32(binary.LittleEndian.Uint64(buf[pos>>3:])>>(pos&7)) & mask
	tbl := d.table[:size]
	if cap(out)-len(out) < n {
		no := make([]uint8, len(out), len(out)+n)
		copy(no, out)
		out = no
	}
	o := out[len(out) : len(out)+n]
	i := 0
	// Fast loop: two symbols per pass while enough bits remain.
	safe := 2 * tableLog
	for ; i+1 < n && pos >= safe; i += 2 {
		e0 := tbl[s0&mask]
		e1 := tbl[s1&mask]
		o[i] = e0.sym
		o[i+1] = e1.sym
		pos -= uint(e0.nbBits)
		v0 := uint32(binary.LittleEndian.Uint64(buf[pos>>3:])>>(pos&7)) & (1<<e0.nbBits - 1)
		pos -= uint(e1.nbBits)
		v1 := uint32(binary.LittleEndian.Uint64(buf[pos>>3:])>>(pos&7)) & (1<<e1.nbBits - 1)
		s0 = uint32(e0.newState) + v0
		s1 = uint32(e1.newState) + v1
	}
	for ; i < n; i++ {
		st := &s0
		if i&1 == 1 {
			st = &s1
		}
		e := tbl[*st&mask]
		o[i] = e.sym
		nb := uint(e.nbBits)
		if nb > pos {
			return out, 0, ErrCorrupt
		}
		pos -= nb
		*st = uint32(e.newState) + uint32(binary.LittleEndian.Uint64(buf[pos>>3:])>>(pos&7))&(1<<nb-1)
	}
	out = out[:len(out)+n]
	if pos != 0 || s0 != 0 || s1 != 0 {
		return out, 0, ErrCorrupt
	}
	return out, p, nil
}
