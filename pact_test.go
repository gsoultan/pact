package pact

import (
	"bytes"
	"math/rand/v2"
	"testing"
)

func TestFrameRoundTrip(t *testing.T) {
	r := rand.New(rand.NewPCG(7, 8))
	src := make([]byte, 300000)
	for i := range src {
		src[i] = "abcdefgh"[r.IntN(8)]
	}
	copy(src[100000:], src[:50000])
	for _, o := range []*Options{nil, {Level: 1, BlockLog: 16}, {Level: 9, NoChecksum: true, Concurrency: 1}} {
		for _, in := range [][]byte{nil, {1, 2, 3}, src} {
			enc := Compress(nil, in, o)
			out, err := Decompress([]byte("x"), enc, nil)
			if err != nil || !bytes.Equal(out[1:], in) || out[0] != 'x' {
				t.Fatalf("round trip: %v", err)
			}
		}
	}
}

func TestChecksum(t *testing.T) {
	enc := Compress(nil, bytes.Repeat([]byte("hello world "), 1000), nil)
	enc[len(enc)-3] ^= 1
	if _, err := Decompress(nil, enc, nil); err == nil {
		t.Fatal("corruption not caught")
	}
}

func FuzzDecompress(f *testing.F) {
	f.Add(Compress(nil, []byte("hello hello hello hello"), nil))
	f.Fuzz(func(t *testing.T, src []byte) {
		Decompress(nil, src, &Options{MaxOutput: 1 << 22})
	})
}
