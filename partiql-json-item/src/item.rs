use std::fmt;
use std::sync::Arc;

use crate::error::TapeError;
use crate::scalar::{JsonKind, JsonScalar};
use crate::view::{validate_stored, Elements, JsonView, Members};
use crate::TAPE_VERSION;

/// An owned SQL/JSON item. EXPERIMENTAL.
///
/// It is a range of a shared tape. A root item's tape holds the version byte and the node. A sub-item from
/// [`get`](Self::get), [`elements`](Self::elements) or [`members`](Self::members) shares its parent's tape, so it
/// costs no copy, and keeps the whole tape alive, which can be up to [`MAX_TAPE_BYTES`](crate::MAX_TAPE_BYTES). A
/// caller that keeps a small sub-item of a large item for long should copy it with
/// [`JsonBuilder::item`](crate::JsonBuilder::item).
///
/// Every `JsonItem` holds a valid node: the builder makes valid nodes, and [`from_stored`](Self::from_stored)
/// validates its input.
#[derive(Clone)]
pub struct JsonItem {
    tape: Arc<[u8]>,
    start: u32,
    end: u32,
}

impl JsonItem {
    /// `tape` is a stored tape, with its version byte, that is already known to be valid.
    pub(crate) fn from_valid_stored(tape: Arc<[u8]>) -> Self {
        // A valid tape is at most MAX_TAPE_BYTES, so its length fits in a u32.
        let end = u32::try_from(tape.len()).unwrap_or(u32::MAX);
        JsonItem {
            tape,
            start: 1,
            end,
        }
    }

    /// Validates a stored tape, a version byte followed by one node, and copies it into an item.
    pub fn from_stored(stored: &[u8]) -> Result<Self, TapeError> {
        validate_stored(stored)?;
        Ok(Self::from_valid_stored(Arc::from(stored)))
    }

    /// The stored tape of this item: the version byte and the node. For a root item it is one copy.
    pub fn to_stored(&self) -> Vec<u8> {
        if self.start == 1 && self.end as usize == self.tape.len() {
            return self.tape.to_vec();
        }
        let node = self.node();
        let mut out = Vec::with_capacity(node.len() + 1);
        out.push(TAPE_VERSION);
        out.extend_from_slice(node);
        out
    }

    fn node(&self) -> &[u8] {
        self.tape
            .get(self.start as usize..self.end as usize)
            .unwrap_or(&[])
    }

    /// A borrowed view of this item.
    pub fn view(&self) -> JsonView<'_> {
        JsonView::new(self.node())
    }

    /// The item's kind.
    pub fn kind(&self) -> JsonKind {
        self.view().kind()
    }

    /// The scalar, or `None` if the item is not a scalar.
    pub fn scalar(&self) -> Option<JsonScalar<'_>> {
        self.view().scalar()
    }

    /// The number of elements of an array or members of an object, or `None` for any other item.
    pub fn len(&self) -> Option<usize> {
        self.view().len()
    }

    /// Whether an array or object is empty, or `None` for any other item.
    pub fn is_empty(&self) -> Option<bool> {
        self.view().is_empty()
    }

    /// Element `i` of an array, in O(1), sharing this item's tape.
    pub fn get(&self, i: usize) -> Option<JsonItem> {
        self.view().get(i).map(|v| self.sub(v))
    }

    /// The elements of an array, in order, each sharing this item's tape. Empty if the item is not an array.
    pub fn elements(&self) -> ItemElements<'_> {
        ItemElements {
            parent: self,
            inner: self.view().elements(),
        }
    }

    /// The members of an object, in order and with repeated keys, each sharing this item's tape. Empty if the
    /// item is not an object.
    pub fn members(&self) -> ItemMembers<'_> {
        ItemMembers {
            parent: self,
            inner: self.view().members(),
        }
    }

    /// The item for `v`, sharing this item's tape, or `None` if `v`'s bytes are not inside this item.
    ///
    /// `v` must be a view of a node of this item: [`view`](Self::view) or a child of it, or a path result over
    /// it. Then the result is that node, at no cost. For other bytes inside this item, the result is unspecified,
    /// as for [`JsonView::from_trusted`], but its accessors still never panic.
    pub fn sub_item(&self, v: JsonView<'_>) -> Option<JsonItem> {
        let node = self.node();
        let start = (v.as_bytes().as_ptr() as usize).checked_sub(node.as_ptr() as usize)?;
        let end = start.checked_add(v.as_bytes().len())?;
        if v.as_bytes().is_empty() || end > node.len() {
            return None;
        }
        debug_assert!(crate::validate::validate_node(v.as_bytes(), crate::MAX_DEPTH).is_ok());
        Some(self.sub(v))
    }

    /// The item for a view of a sub-node of this item's tape.
    fn sub(&self, v: JsonView<'_>) -> JsonItem {
        let bytes = v.as_bytes();
        // `bytes` is a sub-slice of `self.tape`, so the difference of the addresses is its offset.
        let start = bytes.as_ptr() as usize - self.tape.as_ptr() as usize;
        JsonItem {
            tape: Arc::clone(&self.tape),
            start: start as u32,
            end: (start + bytes.len()) as u32,
        }
    }
}

/// The elements of an array item. See [`JsonItem::elements`].
pub struct ItemElements<'a> {
    parent: &'a JsonItem,
    inner: Elements<'a>,
}

impl Iterator for ItemElements<'_> {
    type Item = JsonItem;

    fn next(&mut self) -> Option<JsonItem> {
        let v = self.inner.next()?;
        Some(self.parent.sub(v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

/// The members of an object item. See [`JsonItem::members`].
pub struct ItemMembers<'a> {
    parent: &'a JsonItem,
    inner: Members<'a>,
}

impl<'a> Iterator for ItemMembers<'a> {
    type Item = (&'a str, JsonItem);

    fn next(&mut self) -> Option<(&'a str, JsonItem)> {
        let (k, v) = self.inner.next()?;
        Some((k, self.parent.sub(v)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl fmt::Debug for JsonItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.view(), f)
    }
}

impl fmt::Display for JsonItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.view(), f)
    }
}
