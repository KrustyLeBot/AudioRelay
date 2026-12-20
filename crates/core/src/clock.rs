//! NTP-like clock offset estimation between the PC and the Pi.
//!
//! The PC pings the Pi a few times per second. For each exchange
//! (t1 PC send, t2 Pi receive, t3 Pi send, t4 PC receive):
//!
//! ```text
//! rtt    = (t4 - t1) - (t3 - t2)
//! offset = ((t2 - t1) + (t3 - t4)) / 2      // pi_clock - pc_clock
//! ```
//!
//! Queuing delays only ever add to the RTT, so the sample with the smallest
//! RTT over a sliding window is the most trustworthy one: we keep that one.

const WINDOW: usize = 32;

#[derive(Debug, Clone, Copy)]
struct Sample {
    rtt: i64,
    offset: i64,
}

#[derive(Debug, Clone)]
pub struct ClockSync {
    samples: [Option<Sample>; WINDOW],
    next: usize,
    best: Option<Sample>,
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSync {
    pub fn new() -> Self {
        ClockSync {
            samples: [None; WINDOW],
            next: 0,
            best: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feeds one ping/pong exchange (all values in µs).
    pub fn add(&mut self, t1: u64, t2: u64, t3: u64, t4: u64) {
        let (t1, t2, t3, t4) = (t1 as i64, t2 as i64, t3 as i64, t4 as i64);
        let rtt = (t4 - t1) - (t3 - t2);
        if rtt < 0 || rtt > 1_000_000 {
            return;
        }
        let offset = ((t2 - t1) + (t3 - t4)) / 2;
        self.samples[self.next] = Some(Sample { rtt, offset });
        self.next = (self.next + 1) % WINDOW;
        self.best = self.samples.iter().flatten().min_by_key(|s| s.rtt).copied();
    }

    /// `pi_clock - pc_clock` in µs, once at least one exchange succeeded.
    pub fn offset(&self) -> Option<i64> {
        self.best.map(|s| s.offset)
    }

    /// RTT of the sample the offset comes from (µs).
    pub fn rtt(&self) -> Option<i64> {
        self.best.map(|s| s.rtt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_lowest_rtt_sample() {
        let mut c = ClockSync::new();
        // True offset: Pi is 1_000_000 µs ahead. Symmetric 500 µs path.
        c.add(100, 1_000_600, 1_000_610, 1_110);
        assert_eq!(c.offset(), Some(1_000_000));
        // Asymmetric, slow sample (queued on the way out): ignored.
        c.add(2_000, 1_008_000, 1_008_010, 8_510);
        assert_eq!(c.offset(), Some(1_000_000));
        assert_eq!(c.rtt(), Some(1_000));
    }

    #[test]
    fn rejects_nonsense() {
        let mut c = ClockSync::new();
        c.add(1000, 0, 0, 500);
        assert_eq!(c.offset(), None);
    }

    #[test]
    fn old_samples_expire() {
        let mut c = ClockSync::new();
        c.add(0, 100, 100, 100); // rtt 100, offset 50
        for i in 0..WINDOW as u64 {
            let t = 1000 * (i + 1);
            c.add(t, t + 400, t + 400, t + 400); // rtt 400, offset 200
        }
        assert_eq!(c.offset(), Some(200));
    }
}
