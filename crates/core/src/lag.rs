//! Delay between two recordings of the same sound (cross-correlation).
//!
//! The Windows app records Game twice: from the Windows mixer (loopback,
//! exact timestamps but 10 ms blocks) and from the cable's recording side
//! (small blocks, but VB-Cable buffers it for an unknown time). Comparing
//! the two gives that buffering time, so the faster path can be chosen and
//! its timestamps corrected.

/// Finds where `reference` best matches inside `target`, for start offsets
/// `base + lag`, `lag` in `lags`. Returns `(lag, normalized correlation)`;
/// `None` when the reference is silent or no offset fits in `target`.
pub fn find_lag(
    reference: &[f32],
    target: &[f32],
    base: isize,
    lags: std::ops::RangeInclusive<isize>,
) -> Option<(isize, f32)> {
    let n = reference.len();
    let ea: f64 = reference.iter().map(|&v| (v as f64) * (v as f64)).sum();
    if n == 0 || ea / (n as f64) < 1e-7 {
        return None;
    }
    let mut best: Option<(isize, f64)> = None;
    for lag in lags {
        let start = base + lag;
        if start < 0 || start as usize + n > target.len() {
            continue;
        }
        let t = &target[start as usize..start as usize + n];
        let (mut dot, mut eb) = (0f64, 0f64);
        for (a, b) in reference.iter().zip(t) {
            dot += (*a as f64) * (*b as f64);
            eb += (*b as f64) * (*b as f64);
        }
        if eb <= 0.0 {
            continue;
        }
        let c = dot / (ea * eb).sqrt();
        if best.is_none_or(|(_, bc)| c > bc) {
            best = Some((lag, c));
        }
    }
    best.map(|(l, c)| (l, c as f32))
}

/// Median of a small set (sorted copy).
pub fn median(v: &[i64]) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    Some(s[s.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((x >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.5
            })
            .collect()
    }

    #[test]
    fn finds_known_delay() {
        // Music-like signal: noise plus a tone.
        let src: Vec<f32> = noise(9600, 7)
            .iter()
            .enumerate()
            .map(|(i, v)| v + 0.3 * (i as f32 * 0.05).sin())
            .collect();
        let delay = 317usize;
        let mut target = vec![0f32; delay];
        target.extend_from_slice(&src);
        let reference = &src[2000..4400];
        // Expected position of the reference in target without delay: 2000.
        let (lag, c) = find_lag(reference, &target, 2000, -240..=1440).unwrap();
        assert_eq!(lag, delay as isize);
        assert!(c > 0.99);
        // Silence: no answer.
        assert!(find_lag(&vec![0.0; 2400], &target, 2000, 0..=10).is_none());
        assert_eq!(median(&[5, 1, 9, 3, 7]), Some(5));
    }
}
