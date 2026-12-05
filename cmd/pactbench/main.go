// Command pactbench measures pact levels on files, single-threaded by default,
// and prints CSV in lzbench's column order so results line up with rivals.
//
//	pactbench [-levels 1,3,5] [-runs 3] [-T 1] file...
package main

import (
	"bytes"
	"flag"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"

	"github.com/gsoultan/pact"
)

func main() {
	levels := flag.String("levels", "1,2,3,4,5,6,7,8,9", "comma-separated levels")
	runs := flag.Int("runs", 3, "runs per measurement; the fastest counts")
	threads := flag.Int("T", 1, "threads")
	flag.Parse()
	fmt.Println("Compressor name,Compression speed,Decompression speed,Original size,Compressed size,Ratio,Filename")
	for _, f := range flag.Args() {
		src, err := os.ReadFile(f)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		for _, ls := range strings.Split(*levels, ",") {
			lv, err := strconv.Atoi(strings.TrimSpace(ls))
			if err != nil {
				fmt.Fprintln(os.Stderr, "bad level", ls)
				os.Exit(2)
			}
			opt := &pact.Options{Level: lv, Concurrency: *threads, NoChecksum: true}
			var enc []byte
			ct := best(*runs, func() { enc = pact.Compress(enc[:0], src, opt) })
			out := make([]byte, 0, len(src))
			dt := best(*runs, func() {
				var err error
				if out, err = pact.Decompress(out[:0], enc, opt); err != nil {
					panic(err)
				}
			})
			if !bytes.Equal(out, src) {
				panic("round trip mismatch")
			}
			mb := float64(len(src)) / 1e6
			fmt.Printf("pact -%d,%.2f,%.2f,%d,%d,%.2f,%s\n", lv, mb/ct.Seconds(), mb/dt.Seconds(),
				len(src), len(enc), 100*float64(len(enc))/float64(len(src)), f)
		}
	}
}

func best(n int, f func()) time.Duration {
	b := time.Duration(1 << 62)
	for i := 0; i < n; i++ {
		t := time.Now()
		f()
		if d := time.Since(t); d < b {
			b = d
		}
	}
	return b
}
