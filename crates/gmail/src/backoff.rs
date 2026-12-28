use std::time::Duration;

use rand::RngCore;

/// Randomness source for [`next_delay_with`], injectable so tests stay deterministic.
pub trait Rng {
    fn next_u64(&mut self) -> u64;
}

impl<T: RngCore + ?Sized> Rng for T {
    fn next_u64(&mut self) -> u64 {
        RngCore::next_u64(self)
    }
}

/// Exponential backoff with full jitter: a uniform draw from `[0, min(max, base * 2^attempt)]`.
pub fn next_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    next_delay_with(attempt, base, max, &mut rand::rng())
}

pub fn next_delay_with<R: Rng + ?Sized>(
    attempt: u32,
    base: Duration,
    max: Duration,
    rng: &mut R,
) -> Duration {
    let factor = exponent_factor(attempt);
    let capped = base.saturating_mul(factor).min(max);
    let span = u64::try_from(capped.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(rng.next_u64() % span.saturating_add(1))
}

fn exponent_factor(attempt: u32) -> u32 {
    u32::try_from(1u64.checked_shl(attempt).unwrap_or(u64::MAX)).unwrap_or(u32::MAX)
}
