//! Hand-rolled HyperLogLog for approximate unique-visitor counting.
//!
//! We chose to implement HLL ourselves rather than reach for the Postgres
//! `hll` extension (citusdata/postgresql-hll) because that extension is not
//! part of a stock Postgres install and would require building/installing a
//! native extension inside the WSL Postgres cluster used for this project --
//! an extra moving part this portfolio piece doesn't need. Implementing the
//! sketch in Rust also demonstrates the actual algorithm rather than
//! delegating to a library, which is the point of including it here.
//!
//! ## How it works
//! A HyperLogLog sketch approximates the number of distinct elements added
//! to it using O(m) memory regardless of how many elements are added (m =
//! number of registers), by exploiting the statistics of leading zero runs
//! in a well-distributed hash.
//!
//! 1. Hash the visitor id with a 64-bit hash (FNV-1a here -- simple,
//!    dependency-free, and deterministic across process restarts, which
//!    matters because the sketch is persisted in Postgres and merged into
//!    across many separate requests/connections).
//! 2. Use the low `P` bits of the hash as a register index (`m = 2^P`
//!    registers).
//! 3. Use the remaining `64 - P` bits as the "value"; the register stores
//!    the position of the leftmost 1-bit in that value (i.e. count of
//!    leading zeros + 1), which is a rough proxy for "how rare was this
//!    hash" -- runs of leading zeros of length k occur with probability
//!    2^-k, so seeing a long run is (weak) evidence that many distinct
//!    values have been hashed into that bucket.
//! 4. Each register keeps the *maximum* rank ever seen. Estimating the
//!    cardinality from the harmonic mean of `2^register` across all m
//!    registers (with a bias-correction constant `alpha_m`) gives a
//!    remarkably accurate cardinality estimate from a few KB of state.
//!
//! ## Accuracy
//! With `P = 12` (`m = 4096` registers, 4KB per sketch as one byte per
//! register), the theoretical relative standard error of HyperLogLog is
//! `1.04 / sqrt(m) ≈ 1.6%`. Our tests assert estimates land within a wider
//! ~10% tolerance for cardinalities in the thousands: HLL's error is
//! probabilistic (it's a standard deviation, not a hard bound), and for
//! test-sized cardinalities (hundreds to low thousands of unique visitors)
//! occasional draws land a few standard errors out, so we allow headroom
//! rather than writing a test that is flaky ~1-in-20 runs.
//!
//! For small cardinalities (below ~2.5m), we switch to linear counting
//! (based on the fraction of still-empty registers), which is far more
//! accurate than the raw HLL estimator in that regime -- this is the
//! standard HLL algorithm as published by Flajolet et al., not a
//! simplification.

/// Precision: number of bits used for the register index.
pub const P: u32 = 12;
/// Number of registers (buckets) in the sketch: 2^P = 4096.
pub const M: usize = 1 << P;

/// A fresh, empty sketch: all registers at zero.
pub fn empty_registers() -> Vec<u8> {
    vec![0u8; M]
}

/// FNV-1a 64-bit hash, followed by a SplitMix64-style finalizer.
///
/// Simple, dependency-free, and deterministic (no process-random seed),
/// which is required since the sketch persists across requests and process
/// restarts. Plain FNV-1a alone is *not* used directly: it mixes bytes
/// sequentially (`hash = (hash ^ byte) * prime`), so for near-identical
/// inputs that differ only in a short numeric suffix (e.g. `"visitor-4999"`
/// vs. `"visitor-5000"`, exactly the shape of realistic visitor/session
/// ids) the differing bytes only get a couple of mixing rounds before the
/// hash is read out, which measurably correlates the high bits HLL's rank
/// calculation depends on. The finalizer below (the well-known SplitMix64 /
/// MurmurHash3 `fmix64`-style xor-multiply-shift sequence) forces full
/// avalanche -- every input bit affects every output bit -- independent of
/// where in the input it appeared, which is what the register-index and
/// rank derivation below actually need.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    finalize(hash)
}

/// SplitMix64 finalizer: forces full bit avalanche on an input hash.
fn finalize(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58476d1ce4e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d049bb133111eb);
    h ^= h >> 31;
    h
}

/// Merge a single visitor id into the sketch (mutates `registers` in
/// place). Idempotent-ish: adding the same visitor id twice can only ever
/// keep a register the same or... actually it is fully idempotent, since
/// the same id always hashes to the same (index, rank) pair.
pub fn add(registers: &mut [u8], visitor_id: &str) {
    debug_assert_eq!(registers.len(), M);
    let hash = fnv1a_64(visitor_id.as_bytes());
    let idx = (hash & (M as u64 - 1)) as usize;
    let w = hash >> P;
    // w's top P bits are structurally zero (we shifted them out), so
    // leading_zeros(w) is always >= P; subtracting P gives the count of
    // leading zeros within the meaningful (64-P)-bit value. This also
    // correctly handles w == 0 (leading_zeros returns 64).
    let rank = (w.leading_zeros() - P) as u8 + 1;
    if rank > registers[idx] {
        registers[idx] = rank;
    }
}

/// Merge (union) sketch `other` into `into`. The union of two HLL sketches
/// is simply the element-wise maximum of their registers -- this is what
/// makes HLL sketches composable (e.g. combining per-day sketches into a
/// weekly estimate) without ever re-processing raw visitor ids.
#[allow(dead_code)]
pub fn merge(into: &mut [u8], other: &[u8]) {
    debug_assert_eq!(into.len(), other.len());
    for (a, b) in into.iter_mut().zip(other.iter()) {
        if *b > *a {
            *a = *b;
        }
    }
}

/// Estimate the number of distinct elements added to the sketch.
pub fn estimate(registers: &[u8]) -> f64 {
    let m = registers.len() as f64;
    let alpha_m = 0.7213 / (1.0 + 1.079 / m);

    let sum_inv: f64 = registers.iter().map(|&r| 2f64.powi(-(r as i32))).sum();
    let raw = alpha_m * m * m / sum_inv;

    if raw <= 2.5 * m {
        let zero_registers = registers.iter().filter(|&&r| r == 0).count();
        if zero_registers > 0 {
            // Linear counting correction for the small-cardinality regime.
            return m * (m / zero_registers as f64).ln();
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sketch_estimates_zero() {
        let regs = empty_registers();
        assert_eq!(estimate(&regs), 0.0);
    }

    #[test]
    fn duplicate_visitor_does_not_inflate_estimate() {
        let mut regs = empty_registers();
        for _ in 0..1000 {
            add(&mut regs, "same-visitor");
        }
        let est = estimate(&regs);
        assert!(est < 3.0, "expected ~1 unique visitor, got estimate {est}");
    }

    #[test]
    fn estimate_within_tolerance_for_known_cardinality() {
        for &true_count in &[100usize, 1_000, 5_000, 20_000] {
            let mut regs = empty_registers();
            for i in 0..true_count {
                add(&mut regs, &format!("visitor-{i}"));
            }
            let est = estimate(&regs);
            let rel_err = (est - true_count as f64).abs() / true_count as f64;
            assert!(
                rel_err < 0.10,
                "cardinality {true_count}: estimate {est} is {:.2}% off (want < 10%)",
                rel_err * 100.0
            );
        }
    }

    #[test]
    fn merge_matches_adding_all_elements_to_one_sketch() {
        let mut combined = empty_registers();
        let mut a = empty_registers();
        let mut b = empty_registers();
        for i in 0..3000 {
            let id = format!("visitor-{i}");
            add(&mut combined, &id);
            if i % 2 == 0 {
                add(&mut a, &id);
            } else {
                add(&mut b, &id);
            }
        }
        merge(&mut a, &b);
        let est_merged = estimate(&a);
        let est_combined = estimate(&combined);
        let rel_err = (est_merged - est_combined).abs() / est_combined;
        assert!(
            rel_err < 0.01,
            "merged-sketch estimate {est_merged} should match combined-sketch estimate {est_combined}"
        );
    }
}
