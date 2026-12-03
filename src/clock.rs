//! The current time. Tests move it forward instead of waiting for it.

use jiff::Timestamp;

#[cfg(test)]
thread_local! {
    /// How far this test thread's clock runs ahead of the system clock.
    static AHEAD: std::cell::Cell<jiff::SignedDuration> =
        const { std::cell::Cell::new(jiff::SignedDuration::ZERO) };
}

/// The current time, as every expiry and age check reads it.
pub(crate) fn now() -> Timestamp {
    let now = Timestamp::now();
    #[cfg(test)]
    let now = now
        .checked_add(AHEAD.with(std::cell::Cell::get))
        .expect("the test clock stays in range");
    now
}

/// The current time in whole seconds since the Unix epoch.
pub(crate) fn unix_seconds() -> u64 {
    u64::try_from(now().as_second()).unwrap_or(0)
}

/// The current local wall-clock time of day.
pub(crate) fn local_time() -> jiff::civil::Time {
    now().to_zoned(jiff::tz::TimeZone::system()).time()
}

/// Move this test thread's clock forward.
#[cfg(test)]
pub(crate) fn advance(by: jiff::SignedDuration) {
    AHEAD.with(|ahead| ahead.set(ahead.get() + by));
}
