//! Serde: an item is the bytes of its stored tape, and reading one validates it.
//!
//! While the crate is EXPERIMENTAL, a later release may change the tape layout and refuse bytes that this one
//! wrote. Don't keep serialized items across upgrades.

use std::fmt;

use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::item::JsonItem;
use crate::MAX_TAPE_BYTES;

impl Serialize for JsonItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.to_stored())
    }
}

struct StoredVisitor;

impl<'de> Visitor<'de> for StoredVisitor {
    type Value = JsonItem;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the bytes of a stored SQL/JSON item tape")
    }

    fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<JsonItem, E> {
        JsonItem::from_stored(v).map_err(E::custom)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<JsonItem, A::Error> {
        // The hint comes from the input, so it is clamped, and the bytes stop at the tape cap.
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(b) = seq.next_element::<u8>()? {
            if bytes.len() == MAX_TAPE_BYTES {
                return Err(de::Error::custom(format_args!(
                    "a stored SQL/JSON item tape is longer than {MAX_TAPE_BYTES} bytes"
                )));
            }
            bytes.push(b);
        }
        self.visit_bytes(&bytes)
    }
}

impl<'de> Deserialize<'de> for JsonItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<JsonItem, D::Error> {
        deserializer.deserialize_bytes(StoredVisitor)
    }
}
