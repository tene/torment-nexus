//! Simulated world time.
//!
//! World time is independent of the wall clock: milliseconds since the world's epoch.

use std::fmt;
use std::ops::{Add, AddAssign, Sub};

use serde::{Deserialize, Serialize};

/// A moment in simulated time, in milliseconds since the world's epoch.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct WorldTime(pub i64);

/// A span of simulated time, in milliseconds.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct WorldDuration(pub i64);

impl WorldTime {
    pub const EPOCH: WorldTime = WorldTime(0);

    pub fn millis(self) -> i64 {
        self.0
    }
}

impl WorldDuration {
    pub const ZERO: WorldDuration = WorldDuration(0);

    pub const fn millis(ms: i64) -> Self {
        Self(ms)
    }
    pub const fn secs(s: i64) -> Self {
        Self(s * 1_000)
    }
    pub const fn minutes(m: i64) -> Self {
        Self(m * 60_000)
    }
    pub const fn hours(h: i64) -> Self {
        Self(h * 3_600_000)
    }
    pub const fn days(d: i64) -> Self {
        Self(d * 86_400_000)
    }
}

impl Add<WorldDuration> for WorldTime {
    type Output = WorldTime;
    fn add(self, rhs: WorldDuration) -> WorldTime {
        WorldTime(self.0 + rhs.0)
    }
}

impl AddAssign<WorldDuration> for WorldTime {
    fn add_assign(&mut self, rhs: WorldDuration) {
        self.0 += rhs.0;
    }
}

impl Sub for WorldTime {
    type Output = WorldDuration;
    fn sub(self, rhs: WorldTime) -> WorldDuration {
        WorldDuration(self.0 - rhs.0)
    }
}

/// Formats as `day 3, 14:05:09`, counting days from 1.
impl fmt::Display for WorldTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = self.0.max(0);
        let day = ms / 86_400_000 + 1;
        let rem = ms % 86_400_000;
        let (h, m, s) = (rem / 3_600_000, (rem / 60_000) % 60, (rem / 1_000) % 60);
        write!(f, "day {day}, {h:02}:{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_arithmetic() {
        let t = WorldTime::EPOCH
            + WorldDuration::days(2)
            + WorldDuration::hours(14)
            + WorldDuration::secs(9);
        assert_eq!(t.to_string(), "day 3, 14:00:09");
        assert_eq!(
            t - WorldTime::EPOCH,
            WorldDuration(2 * 86_400_000 + 14 * 3_600_000 + 9_000)
        );
    }
}
