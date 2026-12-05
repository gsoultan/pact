// Package bitio holds the two bit streams pact's coders use.
//
// Forward streams carry extra bits in the order they are written. Backward
// streams carry entropy-coded symbols: the encoder writes them last-first and
// the decoder reads them first-first, which is how tANS works.
package bitio

import (
	"encoding/binary"
	"errors"
	"math/bits"
)

// ErrCorrupt reports a bit stream that ends early or carries no end mark.
var ErrCorrupt = errors.New("bitio: corrupt bit stream")

// Writer appends bits LSB-first.
type Writer struct {
	buf   []byte
	acc   uint64
	nbits uint
}

// Reset starts a new stream that appends to dst.
func (w *Writer) Reset(dst []byte) { w.buf, w.acc, w.nbits = dst, 0, 0 }

// Write appends the low n bits of v; n is at most 32.
func (w *Writer) Write(v uint64, n uint) {
	w.acc |= (v & (1<<n - 1)) << w.nbits
	w.nbits += n
	if w.nbits >= 32 {
		w.buf = binary.LittleEndian.AppendUint32(w.buf, uint32(w.acc))
		w.acc >>= 32
		w.nbits -= 32
	}
}

func (w *Writer) flushBytes() {
	for w.nbits >= 8 {
		w.buf = append(w.buf, byte(w.acc))
		w.acc >>= 8
		w.nbits -= 8
	}
}

// Close ends a forward stream, padding the last byte with zeros.
func (w *Writer) Close() []byte {
	w.flushBytes()
	if w.nbits > 0 {
		w.buf = append(w.buf, byte(w.acc))
	}
	w.acc, w.nbits = 0, 0
	return w.buf
}

// CloseBackward ends a backward stream with a 1-bit end mark, so the reader
// can find where the last written bit is.
func (w *Writer) CloseBackward() []byte {
	w.Write(1, 1)
	return w.Close()
}

// Reader reads a forward stream.
type Reader struct {
	buf []byte
	pos uint // bit position
	end uint
}

// Reset reads src from its first bit.
func (r *Reader) Reset(src []byte) { r.buf, r.pos, r.end = src, 0, uint(len(src))*8 }

// Read returns the next n bits (n at most 56). Reading past the end returns
// zeros and makes Overrun true.
func (r *Reader) Read(n uint) uint64 {
	if n == 0 {
		return 0
	}
	p := r.pos
	r.pos += n
	byteAt := p >> 3
	var v uint64
	if byteAt+8 <= uint(len(r.buf)) {
		v = binary.LittleEndian.Uint64(r.buf[byteAt:])
	} else {
		var tmp [8]byte
		if byteAt < uint(len(r.buf)) {
			copy(tmp[:], r.buf[byteAt:])
		}
		v = binary.LittleEndian.Uint64(tmp[:])
	}
	return (v >> (p & 7)) & (1<<n - 1)
}

// Overrun reports whether more bits were read than the stream holds.
func (r *Reader) Overrun() bool { return r.pos > r.end }

// BackReader reads a backward stream from its last written bit.
type BackReader struct {
	buf []byte
	pos uint // bits remaining before the read position
	bad bool
}

// Reset finds the end mark of src.
func (r *BackReader) Reset(src []byte) error {
	r.buf, r.bad = src, false
	if len(src) == 0 || src[len(src)-1] == 0 {
		return ErrCorrupt
	}
	last := src[len(src)-1]
	r.pos = uint(len(src)-1)*8 + uint(bits.Len8(last)) - 1
	return nil
}

// Read returns the n bits written just before the ones last read.
func (r *BackReader) Read(n uint) uint64 {
	if n == 0 {
		return 0
	}
	if n > r.pos {
		r.bad = true
		r.pos = 0
		return 0
	}
	r.pos -= n
	p := r.pos
	byteAt := p >> 3
	var v uint64
	if byteAt+8 <= uint(len(r.buf)) {
		v = binary.LittleEndian.Uint64(r.buf[byteAt:])
	} else {
		var tmp [8]byte
		copy(tmp[:], r.buf[byteAt:])
		v = binary.LittleEndian.Uint64(tmp[:])
	}
	return (v >> (p & 7)) & (1<<n - 1)
}

// Done reports whether every bit was read and none past the start.
func (r *BackReader) Done() bool { return r.pos == 0 && !r.bad }

// Bad reports a read past the start.
func (r *BackReader) Bad() bool { return r.bad }
