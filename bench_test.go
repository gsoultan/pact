package pact

import (
	"os"
	"testing"
)

// BenchmarkSilesia runs when PACT_BENCH names a file.
func BenchmarkSilesia(b *testing.B) {
	f := os.Getenv("PACT_BENCH")
	if f == "" {
		b.Skip("set PACT_BENCH to a file")
	}
	src, err := os.ReadFile(f)
	if err != nil {
		b.Fatal(err)
	}
	opt := &Options{Level: 3, Concurrency: 1, NoChecksum: true}
	enc := Compress(nil, src, opt)
	b.Run("compress", func(b *testing.B) {
		b.SetBytes(int64(len(src)))
		for b.Loop() {
			Compress(enc[:0], src, opt)
		}
	})
	b.Run("decompress", func(b *testing.B) {
		b.SetBytes(int64(len(src)))
		out := make([]byte, 0, len(src))
		for b.Loop() {
			out, _ = Decompress(out[:0], enc, opt)
		}
	})
}
