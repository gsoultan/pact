// Package lz is pact's balanced engine: LZ77 with repeat offsets and lazy
// matching, entropy-coded with tANS.
//
// A block is coded on its own. Its payload is:
//
//	varint literal count, varint sequence count
//	literals        (fse section)
//	literal-length codes, match-length codes, offset codes (fse sections)
//	u32 length, forward bit stream of extra bits
//
// A sequence copies litLen literals then matchLen bytes from offset back.
// Offset values 1 to 3 name the three most recent offsets; larger values are
// the offset plus 3.
package lz

import (
	"encoding/binary"
	"errors"
	"math/bits"

	"github.com/gsoultan/pact/internal/bitio"
	"github.com/gsoultan/pact/internal/fse"
)

// ErrCorrupt reports a block that cannot have come from Encoder.
var ErrCorrupt = errors.New("lz: corrupt block")

const (
	minMatch   = 4
	litMaxLog  = 11
	codeMaxLog = 9
)

// Encoder compresses blocks. Its tables are kept between calls; it is not safe
// for concurrent use.
type Encoder struct {
	p     params
	head  []int32
	chain []int32

	lits          []byte
	llC, mlC, ofC []uint8
	llV, mlV, ofV []uint32
	fe            fse.Encoder
	bw            bitio.Writer
}

// NewEncoder returns an encoder for a level from 1 to MaxLevel.
func NewEncoder(level int) *Encoder {
	return &Encoder{p: levelParams(level)}
}

func load32(b []byte, i int) uint32 { return binary.LittleEndian.Uint32(b[i:]) }
func load64(b []byte, i int) uint64 { return binary.LittleEndian.Uint64(b[i:]) }

func (e *Encoder) hash(src []byte, i int) uint32 {
	switch e.p.hashLen {
	case 4:
		return (load32(src, i) * 2654435761) >> (32 - e.p.hashLog)
	case 5:
		return uint32(((load64(src, i) << 24) * 889523592379) >> (64 - e.p.hashLog))
	default:
		return uint32(((load64(src, i) << 16) * 227718039650203) >> (64 - e.p.hashLog))
	}
}

// matchLen counts equal bytes at a and b (a < b), stopping at end.
func matchLen(src []byte, a, b, end int) int {
	n := 0
	for b+n+8 <= end {
		x := load64(src, a+n) ^ load64(src, b+n)
		if x != 0 {
			return n + bits.TrailingZeros64(x)>>3
		}
		n += 8
	}
	for b+n < end && src[a+n] == src[b+n] {
		n++
	}
	return n
}

func (e *Encoder) reset() {
	hs := 1 << e.p.hashLog
	if cap(e.head) < hs {
		e.head = make([]int32, hs)
	}
	e.head = e.head[:hs]
	clear(e.head)
	if e.p.chainLog > 0 {
		cs := 1 << e.p.chainLog
		if cap(e.chain) < cs {
			e.chain = make([]int32, cs)
		}
		e.chain = e.chain[:cs]
	}
	e.lits = e.lits[:0]
	e.llC, e.mlC, e.ofC = e.llC[:0], e.mlC[:0], e.ofC[:0]
	e.llV, e.mlV, e.ofV = e.llV[:0], e.mlV[:0], e.ofV[:0]
}

// insert adds position i to the tables and returns the previous head.
func (e *Encoder) insert(src []byte, i int) int32 {
	h := e.hash(src, i)
	prev := e.head[h]
	if e.chain != nil {
		e.chain[i&(len(e.chain)-1)] = prev
	}
	e.head[h] = int32(i + 1)
	return prev
}

// find returns the best match at i, inserting i. rep is the most recent offset.
func (e *Encoder) find(src []byte, i, end int, rep int) (ml, off int) {
	if i >= rep && load32(src, i) == load32(src, i-rep) {
		ml, off = 4+matchLen(src, i-rep+4, i+4, end), rep
	}
	cand := int(e.insert(src, i)) - 1
	if e.chain == nil {
		if cand >= 0 && load32(src, cand) == load32(src, i) {
			if l := 4 + matchLen(src, cand+4, i+4, end); l > ml {
				ml, off = l, i-cand
			}
		}
		return
	}
	window := len(e.chain)
	mask := window - 1
	for d := e.p.depth; d > 0 && cand >= 0 && i-cand < window; d-- {
		if ml < 4 || (i+ml < end && src[cand+ml] == src[i+ml]) {
			if load32(src, cand) == load32(src, i) {
				if l := 4 + matchLen(src, cand+4, i+4, end); l > ml {
					ml, off = l, i-cand
					if i+ml >= end {
						break
					}
				}
			}
		}
		next := int(e.chain[cand&mask]) - 1
		if next >= cand {
			break
		}
		cand = next
	}
	return
}

func gain(ml, off int) int { return ml*4 - bits.Len(uint(off)) }

// Encode appends the coded block for src to dst. It returns ok=false if the
// block does not shrink, in which case dst is unchanged.
func (e *Encoder) Encode(dst, src []byte) ([]byte, bool) {
	e.reset()
	n := len(src)
	end := n
	limit := n - 8 // last position a match may start; leaves room for 8-byte loads
	rep := [3]int{1, 4, 8}
	anchor, i := 0, 0

	for i < limit {
		ml, off := e.find(src, i, end, rep[0])
		if ml < minMatch {
			step := 1
			if e.p.skip > 0 {
				step += (i - anchor) >> e.p.skip
			}
			i += step
			continue
		}
		// Lazy evaluation: a better match one or two bytes on wins.
		for l := 0; l < e.p.lazy && i+1 < limit; l++ {
			ml2, off2 := e.find(src, i+1, end, rep[0])
			if ml2 >= minMatch && gain(ml2, off2) > gain(ml, off)+4 {
				i, ml, off = i+1, ml2, off2
				continue
			}
			break
		}
		// Extend backward over the literals.
		for i > anchor && i-off > 0 && src[i-1] == src[i-off-1] {
			i--
			ml++
		}

		// Map the offset to a value, keeping the repeat list in order.
		var ov uint32
		switch off {
		case rep[0]:
			ov = 1
		case rep[1]:
			ov = 2
			rep[0], rep[1] = rep[1], rep[0]
		case rep[2]:
			ov = 3
			rep[0], rep[1], rep[2] = rep[2], rep[0], rep[1]
		default:
			ov = uint32(off) + 3
			rep[0], rep[1], rep[2] = off, rep[0], rep[1]
		}
		e.emit(src[anchor:i], uint32(ml-minMatch), ov)

		// Index positions inside the match.
		stop := i + ml
		if e.chain != nil {
			for j := i + 1; j < stop && j < limit; j++ {
				e.insert(src, j)
			}
		} else if stop-2 < limit && stop-2 > i {
			e.insert(src, stop-2)
		}
		i = stop
		anchor = i
	}
	e.lits = append(e.lits, src[anchor:]...)

	start := len(dst)
	dst = binary.AppendUvarint(dst, uint64(len(e.lits)))
	dst = binary.AppendUvarint(dst, uint64(len(e.llC)))
	dst = e.fe.Encode(dst, e.lits, litMaxLog)
	dst = e.fe.Encode(dst, e.llC, codeMaxLog)
	dst = e.fe.Encode(dst, e.mlC, codeMaxLog)
	dst = e.fe.Encode(dst, e.ofC, codeMaxLog)
	lenAt := len(dst)
	dst = append(dst, 0, 0, 0, 0)
	e.bw.Reset(dst)
	for k := range e.llC {
		e.writeExtra(e.llC[k], e.llV[k])
		e.writeExtra(e.mlC[k], e.mlV[k])
		e.writeExtra(e.ofC[k], e.ofV[k])
	}
	dst = e.bw.Close()
	binary.LittleEndian.PutUint32(dst[lenAt:], uint32(len(dst)-lenAt-4))
	if len(dst)-start >= n {
		return dst[:start], false
	}
	return dst, true
}

func (e *Encoder) writeExtra(code uint8, v uint32) {
	base, nb := codeBase(code)
	if nb > 0 {
		e.bw.Write(uint64(v-base), nb)
	}
}

func (e *Encoder) emit(lits []byte, mlv, ov uint32) {
	e.lits = append(e.lits, lits...)
	c, _, _ := valueCode(uint32(len(lits)))
	e.llC, e.llV = append(e.llC, c), append(e.llV, uint32(len(lits)))
	c, _, _ = valueCode(mlv)
	e.mlC, e.mlV = append(e.mlC, c), append(e.mlV, mlv)
	c, _, _ = valueCode(ov)
	e.ofC, e.ofV = append(e.ofC, c), append(e.ofV, ov)
}

// Decoder expands blocks. It is not safe for concurrent use.
type Decoder struct {
	fd            fse.Decoder
	lits          []byte
	llC, mlC, ofC []uint8
	pad           []byte
}

// Decode appends the rawLen bytes coded in src to dst.
func (d *Decoder) Decode(dst, src []byte, rawLen int) ([]byte, error) {
	nLit, k := binary.Uvarint(src)
	if k <= 0 || nLit > uint64(rawLen) {
		return dst, ErrCorrupt
	}
	p := k
	nSeq, k := binary.Uvarint(src[p:])
	if k <= 0 || nSeq > uint64(rawLen)/minMatch+1 {
		return dst, ErrCorrupt
	}
	p += k
	var err error
	var used int
	if d.lits, used, err = d.fd.Decode(d.lits[:0], src[p:], int(nLit), litMaxLog); err != nil {
		return dst, ErrCorrupt
	}
	p += used
	for _, s := range []*[]uint8{&d.llC, &d.mlC, &d.ofC} {
		if *s, used, err = d.fd.Decode((*s)[:0], src[p:], int(nSeq), codeMaxLog); err != nil {
			return dst, ErrCorrupt
		}
		p += used
	}
	if len(src) < p+4 {
		return dst, ErrCorrupt
	}
	xl := int(binary.LittleEndian.Uint32(src[p:]))
	p += 4
	if xl != len(src)-p {
		return dst, ErrCorrupt
	}
	d.pad = append(append(d.pad[:0], src[p:]...), make([]byte, 16)...)
	xbuf := d.pad
	xend := uint(xl) * 8
	var xpos uint

	start := len(dst)
	limit := start + rawLen
	if cap(dst) < limit {
		nd := make([]byte, len(dst), limit)
		copy(nd, dst)
		dst = nd
	}
	rep := [3]int{1, 4, 8}
	lp := 0
	for k := range d.llC {
		if d.llC[k] > maxCode || d.mlC[k] > maxCode || d.ofC[k] > maxCode {
			return dst, ErrCorrupt
		}
		if xpos > xend {
			return dst, ErrCorrupt
		}
		// Each value has at most 30 extra bits; the padding covers one read.
		lb, ln := codeBase(d.llC[k])
		mb, mn := codeBase(d.mlC[k])
		ob, on := codeBase(d.ofC[k])
		w := binary.LittleEndian.Uint64(xbuf[xpos>>3:]) >> (xpos & 7)
		ll := int(lb + uint32(w)&(1<<ln-1))
		xpos += ln
		w = binary.LittleEndian.Uint64(xbuf[xpos>>3:]) >> (xpos & 7)
		ml := int(mb+uint32(w)&(1<<mn-1)) + minMatch
		xpos += mn
		w = binary.LittleEndian.Uint64(xbuf[xpos>>3:]) >> (xpos & 7)
		ov := int(ob + uint32(w)&(1<<on-1))
		xpos += on
		if ll > len(d.lits)-lp || ll > limit-len(dst) {
			return dst, ErrCorrupt
		}
		dst = append(dst, d.lits[lp:lp+ll]...)
		lp += ll
		var off int
		switch ov {
		case 0:
			return dst, ErrCorrupt
		case 1:
			off = rep[0]
		case 2:
			off = rep[1]
			rep[0], rep[1] = rep[1], rep[0]
		case 3:
			off = rep[2]
			rep[0], rep[1], rep[2] = rep[2], rep[0], rep[1]
		default:
			off = ov - 3
			rep[0], rep[1], rep[2] = off, rep[0], rep[1]
		}
		if off > len(dst)-start || ml > limit-len(dst) || off <= 0 {
			return dst, ErrCorrupt
		}
		from := len(dst) - off
		if off >= ml {
			dst = append(dst, dst[from:from+ml]...)
		} else {
			for j := 0; j < ml; j++ {
				dst = append(dst, dst[from+j])
			}
		}
	}
	if xpos > xend {
		return dst, ErrCorrupt
	}
	if len(d.lits)-lp != limit-len(dst) {
		return dst, ErrCorrupt
	}
	dst = append(dst, d.lits[lp:]...)
	return dst, nil
}
