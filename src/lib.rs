pub mod cache;
pub mod cli;
pub mod engine;
pub mod peer;
pub mod torrent;
pub mod tracker;

/// Converts a `u64` to `f64` without `as` casts by splitting into 32-bit halves.
#[must_use]
pub fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(0);
    let lo = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}
