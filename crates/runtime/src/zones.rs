//! The zone database behind `time_bucket` (PR 10 C4). It is compiled into the binary, so a
//! metric buckets the same way on every host; the host's zoneinfo, `TZ` and `TZDIR` are never
//! read.

use aikoql_kernel::knowledge::metric_eval::TimeZones;
use jiff::tz::TimeZoneDatabase;
use jiff::Timestamp;
use std::sync::OnceLock;

/// The bundled IANA time zone database.
pub struct BundledZones;

fn db() -> &'static TimeZoneDatabase {
    static DB: OnceLock<TimeZoneDatabase> = OnceLock::new();
    DB.get_or_init(TimeZoneDatabase::bundled)
}

impl TimeZones for BundledZones {
    fn offset_at(&self, zone: &str, utc_secs: i64) -> Option<i32> {
        let tz = db().get(zone).ok()?;
        // the lookup ignores case and maps Etc/Unknown to UTC: a zone must be named exactly
        if tz.is_unknown() || tz.iana_name() != Some(zone) {
            return None;
        }
        Some(
            tz.to_offset(Timestamp::from_second(utc_secs).ok()?)
                .seconds(),
        )
    }

    fn version(&self) -> &str {
        jiff_tzdb::VERSION
    }
}
