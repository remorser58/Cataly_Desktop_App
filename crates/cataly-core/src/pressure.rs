//! Stateless memory-pressure policy: pure, no timers, no idle eviction. `available` = min(cgroup, host) free bytes.
const MIB: u64 = 1 << 20;
pub const PER_STARTING: u64 = 256 * MIB; // reserved per concurrently starting process
pub const HEADROOM: u64 = 64 * MIB; // protected; below this, abort new large bodies
const LIMITED: u64 = HEADROOM + PER_STARTING;
const RECLAIM: u64 = HEADROOM + 2 * PER_STARTING;
const CONTINUE_MIN: u64 = HEADROOM + 16 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Reclaim,
    Limited,
    Critical,
    Unknown,
}

/// One memory sample after reserving headroom for outstanding starts.
pub struct Sample(Option<u64>);

impl Sample {
    pub fn new(available: Option<u64>, starting: usize) -> Self {
        Self(available.map(|available| {
            let reserve = u64::try_from(starting)
                .unwrap_or(u64::MAX)
                .saturating_mul(PER_STARTING);
            available.saturating_sub(reserve)
        }))
    }

    pub fn level(&self) -> Pressure {
        self.0.map_or(Pressure::Unknown, level)
    }

    pub fn allows(&self, new_worker: bool) -> bool {
        let minimum = if new_worker { LIMITED } else { CONTINUE_MIN };
        self.0.is_some_and(|headroom| headroom >= minimum)
    }
}

fn level(e: u64) -> Pressure {
    if e < HEADROOM {
        Pressure::Critical
    } else if e < LIMITED {
        Pressure::Limited
    } else if e < RECLAIM {
        Pressure::Reclaim
    } else {
        Pressure::Normal
    }
}

pub fn classify(available: Option<u64>, starting: usize) -> Pressure {
    Sample::new(available, starting).level()
}

/// Single admission gate. Unknown fails closed; Limited admits only continuations/large allocations with >= 64+16 MiB.
pub fn allows(available: Option<u64>, starting: usize, new_worker: bool) -> bool {
    Sample::new(available, starting).allows(new_worker)
}

#[cfg(test)]
mod tests {
    use super::{Pressure::*, *};
    #[test]
    fn classify_edges() {
        assert_eq!(classify(None, 0), Unknown);
        let cases = [
            (0, Critical),
            (HEADROOM - 1, Critical),
            (HEADROOM, Limited),
            (LIMITED - 1, Limited),
            (LIMITED, Reclaim),
            (RECLAIM - 1, Reclaim),
            (RECLAIM, Normal),
            (u64::MAX, Normal),
        ];
        for (a, p) in cases {
            assert_eq!(classify(Some(a), 0), p, "{a}");
        }
    }
    #[test]
    fn starting_reserve_saturates() {
        assert_eq!(classify(Some(RECLAIM + PER_STARTING), 1), Normal);
        assert_eq!(classify(Some(RECLAIM + PER_STARTING - 1), 1), Reclaim);
        assert_eq!(classify(Some(PER_STARTING), usize::MAX), Critical);
        assert_eq!(classify(None, usize::MAX), Unknown);
    }
    #[test]
    fn allows_edges() {
        assert!(!allows(None, 0, false) && !allows(None, 0, true));
        assert!(!allows(Some(HEADROOM - 1), 0, false) && !allows(Some(CONTINUE_MIN - 1), 0, false));
        assert!(allows(Some(CONTINUE_MIN), 0, false) && !allows(Some(LIMITED - 1), 0, true));
        assert!(allows(Some(LIMITED), 0, true) && allows(Some(u64::MAX), 0, true));
        assert!(!allows(Some(CONTINUE_MIN + PER_STARTING - 1), 1, false));
    }
}
