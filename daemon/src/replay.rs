//! Sliding-window bitmap used twice:
//!  * on AEAD counters: anti-replay, and (because DUPLICATE mode sends the
//!    same ciphertext on every link) cheap pre-decryption dedup;
//!  * on data sequence numbers: dedup between FEC-recovered and late
//!    original packets.
//!
//! The window must be wide enough to cover the counter spread caused by
//! per-link latency differences: at 1 Gbit/s (~85 kpps) a 150 ms skew is
//! ~13k packets, so the default is 64k entries (8 KiB of bitmap).

pub struct Window {
    bits: Vec<u64>,
    size: u64,
    max: u64,
    any: bool,
}

impl Window {
    pub fn new(size_pow2: u32) -> Self {
        let size = 1u64 << size_pow2;
        Window {
            bits: vec![0; (size / 64) as usize],
            size,
            max: 0,
            any: false,
        }
    }

    fn bit(&self, c: u64) -> (usize, u64) {
        let i = c % self.size;
        ((i / 64) as usize, 1u64 << (i % 64))
    }

    /// True if `c` would be accepted (not seen, not too old). Does not modify.
    pub fn check(&self, c: u64) -> bool {
        if !self.any || c > self.max {
            return true;
        }
        if self.max - c >= self.size {
            return false;
        }
        let (w, m) = self.bit(c);
        self.bits[w] & m == 0
    }

    /// Mark `c` seen. Returns false (and changes nothing) if it was already
    /// seen or is too old.
    pub fn update(&mut self, c: u64) -> bool {
        if !self.check(c) {
            return false;
        }
        if !self.any {
            self.any = true;
            self.max = c;
        } else if c > self.max {
            let gap = c - self.max;
            if gap >= self.size {
                self.bits.iter_mut().for_each(|w| *w = 0);
            } else {
                // clear the entries that slide into the window
                let mut x = self.max + 1;
                while x < c {
                    let i = x % self.size;
                    if i.is_multiple_of(64) && c - x >= 64 {
                        self.bits[(i / 64) as usize] = 0;
                        x += 64;
                    } else {
                        let (w, m) = self.bit(x);
                        self.bits[w] &= !m;
                        x += 1;
                    }
                }
                let (w, m) = self.bit(c);
                self.bits[w] &= !m;
            }
            self.max = c;
        }
        let (w, m) = self.bit(c);
        self.bits[w] |= m;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        let mut w = Window::new(8); // 256
        assert!(w.update(0));
        assert!(!w.update(0));
        assert!(w.update(5));
        assert!(w.update(3));
        assert!(!w.update(3));
        assert!(w.update(300));
        assert!(!w.check(44)); // too old: 300-44 >= 256
        assert!(w.check(45));
        assert!(w.update(45));
        assert!(!w.update(45));
        assert!(w.update(1000));
        assert!(!w.check(300));
        assert!(w.check(999));
    }

    #[test]
    fn slide_clears() {
        let mut w = Window::new(7); // 128
        for c in 0..128 {
            assert!(w.update(c));
        }
        // sliding by exactly the window must not leave stale bits
        for c in 128..512 {
            assert!(w.update(c), "c={c}");
            assert!(!w.check(c));
        }
        for c in 385..512 {
            assert!(!w.check(c));
        }
    }

    #[test]
    fn model_check() {
        // compare against a naive model with pseudo-random input
        use std::collections::HashSet;
        let mut w = Window::new(9);
        let mut seen = HashSet::new();
        let mut max = 0u64;
        let mut x: u64 = 12345;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let c = max.saturating_sub(600) + (x % 700);
            let expect = !seen.contains(&c) && !(max >= c + 512 && !seen.is_empty());
            let got = w.update(c);
            assert_eq!(got, expect, "c={c} max={max}");
            if got {
                seen.insert(c);
                max = max.max(c);
            }
        }
    }
}
