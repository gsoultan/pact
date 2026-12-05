package fse

import (
	"bytes"
	"math/rand/v2"
	"testing"
)

func roundTrip(t *testing.T, syms []uint8) int {
	t.Helper()
	var e Encoder
	enc := e.Encode(nil, syms, MaxTableLog)
	var d Decoder
	out, used, err := d.Decode(nil, enc, len(syms), MaxTableLog)
	if err != nil {
		t.Fatalf("decode: %v (n=%d)", err, len(syms))
	}
	if used != len(enc) {
		t.Fatalf("used %d of %d", used, len(enc))
	}
	if !bytes.Equal(out, syms) {
		t.Fatalf("mismatch")
	}
	return len(enc)
}

func TestRoundTrip(t *testing.T) {
	r := rand.New(rand.NewPCG(1, 2))
	for _, n := range []int{0, 1, 2, 31, 32, 33, 100, 1000, 4096, 100000} {
		for _, alpha := range []int{1, 2, 3, 16, 64, 256} {
			syms := make([]uint8, n)
			for i := range syms {
				// skewed distribution
				v := int(r.ExpFloat64() * float64(alpha) / 4)
				if v >= alpha {
					v = alpha - 1
				}
				syms[i] = uint8(v)
			}
			roundTrip(t, syms)
		}
	}
}

func TestCompresses(t *testing.T) {
	r := rand.New(rand.NewPCG(3, 4))
	syms := make([]uint8, 100000)
	for i := range syms {
		if r.IntN(10) == 0 {
			syms[i] = uint8(r.IntN(4)) + 1
		}
	}
	n := roundTrip(t, syms)
	// Entropy is about 0.669 bits/symbol (8363 bytes); allow 3% overhead.
	if n > 8363*103/100 {
		t.Fatalf("coded %d bytes, want near entropy", n)
	}
}

func FuzzDecode(f *testing.F) {
	var e Encoder
	f.Add(e.Encode(nil, []byte("hello hello hello hello hello hello hello"), MaxTableLog), 41)
	f.Fuzz(func(t *testing.T, src []byte, n int) {
		if n < 0 || n > 1<<16 {
			return
		}
		var d Decoder
		d.Decode(nil, src, n, MaxTableLog)
	})
}
