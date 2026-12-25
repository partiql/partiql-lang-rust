/// The encoding to use when decoding/encoding Ion to/from `PartiQL` [`partiql_value::Value`]
///
/// The text reader of ion-rs 0.18, which this crate decodes with, panics on some text, such as a decimal exponent past
/// `i64`. A caller that reads untrusted Ion text must be ready for a panic. Binary Ion is not known to panic.
#[derive(Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum Encoding {
    /// 'Unlifted'/'Unlowered' Ion to/from PartiQL [`partiql_value::Value`]. [`partiql_value::Value`]s that do not have a direct
    /// Ion analog will result in an error (e.g. PartiQL [`partiql_value::Value`] has a 'bag' type, but Ion does not,
    /// so attempting to encode a 'bag' results in an error).
    Ion,
    /// PartiQL encoded into Ion as supported by `partiql-tests` and by other implementations.
    /// (e.g., a PartiQL bag is encoded as an Ion list annotated with "$bag").
    PartiqlEncodedAsIon,
}

pub(crate) const BOXED_ION_ANNOT: &str = "$ion";

pub(crate) const BAG_ANNOT: &str = "$bag";
pub(crate) const TIME_ANNOT: &str = "$time";
pub(crate) const DATE_ANNOT: &str = "$date";
/// A timestamp struct, `$timestamp::{year: 2025, ...}`, as partiql-tests writes one.
pub(crate) const TIMESTAMP_ANNOT: &str = "$timestamp";
/// A value of type JSON, `$json::{a: 1}`, as partiql-tests writes one.
pub(crate) const JSON_ANNOT: &str = "$json";
pub(crate) const MISSING_ANNOT: &str = "$missing";
pub(crate) const GRAPH_ANNOT: &str = "$graph";
/// A year-month interval, `$interval_ym::{sign: "+", years: 1, months: 2}`, as partiql-tests
/// writes one.
pub(crate) const INTERVAL_YM_ANNOT: &str = "$interval_ym";
/// A day-time interval, `$interval_dt::{sign: "-", days: 1, hours: 2, minutes: 3, seconds: 4,
/// nanos: 5}`, as partiql-tests writes one.
pub(crate) const INTERVAL_DT_ANNOT: &str = "$interval_dt";
pub(crate) const INTERVAL_SIGN_KEY: &str = "sign";
/// The field names of a year-month interval, then of a day-time one, after `sign`.
pub(crate) const INTERVAL_YM_KEYS: [&str; 2] = ["years", "months"];
pub(crate) const INTERVAL_DT_KEYS: [&str; 5] = ["days", "hours", "minutes", "seconds", "nanos"];
pub(crate) const TIME_PART_HOUR_KEY: &str = "hour";
pub(crate) const TIME_PART_MINUTE_KEY: &str = "minute";
pub(crate) const TIME_PART_SECOND_KEY: &str = "second";
pub(crate) const TIME_PART_TZ_HOUR_KEY: &str = "timezone_hour";
pub(crate) const TIME_PART_TZ_MINUTE_KEY: &str = "timezone_minute";

pub(crate) const RE_SET_TIME_PARTS: [&str; 6] = [
    "^hour$",
    "^minute$",
    "^second$",
    "^timezone_hour$",
    "^timezone_minute$",
    "^offset$",
];
pub(crate) const TIME_PARTS_HOUR: usize = 0;
pub(crate) const TIME_PARTS_MINUTE: usize = 1;
pub(crate) const TIME_PARTS_SECOND: usize = 2;
pub(crate) const TIME_PARTS_TZ_HOUR: usize = 3;
pub(crate) const TIME_PARTS_TZ_MINUTE: usize = 4;
/// Minutes from UTC, in place of the two time zone parts, as partiql-tests writes it.
pub(crate) const TIME_PARTS_OFFSET: usize = 5;
