//! The encoder's index of the viewer's tile cache.
//!
//! The viewer keeps the last `n` tiles it was sent in full, in slots filled
//! in turn (the oldest goes first). The encoder keeps only their hashes, in
//! an open-addressed table that is sized once and never grows.

use crate::hash::H128;

pub(crate) struct CacheIndex {
    /// The hash each slot holds; `filled` says whether it holds one.
    slots: Vec<H128>,
    filled: Vec<bool>,
    /// Linear probing; 0 is empty, otherwise slot + 1.
    table: Vec<u32>,
    mask: usize,
    pub next: u32,
}

impl CacheIndex {
    pub(crate) fn new(n: usize) -> CacheIndex {
        let size = (n * 4).max(4).next_power_of_two();
        CacheIndex {
            slots: vec![H128::default(); n],
            filled: vec![false; n],
            table: vec![0; size],
            mask: size - 1,
            next: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(crate) fn clear(&mut self) {
        self.filled.fill(false);
        self.table.fill(0);
        self.next = 0;
    }

    #[inline]
    fn home(&self, h: H128) -> usize {
        (h.0 as usize) & self.mask
    }

    /// The slot holding a tile with this hash.
    pub(crate) fn find(&self, h: H128) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mut i = self.home(h);
        loop {
            let e = self.table[i];
            if e == 0 {
                return None;
            }
            if self.slots[(e - 1) as usize] == h {
                return Some(e - 1);
            }
            i = (i + 1) & self.mask;
        }
    }

    /// Puts a tile in the next slot, evicting what was there. Returns the slot.
    pub(crate) fn insert(&mut self, h: H128) -> u32 {
        let slot = self.next;
        self.next = (self.next + 1) % self.slots.len() as u32;
        if self.filled[slot as usize] {
            self.remove(slot);
        }
        self.slots[slot as usize] = h;
        self.filled[slot as usize] = true;
        let mut i = self.home(h);
        while self.table[i] != 0 {
            i = (i + 1) & self.mask;
        }
        self.table[i] = slot + 1;
        slot
    }

    /// Takes a slot's entry out of the table, shifting back the entries
    /// after it so probing still finds them.
    fn remove(&mut self, slot: u32) {
        let h = self.slots[slot as usize];
        let mut i = self.home(h);
        while self.table[i] != slot + 1 {
            if self.table[i] == 0 {
                return; // not there; nothing to do
            }
            i = (i + 1) & self.mask;
        }
        self.table[i] = 0;
        let mut j = i;
        loop {
            j = (j + 1) & self.mask;
            let e = self.table[j];
            if e == 0 {
                return;
            }
            let k = self.home(self.slots[(e - 1) as usize]);
            // Move e back into the hole at i unless its home lies in (i, j].
            let stays = if i <= j {
                i < k && k <= j
            } else {
                i < k || k <= j
            };
            if !stays {
                self.table[i] = e;
                self.table[j] = 0;
                i = j;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_in_turn_and_finds_the_rest() {
        let mut c = CacheIndex::new(8);
        let h = |i: u64| H128(i.wrapping_mul(0x9E37_79B9_7F4A_7C15) & 0x7, i);
        for i in 0..100u64 {
            c.insert(h(i));
            for j in 0..=i {
                let found = c.find(h(j));
                if i - j < 8 {
                    assert_eq!(found, Some((j % 8) as u32), "i={i} j={j}");
                } else {
                    assert_eq!(found, None, "i={i} j={j}");
                }
            }
        }
    }
}
