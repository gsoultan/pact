// Command pact compresses and decompresses files.
//
//	pact [-l level] [-d] [-o out] file
package main

import (
	"flag"
	"fmt"
	"os"
	"strings"

	"github.com/gsoultan/pact"
)

func main() {
	level := flag.Int("l", pact.DefaultLevel, "level 1 to 9")
	decomp := flag.Bool("d", false, "decompress")
	out := flag.String("o", "", "output file (default: add or strip .pact)")
	threads := flag.Int("T", 0, "threads (0: all cores)")
	flag.Parse()
	if flag.NArg() != 1 {
		fmt.Fprintln(os.Stderr, "usage: pact [-l level] [-d] [-o out] file")
		os.Exit(2)
	}
	in := flag.Arg(0)
	src, err := os.ReadFile(in)
	if err != nil {
		fail(err)
	}
	opt := &pact.Options{Level: *level, Concurrency: *threads}
	var res []byte
	name := *out
	if *decomp {
		if res, err = pact.Decompress(nil, src, opt); err != nil {
			fail(err)
		}
		if name == "" {
			name = strings.TrimSuffix(in, ".pact")
			if name == in {
				name = in + ".out"
			}
		}
	} else {
		res = pact.Compress(nil, src, opt)
		if name == "" {
			name = in + ".pact"
		}
	}
	if err := os.WriteFile(name, res, 0o644); err != nil {
		fail(err)
	}
	fmt.Fprintf(os.Stderr, "%s: %d -> %d bytes\n", name, len(src), len(res))
}

func fail(err error) {
	fmt.Fprintln(os.Stderr, "pact:", err)
	os.Exit(1)
}
