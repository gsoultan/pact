package lz

import "math/bits"

// A value v is sent as a code and extra bits. Values below 16 are their own
// code. Larger ones send the position of the top bit and the bit below it in
// the code, and the rest of the bits as extras.

func valueCode(v uint32) (code uint8, nExtra uint, extra uint32) {
	if v < 16 {
		return uint8(v), 0, 0
	}
	hb := uint(bits.Len32(v) - 1) // >= 4
	code = uint8(16 + (hb-4)*2 + uint((v>>(hb-1))&1))
	nExtra = hb - 1
	return code, nExtra, v & (1<<nExtra - 1)
}

// maxCode is the largest code a 32-bit value can need.
const maxCode = 16 + (31-4)*2 + 1

// codeBase returns the value of a code with zero extra bits, and how many
// extra bits follow.
func codeBase(code uint8) (base uint32, nExtra uint) {
	if code < 16 {
		return uint32(code), 0
	}
	c := uint(code - 16)
	hb := c/2 + 4
	top := uint32(2 | c&1)
	return top << (hb - 1), hb - 1
}
