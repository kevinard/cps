//! Code that tests across the crate share.

mod fixture;

pub(crate) use fixture::*;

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

/// Check the seed inputs of the fuzz target `name` in `fuzz/seeds/<name>`.
/// With `CPS_UPDATE_GOLDEN` set, `generate` first rewrites them. `target`
/// must accept every seed and keep its own invariants for `mutations`
/// mutated copies of each, so the fuzz targets also run under `cargo test`.
pub(crate) fn fuzz_seeds(
    name: &str,
    target: fn(&[u8]) -> bool,
    mutations: usize,
    generate: impl FnOnce() -> anyhow::Result<Vec<Vec<u8>>>,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/seeds")
        .join(name);
    if std::env::var_os("CPS_UPDATE_GOLDEN").is_some() {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        for (index, seed) in generate()?.iter().enumerate() {
            std::fs::write(dir.join(format!("seed-{index}")), seed)?;
        }
    }
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .with_context(|| format!("reading {}; set CPS_UPDATE_GOLDEN=1", dir.display()))?
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<_>>()?;
    paths.sort();
    anyhow::ensure!(!paths.is_empty(), "{} has no seeds", dir.display());
    let mut mutator = Mutator::new(
        name.bytes()
            .fold(0, |seed: u64, byte| seed.wrapping_mul(31) ^ u64::from(byte)),
    );
    for path in paths {
        let seed = std::fs::read(&path)?;
        assert!(
            target(&seed),
            "the {name} fuzz target rejects {}; set CPS_UPDATE_GOLDEN=1 to regenerate its seeds",
            path.display()
        );
        for _ in 0..mutations {
            target(&mutator.mutate(&seed));
        }
    }
    Ok(())
}
