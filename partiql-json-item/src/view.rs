use std::fmt;
use std::str::from_utf8;

use crate::error::TapeError;
use crate::scalar::{read_scalar, JsonKind, JsonScalar};
use crate::tape::*;
use crate::validate::validate_node;
use crate::{MAX_DEPTH, MAX_TAPE_BYTES, TAPE_VERSION};

/// A borrowed SQL/JSON item: the bytes of one node of a tape. EXPERIMENTAL.
///
/// A view made by [`JsonView::validate`] or taken from a [`JsonItem`](crate::JsonItem) holds a valid node. A view
/// made by [`JsonView::from_trusted`] may not. Every accessor is safe on any bytes: it returns `None` or stops
/// early, and never panics or hangs. An iterator never allocates more than its input.
#[derive(Clone, Copy)]
pub struct JsonView<'a> {
    node: &'a [u8],
}

impl<'a> JsonView<'a> {
    /// Validates a stored tape, a version byte followed by one node, and returns a view of the node.
    pub fn validate(stored: &'a [u8]) -> Result<Self, TapeError> {
        let node = validate_stored(stored)?;
        Ok(JsonView { node })
    }

    /// Wraps a bare node, without a version byte, that the caller copied out of a valid item, and skips validation.
    ///
    /// On other bytes the accessors' results are unspecified, but they never panic or hang, and none allocates
    /// more than a small multiple of the input. See the crate docs on equality for the largest multiple. [`JsonBuilder::item`](crate::JsonBuilder::item) validates a view as it copies it.
    #[doc(hidden)]
    pub fn from_trusted(node: &'a [u8]) -> Self {
        JsonView { node }
    }

    pub(crate) fn new(node: &'a [u8]) -> Self {
        JsonView { node }
    }

    /// The bytes of the node, without a version byte.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.node
    }

    /// The item's kind.
    pub fn kind(&self) -> JsonKind {
        match self.node.first() {
            Some(&TAG_ARRAY) => JsonKind::Array,
            Some(&TAG_OBJECT) => JsonKind::Object,
            Some(&TAG_NULL) | None => JsonKind::Null,
            Some(_) => JsonKind::Scalar,
        }
    }

    /// The scalar, or `None` if the item is not a scalar.
    pub fn scalar(&self) -> Option<JsonScalar<'a>> {
        read_scalar(self.node)
    }

    /// The number of elements of an array or members of an object, or `None` for any other item.
    pub fn len(&self) -> Option<usize> {
        container(self.node).map(|c| c.count as usize)
    }

    /// Whether an array or object is empty, or `None` for any other item.
    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|n| n == 0)
    }

    /// Element `i` of an array, in O(1). `None` if the item is not an array or `i` is out of range.
    pub fn get(&self, i: usize) -> Option<JsonView<'a>> {
        if self.node.first() != Some(&TAG_ARRAY) {
            return None;
        }
        let c = container(self.node)?;
        if i >= c.count as usize {
            return None;
        }
        let entry = add_len(c.payload_end, (i as u64).checked_mul(4)?)?;
        let offset = usize::try_from(u32_at(self.node, entry)?).ok()?;
        if offset < CONTAINER_HEADER || offset >= c.payload_end {
            return None;
        }
        let child = self.node.get(offset..c.payload_end)?;
        let len = node_len(child)?;
        Some(JsonView::new(&child[..len]))
    }

    /// The elements of an array, in order. Empty if the item is not an array.
    pub fn elements(&self) -> Elements<'a> {
        Elements(Children::new(self.node, TAG_ARRAY))
    }

    /// The members of an object, in order, with repeated keys. Empty if the item is not an object.
    pub fn members(&self) -> Members<'a> {
        Members(Children::new(self.node, TAG_OBJECT))
    }

    /// Whether the item is an array, and so has elements.
    pub fn is_array(&self) -> bool {
        self.kind() == JsonKind::Array
    }

    /// Whether the item is an object, and so has members.
    pub fn is_object(&self) -> bool {
        self.kind() == JsonKind::Object
    }
}

/// Checks a stored tape and returns its node.
pub(crate) fn validate_stored(stored: &[u8]) -> Result<&[u8], TapeError> {
    match stored.first() {
        Some(&TAPE_VERSION) => {}
        found => {
            return Err(TapeError::Version {
                position: 0,
                found: found.copied(),
            })
        }
    }
    if stored.len() > MAX_TAPE_BYTES {
        return Err(TapeError::TooLarge {
            position: MAX_TAPE_BYTES,
            max: MAX_TAPE_BYTES,
        });
    }
    let node = &stored[1..];
    validate_node(node, MAX_DEPTH).map_err(|e| e.shifted(1))?;
    Ok(node)
}

/// The children of one container, read in sequence. It never reads the offset table.
#[derive(Clone)]
struct Children<'a> {
    node: &'a [u8],
    pos: usize,
    payload_end: usize,
    remaining: u32,
    is_object: bool,
}

impl<'a> Children<'a> {
    fn new(node: &'a [u8], want: u8) -> Self {
        match container(node) {
            Some(c) if node[0] == want => Children {
                node,
                pos: CONTAINER_HEADER,
                payload_end: c.payload_end,
                remaining: c.count,
                is_object: want == TAG_OBJECT,
            },
            _ => Children {
                node,
                pos: 0,
                payload_end: 0,
                remaining: 0,
                is_object: false,
            },
        }
    }

    fn stop(&mut self) {
        self.remaining = 0;
    }

    fn next_child(&mut self) -> Option<(Option<&'a str>, &'a [u8])> {
        if self.remaining == 0 || self.pos >= self.payload_end {
            return None;
        }
        let mut rest = &self.node[self.pos..self.payload_end];
        let mut key = None;
        if self.is_object {
            let Some((k, size)) = member_key(rest) else {
                self.stop();
                return None;
            };
            let Ok(k) = from_utf8(k) else {
                self.stop();
                return None;
            };
            key = Some(k);
            rest = &rest[size..];
            self.pos += size;
        }
        let Some(len) = node_len(rest) else {
            self.stop();
            return None;
        };
        self.pos += len;
        self.remaining -= 1;
        Some((key, &rest[..len]))
    }

    /// Clamped to the bytes left over the smallest child, so `collect` can't allocate past the input.
    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.payload_end.saturating_sub(self.pos);
        let smallest = if self.is_object { MIN_MEMBER_SIZE } else { 1 };
        (0, Some((self.remaining as usize).min(left / smallest)))
    }
}

/// The elements of an array. See [`JsonView::elements`].
#[derive(Clone)]
pub struct Elements<'a>(Children<'a>);

impl<'a> Iterator for Elements<'a> {
    type Item = JsonView<'a>;

    fn next(&mut self) -> Option<JsonView<'a>> {
        self.0.next_child().map(|(_, node)| JsonView::new(node))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

/// The members of an object, as keys and items. See [`JsonView::members`].
#[derive(Clone)]
pub struct Members<'a>(Children<'a>);

impl<'a> Iterator for Members<'a> {
    type Item = (&'a str, JsonView<'a>);

    fn next(&mut self) -> Option<(&'a str, JsonView<'a>)> {
        let (key, node) = self.0.next_child()?;
        Some((key.unwrap_or(""), JsonView::new(node)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl fmt::Debug for JsonView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
