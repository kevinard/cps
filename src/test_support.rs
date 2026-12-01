//! Code that tests across the crate share.

/// A small deterministic generator for mutation tests. Seeded runs repeat
/// exactly, so a failure reproduces without a saved corpus.
pub(crate) struct Mutator(u64);

impl Mutator {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    /// The next value of an xorshift64* sequence.
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A value below `bound`, which must not be zero.
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    /// A copy of `input` with up to four random edits: a flipped byte, an
    /// interesting byte, a truncation, a duplicated range, or an insertion.
    pub(crate) fn mutate(&mut self, input: &[u8]) -> Vec<u8> {
        let mut output = input.to_vec();
        for _ in 0..=self.below(4) {
            if output.is_empty() {
                output.push(self.next() as u8);
                continue;
            }
            let at = self.below(output.len());
            match self.below(5) {
                0 => output[at] ^= 1 << self.below(8),
                1 => output[at] = [0, 1, 0x7f, 0x80, 0xff][self.below(5)],
                2 => output.truncate(at),
                3 => {
                    let end = (at + 1 + self.below(16)).min(output.len());
                    let range = output[at..end].to_vec();
                    output.splice(at..at, range);
                }
                _ => output.insert(at, self.next() as u8),
            }
        }
        output
    }
}
