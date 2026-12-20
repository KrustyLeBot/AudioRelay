//! Latency statistics accumulated over a reporting window.

/// Histogram of latencies with 50 µs bins up to 100 ms.
#[derive(Clone)]
pub struct LatencyWindow {
    bins: Box<[u32; BINS]>,
    pub count: u32,
    sum: u64,
    min: u32,
    max: u32,
}

const BIN_US: u32 = 50;
const BINS: usize = 2000;

impl Default for LatencyWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyWindow {
    pub fn new() -> Self {
        LatencyWindow {
            bins: Box::new([0; BINS]),
            count: 0,
            sum: 0,
            min: u32::MAX,
            max: 0,
        }
    }

    pub fn clear(&mut self) {
        self.bins.iter_mut().for_each(|b| *b = 0);
        self.count = 0;
        self.sum = 0;
        self.min = u32::MAX;
        self.max = 0;
    }

    pub fn add(&mut self, us: u32) {
        let b = ((us / BIN_US) as usize).min(BINS - 1);
        self.bins[b] += 1;
        self.count += 1;
        self.sum += us as u64;
        self.min = self.min.min(us);
        self.max = self.max.max(us);
    }

    pub fn avg(&self) -> u32 {
        if self.count == 0 {
            0
        } else {
            (self.sum / self.count as u64) as u32
        }
    }
    pub fn min(&self) -> u32 {
        if self.count == 0 {
            0
        } else {
            self.min
        }
    }
    pub fn max(&self) -> u32 {
        self.max
    }

    /// Upper edge of the bin holding the given percentile (0–100).
    pub fn percentile(&self, p: u32) -> u32 {
        if self.count == 0 {
            return 0;
        }
        let target = ((self.count as u64 * p as u64 + 99) / 100).max(1);
        let mut acc = 0u64;
        for (i, b) in self.bins.iter().enumerate() {
            acc += *b as u64;
            if acc >= target {
                return ((i as u32 + 1) * BIN_US).min(self.max);
            }
        }
        self.max
    }
}

/// Running average of a few values.
#[derive(Default, Clone, Copy)]
pub struct Avg {
    sum: i64,
    n: u32,
}

impl Avg {
    pub fn add(&mut self, v: i64) {
        self.sum += v;
        self.n += 1;
    }
    pub fn get(&self) -> u32 {
        if self.n == 0 {
            0
        } else {
            (self.sum / self.n as i64).max(0) as u32
        }
    }
    pub fn clear(&mut self) {
        *self = Avg::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let mut w = LatencyWindow::new();
        for i in 0..100 {
            w.add(5000 + i * 10);
        }
        w.add(20_000);
        assert_eq!(w.min(), 5000);
        assert_eq!(w.max(), 20_000);
        assert!(w.avg() > 5000 && w.avg() < 6000);
        let p99 = w.percentile(99);
        assert!((5950..=6000).contains(&p99), "{p99}");
        assert_eq!(w.percentile(100), 20_000);
        w.clear();
        assert_eq!(w.percentile(99), 0);
    }
}
