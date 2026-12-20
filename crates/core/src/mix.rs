//! Integer mixing helpers: sums are accumulated in i32, then a peak limiter
//! brings them back into i16 without hard clipping when several sources
//! play loud at the same time.

/// Simple feed-forward peak limiter working on i32 sums.
///
/// The gain (Q16) drops instantly to keep the peak under full scale, then
/// recovers smoothly (about 50 ms at 48 kHz). With a single source at normal
/// levels the gain stays at unity and samples pass through untouched.
#[derive(Debug, Clone)]
pub struct Limiter {
    gain: i64,
    release_step: i64,
}

const UNITY: i64 = 1 << 16;
const CEILING: i64 = 32_000;

impl Limiter {
    pub fn new(sample_rate: u32) -> Self {
        // Recover from -6 dB to 0 dB in ~50 ms.
        let frames = (sample_rate as i64 / 20).max(1);
        Limiter {
            gain: UNITY,
            release_step: (UNITY / 2 / frames).max(1),
        }
    }

    pub fn gain_q16(&self) -> i64 {
        self.gain
    }

    /// Processes `acc` (interleaved, `channels` wide) into `out`.
    pub fn process(&mut self, acc: &[i32], out: &mut [i16], channels: usize) {
        debug_assert_eq!(acc.len(), out.len());
        for (fa, fo) in acc
            .chunks_exact(channels)
            .zip(out.chunks_exact_mut(channels))
        {
            let peak = fa.iter().map(|v| (*v as i64).abs()).max().unwrap_or(0);
            if self.gain < UNITY {
                self.gain = (self.gain + self.release_step).min(UNITY);
            }
            if peak * self.gain > CEILING * UNITY {
                self.gain = CEILING * UNITY / peak;
            }
            for (a, o) in fa.iter().zip(fo.iter_mut()) {
                let v = if self.gain == UNITY {
                    *a as i64
                } else {
                    (*a as i64 * self.gain) >> 16
                };
                *o = v.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unity_passthrough() {
        let mut l = Limiter::new(48_000);
        let acc = [1000, -2000, 32_000, -32_000];
        let mut out = [0i16; 4];
        l.process(&acc, &mut out, 2);
        assert_eq!(out, [1000, -2000, 32_000, -32_000]);
    }

    #[test]
    fn limits_sum_of_two_loud_sources() {
        let mut l = Limiter::new(48_000);
        let acc = vec![60_000i32; 200];
        let mut out = vec![0i16; 200];
        l.process(&acc, &mut out, 2);
        assert!(
            out.iter().all(|&v| v <= 32_000 && v > 31_000),
            "{:?}",
            &out[..8]
        );
        // Recovers afterwards.
        let quiet = vec![100i32; 48_000];
        let mut out = vec![0i16; 48_000];
        l.process(&quiet, &mut out, 2);
        assert_eq!(l.gain_q16(), 1 << 16);
    }
}
