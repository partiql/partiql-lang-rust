//! The 12-byte item of an SQL/JSON sequence.

use partiql_json_item::{JsonDate, JsonTime};

use crate::num::Dec;

/// What an [`Item`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Tag {
    /// A node of a tape: `slot` names the tape, `a` is the node's offset and `b` its length.
    View,
    /// An INTEGER in `a`.
    Int,
    /// A BIGINT, low half in `a` and high half in `b`.
    BigInt,
    /// A DOUBLE PRECISION's bits, as for BIGINT.
    Double,
    /// A BOOLEAN in `a`.
    Bool,
    /// A computed item in the arena, at index `a`: a DECIMAL, a string, a datetime or a `.keyvalue()` object.
    Computed,
    /// A string of [`NAMES`], at index `a`: a `.type()` name, a member name of a `.keyvalue()` object, or the
    /// `.string()` of a boolean.
    Name,
    /// A member's key, as a string: `slot` names the tape, `a` is the offset of the key's UTF-8 bytes and `b` their
    /// length. `.keyvalue()` makes these, so its `key` copies nothing.
    Key,
}

/// The strings a [`Tag::Name`] item names.
pub(crate) const NAMES: [&str; 16] = [
    "null",
    "boolean",
    "number",
    "string",
    "array",
    "object",
    "date",
    "time without time zone",
    "time with time zone",
    "timestamp without time zone",
    "timestamp with time zone",
    "key",
    "value",
    "id",
    "TRUE",
    "FALSE",
];

/// The index in [`NAMES`] of each string.
pub(crate) mod names {
    pub(crate) const NULL: u32 = 0;
    pub(crate) const BOOLEAN: u32 = 1;
    pub(crate) const NUMBER: u32 = 2;
    pub(crate) const STRING: u32 = 3;
    pub(crate) const ARRAY: u32 = 4;
    pub(crate) const OBJECT: u32 = 5;
    pub(crate) const DATE: u32 = 6;
    pub(crate) const TIME: u32 = 7;
    pub(crate) const TIME_TZ: u32 = 8;
    pub(crate) const TIMESTAMP: u32 = 9;
    pub(crate) const TIMESTAMP_TZ: u32 = 10;
    pub(crate) const KEY: u32 = 11;
    pub(crate) const VALUE: u32 = 12;
    pub(crate) const ID: u32 = 13;
    pub(crate) const TRUE: u32 = 14;
    pub(crate) const FALSE: u32 = 15;
}

/// The member names of a `.keyvalue()` object, in member order.
pub(crate) const KEY_VALUE_NAMES: [u32; 3] = [names::KEY, names::VALUE, names::ID];

/// A datetime an item method computed, with its fractional-seconds precision. EXPERIMENTAL.
///
/// An offset is in minutes east of UTC, from -1,080 to 1,080, as in `partiql-json-item`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Datetime {
    /// DATE.
    Date(JsonDate),
    /// TIME(`precision`).
    Time { time: JsonTime, precision: u8 },
    /// TIME(`precision`) WITH TIME ZONE.
    TimeTz {
        time: JsonTime,
        offset_minutes: i16,
        precision: u8,
    },
    /// TIMESTAMP(`precision`).
    Timestamp {
        date: JsonDate,
        time: JsonTime,
        precision: u8,
    },
    /// TIMESTAMP(`precision`) WITH TIME ZONE.
    TimestampTz {
        date: JsonDate,
        time: JsonTime,
        offset_minutes: i16,
        precision: u8,
    },
}

/// An entry of a path call's arena: an item that is neither held inline nor read from a tape.
#[derive(Debug, Clone)]
pub(crate) enum Computed {
    Dec(Dec),
    /// A string `.string()` made from a number or a boolean.
    Str(Box<str>),
    Datetime(Datetime),
    /// An object `{"key": k, "value": v, "id": n}` that `.keyvalue()` returned. `own_id` is the id `.keyvalue()`
    /// gave this object itself, once it meets it.
    KeyValue {
        key: Item,
        value: Item,
        id: i32,
        own_id: Option<i32>,
    },
}

impl Computed {
    /// The bytes the entry holds outside itself, for the arena cap.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Computed::Dec(d) => d.heap_bytes(),
            Computed::Str(s) => s.len(),
            Computed::Datetime(_) | Computed::KeyValue { .. } => 0,
        }
    }
}

/// One item of an SQL/JSON sequence: a tag and 8 bytes of payload, 12 bytes aligned to 4.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Item {
    tag: Tag,
    slot: u16,
    a: u32,
    b: u32,
}

const _: () = assert!(std::mem::size_of::<Item>() == 12);

// One arena entry stays small, because a `.keyvalue()` chain can make a million of them.
const _: () = assert!(std::mem::size_of::<Computed>() <= 64);

/// The size of an item, for the byte counts of sequences.
pub(crate) const ITEM_BYTES: usize = std::mem::size_of::<Item>();

fn split(v: u64) -> (u32, u32) {
    let [b0, b1, b2, b3, b4, b5, b6, b7] = v.to_le_bytes();
    (
        u32::from_le_bytes([b0, b1, b2, b3]),
        u32::from_le_bytes([b4, b5, b6, b7]),
    )
}

fn join(a: u32, b: u32) -> u64 {
    u64::from(a) | (u64::from(b) << 32)
}

impl Item {
    pub(crate) fn view(slot: u16, offset: u32, len: u32) -> Item {
        Item {
            tag: Tag::View,
            slot,
            a: offset,
            b: len,
        }
    }

    pub(crate) fn int(v: i32) -> Item {
        Item {
            tag: Tag::Int,
            slot: 0,
            a: u32::from_le_bytes(v.to_le_bytes()),
            b: 0,
        }
    }

    pub(crate) fn bigint(v: i64) -> Item {
        let (a, b) = split(u64::from_le_bytes(v.to_le_bytes()));
        Item {
            tag: Tag::BigInt,
            slot: 0,
            a,
            b,
        }
    }

    pub(crate) fn double(v: f64) -> Item {
        let (a, b) = split(v.to_bits());
        Item {
            tag: Tag::Double,
            slot: 0,
            a,
            b,
        }
    }

    pub(crate) fn bool(v: bool) -> Item {
        Item {
            tag: Tag::Bool,
            slot: 0,
            a: u32::from(v),
            b: 0,
        }
    }

    pub(crate) fn computed(index: u32) -> Item {
        Item {
            tag: Tag::Computed,
            slot: 0,
            a: index,
            b: 0,
        }
    }

    /// A string of [`NAMES`].
    pub(crate) fn name(index: u32) -> Item {
        Item {
            tag: Tag::Name,
            slot: 0,
            a: index,
            b: 0,
        }
    }

    /// A member's key in the tape in `slot`, at `offset` with `len` bytes.
    pub(crate) fn key(slot: u16, offset: u32, len: u32) -> Item {
        Item {
            tag: Tag::Key,
            slot,
            a: offset,
            b: len,
        }
    }

    pub(crate) fn tag(&self) -> Tag {
        self.tag
    }

    pub(crate) fn slot(&self) -> u16 {
        self.slot
    }

    /// A view's or a key's offset and length.
    pub(crate) fn span(&self) -> (u32, u32) {
        (self.a, self.b)
    }

    pub(crate) fn as_i32(&self) -> i32 {
        i32::from_le_bytes(self.a.to_le_bytes())
    }

    pub(crate) fn as_i64(&self) -> i64 {
        i64::from_le_bytes(join(self.a, self.b).to_le_bytes())
    }

    pub(crate) fn as_f64(&self) -> f64 {
        f64::from_bits(join(self.a, self.b))
    }

    pub(crate) fn as_bool(&self) -> bool {
        self.a != 0
    }

    pub(crate) fn arena_index(&self) -> Option<usize> {
        usize::try_from(self.a).ok()
    }

    /// The string a [`Tag::Name`] item names.
    pub(crate) fn as_name(&self) -> Option<&'static str> {
        NAMES.get(usize::try_from(self.a).ok()?).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_index_names_its_string() {
        for (index, name) in [
            (names::NULL, "null"),
            (names::BOOLEAN, "boolean"),
            (names::NUMBER, "number"),
            (names::STRING, "string"),
            (names::ARRAY, "array"),
            (names::OBJECT, "object"),
            (names::DATE, "date"),
            (names::TIME, "time without time zone"),
            (names::TIME_TZ, "time with time zone"),
            (names::TIMESTAMP, "timestamp without time zone"),
            (names::TIMESTAMP_TZ, "timestamp with time zone"),
            (names::KEY, "key"),
            (names::VALUE, "value"),
            (names::ID, "id"),
            (names::TRUE, "TRUE"),
            (names::FALSE, "FALSE"),
        ] {
            assert_eq!(Item::name(index).as_name(), Some(name));
        }
    }

    #[test]
    fn inline_scalars_round_trip() {
        for v in [0, 1, -1, i32::MIN, i32::MAX] {
            assert_eq!(Item::int(v).as_i32(), v);
        }
        for v in [0, -1, i64::MIN, i64::MAX, 1 << 40] {
            assert_eq!(Item::bigint(v).as_i64(), v);
        }
        for v in [0.0, -1.5, f64::MAX, f64::MIN_POSITIVE] {
            assert_eq!(Item::double(v).as_f64().to_bits(), v.to_bits());
        }
        assert!(Item::bool(true).as_bool());
        assert!(!Item::bool(false).as_bool());
    }
}
