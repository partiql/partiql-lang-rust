//! The tape layout: tags, node sizes and the little-endian readers.
//!
//! Every reader here takes a slice that starts at a node and returns `None` when the bytes don't hold what the tag
//! says. None of them indexes past a slice or does arithmetic that can wrap, so they are safe on bytes that were
//! never validated.
//!
//! The layout is in the crate docs. Its bytes are canonical, so equal items have equal bytes, with one named
//! exception: the `u16` precision field of a DECIMAL (`0x06`) or EXACT (`0x07`) node. It holds PLK's declared
//! precision, which is not part of the value, so `==` and `Hash` skip it (see [`scalar_parts`]).

// The canonical order of kinds is the order of these numbers: null, then the scalars, then arrays, then objects. A
// new scalar tag goes below `TAG_ARRAY`, and the numbers never change.
pub(crate) const TAG_NULL: u8 = 0x01;
pub(crate) const TAG_FALSE: u8 = 0x02;
pub(crate) const TAG_TRUE: u8 = 0x03;
pub(crate) const TAG_INT: u8 = 0x04;
pub(crate) const TAG_BIGINT: u8 = 0x05;
pub(crate) const TAG_DECIMAL: u8 = 0x06;
pub(crate) const TAG_EXACT: u8 = 0x07;
pub(crate) const TAG_DOUBLE: u8 = 0x08;
pub(crate) const TAG_STRING: u8 = 0x09;
pub(crate) const TAG_DATE: u8 = 0x0A;
pub(crate) const TAG_TIME: u8 = 0x0B;
pub(crate) const TAG_TIME_TZ: u8 = 0x0C;
pub(crate) const TAG_TIMESTAMP: u8 = 0x0D;
pub(crate) const TAG_TIMESTAMP_TZ: u8 = 0x0E;
pub(crate) const TAG_ARRAY: u8 = 0x10;
pub(crate) const TAG_OBJECT: u8 = 0x11;

const _: () = assert!(
    TAG_NULL < TAG_FALSE && TAG_TIMESTAMP_TZ < TAG_ARRAY && TAG_ARRAY < TAG_OBJECT,
    "the order of the tags is the canonical order of kinds"
);

/// A container's header: the tag, the node length and the count.
pub(crate) const CONTAINER_HEADER: usize = 9;
/// A DECIMAL node: the tag, an `i128` mantissa, a `u16` scale and a `u16` precision.
pub(crate) const DECIMAL_SIZE: usize = 21;
/// An EXACT node before its digits: the tag, the sign, the scale, the precision and the digit count.
pub(crate) const EXACT_HEADER: usize = 8;
/// The smallest object member: a 4-byte key length, an empty key and a 1-byte node.
pub(crate) const MIN_MEMBER_SIZE: usize = 5;

pub(crate) fn is_container(tag: u8) -> bool {
    tag == TAG_ARRAY || tag == TAG_OBJECT
}

pub(crate) fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    let s = b.get(i..i.checked_add(2)?)?;
    Some(u16::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn i16_at(b: &[u8], i: usize) -> Option<i16> {
    let s = b.get(i..i.checked_add(2)?)?;
    Some(i16::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    let s = b.get(i..i.checked_add(4)?)?;
    Some(u32::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn i32_at(b: &[u8], i: usize) -> Option<i32> {
    let s = b.get(i..i.checked_add(4)?)?;
    Some(i32::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn u64_at(b: &[u8], i: usize) -> Option<u64> {
    let s = b.get(i..i.checked_add(8)?)?;
    Some(u64::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn i64_at(b: &[u8], i: usize) -> Option<i64> {
    let s = b.get(i..i.checked_add(8)?)?;
    Some(i64::from_le_bytes(s.try_into().ok()?))
}

pub(crate) fn i128_at(b: &[u8], i: usize) -> Option<i128> {
    let s = b.get(i..i.checked_add(16)?)?;
    Some(i128::from_le_bytes(s.try_into().ok()?))
}

/// Adds two lengths read from a tape, in `u64`, and gives the sum as a `usize` only if it fits. A 32-bit target
/// such as wasm32 can't wrap.
pub(crate) fn add_len(a: usize, b: u64) -> Option<usize> {
    let sum = (a as u64).checked_add(b)?;
    usize::try_from(sum).ok()
}

/// The fixed size of a scalar node, or `None` for a tag with a variable size or no meaning.
pub(crate) fn fixed_size(tag: u8) -> Option<usize> {
    match tag {
        TAG_NULL | TAG_FALSE | TAG_TRUE => Some(1),
        TAG_INT => Some(5),
        TAG_BIGINT | TAG_DOUBLE => Some(9),
        TAG_DECIMAL => Some(DECIMAL_SIZE),
        TAG_DATE => Some(5),
        TAG_TIME => Some(8),
        TAG_TIME_TZ => Some(10),
        TAG_TIMESTAMP => Some(12),
        TAG_TIMESTAMP_TZ => Some(14),
        _ => None,
    }
}

/// The size of the node at the start of `b`, if the whole node fits in `b`. It reads only the node's header.
pub(crate) fn node_len(b: &[u8]) -> Option<usize> {
    let tag = *b.first()?;
    let size = match tag {
        TAG_EXACT => add_len(EXACT_HEADER, u64::from(u16_at(b, 6)?))?,
        TAG_STRING => add_len(5, u64::from(u32_at(b, 1)?))?,
        TAG_ARRAY | TAG_OBJECT => {
            let len = usize::try_from(u32_at(b, 1)?).ok()?;
            if len < CONTAINER_HEADER {
                return None;
            }
            len
        }
        _ => fixed_size(tag)?,
    };
    (size <= b.len()).then_some(size)
}

/// A container's parts: its length, its count, and where its payload ends, which is where its offset table starts.
#[derive(Clone, Copy)]
pub(crate) struct Container {
    pub(crate) len: usize,
    pub(crate) count: u32,
    pub(crate) payload_end: usize,
}

/// Reads the header of the container at the start of `b`. The node must fit in `b`, and its table must fit after
/// its header.
pub(crate) fn container(b: &[u8]) -> Option<Container> {
    if !is_container(*b.first()?) {
        return None;
    }
    let len = node_len(b)?;
    let count = u32_at(b, 5)?;
    let table = u64::from(count).checked_mul(4)?;
    let payload_end = (len as u64).checked_sub(table)?;
    if payload_end < CONTAINER_HEADER as u64 {
        return None;
    }
    Some(Container {
        len,
        count,
        payload_end: usize::try_from(payload_end).ok()?,
    })
}

/// Reads the key of the object member at the start of `b`: the key bytes and the size of the key part.
pub(crate) fn member_key(b: &[u8]) -> Option<(&[u8], usize)> {
    let k = u32_at(b, 0)?;
    let end = add_len(4, u64::from(k))?;
    Some((b.get(4..end)?, end))
}

/// The bytes of a scalar node that its value is made of, as two parts, so that equality and hashing can skip a
/// DECIMAL's or EXACT's precision field. A null, `false` or `true` has no parts.
pub(crate) fn scalar_parts(node: &[u8]) -> (&[u8], &[u8]) {
    let empty: &[u8] = &[];
    match node.first() {
        Some(&TAG_DECIMAL) => (node.get(1..19).unwrap_or(empty), empty),
        Some(&TAG_EXACT) => (
            node.get(1..4).unwrap_or(empty),
            node.get(6..).unwrap_or(empty),
        ),
        Some(_) => (node.get(1..).unwrap_or(empty), empty),
        None => (empty, empty),
    }
}
