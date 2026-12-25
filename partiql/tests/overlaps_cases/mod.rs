//! The `OVERLAPS` cases both evaluators run: the tree-walking evaluator in
//! `partiql/tests/overlaps.rs` and the VM in `partiql-vm/tests/vm_tests.rs`, so that the two
//! agree. They add to the partiql-tests cases (`eval/primitives/operators/overlaps.ion`, which use
//! dates only): times, timestamps, time zones, the month arithmetic of a period with an interval,
//! and rows.
//!
//! Each `(query, expected)`: the query evaluates, in both modes, to what the expression
//! `expected` evaluates to; in [`DATA_ERRORS`] it is MISSING, and an error in strict mode; in
//! [`MESSAGES`] `expected` is part of the strict-mode error.

pub type Cases = &'static [(&'static str, &'static str)];

/// The groups whose queries have a value in both modes.
pub const VALUES: [(&str, Cases); 4] = [
    ("dates and intervals", DATES),
    ("times and timestamps", TIMES),
    ("unknowns", UNKNOWNS),
    ("rows", ROWS),
];

pub const DATES: Cases = &[
    (
        "(DATE '2023-01-01', DATE '2023-01-31') OVERLAPS (DATE '2023-01-31', DATE '2023-02-01')",
        "false",
    ),
    // A month after January 29th is February 29th, which only a leap year has.
    (
        "(DATE '2024-01-29', INTERVAL '1' MONTH) OVERLAPS (DATE '2024-02-28', DATE '2024-03-01')",
        "true",
    ),
    (
        "(DATE '2023-03-28', INTERVAL '-1-1' YEAR TO MONTH) OVERLAPS (DATE '2022-02-28', DATE '2022-03-01')",
        "true",
    ),
    // A date plus a day-time interval adds its whole days: 47 hours is one day.
    (
        "(DATE '2023-01-01', INTERVAL '47' HOUR) OVERLAPS (DATE '2023-01-02', DATE '2023-01-03')",
        "false",
    ),
    (
        "(DATE '2023-01-01', INTERVAL '2 00:00:01' DAY TO SECOND) OVERLAPS (DATE '2023-01-02', DATE '2023-01-03')",
        "true",
    ),
    // A bag's values have no order: its interval is the second value wherever it is.
    (
        "<<DATE '2023-01-10', INTERVAL '-9' DAY>> OVERLAPS [DATE '2023-01-01', DATE '2023-01-02']",
        "true",
    ),
    (
        "<<INTERVAL '-9' DAY, DATE '2023-01-10'>> OVERLAPS [DATE '2023-01-01', DATE '2023-01-02']",
        "true",
    ),
    (
        "<<INTERVAL '1' DAY, NULL>> OVERLAPS [DATE '2023-01-01', DATE '2023-01-02']",
        "NULL",
    ),
];

pub const TIMES: Cases = &[
    (
        "(TIME '10:00:00', TIME '11:00:00') OVERLAPS (TIME '10:59:59.5', INTERVAL '1' MINUTE)",
        "true",
    ),
    // A time plus an interval wraps around midnight: the period is 23:00 to 01:00, reordered to
    // 01:00 to 23:00.
    (
        "(TIME '23:00:00', INTERVAL '2' HOUR) OVERLAPS (TIME '00:00:00', TIME '00:30:00')",
        "false",
    ),
    (
        "(TIME '23:00:00', INTERVAL '2' HOUR) OVERLAPS (TIME '12:00:00', TIME '12:30:00')",
        "true",
    ),
    // A value without a time zone is in UTC.
    (
        "(TIME '10:00:00', TIME '11:00:00') OVERLAPS (TIME WITH TIME ZONE '12:30:00+02:00', INTERVAL '1' HOUR)",
        "true",
    ),
    // Unknown ends, as for two values without a time zone
    (
        "(TIME '10:00:00', NULL) OVERLAPS (TIME WITH TIME ZONE '10:00:00+00:00', NULL)",
        "NULL",
    ),
    (
        "(TIMESTAMP '2023-01-01 00:00:00', INTERVAL '1' DAY) OVERLAPS (TIMESTAMP WITH TIME ZONE '2023-01-01 23:00:00-02:00', INTERVAL '1' DAY)",
        "false",
    ),
    // Zoned times compare in UTC: 10:00+02:00 to 11:00+02:00 is 08:00Z to 09:00Z.
    (
        "(TIME WITH TIME ZONE '10:00:00+02:00', TIME WITH TIME ZONE '11:00:00+02:00') OVERLAPS (TIME WITH TIME ZONE '08:30:00+00:00', INTERVAL '1' HOUR)",
        "true",
    ),
    (
        "(TIME WITH TIME ZONE '10:00:00+02:00', TIME WITH TIME ZONE '11:00:00+02:00') OVERLAPS (TIME WITH TIME ZONE '09:00:00+00:00', INTERVAL '1' HOUR)",
        "false",
    ),
    (
        "(TIMESTAMP '2023-01-28 12:00:00', INTERVAL '1' MONTH) OVERLAPS (TIMESTAMP '2023-02-28 11:59:59', TIMESTAMP '2023-02-28 12:00:00')",
        "true",
    ),
    (
        "(TIMESTAMP '2023-01-01 00:00:00', INTERVAL '0.000001' SECOND) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00', TIMESTAMP '2023-01-01 00:00:00')",
        "true",
    ),
    (
        "(TIMESTAMP WITH TIME ZONE '2023-01-01 23:00:00-05:00', INTERVAL '2' HOUR) OVERLAPS (TIMESTAMP WITH TIME ZONE '2023-01-02 05:30:00+00:00', TIMESTAMP WITH TIME ZONE '2023-01-02 06:00:00+00:00')",
        "true",
    ),
    (
        "(TIMESTAMP WITH TIME ZONE '2023-01-01 23:00:00-05:00', INTERVAL '2' HOUR) OVERLAPS (TIMESTAMP WITH TIME ZONE '2023-01-02 06:00:00+00:00', INTERVAL '1' HOUR)",
        "false",
    ),
];

pub const UNKNOWNS: Cases = &[
    ("MISSING OVERLAPS 1", "MISSING"),
    ("NULL OVERLAPS 'x'", "NULL"),
    (
        "(NULL, INTERVAL '1' DAY) OVERLAPS (DATE '2023-01-01', DATE '2023-01-02')",
        "NULL",
    ),
    // Equal starts overlap when both ends are known (`T1 <> T2 OR T1 = T2`), and are unknown
    // when an end is.
    (
        "(DATE '2023-01-01', NULL) OVERLAPS (DATE '2023-01-01', MISSING)",
        "NULL",
    ),
    (
        "(DATE '2023-01-01', NULL) OVERLAPS (DATE '2023-01-01', DATE '2023-02-01')",
        "NULL",
    ),
    (
        "(NULL, DATE '2023-01-31') OVERLAPS (DATE '2023-01-31', INTERVAL '1' DAY)",
        "NULL",
    ),
    (
        "(DATE '2023-01-01', DATE '2023-01-01') OVERLAPS (DATE '2023-01-01', INTERVAL '3' DAY)",
        "true",
    ),
    (
        "(DATE '2023-01-02', NULL) OVERLAPS (DATE '2023-01-01', MISSING)",
        "NULL",
    ),
];

pub const ROWS: Cases = &[
    (
        "SELECT VALUE (t.s, t.e) OVERLAPS (DATE '2023-01-15', INTERVAL '10' DAY) FROM << {'s': DATE '2023-01-01', 'e': DATE '2023-01-31'}, {'s': DATE '2023-02-01', 'e': INTERVAL '1' DAY}, {'s': NULL, 'e': DATE '2023-01-20'}, {'s': NULL, 'e': DATE '2023-01-10'} >> AS t",
        // The last: S1 = Jan 10 < S2, and T1 is unknown, so `T2 >= T1` is unknown.
        "<<true, false, true, NULL>>",
    ),
    (
        "SELECT VALUE p FROM << [DATE '2023-01-01', DATE '2023-01-31'], [DATE '2023-02-01', DATE '2023-02-02'] >> AS p WHERE p OVERLAPS [DATE '2023-01-30', DATE '2023-02-01']",
        "<<[DATE '2023-01-01', DATE '2023-01-31']>>",
    ),
];

/// Queries whose periods are no periods: MISSING, and an error in strict mode.
pub const DATA_ERRORS: Cases = &[
    // A DATE and a TIMESTAMP do not compare.
    (
        "(DATE '2023-01-01', NULL) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00', NULL)",
        "MISSING",
    ),
    (
        "(DATE '2023-01-01', TIMESTAMP '2023-01-02 00:00:00') OVERLAPS (NULL, NULL)",
        "MISSING",
    ),
    // A time takes no months; an interval is no start.
    (
        "(TIME '10:00:00', INTERVAL '1' MONTH) OVERLAPS (TIME '10:00:00', NULL)",
        "MISSING",
    ),
    (
        "(INTERVAL '1' DAY, DATE '2023-01-01') OVERLAPS (DATE '2023-01-01', NULL)",
        "MISSING",
    ),
    (
        "<<INTERVAL '1' DAY, INTERVAL '2' DAY>> OVERLAPS (DATE '2023-01-01', NULL)",
        "MISSING",
    ),
    // The end is `D1 + I1` (8.14 GR 3 b), which has no value where the month does not have the day
    // (6.42 GR 6 b).
    (
        "(DATE '2023-01-31', INTERVAL '1' MONTH) OVERLAPS (DATE '2023-02-28', DATE '2023-03-01')",
        "MISSING",
    ),
    (
        "(DATE '2023-03-31', INTERVAL '-1-1' YEAR TO MONTH) OVERLAPS (DATE '2022-02-28', DATE '2022-03-01')",
        "MISSING",
    ),
    (
        "(TIMESTAMP '2023-01-31 12:00:00', INTERVAL '1' MONTH) OVERLAPS (TIMESTAMP '2023-02-28 11:59:59', TIMESTAMP '2023-02-28 12:00:00')",
        "MISSING",
    ),
    // Out of range: past the year 9999.
    (
        "(DATE '9999-12-31', INTERVAL '1' DAY) OVERLAPS (DATE '2023-01-01', NULL)",
        "MISSING",
    ),
    (
        "(TIMESTAMP '9999-12-31 23:00:00', INTERVAL '2' HOUR) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00', NULL)",
        "MISSING",
    ),
    (
        "(DATE '2023-01-01', INTERVAL '999999999' DAY(9)) OVERLAPS (DATE '2023-01-01', NULL)",
        "MISSING",
    ),
    ("(1, 2) OVERLAPS (3, 4)", "MISSING"),
    ("{'a': 1} OVERLAPS (DATE '2023-01-01', NULL)", "MISSING"),
];

/// Queries whose results differ below a microsecond: the tree-walking evaluator keeps a
/// datetime's and an interval's nanoseconds, the VM's datetimes hold microseconds (a literal's
/// fraction rounded to them, an interval's sub-microsecond part dropped). Each
/// `(query, tree-walking result, VM result)`.
pub const SUB_MICROSECOND: &[(&str, &str, &str)] = &[
    (
        "[TIMESTAMP '2023-01-01 00:00:00', TIMESTAMP '2023-01-01 00:00:00.0000009'] OVERLAPS [TIMESTAMP '2023-01-01 00:00:00.0000006', TIMESTAMP '2023-01-01 00:00:01']",
        "true",
        "false",
    ),
    (
        "[TIMESTAMP '2023-01-01 00:00:00', INTERVAL '0.0000015' SECOND(2, 7)] OVERLAPS [TIMESTAMP '2023-01-01 00:00:00.000001', TIMESTAMP '2023-01-01 00:00:00.000002']",
        "true",
        "false",
    ),
    (
        "TIMESTAMP '2023-01-01 00:00:00.0000005' = TIMESTAMP '2023-01-01 00:00:00.000001'",
        "false",
        "true",
    ),
];

/// Data errors with the message both evaluators give in strict mode, so that the two name
/// types the same way.
pub const MESSAGES: Cases = &[
    (
        "'a' OVERLAPS [DATE '2000-01-01', DATE '2000-01-02']",
        "a period is a list or bag of two values, not STRING",
    ),
    (
        "[DATE '2000-01-01', 1] OVERLAPS [DATE '2000-01-01', DATE '2000-01-02']",
        "a period's values are datetimes or an interval, not INT",
    ),
    (
        "(DATE '2023-01-01', NULL) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00', NULL)",
        "a DATE does not compare with a TIMESTAMP",
    ),
    (
        "(TIME '10:00:00', NULL) OVERLAPS (TIMESTAMP '2023-01-01 10:00:00', NULL)",
        "a TIME does not compare with a TIMESTAMP",
    ),
    // The interval's display may differ between the evaluators, so only the start is checked.
    (
        "(DATE '9999-12-31', INTERVAL '1' DAY) OVERLAPS (DATE '2023-01-01', NULL)",
        "OVERLAPS: a DATE plus ",
    ),
];
