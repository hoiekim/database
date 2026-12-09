//! Packing: a large value made smaller before it is stored, and made
//! whole again when it is read.
//!
//! LZ77, as LZ4 does it: a run of four bytes or more that occurred in the
//! last 64 kB is replaced by how far back it was and how long it is.
//! Nothing is coded by how often it occurs, so unpacking is copying, and
//! packing finds its repeats with a table of where each four bytes were
//! last seen, one lookup a byte. A JSON document of 8 kB packs to less
//! than half: its keys repeat, and so do its words.
//!
//! ```text
//! sequence   token: the count of literals (high 4 bits), the length of the
//!            repeat less 4 (low 4 bits)
//!            if the literal count is 15: the rest of it, in bytes of 255
//!            and then one below 255
//!            the literals
//!            how far back the repeat begins, 1 to 65,535 (u16 little-endian)
//!            if its length less 4 is 15: the rest of it, as for literals
//! ```
//!
//! The last sequence is literals alone, possibly none: the packed bytes
//! end after them. Whoever keeps a packed value keeps its length beside
//! it, and unpacking checks that it comes to exactly that.

use std::cell::RefCell;

/// The shortest repeat worth its three bytes.
const MIN_REPEAT: usize = 4;
/// The farthest back a repeat can begin.
const WINDOW: usize = u16::MAX as usize;

fn read_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn read_u64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn hash(word: u32, bits: u32) -> usize {
    (word.wrapping_mul(2_654_435_761) >> (32 - bits)) as usize
}

/// How many bytes from `from` on repeat those from `at` on, where `at`
/// comes first. The two may overlap: a run of one byte repeats itself
/// from one byte back.
fn common(data: &[u8], at: usize, from: usize) -> usize {
    let mut n = 0;
    while from + n + 8 <= data.len() {
        let differ = read_u64(data, at + n) ^ read_u64(data, from + n);
        if differ != 0 {
            return n + (differ.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while from + n < data.len() && data[at + n] == data[from + n] {
        n += 1;
    }
    n
}

/// A count past the 15 its 4 bits hold.
fn put_rest(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

fn put_literals(out: &mut Vec<u8>, token: u8, literals: &[u8]) {
    out.push(token | ((literals.len().min(15) as u8) << 4));
    if literals.len() >= 15 {
        put_rest(out, literals.len() - 15);
    }
    out.extend_from_slice(literals);
}

/// The table of where each four bytes were last seen, kept by a thread
/// from one value to the next. A table of 64 kB made for each value is
/// fresh memory whenever the thread's heap has just grown, as it does
/// while a bulk load starts, and then every page of it is faulted in
/// twice, read and then written: that took longer than the packing.
struct Seen {
    table: Vec<u32>,
    /// What every place written so far is above. A value's places are
    /// kept as `base` plus the place plus 1, so a slot left by an
    /// earlier value is none, and the table is not cleared between
    /// values.
    base: u32,
}

thread_local! {
    static SEEN: RefCell<Seen> = const { RefCell::new(Seen { table: Vec::new(), base: 0 }) };
}

/// `data` packed, if that takes `limit` bytes at most: packing stops as
/// soon as it would take more.
pub fn pack(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    // Places are kept in 32 bits.
    if data.len() >= u32::MAX as usize {
        return None;
    }
    // A slot for every place up to 16,384, so that a short value uses a
    // short stretch of the table.
    let bits = (usize::BITS - data.len().leading_zeros()).clamp(8, 14);
    SEEN.with_borrow_mut(|seen| {
        if seen.table.len() < 1 << bits {
            seen.table.resize(1 << bits, 0);
        }
        // This value's places, and the base after them, are to fit in 32
        // bits: if they would not, the table starts again.
        if data.len() >= (u32::MAX - seen.base) as usize {
            seen.table.fill(0);
            seen.base = 0;
        }
        let base = seen.base;
        seen.base += data.len() as u32 + 1;
        pack_with(data, limit, &mut seen.table[..1 << bits], bits, base)
    })
}

/// `pack`, with a table of `1 << bits` slots whose places are kept above
/// `base`.
fn pack_with(data: &[u8], limit: usize, table: &mut [u32], bits: u32, base: u32) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(limit.min(data.len()) + 16);
    let mut anchor = 0;
    let mut at = 0;
    // Past a long stretch with no repeat, places are looked at further
    // apart: data that does not pack is passed over quickly.
    let mut misses = 0;
    while at + MIN_REPEAT <= data.len() {
        let word = read_u32(data, at);
        let slot = &mut table[hash(word, bits)];
        // One up from the place, 0 for none.
        let seen = slot.saturating_sub(base) as usize;
        *slot = base + at as u32 + 1;
        if seen > 0 && at - (seen - 1) <= WINDOW && read_u32(data, seen - 1) == word {
            let (mut from, mut start) = (seen - 1, at);
            let mut len = MIN_REPEAT + common(data, from + MIN_REPEAT, at + MIN_REPEAT);
            while start > anchor && from > 0 && data[start - 1] == data[from - 1] {
                (start, from, len) = (start - 1, from - 1, len + 1);
            }
            let rest = len - MIN_REPEAT;
            put_literals(&mut out, rest.min(15) as u8, &data[anchor..start]);
            out.extend_from_slice(&((start - from) as u16).to_le_bytes());
            if rest >= 15 {
                put_rest(&mut out, rest - 15);
            }
            if out.len() > limit {
                return None;
            }
            at = start + len;
            anchor = at;
            misses = 0;
            // The repeat's end is where the next one most often begins.
            if at + MIN_REPEAT <= data.len() && at >= 2 {
                table[hash(read_u32(data, at - 2), bits)] = base + (at - 2) as u32 + 1;
            }
            continue;
        }
        misses += 1;
        at += 1 + (misses >> 6);
    }
    put_literals(&mut out, 0, &data[anchor..]);
    (out.len() <= limit).then_some(out)
}

/// A count of 15 or more: the rest of it, from `at`.
fn get_rest(packed: &[u8], at: &mut usize) -> Option<usize> {
    let mut n = 15usize;
    loop {
        let byte = *packed.get(*at)?;
        *at += 1;
        n = n.checked_add(byte as usize)?;
        if byte != 255 {
            return Some(n);
        }
    }
}

/// The value `packed` was made from, which is `len` bytes long. `None`
/// if the bytes are not a packed value of that length: never a value of
/// another length, and never a read outside what is given.
pub fn unpack(packed: &[u8], len: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(len);
    let mut at = 0;
    loop {
        let token = *packed.get(at)?;
        at += 1;
        let mut literals = (token >> 4) as usize;
        if literals == 15 {
            literals = get_rest(packed, &mut at)?;
        }
        if literals > len - out.len() {
            return None;
        }
        out.extend_from_slice(packed.get(at..at.checked_add(literals)?)?);
        at += literals;
        if at == packed.len() {
            return (out.len() == len).then_some(out);
        }
        let back = u16::from_le_bytes(packed.get(at..at + 2)?.try_into().unwrap()) as usize;
        at += 2;
        let mut repeat = (token & 15) as usize;
        if repeat == 15 {
            repeat = get_rest(packed, &mut at)?;
        }
        let repeat = repeat + MIN_REPEAT;
        if back == 0 || back > out.len() || repeat > len - out.len() {
            return None;
        }
        // Copied a stretch at a time, each no longer than the distance
        // back: a repeat that overlaps its own source copies what it
        // has just written.
        let (mut from, mut left) = (out.len() - back, repeat);
        while left > 0 {
            let n = left.min(back);
            out.extend_from_within(from..from + n);
            from += n;
            left -= n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::Rng;

    fn round_trip(data: &[u8]) -> Vec<u8> {
        let packed = pack(data, usize::MAX).unwrap();
        assert_eq!(unpack(&packed, data.len()).as_deref(), Some(data), "{} bytes", data.len());
        packed
    }

    /// Words from a vocabulary, as a document's text is made of.
    fn prose(rng: &mut Rng, words: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..words {
            out.extend_from_slice(format!("term{} ", rng.below(5000)).as_bytes());
        }
        out
    }

    #[test]
    fn every_value_comes_back_as_it_was() {
        let mut rng = Rng::new(7);
        let random: Vec<u8> = (0..70_000).map(|_| rng.next() as u8).collect();
        let mut cases: Vec<Vec<u8>> = vec![Vec::new(), b"a".to_vec(), b"abc".to_vec(), b"abcd".to_vec(), b"abcdabcd".to_vec(), vec![0; 100_000], random.clone(), prose(&mut rng, 3000)];
        // Literal runs and repeats of every length about where their
        // counts take another byte.
        for n in [14, 15, 16, 18, 19, 20, 269, 270, 271, 524, 525, 526] {
            let mut data = random[..n].to_vec();
            data.extend_from_slice(&random[..n]);
            data.extend_from_slice(&random[1000..1000 + n]);
            cases.push(data);
        }
        for data in &cases {
            round_trip(data);
        }
    }

    #[test]
    fn a_repeat_is_found_as_far_back_as_the_window_and_no_further() {
        let mut rng = Rng::new(8);
        let random: Vec<u8> = (0..64).map(|_| rng.next() as u8 | 1).collect();
        // 64 bytes come again as far back as the window reaches, and one
        // byte further, with a run of zeros between that packs to almost
        // nothing: the 64 bytes are packed the first time only.
        let packed = |back: usize| {
            let mut data = random.clone();
            data.resize(back, 0);
            data.extend_from_slice(&random);
            round_trip(&data).len()
        };
        let (inside, outside) = (packed(WINDOW), packed(WINDOW + 1));
        assert!(inside + 50 < outside, "{inside} bytes, and {outside} once out of reach");
    }

    #[test]
    fn a_long_run_of_one_byte_packs_to_a_few_bytes() {
        assert!(round_trip(&vec![b'x'; 100_000]).len() < 450);
    }

    #[test]
    fn text_made_of_a_vocabulary_packs_to_less_than_half() {
        let data = prose(&mut Rng::new(9), 1000);
        assert!(round_trip(&data).len() * 2 < data.len());
    }

    #[test]
    fn a_value_packs_to_the_same_bytes_whatever_the_thread_packed_before_it() {
        let mut rng = Rng::new(11);
        let (short, long) = (prose(&mut rng, 1000), prose(&mut rng, 6000));
        let alone = std::thread::scope(|s| s.spawn(|| round_trip(&short)).join().unwrap());
        round_trip(&long);
        assert_eq!(round_trip(&short), alone);
    }

    #[test]
    fn a_value_whose_places_would_pass_32_bits_starts_the_table_again() {
        let mut rng = Rng::new(12);
        let (first, second) = (prose(&mut rng, 2000), prose(&mut rng, 500));
        let alone = std::thread::scope(|s| s.spawn(|| round_trip(&second)).join().unwrap());
        // The second value is the first whose places, and the base after
        // them, would not fit in 32 bits.
        SEEN.with_borrow_mut(|seen| seen.base = u32::MAX - (first.len() + 1 + second.len()) as u32);
        round_trip(&first);
        assert_eq!(round_trip(&second), alone);
    }

    #[test]
    fn packing_gives_up_once_past_its_limit() {
        let mut rng = Rng::new(10);
        let random: Vec<u8> = (0..10_000).map(|_| rng.next() as u8).collect();
        assert_eq!(pack(&random, random.len() * 7 / 8), None);
        let text = prose(&mut rng, 1000);
        assert!(pack(&text, text.len() * 7 / 8).is_some());
    }

    #[test]
    fn damaged_packed_bytes_never_unpack_to_another_length_or_panic() {
        let mut rng = Rng::new(11);
        let data = prose(&mut rng, 500);
        let packed = round_trip(&data);
        for n in 0..packed.len() {
            assert_eq!(unpack(&packed[..n], data.len()), None, "cut to {n} bytes");
        }
        assert_eq!(unpack(&packed, data.len() - 1), None);
        assert_eq!(unpack(&packed, data.len() + 1), None);
        for _ in 0..2000 {
            let mut bad = packed.clone();
            for _ in 0..1 + rng.below(3) {
                let at = rng.below(bad.len() as u64) as usize;
                bad[at] = rng.next() as u8;
            }
            if let Some(out) = unpack(&bad, data.len()) {
                assert_eq!(out.len(), data.len());
            }
        }
    }
}
