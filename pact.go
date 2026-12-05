// Package pact is a general-purpose lossless compressor.
//
// A frame is the magic "PACT", a version byte, a flags byte and the log2 of
// the largest block, then blocks, then an end byte 0xFF. Each block is a type
// byte (0 raw, 1 lz), the varint raw length, the varint coded length, the
// coded bytes and, when flag bit 0 is set, the CRC-32C of the raw bytes.
// Blocks are independent, so both directions run them in parallel.
package pact

import (
	"encoding/binary"
	"errors"
	"hash/crc32"
	"runtime"
	"sync"

	"github.com/gsoultan/pact/internal/engine/lz"
)

// Levels.
const (
	MinLevel     = 1
	DefaultLevel = 3
	MaxLevel     = lz.MaxLevel
)

const (
	version      = 1
	flagChecksum = 1
	blockRaw     = 0
	blockLZ      = 1
	endMark      = 0xFF
	defBlockLog  = 22 // 4 MiB
	maxBlockLog  = 26
)

var magic = [4]byte{'P', 'A', 'C', 'T'}

// ErrCorrupt reports input that is not a valid pact frame.
var ErrCorrupt = errors.New("pact: corrupt input")

// ErrChecksum reports a block whose bytes do not match its checksum.
var ErrChecksum = errors.New("pact: checksum mismatch")

var castagnoli = crc32.MakeTable(crc32.Castagnoli)

// Options tune Compress and Decompress. The zero value is valid.
type Options struct {
	Level       int  // 1 to MaxLevel; 0 means DefaultLevel
	Concurrency int  // goroutines; 0 means GOMAXPROCS
	NoChecksum  bool // skip the per-block CRC-32C
	BlockLog    uint // log2 block size, 16 to 26; 0 means 22
	// MaxOutput bounds Decompress; 0 means 1 GiB.
	MaxOutput int
}

func (o *Options) norm() Options {
	r := Options{}
	if o != nil {
		r = *o
	}
	if r.Level == 0 {
		r.Level = DefaultLevel
	}
	if r.Concurrency <= 0 {
		r.Concurrency = runtime.GOMAXPROCS(0)
	}
	if r.BlockLog == 0 {
		r.BlockLog = defBlockLog
	}
	if r.BlockLog < 16 {
		r.BlockLog = 16
	}
	if r.BlockLog > maxBlockLog {
		r.BlockLog = maxBlockLog
	}
	if r.MaxOutput <= 0 {
		r.MaxOutput = 1 << 30
	}
	return r
}

var encPool [MaxLevel + 1]sync.Pool
var decPool = sync.Pool{New: func() any { return new(lz.Decoder) }}

func getEnc(level int) *lz.Encoder {
	if e, ok := encPool[level].Get().(*lz.Encoder); ok {
		return e
	}
	return lz.NewEncoder(level)
}

// Compress appends the frame for src to dst.
func Compress(dst, src []byte, opt *Options) []byte {
	o := opt.norm()
	flags := byte(0)
	if !o.NoChecksum {
		flags |= flagChecksum
	}
	dst = append(dst, magic[:]...)
	dst = append(dst, version, flags, byte(o.BlockLog))

	bs := 1 << o.BlockLog
	nb := (len(src) + bs - 1) / bs
	outs := make([][]byte, nb)
	work := func(b int) {
		lo, hi := b*bs, min((b+1)*bs, len(src))
		raw := src[lo:hi]
		e := getEnc(o.Level)
		out := make([]byte, 0, 16+len(raw)/2)
		out = append(out, blockLZ)
		out = binary.AppendUvarint(out, uint64(len(raw)))
		body := make([]byte, 0, len(raw)/2)
		body, ok := e.Encode(body, raw)
		encPool[o.Level].Put(e)
		if !ok {
			out[0] = blockRaw
			body = raw
		}
		out = binary.AppendUvarint(out, uint64(len(body)))
		out = append(out, body...)
		if flags&flagChecksum != 0 {
			out = binary.LittleEndian.AppendUint32(out, crc32.Checksum(raw, castagnoli))
		}
		outs[b] = out
	}
	parallel(nb, o.Concurrency, work)
	for _, b := range outs {
		dst = append(dst, b...)
	}
	return append(dst, endMark)
}

func parallel(n, workers int, f func(int)) {
	if workers <= 1 || n <= 1 {
		for i := 0; i < n; i++ {
			f(i)
		}
		return
	}
	var wg sync.WaitGroup
	next := make(chan int)
	for w := 0; w < min(workers, n); w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := range next {
				f(i)
			}
		}()
	}
	for i := 0; i < n; i++ {
		next <- i
	}
	close(next)
	wg.Wait()
}

type blockRef struct {
	typ      byte
	raw      int
	body     []byte
	crc      uint32
	outStart int
}

// Decompress appends the bytes coded in the frame src to dst.
func Decompress(dst, src []byte, opt *Options) ([]byte, error) {
	o := opt.norm()
	if len(src) < 7 || [4]byte(src[:4]) != magic || src[4] != version {
		return dst, ErrCorrupt
	}
	flags, blockLog := src[5], uint(src[6])
	if flags&^flagChecksum != 0 || blockLog < 16 || blockLog > maxBlockLog {
		return dst, ErrCorrupt
	}
	maxRaw := 1 << blockLog
	p := 7
	var blocks []blockRef
	total := 0
	for {
		if p >= len(src) {
			return dst, ErrCorrupt
		}
		typ := src[p]
		p++
		if typ == endMark {
			break
		}
		if typ != blockRaw && typ != blockLZ {
			return dst, ErrCorrupt
		}
		raw, k := binary.Uvarint(src[p:])
		if k <= 0 || raw > uint64(maxRaw) {
			return dst, ErrCorrupt
		}
		p += k
		cl, k := binary.Uvarint(src[p:])
		if k <= 0 || cl > uint64(len(src)-p-k) {
			return dst, ErrCorrupt
		}
		p += k
		b := blockRef{typ: typ, raw: int(raw), body: src[p : p+int(cl)], outStart: total}
		p += int(cl)
		if typ == blockRaw && len(b.body) != b.raw {
			return dst, ErrCorrupt
		}
		if flags&flagChecksum != 0 {
			if len(src)-p < 4 {
				return dst, ErrCorrupt
			}
			b.crc = binary.LittleEndian.Uint32(src[p:])
			p += 4
		}
		total += b.raw
		if total > o.MaxOutput {
			return dst, ErrCorrupt
		}
		blocks = append(blocks, b)
	}
	if p != len(src) {
		return dst, ErrCorrupt
	}
	base := len(dst)
	if cap(dst)-base < total {
		nd := make([]byte, base, base+total)
		copy(nd, dst)
		dst = nd
	}
	dst = dst[:base+total]
	errs := make([]error, len(blocks))
	parallel(len(blocks), o.Concurrency, func(i int) {
		b := blocks[i]
		out := dst[base+b.outStart : base+b.outStart : base+b.outStart+b.raw]
		var err error
		if b.typ == blockRaw {
			out = append(out, b.body...)
		} else {
			d := decPool.Get().(*lz.Decoder)
			out, err = d.Decode(out, b.body, b.raw)
			decPool.Put(d)
			if err != nil || len(out) != b.raw {
				errs[i] = ErrCorrupt
				return
			}
		}
		if flags&flagChecksum != 0 && crc32.Checksum(out, castagnoli) != b.crc {
			errs[i] = ErrChecksum
		}
	})
	for _, err := range errs {
		if err != nil {
			return dst[:base], err
		}
	}
	return dst, nil
}
