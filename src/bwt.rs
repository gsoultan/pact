//! The Burrows-Wheeler transform, built from a suffix array.
//!
//! The transform sorts every suffix of a block and outputs the byte before
//! each one. Bytes that share a following context end up next to each other,
//! which is what the context-mixing coder in `cm` models.
//!
//! With `$` a virtual end marker smaller than every byte, row 0 is the suffix
//! `$` and row `r` is the `r`-th smallest suffix. The output is the byte
//! before each row's suffix, with the one row whose suffix is the whole block
//! (it has no byte before it) left out; `primary` is that row's number.

// --- suffix sorting ----------------------------------------------------------
//
// Suffixes are sorted by induced sorting (SA-IS). A suffix is S-type if it is
// smaller than the one that starts a symbol later, and L-type otherwise; the
// last one is L-type. An S-type suffix right after an L-type one is an "LMS"
// suffix. Once those are in order, two sweeps over the array put every other
// suffix in its place, each from the one that starts a symbol later.
//
// The sweeps read the text in sorted order, which is random order, so nearly
// every read misses the cache. Two things keep that cheap. An entry's top bit
// says whether the current sweep must follow it, so a sweep only reads text
// it needs. And the sweep looks ahead in the array and asks for the text of
// coming entries early.

/// A symbol of the string being sorted.
trait Sym: Copy + Ord {
    /// How many entries ahead a sweep asks for text.
    const LEAD: usize;
    fn idx(self) -> usize;
    /// How many symbols `word` holds.
    const WORD: usize;
    /// The symbols from `i` on, as a number that sorts the way they do. Past
    /// the end it reads the lowest value, so the end may tie but never sorts
    /// after anything.
    fn word(s: &[Self], i: usize) -> u64;
    /// How many symbols `bucket` covers.
    const FIRST: usize;
    /// How many buckets there are for `symbols` symbols.
    fn buckets(symbols: usize) -> usize;
    /// A bucket for the suffix at `i`, in the order of its first symbols.
    fn bucket(s: &[Self], i: usize) -> usize;
}
impl Sym for u8 {
    const LEAD: usize = AHEAD;
    const WORD: usize = 8;
    #[inline(always)]
    fn word(s: &[u8], i: usize) -> u64 {
        match s.get(i..i + 8) {
            Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
            None => (i..i + 8).fold(0, |w, i| w << 8 | *s.get(i).unwrap_or(&0) as u64),
        }
    }
    #[inline(always)]
    fn idx(self) -> usize {
        self as usize
    }
    const FIRST: usize = 2;
    fn buckets(_: usize) -> usize {
        1 << 16
    }
    #[inline(always)]
    fn bucket(s: &[u8], i: usize) -> usize {
        (s[i] as usize) << 8 | s[i + 1] as usize
    }
}
impl Sym for u32 {
    const LEAD: usize = 2 * AHEAD;
    const WORD: usize = 2;
    #[inline(always)]
    fn word(s: &[u32], i: usize) -> u64 {
        let at = |i: usize| *s.get(i).unwrap_or(&0) as u64;
        at(i) << 32 | at(i + 1)
    }
    #[inline(always)]
    fn idx(self) -> usize {
        self as usize
    }
    const FIRST: usize = 1;
    fn buckets(symbols: usize) -> usize {
        symbols
    }
    #[inline(always)]
    fn bucket(s: &[u32], i: usize) -> usize {
        s[i] as usize
    }
}

/// Asks for the cache line at `p`, which may be any address.
#[inline(always)]
pub(crate) fn ask<T>(p: *const T) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a prefetch does not touch memory; any address will do.
    unsafe {
        use std::arch::x86_64::*;
        _mm_prefetch::<_MM_HINT_T0>(p.cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = p;
}

/// Asks for the cache line of `s[i]`; does nothing if there is no such item.
#[inline(always)]
pub(crate) fn prefetch<T>(s: &[T], i: usize) {
    ask(s.as_ptr().wrapping_add(i));
}

/// How many entries ahead to ask for text.
const AHEAD: usize = 40;
/// Marks an entry the current sweep must not follow.
const SKIP: u32 = 1 << 31;
/// Marks an LMS suffix whose name others share.
const SHARED: u32 = 1 << 31;

/// With many symbols, `next` and the slots miss the cache too. Asks for the
/// `next` that entry `far` will use and the slot that entry `near` will.
#[inline(always)]
fn look_up<T: Sym>(s: &[T], sa: &[u32], next: &[u32], far: usize, near: usize) {
    let p = sa[far];
    if p as i32 > 0 {
        prefetch(next, s[p as usize - 1].idx());
    }
    let p = sa[near];
    if p as i32 > 0 {
        prefetch(sa, next[s[p as usize - 1].idx()] as usize);
    }
}

/// What the two sweeps leave in the array.
trait Goal {
    /// The byte before each suffix, instead of the suffix.
    const BYTES: bool = false;
    /// Told that the suffix at `p` is in slot `at`, when `BYTES`. A suffix
    /// may be reported twice; the last report is right.
    #[inline(always)]
    fn landed(&mut self, _p: u32, _at: usize) {}
}
struct Suffixes;
impl Goal for Suffixes {}
/// The transform, noting the row at which each piece of the text starts.
struct Transform<'a> {
    rows: &'a mut [u32],
    seg: u32,
    // p is a multiple of seg iff p * inverse, rotated, is at most `most`.
    inverse: u32,
    shift: u32,
    most: u32,
}
impl<'a> Transform<'a> {
    fn new(rows: &'a mut [u32], seg: usize) -> Self {
        let seg = seg as u32;
        let shift = seg.trailing_zeros();
        let odd = seg >> shift;
        // Newton's iteration doubles the number of right bits each time.
        let mut inverse = odd;
        for _ in 0..4 {
            inverse = inverse.wrapping_mul(2u32.wrapping_sub(odd.wrapping_mul(inverse)));
        }
        Transform {
            rows,
            seg,
            inverse,
            shift,
            most: u32::MAX / seg,
        }
    }
}
impl Goal for Transform<'_> {
    const BYTES: bool = true;
    #[inline(always)]
    fn landed(&mut self, p: u32, at: usize) {
        if p.wrapping_mul(self.inverse).rotate_right(self.shift) <= self.most {
            self.rows[(p / self.seg) as usize] = at as u32 + 1;
        }
    }
}

/// Fills in the L-type suffixes, left to right. `next[c]` is the first slot
/// of symbol `c`. On entry the LMS suffixes are at the ends of their symbols'
/// slots and the rest of `sa` is 0.
#[inline(always)]
fn sweep_l<T: Sym, G: Goal>(s: &[T], sa: &mut [u32], next: &mut [u32], goal: &mut G) {
    let n = s.len();
    let put = |sa: &mut [u32], next: &mut [u32], goal: &mut G, j: usize| {
        // j is L-type, and so is j - 1 unless its symbol is smaller. Position
        // 0 compares with itself and stores 0, which no sweep follows.
        let c = s[j];
        let turns = (s[j.saturating_sub(1)] < c) as u32;
        let at = next[c.idx()] as usize;
        next[c.idx()] += 1;
        sa[at] = j as u32 | turns << 31;
        if G::BYTES && j == 0 {
            goal.landed(0, at);
        }
    };
    put(sa, next, goal, n - 1);
    for i in 0..n {
        if let Some(&p) = sa.get(i + T::LEAD) {
            prefetch(s, (p & !SKIP) as usize);
        }
        if T::LEAD > AHEAD && i + AHEAD < n {
            look_up(s, sa, next, i + AHEAD, i + AHEAD / 2);
        }
        let p = sa[i];
        if p as i32 > 0 {
            let j = p as usize - 1;
            sa[i] = if G::BYTES {
                goal.landed(p, i);
                SKIP | s[j].idx() as u32
            } else {
                SKIP | p
            };
            put(sa, next, goal, j);
        } else {
            // Left for the other sweep.
            sa[i] = p & !SKIP;
        }
    }
}

/// Fills in the S-type suffixes, right to left, over the LMS suffixes that
/// started it all. `next[c]` is one past the last slot of symbol `c`.
#[inline(always)]
fn sweep_s<T: Sym, G: Goal>(s: &[T], sa: &mut [u32], next: &mut [u32], goal: &mut G) {
    for i in (0..s.len()).rev() {
        if i >= T::LEAD {
            prefetch(s, (sa[i - T::LEAD] & !SKIP) as usize);
        }
        if T::LEAD > AHEAD && i >= AHEAD {
            look_up(s, sa, next, i - AHEAD, i - AHEAD / 2);
        }
        let p = sa[i];
        if p as i32 > 0 {
            let j = p as usize - 1;
            let c = s[j];
            if G::BYTES {
                goal.landed(p, i);
                sa[i] = c.idx() as u32;
            }
            // j is S-type. If j - 1 is not, j is an LMS suffix.
            let before = s[j.saturating_sub(1)];
            let lms = before > c;
            let at = next[c.idx()] as usize - 1;
            next[c.idx()] = at as u32;
            let done = if G::BYTES { before.idx() } else { j };
            sa[at] = if lms { done as u32 | SKIP } else { j as u32 };
            if G::BYTES && (lms || j == 0) {
                goal.landed(j as u32, at);
            }
        } else {
            sa[i] = p & !SKIP;
        }
    }
}

/// Working memory for one level of the sort, kept between blocks.
#[derive(Default)]
struct Level {
    /// The first slot of each symbol, then the number of slots.
    start: Vec<u32>,
    /// A slot in use by a sweep, or a count, for each symbol.
    next: Vec<u32>,
    /// At half an LMS position: how far the next one is, then its name.
    names: Vec<u32>,
    /// Where each bucket of LMS suffixes starts.
    buckets: Vec<u32>,
    /// The bucket being named.
    group: Vec<Entry>,
    /// The names that still need sorting, in text order, and then that order,
    /// if the array has no room for them.
    spare: Vec<u32>,
}

/// How many more times to split a group once its LMS stretches are known to
/// be equal, before leaving the rest to the smaller problem.
const ROUNDS: u32 = 2;

/// Puts LMS suffixes in order and numbers them. Two get the same number only
/// if they are equal up to the next LMS position and also have that at the
/// same distance, so the numbers after them settle which is smaller.
struct Namer<'a, T> {
    s: &'a [T],
    /// At half an LMS position: how far the next one is, then its name.
    names: &'a mut [u32],
    /// How many names are taken.
    name: u32,
}

/// The text after what is known of a suffix, and the suffix.
type Entry = (u64, u32);

impl<T: Sym> Namer<'_, T> {
    fn unique(&mut self, p: u32, out: &mut u32) {
        *out = p;
        self.names[p as usize / 2] = self.name;
        self.name += 1;
    }

    /// Orders and names suffixes that share their first `known` symbols,
    /// given the word after those, and writes them to `out`.
    fn split(&mut self, mut group: &mut [Entry], out: &mut [u32], known: usize, rounds: u32) {
        group.sort_unstable_by_key(|e| e.0);
        let mut out = out;
        while let Some(&(key, _)) = group.first() {
            let len = group.iter().take_while(|e| e.0 == key).count();
            // The name table is large and this order is random to it.
            if let Some(e) = group.get(16) {
                prefetch(self.names, e.1 as usize / 2);
            }
            let (tied, rest) = group.split_at_mut(len);
            let (o, more) = out.split_at_mut(len);
            self.tied(tied, o, known + T::WORD, rounds);
            (group, out) = (rest, more);
        }
    }

    /// The same for suffixes with no word loaded.
    fn tied(
        &mut self,
        mut group: &mut [Entry],
        mut out: &mut [u32],
        mut known: usize,
        mut rounds: u32,
    ) {
        let n = self.s.len();
        loop {
            if let [(_, p)] = *group {
                return self.unique(p, &mut out[0]);
            }
            // Where the text ends within what is known, the shorter suffix
            // is the smaller one, and smaller than any that go on.
            if group.iter().any(|e| e.1 as usize + known > n) {
                group.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
                while let Some(&mut (_, p)) = group.first_mut() {
                    if p as usize + known <= n {
                        break;
                    }
                    self.unique(p, &mut out[0]);
                    (group, out) = (&mut group[1..], &mut out[1..]);
                }
                if group.len() < 2 {
                    if let Some(&(_, p)) = group.first() {
                        self.unique(p, &mut out[0]);
                    }
                    return;
                }
            }
            // One suffix's next LMS position can fall inside what is known
            // and another's not: whether a symbol starts a rise depends on
            // what follows it. So look at every one.
            let far = |e: &Entry| self.names[e.1 as usize / 2] as usize;
            if group.iter().all(|e| known > far(e)) {
                if rounds == 0 {
                    for (out, &(_, p)) in out.iter_mut().zip(&*group) {
                        *out = p | SHARED;
                        self.names[p as usize / 2] = self.name | SHARED;
                    }
                    self.name += 1;
                    return;
                }
                rounds -= 1;
            }
            for e in group.iter_mut() {
                e.0 = T::word(self.s, e.1 as usize + known);
            }
            if group.iter().any(|e| e.0 != group[0].0) {
                return self.split(group, out, known, rounds);
            }
            known += T::WORD;
        }
    }
}

/// Makes `v` at least `n` long and returns its first `n` items, whatever
/// they hold.
fn scratch(v: &mut Vec<u32>, n: usize) -> &mut [u32] {
    if v.len() < n {
        // A little to spare, so that growing with every block ends soon, but
        // not double.
        v.reserve_exact(n + v.len() / 8 - v.len());
        v.resize(n, 0);
    }
    &mut v[..n]
}

/// Counts the symbols of `s` in `next`, sets `start` to the first slot of
/// each and lists the LMS positions at the end of `lms`. Returns those.
#[inline(always)]
fn list<'a, T: Sym>(s: &[T], lms: &'a mut [u32], next: &mut [u32], start: &mut [u32]) -> &'a [u32] {
    let n = s.len();
    let mut m = lms.len();
    next.fill(0);
    let mut later = s[n - 1];
    next[later.idx()] += 1;
    let mut rising = false;
    for (i, &c) in s[..n - 1].iter().enumerate().rev() {
        next[c.idx()] += 1;
        let r = c < later || (c == later && rising);
        lms[m - 1] = i as u32 + 1;
        m -= (rising && !r) as usize;
        rising = r;
        later = c;
    }
    let mut sum = 0;
    for (start, count) in start.iter_mut().zip(&*next) {
        *start = sum;
        sum += count;
    }
    start[next.len()] = sum;
    &lms[m..]
}

/// Puts LMS suffixes in buckets by their first symbols. Leaves in `buckets`
/// where each ends.
#[inline(always)]
fn distribute<T: Sym>(s: &[T], lms: &[u32], buckets: &mut [u32], sorted: &mut [u32]) {
    buckets.fill(0);
    for &p in lms {
        buckets[T::bucket(s, p as usize)] += 1;
    }
    let mut sum = 0;
    for b in buckets.iter_mut() {
        sum += std::mem::replace(b, sum);
    }
    for &p in lms {
        let b = &mut buckets[T::bucket(s, p as usize)];
        sorted[*b as usize] = p;
        *b += 1;
    }
}

/// Counts the first symbols of LMS suffixes.
#[inline(always)]
fn count<T: Sym>(s: &[T], lms: &[u32], counts: &mut [u32]) {
    counts.fill(0);
    for &p in lms {
        counts[s[p as usize].idx()] += 1;
    }
}

/// Moves the sorted LMS suffixes, `counts` of each symbol, from the front of
/// `sa` to the ends of their symbols' slots and clears the rest.
#[inline(always)]
fn place(counts: &[u32], m: usize, start: &[u32], sa: &mut [u32]) {
    let (mut left, mut clear) = (m, sa.len());
    for (c, &k) in counts.iter().enumerate().rev() {
        let k = k as usize;
        if k > 0 {
            let end = start[c + 1] as usize;
            sa.copy_within(left - k..left, end - k);
            sa[end..clear].fill(0);
            left -= k;
            clear = end - k;
        }
    }
    sa[..clear].fill(0);
}

/// How many bytes a [`Sorter`] looks at.
pub(crate) const DEPTH: usize = 64;

/// Orders suffixes that share their first `known` bytes by the next up to
/// [`DEPTH`], given the word after those, and writes them to `out`.
fn order_near(s: &[u8], mut group: &mut [Entry], mut out: &mut [u32], known: usize) {
    group.sort_unstable_by_key(|e| e.0);
    while let Some(&(key, p)) = group.first() {
        let len = group.iter().take_while(|e| e.0 == key).count();
        let (tied, rest) = group.split_at_mut(len);
        let (o, more) = out.split_at_mut(len);
        if len == 1 {
            o[0] = p;
        } else {
            order_tied(s, tied, o, known + 8);
        }
        (group, out) = (rest, more);
    }
}

/// The same for suffixes with no word loaded.
fn order_tied(s: &[u8], mut group: &mut [Entry], mut out: &mut [u32], mut known: usize) {
    loop {
        if group.iter().any(|e| e.1 as usize + known > s.len()) {
            // Where the text ends within what is known, the shorter suffix
            // is the smaller one, and smaller than any that go on.
            group.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            while let Some(&(_, p)) = group.first()
                && p as usize + known > s.len()
            {
                out[0] = p;
                (group, out) = (&mut group[1..], &mut out[1..]);
            }
        }
        if known >= DEPTH {
            break;
        }
        for e in group.iter_mut() {
            e.0 = u8::word(s, e.1 as usize + known);
        }
        if group.iter().any(|e| e.0 != group[0].0) {
            return order_near(s, group, out, known);
        }
        known += 8;
    }
    for (o, e) in out.iter_mut().zip(group) {
        *o = e.1;
    }
}

/// Sorts the suffixes of `s`, whose symbols are below `symbols`, and leaves
/// what `goal` asks for in `sa`. A shorter suffix sorts before a longer one
/// it prefixes.
fn sort<T: Sym, G: Goal>(
    s: &[T],
    symbols: usize,
    sa: &mut [u32],
    levels: &mut Vec<Level>,
    depth: usize,
    goal: &mut G,
) {
    let n = s.len();
    assert!(n >= 1 && sa.len() == n && n < SKIP as usize);
    if levels.len() == depth {
        levels.push(Level::default());
    }
    let mut level = std::mem::take(&mut levels[depth]);
    let start = scratch(&mut level.start, symbols + 1);
    let next = scratch(&mut level.next, symbols);

    // The LMS positions in text order go to the front of the array. There are
    // at most half as many as symbols, so once sorted they fit behind that.
    let half = n / 2 + 1;
    let m = list(s, &mut sa[..half], next, start).len();
    sa.copy_within(half - m..half, 0);

    if m == 0 {
        sa.fill(0);
    } else {
        count(s, &sa[..m], next);
        if m > 1 {
            // Put them in buckets by their first symbols, then order and
            // name each bucket.
            let (front, sorted) = sa.split_at_mut(n - m);
            let lms = &mut front[..m];
            let names = scratch(&mut level.names, half);
            for w in lms.windows(2) {
                names[w[0] as usize / 2] = w[1] - w[0];
            }
            names[lms[m - 1] as usize / 2] = n as u32 - lms[m - 1];
            let buckets = scratch(&mut level.buckets, T::buckets(symbols));
            distribute(s, lms, buckets, sorted);
            let mut namer = Namer { s, names, name: 0 };
            let group = &mut level.group;
            let mut from = 0;
            for &to in buckets.iter() {
                let to = to as usize;
                if to > from {
                    group.clear();
                    for i in from..to {
                        if let Some(&q) = sorted.get(i + AHEAD) {
                            prefetch(s, q as usize);
                        }
                        let p = sorted[i];
                        group.push((T::word(s, p as usize + T::FIRST), p));
                    }
                    namer.split(group, &mut sorted[from..to], T::FIRST, ROUNDS);
                    from = to;
                }
            }
            let (names, name) = (namer.names, namer.name as usize);

            // Those that share a name are told apart by the names after
            // them, up to the first that is unique. So only they and that
            // one need sorting, as a smaller string made of names.
            let (mut k, mut before) = (0, 0);
            for i in 0..m {
                let p = lms[i];
                let name = names[p as usize / 2];
                lms[k] = p | name & SHARED;
                k += ((name | before) >> 31) as usize;
                before = name;
            }
            if k > 0 {
                let (kept, room) = front.split_at_mut(k);
                let room = match room.len() >= 2 * k {
                    true => &mut room[..2 * k],
                    false => scratch(&mut level.spare, 2 * k),
                };
                let (reduced, order) = room.split_at_mut(k);
                for (r, p) in reduced.iter_mut().zip(&*kept) {
                    *r = names[(p & !SHARED) as usize / 2] & !SHARED;
                }
                // Number the names in use without gaps, so that the memory
                // this takes depends on `k`. There are fewer names than half
                // the symbols, and what they stood for is not needed again.
                let dense = &mut names[..name];
                dense.fill(0);
                for &r in &*reduced {
                    dense[r as usize] = 1;
                }
                let mut symbols = 0;
                for d in dense.iter_mut() {
                    symbols += std::mem::replace(d, symbols);
                }
                for r in reduced.iter_mut() {
                    *r = dense[*r as usize];
                }
                sort(
                    reduced,
                    symbols as usize,
                    order,
                    levels,
                    depth + 1,
                    &mut Suffixes,
                );
                let mut shared = (0..k).filter_map(|i| {
                    if let Some(&q) = order.get(i + AHEAD) {
                        prefetch(kept, q as usize);
                    }
                    let p = kept[order[i] as usize];
                    (p & SHARED != 0).then_some(p & !SHARED)
                });
                for p in sorted.iter_mut().filter(|p| **p & SHARED != 0) {
                    *p = shared.next().unwrap_or(0);
                }
            }
            sa.copy_within(n - m.., 0);
        }

        place(next, m, start, sa);
    }

    next.copy_from_slice(&start[..symbols]);
    sweep_l(s, sa, next, goal);
    next.copy_from_slice(&start[1..]);
    sweep_s(s, sa, next, goal);
    levels[depth] = level;
}

/// Sorts the suffixes of blocks by their first [`DEPTH`] bytes, keeping its
/// working memory between them.
#[derive(Default)]
pub(crate) struct Sorter(Level);

impl Sorter {
    /// Writes the positions of the suffixes of `s` to `sa`, smallest suffix
    /// first. A suffix sorts before the longer ones it prefixes, and those that
    /// share their first [`DEPTH`] bytes may come in any order. `lms` gets
    /// `s.len() / 2 + 1` items to work with.
    pub(crate) fn run(&mut self, s: &[u8], sa: &mut [u32], lms: &mut [u32]) {
        let n = s.len();
        assert!(n >= 1 && sa.len() == n && n < SKIP as usize);
        let level = &mut self.0;
        let start = scratch(&mut level.start, 257);
        let next = scratch(&mut level.next, 256);
        let lms = list(s, &mut lms[..n / 2 + 1], next, start);
        let m = lms.len();
        let buckets = scratch(&mut level.buckets, 1 << 16);
        let (front, sorted) = sa.split_at_mut(n - m);
        distribute(s, lms, buckets, sorted);
        let group = &mut level.group;
        let mut from = 0;
        for &to in buckets.iter() {
            let to = to as usize;
            if to > from {
                group.clear();
                for i in from..to {
                    if let Some(&q) = sorted.get(i + AHEAD) {
                        prefetch(s, q as usize);
                    }
                    let p = sorted[i];
                    group.push((u8::word(s, p as usize + 2), p));
                }
                order_near(s, group, &mut sorted[from..to], 2);
                from = to;
            }
        }
        front[..m].copy_from_slice(sorted);
        count(s, lms, next);
        place(next, m, start, sa);
        next.copy_from_slice(&start[..256]);
        sweep_l(s, sa, next, &mut Suffixes);
        next.copy_from_slice(&start[1..]);
        sweep_s(s, sa, next, &mut Suffixes);
    }
}

/// Largest block the transform takes: row numbers must fit in 24 bits.
pub(crate) const MAX_BLOCK: usize = (1 << 24) - 2;

/// Blocks from this size on are inverted in eight pieces, two bytes a step.
const SPLIT_FROM: usize = 1 << 16;

/// How many pieces a block of `n` bytes is inverted in, and their length.
/// The decoder walks the pieces side by side, which hides most of the
/// cache misses that make the inverse transform slow. A block that fits in
/// cache has no need for that. The length is even when there are several
/// pieces, so that each can be walked two bytes at a time.
pub(crate) fn pieces(n: usize) -> (usize, usize) {
    if n < SPLIT_FROM {
        (1, n)
    } else {
        (8, n.div_ceil(16) * 2)
    }
}

/// Computes the transform, keeping its working memory between blocks.
#[derive(Default)]
pub(crate) struct Forward {
    sa: Vec<u32>,
    levels: Vec<Level>,
}

impl Forward {
    /// Returns the transform of `src`, in memory of its own, and writes to
    /// `rows` the row at which each piece of the text starts. Rows are in
    /// `1..=src.len()`.
    pub(crate) fn run(&mut self, src: &[u8], rows: &mut [u32]) -> &mut [u8] {
        let n = src.len();
        let (k, seg) = pieces(n);
        assert!(n > 0 && n <= MAX_BLOCK && rows.len() == k);
        let sa = scratch(&mut self.sa, n);
        let mut goal = Transform::new(rows, seg);
        sort(src, 256, sa, &mut self.levels, 0, &mut goal);
        // Each entry holds one byte. Pack them four to an entry, front to
        // back: an entry is written once it and those before it are read.
        // Row 0 is the end marker's. The row of the whole text has no byte.
        let first = rows[0] as usize;
        let mut before = src[n - 1];
        for q in 0..n.div_ceil(4) {
            let mut word = [0; 4];
            for (j, w) in (4 * q..n).zip(&mut word) {
                let c = sa[j] as u8;
                *w = if j < first { before } else { c };
                before = c;
            }
            sa[q] = u32::from_ne_bytes(word);
        }
        self.bytes(n)
    }

    /// The first `n` bytes of the memory that [`run`](Self::run) sorts in.
    pub(crate) fn bytes(&mut self, n: usize) -> &mut [u8] {
        let sa = scratch(&mut self.sa, n.div_ceil(4));
        // SAFETY: `sa` has at least `n` initialized bytes, any byte is a valid
        // u8, which needs no alignment, and `sa` is not used while the result
        // borrows `self`.
        unsafe { std::slice::from_raw_parts_mut(sa.as_mut_ptr().cast::<u8>(), n) }
    }
}

/// How often each byte occurs. Four sets of counters, so that a run does not
/// make every step wait for the one before.
fn histogram(b: &[u8]) -> [u32; 256] {
    let mut h = [[0u32; 256]; 4];
    let (quads, rest) = b.as_chunks::<4>();
    for q in quads {
        for (h, &c) in h.iter_mut().zip(q) {
            h[c as usize] += 1;
        }
    }
    for &c in rest {
        h[0][c as usize] += 1;
    }
    std::array::from_fn(|i| h[0][i] + h[1][i] + h[2][i] + h[3][i])
}

/// Size of the table that finds a row's first byte.
const FIRST_BITS: u32 = 17;

/// Inverts [`Forward`], keeping its working memory between blocks.
#[derive(Default)]
pub(crate) struct Inverse {
    links: Vec<u32>,
    pairs: Vec<u32>,
    first: Vec<u8>,
}

impl Inverse {
    /// Fills `out` from the transform `bwt` and its piece rows. Returns
    /// false if a row is out of range. Any other input yields some output
    /// without panicking; the caller's checksum tells good from bad.
    pub(crate) fn run(&mut self, bwt: &[u8], rows: &[u32], out: &mut [u8]) -> bool {
        let n = bwt.len();
        if n == 0 || n > MAX_BLOCK || out.len() != n || rows.len() != pieces(n).0 {
            return false;
        }
        if rows.iter().any(|&r| r == 0 || r as usize > n) {
            return false;
        }
        match rows.try_into() {
            Ok(rows) => self.by_pairs(bwt, rows, out),
            Err(_) => self.by_bytes(bwt, rows[0] as usize, out),
        }
        true
    }

    /// The plain inverse: one byte per step, from row `p`.
    fn by_bytes(&mut self, bwt: &[u8], p: usize, out: &mut [u8]) {
        // First row of each byte in the sorted first column. Rows are 0..=n;
        // row 0 is the marker's, and row p holds it and is not in `bwt`.
        let mut start = [0u32; 256];
        let mut sum = 1;
        for (s, c) in start.iter_mut().zip(histogram(bwt)) {
            *s = sum;
            sum += c;
        }
        // links[x] = (row whose suffix follows x's in the text) << 8 | byte at x.
        self.links.clear();
        self.links.resize(bwt.len() + 1, 0);
        for (j, &c) in bwt.iter().enumerate() {
            let r = j + (j >= p) as usize;
            let x = start[c as usize];
            start[c as usize] += 1;
            self.links[x as usize] = (r as u32) << 8 | c as u32;
        }
        let mut x = p;
        for o in out {
            let e = self.links[x];
            *o = e as u8;
            x = (e >> 8) as usize;
        }
    }

    /// The same for a large block, two bytes per step: each link skips a row
    /// and keeps the byte it skipped. That halves the slow memory reads. A
    /// row's own first byte follows from where the row is, by a small table.
    fn by_pairs(&mut self, bwt: &[u8], rows: &[u32; 8], out: &mut [u8]) {
        let n = bwt.len();
        let p = rows[0] as usize;
        // Where row i's byte is in `bwt`, which leaves row p out.
        let at = |i: usize| i - (i > p) as usize;

        // Rows start[c]..end[c] begin with the byte c.
        let count = histogram(bwt);
        let mut start = [0u32; 256];
        let mut end = [0u32; 256];
        let mut sum = 1;
        for c in 0..256 {
            start[c] = sum;
            sum += count[c];
            end[c] = sum;
        }

        // pairs[a << 8 | b]: how many rows begin with a then b, and from that
        // the first such row. The suffix of one byte has no pair and sorts
        // before the rest of its byte's rows.
        self.pairs.resize(1 << 16, 0);
        let pairs: &mut [u32; 1 << 16] = self.pairs.first_chunk_mut().unwrap();
        pairs.fill(0);
        for b in 0..256 {
            if count[b] > 0 {
                let h = histogram(&bwt[at(start[b] as usize)..at(end[b] as usize)]);
                for (a, h) in h.into_iter().enumerate() {
                    pairs[a << 8 | b] = h;
                }
            }
        }
        let last = bwt[0] as usize;
        for a in 0..256 {
            let mut row = start[a] + (a == last) as u32;
            for e in &mut pairs[a << 8..(a + 1) << 8] {
                row += std::mem::replace(e, row);
            }
        }

        // first[r >> shift]: the first byte of the first row of r's group.
        let mut shift = 0;
        while n >> shift >= 1 << FIRST_BITS {
            shift += 1;
        }
        self.first.resize(1 << FIRST_BITS, 0);
        let first: &mut [u8; 1 << FIRST_BITS] = self.first.first_chunk_mut().unwrap();
        let mut c = 0;
        for (g, f) in first[..=n >> shift].iter_mut().enumerate() {
            while end[c] as usize <= g << shift {
                c += 1;
            }
            *f = c as u8;
        }
        end[255] = u32::MAX; // ends the search below, whatever the row

        // links[x] = (row two bytes after x in the text) << 8 | byte between.
        // The counts match `bwt` whatever it holds, so the two rows cleared
        // here and the pairs fill links[..=n] exactly.
        self.links.resize(self.links.len().max(n + 1), 0);
        let links = &mut self.links[..n + 1];
        links[0] = 0;
        links[start[last] as usize] = 0;
        let (above, below) = bwt.split_at(p);
        for (bytes, row) in [(above, 0), (below, p + 1)] {
            for (j, &b) in bytes.iter().enumerate() {
                let x = start[b as usize] as usize;
                start[b as usize] += 1;
                if x != p {
                    let e = &mut pairs[(bwt[at(x)] as usize) << 8 | b as usize];
                    links[*e as usize] = ((row + j) as u32) << 8 | b as u32;
                    *e += 1;
                }
            }
        }

        // Eight walks, one per piece, interleaved. The last may be short.
        let step = |x: &mut u32, o: &mut [u8], t: usize| {
            let r = *x;
            let mut c = first[(r >> shift) as usize & ((1 << FIRST_BITS) - 1)];
            while end[c as usize] <= r {
                c += 1;
            }
            let l = links[r as usize];
            o[2 * t..2 * t + 2].copy_from_slice(&[c, l as u8]);
            *x = l >> 8;
        };
        let mut x = *rows;
        let mut parts = out.chunks_mut(pieces(n).1);
        let mut o: [&mut [u8]; 8] = std::array::from_fn(|_| parts.next().unwrap_or_default());
        let (whole, short) = (o[0].len() / 2, o[7].len() / 2);
        for t in 0..short {
            for (x, o) in x.iter_mut().zip(&mut o) {
                step(x, o, t);
            }
        }
        for t in short..whole {
            for (x, o) in x[..7].iter_mut().zip(&mut o) {
                step(x, o, t);
            }
        }
        if n % 2 == 1 {
            out[n - 1] = last as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testrng::Rng;

    fn naive_sa(s: &[u8]) -> Vec<u32> {
        let mut v: Vec<u32> = (0..s.len() as u32).collect();
        v.sort_by(|&a, &b| s[a as usize..].cmp(&s[b as usize..]));
        v
    }

    #[test]
    fn suffix_array_matches_naive() {
        let mut r = Rng::new(21);
        let mut levels = Vec::new();
        for round in 0..6000 {
            let n = 1 + r.below(if round % 10 == 0 { 600 } else { 40 }) as usize;
            let alpha = 1 + r.below(4);
            let high = r.below(2) as u8 * 252;
            let mut s: Vec<u8> = (0..n).map(|_| high + r.below(alpha) as u8).collect();
            if round % 5 == 0 {
                // Long repeats send the sort several levels deep.
                let part = s[..n / 3 + 1].to_vec();
                s.extend(part.iter().chain(&part).chain(&part));
            }
            let mut sa = vec![7; s.len()];
            sort(&s, 256, &mut sa, &mut levels, 0, &mut Suffixes);
            assert_eq!(sa, naive_sa(&s), "{s:?}");
        }
    }

    /// Runs of every length, so that equal stretches of text disagree on
    /// where the next LMS position is, and repeats that end with the text.
    fn runs_and_repeats(r: &mut Rng, round: u32) -> Vec<u8> {
        let mut s = Vec::new();
        let longest = 1 + r.below(40);
        for _ in 0..1 + r.below(60) {
            let c = r.below(3) as u8;
            s.resize(s.len() + 1 + r.below(longest) as usize, c);
        }
        if round.is_multiple_of(4) {
            // The same start, then a run that rises or falls at its end.
            s.clear();
            for _ in 0..2 + r.below(30) {
                s.extend_from_slice(&[0, 2]);
                s.resize(s.len() + 1 + r.below(longest) as usize, 1);
                s.resize(s.len() + 1 + r.below(2) as usize, r.below(2) as u8 * 2);
            }
        }
        if round.is_multiple_of(3) {
            let from = r.below(s.len() as u32) as usize;
            s.extend_from_within(from..);
            s.extend_from_within(from..);
        }
        s
    }

    #[test]
    fn runs_and_repeats_sort_right() {
        let mut r = Rng::new(24);
        let mut levels = Vec::new();
        for round in 0..4000 {
            let s = runs_and_repeats(&mut r, round);
            let mut sa = vec![7; s.len()];
            sort(&s, 256, &mut sa, &mut levels, 0, &mut Suffixes);
            assert_eq!(sa, naive_sa(&s), "{s:?}");
        }
    }

    #[test]
    fn sorter_looks_at_the_front() {
        let mut r = Rng::new(26);
        let mut sorter = Sorter::default();
        for round in 0..4000 {
            let mut s = runs_and_repeats(&mut r, round);
            match round % 16 {
                5 => s.truncate(1 + r.below(4) as usize),
                6 => s.fill(7),
                // Repeats with a period, the last of them cut short.
                7 => {
                    let period = 1 + r.below(s.len().min(90) as u32) as usize;
                    for i in period..s.len() {
                        s[i] = s[i - period];
                    }
                }
                _ => {}
            }
            let n = s.len();
            let (mut sa, mut lms) = (vec![7; n], vec![7; n / 2 + 1]);
            sorter.run(&s, &mut sa, &mut lms);
            let front = |p: u32| &s[p as usize..n.min(p as usize + DEPTH)];
            assert!(sa.is_sorted_by_key(|&p| front(p)), "{s:?}");
            sa.sort_unstable();
            assert!(sa.iter().copied().eq(0..n as u32), "{s:?}");
        }
    }

    #[test]
    fn multiples_are_told_apart() {
        for seg in [1, 2, 3, 6, 4096, 8194, 65_535, 2_097_152] {
            let mut rows = vec![0; 200_000usize.div_ceil(seg)];
            let mut t = Transform::new(&mut rows, seg);
            for p in 0..200_000 {
                t.landed(p, p as usize);
            }
            for (i, &r) in rows.iter().enumerate() {
                assert_eq!(r as usize, i * seg + 1);
            }
        }
    }

    #[test]
    fn transform_inverts() {
        let mut r = Rng::new(22);
        let mut fwd = Forward::default();
        let mut inv = Inverse::default();
        let mut cases: Vec<Vec<u8>> = vec![
            b"a".to_vec(),
            b"banana".to_vec(),
            vec![0; 1000],
            vec![255; 3],
            vec![9; SPLIT_FROM - 1],
            vec![9; SPLIT_FROM],
            vec![9; SPLIT_FROM + 1],
        ];
        // Odd and even sizes around the split, and one past the size where
        // the first-byte table groups rows.
        for n in [0, 1, 2, 7, 14, 15, 16, 17, 31, 40_001, 140_000] {
            let alpha = 1 + r.below(256);
            cases.push((0..SPLIT_FROM + n).map(|_| r.below(alpha) as u8).collect());
        }
        cases.push(b"the quick brown fox jumps over the lazy dog. ".repeat(500));
        for i in 0..300 {
            let n = 1 + r.below(if i % 4 == 0 { 9000 } else { 2000 }) as usize;
            let alpha = 1 + r.below(256);
            cases.push((0..n).map(|_| r.below(alpha) as u8).collect());
        }
        for s in &cases {
            let mut rows = vec![0; pieces(s.len()).0];
            let t = fwd.run(s, &mut rows);
            let mut back = vec![0; s.len()];
            assert!(inv.run(t, &rows, &mut back));
            assert_eq!(&back, s);
        }
    }

    #[test]
    fn bad_rows_are_refused_and_garbage_is_safe() {
        let mut r = Rng::new(23);
        let mut inv = Inverse::default();
        for n in [100usize, SPLIT_FROM, SPLIT_FROM + 5001] {
            let k = pieces(n).0;
            let mut out = vec![0; n];
            let t: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            assert!(!inv.run(&t, &vec![0; k], &mut out));
            assert!(!inv.run(&t, &vec![n as u32 + 1; k], &mut out));
            assert!(!inv.run(&t, &[1], &mut out) || k == 1);
            assert!(!inv.run(&t, &[], &mut out));
            for _ in 0..50 {
                let rows: Vec<u32> = (0..k).map(|_| 1 + r.below(n as u32)).collect();
                assert!(inv.run(&t, &rows, &mut out));
            }
        }
    }
}
