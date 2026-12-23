//! The evaluator's hot reads of a tape, over the layout `partiql-json-item` documents: a container's offset table,
//! member keys, and the scalars a comparison reads most.
//!
//! `JsonView`'s iterators read children in sequence and check each key's UTF-8, which suits a walk over a whole
//! item. A member step reads one key at a time and stops at the first match, and a comparison reads one scalar, so
//! these reads use the offset table and the raw bytes instead. Every read is bounds-checked and returns `None` on
//! bytes that break the layout, so a node that was never validated can't make it panic.

use partiql_json_item::JsonView;

const TAG_NULL: u8 = 0x01;
const TAG_FALSE: u8 = 0x02;
const TAG_TRUE: u8 = 0x03;
const TAG_INT: u8 = 0x04;
const TAG_BIGINT: u8 = 0x05;
const TAG_DECIMAL: u8 = 0x06;
const TAG_DOUBLE: u8 = 0x08;
const TAG_STRING: u8 = 0x09;
const TAG_ARRAY: u8 = 0x10;
const TAG_OBJECT: u8 = 0x11;

/// A container's header is a tag, a `u32` node length and a `u32` count.
const HEADER: usize = 9;

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    let s = b.get(i..i.checked_add(4)?)?;
    Some(u32::from_le_bytes(s.try_into().ok()?))
}

fn usize_at(b: &[u8], i: usize) -> Option<usize> {
    usize::try_from(u32_at(b, i)?).ok()
}

/// An array or object node.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Container<'a> {
    node: &'a [u8],
    count: usize,
    /// Where the payload ends and the offset table starts.
    table: usize,
    is_object: bool,
}

impl<'a> Container<'a> {
    pub(crate) fn new(v: JsonView<'a>) -> Option<Container<'a>> {
        let node = v.as_bytes();
        let is_object = match node.first() {
            Some(&TAG_ARRAY) => false,
            Some(&TAG_OBJECT) => true,
            _ => return None,
        };
        let len = usize_at(node, 1)?;
        let count = usize_at(node, 5)?;
        let table = len.checked_sub(count.checked_mul(4)?)?;
        if table < HEADER || len > node.len() {
            return None;
        }
        Some(Container {
            node: node.get(..len)?,
            count,
            table,
            is_object,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn is_object(&self) -> bool {
        self.is_object
    }

    /// Where child `i` starts and ends in the node. Child `i` ends where child `i + 1` starts, or at the table.
    fn span(&self, i: usize) -> Option<(usize, usize)> {
        let entry = self.table.checked_add(i.checked_mul(4)?)?;
        let start = usize_at(self.node, entry)?;
        let end = if i.checked_add(1)? < self.count {
            usize_at(self.node, entry.checked_add(4)?)?
        } else {
            self.table
        };
        (HEADER <= start && start <= end && end <= self.table).then_some((start, end))
    }

    /// Element `i` of an array, or the value of member `i` of an object, as its start and end in the node.
    pub(crate) fn child(&self, i: usize) -> Option<(usize, usize)> {
        let (start, end) = self.span(i)?;
        if !self.is_object {
            return Some((start, end));
        }
        let klen = usize_at(self.node, start)?;
        let value = start.checked_add(4)?.checked_add(klen)?;
        (value < end).then_some((value, end))
    }

    /// Member `i` of an object: the start and end of its key's bytes, and of its value, in the node.
    pub(crate) fn member(&self, i: usize) -> Option<((usize, usize), (usize, usize))> {
        let (start, _) = self.span(i)?;
        let klen = usize_at(self.node, start)?;
        let k = start.checked_add(4)?;
        let key = (k, k.checked_add(klen)?);
        Some((key, self.child(i)?))
    }

    /// The key of member `i`, as bytes.
    fn key(&self, i: usize) -> Option<&'a [u8]> {
        let (start, _) = self.span(i)?;
        let klen = usize_at(self.node, start)?;
        let k = start.checked_add(4)?;
        self.node.get(k..k.checked_add(klen)?)
    }

    /// The first member whose key is `key`, the number of members examined, and how many of their keys had the
    /// length of `key`. Only those keys are compared byte by byte.
    pub(crate) fn find(&self, key: &[u8]) -> Found {
        let mut found = Found::default();
        for i in 0..self.count {
            found.examined = i.saturating_add(1);
            let Some(k) = self.key(i) else {
                break;
            };
            if k.len() == key.len() {
                found.same_length = found.same_length.saturating_add(1);
                if k == key {
                    found.value = self.child(i);
                    break;
                }
            }
        }
        found
    }
}

/// What [`Container::find`] did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Found {
    pub(crate) value: Option<(usize, usize)>,
    pub(crate) examined: usize,
    pub(crate) same_length: usize,
}

/// A scalar a comparison reads often, read from its tag and bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Fast<'a> {
    Null,
    Bool(bool),
    Int(i32),
    BigInt(i64),
    Double(f64),
    /// A DECIMAL of at most 38 digits: its mantissa, scale and declared precision.
    Dec(i128, u16, u16),
    /// A string's UTF-8 bytes. Byte order is code point order, so a comparison needs no UTF-8 check.
    Str(&'a [u8]),
    Container,
}

/// The scalar at the start of `node`. It is `None` for the other scalar types, and for a DOUBLE or DECIMAL out of
/// its range, which only a tape nobody validated holds. The caller reads those through `JsonView::scalar`, which
/// checks them.
pub(crate) fn fast(node: &[u8]) -> Option<Fast<'_>> {
    let at8 = |b: &[u8]| -> Option<[u8; 8]> { b.get(1..9)?.try_into().ok() };
    Some(match *node.first()? {
        TAG_NULL => Fast::Null,
        TAG_FALSE => Fast::Bool(false),
        TAG_TRUE => Fast::Bool(true),
        TAG_INT => Fast::Int(i32::from_le_bytes(node.get(1..5)?.try_into().ok()?)),
        TAG_BIGINT => Fast::BigInt(i64::from_le_bytes(at8(node)?)),
        TAG_DOUBLE => {
            let d = f64::from_bits(u64::from_le_bytes(at8(node)?));
            if !d.is_finite() || (d == 0.0 && d.is_sign_negative()) {
                return None;
            }
            Fast::Double(d)
        }
        TAG_DECIMAL => {
            let mantissa = i128::from_le_bytes(node.get(1..17)?.try_into().ok()?);
            let scale = u16::from_le_bytes(node.get(17..19)?.try_into().ok()?);
            let precision = u16::from_le_bytes(node.get(19..21)?.try_into().ok()?);
            // 10^precision is beyond an i128 past 38, and the mantissa has at most 38 digits.
            let bound = 10u128.pow(u32::from(precision.min(38)));
            if mantissa.unsigned_abs() >= bound || scale > precision {
                return None;
            }
            Fast::Dec(mantissa, scale, precision)
        }
        TAG_STRING => {
            let len = usize_at(node, 1)?;
            Fast::Str(node.get(5..5usize.checked_add(len)?)?)
        }
        TAG_ARRAY | TAG_OBJECT => Fast::Container,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_children_keys_and_scalars() {
        let item = crate::parse(r#"{"a":1,"bb":[true,"x",2.5e0],"a":null}"#, false).unwrap();
        let c = Container::new(item.view()).unwrap();
        assert!(c.is_object());
        assert_eq!(c.len(), 3);
        let f = c.find(b"bb");
        assert_eq!((f.examined, f.same_length), (2, 1));
        let (s, e) = f.value.unwrap();
        let arr = JsonView::from_trusted(&item.view().as_bytes()[s..e]);
        let a = Container::new(arr).unwrap();
        assert!(!a.is_object());
        let kinds: Vec<String> = (0..a.len())
            .map(|i| {
                let (s, e) = a.child(i).unwrap();
                format!("{:?}", fast(&arr.as_bytes()[s..e]).unwrap())
            })
            .collect();
        assert_eq!(kinds, ["Bool(true)", "Str([120])", "Double(2.5)"]);
        // The first of two members named `a`.
        let (s, e) = c.find(b"a").value.unwrap();
        assert!(matches!(
            fast(&item.view().as_bytes()[s..e]),
            Some(Fast::Int(1))
        ));
        assert!(c.find(b"zz").value.is_none());
    }

    /// The tags and the header size above copy `partiql-json-item`'s layout. Each scalar the builder writes must
    /// read back here as the same value, so a change to that layout fails this test.
    #[test]
    fn reads_what_the_builder_writes() {
        let mut b = partiql_json_item::JsonBuilder::new();
        b.begin_array().unwrap();
        b.null().unwrap();
        b.bool(false).unwrap();
        b.bool(true).unwrap();
        b.int(-7).unwrap();
        b.bigint(i64::MIN).unwrap();
        b.decimal_i128_with_precision(-12345, 2, 9).unwrap();
        b.double(2.5).unwrap();
        b.string("héllo").unwrap();
        b.begin_array().unwrap();
        b.end().unwrap();
        b.begin_object().unwrap();
        b.key("k").unwrap();
        b.int(1).unwrap();
        b.end().unwrap();
        // A DECIMAL of more than 38 digits is read through `JsonView::scalar`.
        b.decimal_digits(false, &"9".repeat(40), 0).unwrap();
        b.end().unwrap();
        let item = b.finish().unwrap();
        let bytes = item.view().as_bytes();
        let c = Container::new(item.view()).unwrap();
        assert!(!c.is_object());
        let read: Vec<Option<Fast<'_>>> = (0..c.len())
            .map(|i| {
                let (s, e) = c.child(i).unwrap();
                fast(&bytes[s..e])
            })
            .collect();
        assert_eq!(read.len(), 11);
        let shown: Vec<String> = read.iter().map(|r| format!("{r:?}")).collect();
        let text = format!("Some(Str({:?}))", "héllo".as_bytes());
        assert_eq!(
            shown,
            [
                "Some(Null)",
                "Some(Bool(false))",
                "Some(Bool(true))",
                "Some(Int(-7))",
                "Some(BigInt(-9223372036854775808))",
                "Some(Dec(-12345, 2, 9))",
                "Some(Double(2.5))",
                text.as_str(),
                "Some(Container)",
                "Some(Container)",
                "None",
            ]
        );
        // The inner containers read too: the empty array, and the object's key and value.
        let (s, e) = c.child(8).unwrap();
        let inner = Container::new(JsonView::from_trusted(&bytes[s..e])).unwrap();
        assert_eq!(inner.len(), 0);
        let (s, e) = c.child(9).unwrap();
        let obj_bytes = &bytes[s..e];
        let obj = Container::new(JsonView::from_trusted(obj_bytes)).unwrap();
        assert!(obj.is_object());
        let (s, e) = obj.find(b"k").value.unwrap();
        assert!(matches!(fast(&obj_bytes[s..e]), Some(Fast::Int(1))));
    }

    #[test]
    fn broken_bytes_read_as_nothing() {
        for bytes in [
            &[][..],
            &[TAG_OBJECT, 1, 0, 0, 0],
            &[TAG_STRING, 9, 0, 0, 0, b'a'],
        ] {
            let v = JsonView::from_trusted(bytes);
            assert!(Container::new(v).is_none());
        }
        assert!(fast(&[TAG_STRING, 9, 0, 0, 0, b'a']).is_none());
    }

    #[test]
    fn a_number_out_of_range_is_left_to_the_checked_read() {
        for d in [f64::NAN, f64::INFINITY, -0.0] {
            let mut node = vec![TAG_DOUBLE];
            node.extend(d.to_bits().to_le_bytes());
            assert!(fast(&node).is_none(), "{d}");
        }
        let ten38 = 10i128.pow(38);
        for (mantissa, scale, precision) in [
            (ten38, 0u16, 39u16),
            (i128::MIN, 0, 1000),
            (5, 0, 0),
            (100, 0, 2),
            (1, 3, 2),
        ] {
            let mut node = vec![TAG_DECIMAL];
            node.extend(mantissa.to_le_bytes());
            node.extend(scale.to_le_bytes());
            node.extend(precision.to_le_bytes());
            assert!(fast(&node).is_none(), "{mantissa} {scale} {precision}");
        }
    }
}
