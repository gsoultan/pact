package lz

import (
	"bytes"
	"math/rand/v2"
	"os"
	"testing"
)

func corpus() [][]byte {
	r := rand.New(rand.NewPCG(5, 6))
	rnd := make([]byte, 50000)
	for i := range rnd {
		rnd[i] = byte(r.Uint32())
	}
	text := bytes.Repeat([]byte("the quick brown fox jumps over the lazy dog. "), 2000)
	mixed := make([]byte, 0, 200000)
	words := []string{"alpha", "beta", "gamma", "delta", "pact", "zstd", " ", "\n", "{", "}"}
	for len(mixed) < 200000 {
		mixed = append(mixed, words[r.IntN(len(words))]...)
	}
	out := [][]byte{nil, {1}, []byte("abc"), bytes.Repeat([]byte{7}, 100000), rnd, text, mixed}
	if b, err := os.ReadFile("lz.go"); err == nil {
		out = append(out, b)
	}
	return out
}

func TestRoundTrip(t *testing.T) {
	for level := 1; level <= MaxLevel; level++ {
		e := NewEncoder(level)
		var d Decoder
		for ci, src := range corpus() {
			enc, ok := e.Encode(nil, src)
			if !ok {
				continue
			}
			out, err := d.Decode(nil, enc, len(src))
			if err != nil {
				t.Fatalf("level %d case %d: %v", level, ci, err)
			}
			if !bytes.Equal(out, src) {
				t.Fatalf("level %d case %d: mismatch", level, ci)
			}
		}
	}
}

func TestCodes(t *testing.T) {
	for v := uint32(0); v < 1<<22; v += 1 + v/1000 {
		c, nb, x := valueCode(v)
		base, nb2 := codeBase(c)
		if nb != nb2 || base+x != v {
			t.Fatalf("v=%d code=%d", v, c)
		}
	}
}

func FuzzDecode(f *testing.F) {
	e := NewEncoder(5)
	for _, src := range corpus()[1:6] {
		if enc, ok := e.Encode(nil, src); ok {
			f.Add(enc, len(src))
		}
	}
	f.Fuzz(func(t *testing.T, src []byte, n int) {
		if n < 0 || n > 1<<20 {
			return
		}
		var d Decoder
		d.Decode(nil, src, n)
	})
}

func FuzzRoundTrip(f *testing.F) {
	f.Add([]byte("hello hello hello world"), 3)
	f.Fuzz(func(t *testing.T, src []byte, level int) {
		if level < 1 || level > MaxLevel {
			return
		}
		enc, ok := NewEncoder(level).Encode(nil, src)
		if !ok {
			return
		}
		var d Decoder
		out, err := d.Decode(nil, enc, len(src))
		if err != nil || !bytes.Equal(out, src) {
			t.Fatalf("round trip failed: %v", err)
		}
	})
}
