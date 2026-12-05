package lz

// params tune the match finder for one level.
type params struct {
	hashLog  uint // head table: 1<<hashLog entries
	chainLog uint // chain table: 1<<chainLog entries; 0 for none
	depth    int  // candidates walked per position
	lazy     int  // 0 greedy, 1 lazy, 2 lazy2
	hashLen  int  // bytes hashed: 4, 5 or 6
	skip     uint // L1 step growth: step = 1 + (p-anchor)>>skip; 0 for none
}

// MaxLevel is the strongest level.
const MaxLevel = 9

var levels = [MaxLevel + 1]params{
	1: {hashLog: 15, hashLen: 6, skip: 6},
	2: {hashLog: 16, chainLog: 16, depth: 2, hashLen: 5, skip: 7},
	3: {hashLog: 17, chainLog: 17, depth: 4, lazy: 1, hashLen: 5},
	4: {hashLog: 17, chainLog: 18, depth: 8, lazy: 1, hashLen: 4},
	5: {hashLog: 18, chainLog: 19, depth: 16, lazy: 2, hashLen: 4},
	6: {hashLog: 18, chainLog: 20, depth: 32, lazy: 2, hashLen: 4},
	7: {hashLog: 19, chainLog: 21, depth: 128, lazy: 2, hashLen: 4},
	8: {hashLog: 20, chainLog: 22, depth: 256, lazy: 2, hashLen: 4},
	9: {hashLog: 20, chainLog: 22, depth: 1024, lazy: 2, hashLen: 4},
}

func levelParams(level int) params {
	if level < 1 {
		level = 1
	}
	if level > MaxLevel {
		level = MaxLevel
	}
	return levels[level]
}
