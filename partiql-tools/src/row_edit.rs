//! Changes one value of an encoded row, for `UPDATE`.
//!
//! A tuple and a list start with a count and hold no byte length, so a change copies the new
//! value's bytes into the row and updates at most one count. The rest of the row keeps its bytes.

use std::ops::Range;

use partiql_logical::{UpdateStep, UpdateTarget};
use partiql_value::BindingsName;

use crate::row_codec::{
    take_array, take_byte, take_str, DeserializeError, MAX_CONTAINER_ELEMENTS, MAX_FIELDS_PER_ROW,
    MAX_NAME_LEN_BYTES, MAX_RECURSION_DEPTH, TAG_BAG, TAG_BOOL, TAG_BYTES, TAG_DATE, TAG_DECIMAL,
    TAG_FLOAT, TAG_GRAPH, TAG_INTEGER, TAG_JSON, TAG_LIST, TAG_MISSING, TAG_NULL, TAG_STRING,
    TAG_TIME, TAG_TIMESTAMP, TAG_TUPLE,
};

/// The bytes of a container's tag and count.
const CONTAINER_HEADER: usize = 5;

/// Why a row cannot be changed.
#[derive(Debug)]
pub(crate) enum EditError {
    /// The row has no place for the target: why, without its data.
    Target(String),
    Corrupt(DeserializeError),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditError::Target(why) => write!(f, "{why}"),
            EditError::Corrupt(e) => write!(f, "row decode failed: {e}"),
        }
    }
}

impl From<DeserializeError> for EditError {
    fn from(e: DeserializeError) -> Self {
        EditError::Corrupt(e)
    }
}

/// Sets the value at `target` in `row` to the encoded `value`, or to MISSING if it is `None`. MISSING
/// removes an attribute, since a tuple has no attribute whose value is MISSING, and stays as an
/// element of a list.
///
/// If several attributes match a name, the first is changed, or stepped into. MISSING removes them
/// all, so that the name is MISSING when it is read again.
///
/// An attribute that the last step names and the tuple does not have goes to its end, and so does
/// an element whose index is the list's length. Every other step must name a value of the row.
pub(crate) fn set_value(
    row: &mut Vec<u8>,
    target: &UpdateTarget,
    value: Option<&[u8]>,
) -> Result<(), EditError> {
    let first = UpdateStep::Key(target.attribute.clone());
    let steps: Vec<&UpdateStep> = std::iter::once(&first).chain(&target.steps).collect();
    let (last, inner) = steps.split_last().expect("the attribute is a step");
    // Where the container that the next step is in starts
    let mut at = 0;
    for (i, step) in inner.iter().enumerate() {
        at = match find(row, at, step, &|| place(target, i))? {
            Found::Values(values) => values[0].value.start,
            Found::End(_) => {
                return Err(EditError::Target(format!(
                    "{} is absent, so {target} cannot be set{}",
                    place(target, i + 1),
                    if i == 0 {
                        "; a SET target starts with an attribute, not with the table or its alias"
                    } else {
                        ""
                    }
                )))
            }
        };
    }
    let container = at;
    let missing = [TAG_MISSING];
    match (
        find(row, container, last, &|| place(target, inner.len()))?,
        last,
    ) {
        (Found::Values(places), UpdateStep::Key(_)) if value.is_none() => {
            for place in places.iter().rev() {
                row.drain(place.start..place.value.end);
            }
            add_to_count(row, container, -(places.len() as i64), target)?;
        }
        (Found::Values(places), _) => {
            row.splice(
                places[0].value.clone(),
                value.unwrap_or(&missing).iter().copied(),
            );
        }
        (Found::End(_), UpdateStep::Key(_)) if value.is_none() => return Ok(()),
        (Found::End(end), step) => {
            let mut added = vec![];
            if let UpdateStep::Key(name) = step {
                let (BindingsName::CaseSensitive(name) | BindingsName::CaseInsensitive(name)) =
                    name
                else {
                    return Err(EditError::Target(format!("{target} cannot be added")));
                };
                if name.len() > MAX_NAME_LEN_BYTES as usize {
                    return Err(EditError::Target(format!(
                        "a name of {} bytes is longer than an attribute's name can be, \
                         {MAX_NAME_LEN_BYTES} bytes",
                        name.len()
                    )));
                }
                added.extend_from_slice(&(name.len() as u32).to_le_bytes());
                added.extend_from_slice(name.as_bytes());
            }
            added.extend_from_slice(value.unwrap_or(&missing));
            row.splice(end..end, added);
            add_to_count(row, container, 1, target)?;
        }
    }
    // The value may nest deeper in its place than it did alone
    let mut cursor = 0;
    skip_value(row, &mut cursor, 0)?;
    Ok(())
}

/// The position of the row to change, and the encoded value of each target, `None` for MISSING.
type RowChanges<'a> = (u64, Vec<Option<&'a [u8]>>);

/// The columns of a row that `UPDATE`'s query made, by number.
pub(crate) fn read_changes(
    encoded: &[u8],
    targets: usize,
) -> Result<RowChanges<'_>, DeserializeError> {
    let mut values = vec![None; targets + 1];
    let mut cursor = 0;
    let bad = || DeserializeError::Unsupported("a row of an UPDATE's query".to_string());
    if take_byte(encoded, &mut cursor)? != TAG_TUPLE {
        return Err(bad());
    }
    for _ in 0..take_u32(encoded, &mut cursor)? {
        let len = take_u32(encoded, &mut cursor)?;
        let column = take_str(encoded, &mut cursor, len)?;
        let start = cursor;
        skip_value(encoded, &mut cursor, 0)?;
        let column = column.parse::<usize>().map_err(|_| bad())?;
        *values.get_mut(column).ok_or_else(bad)? = Some(&encoded[start..cursor]);
    }
    let position = values.remove(0).ok_or_else(bad)?;
    Ok((read_position(position)?, values))
}

/// The position of a row, which is all that a row of a `DELETE`'s query is.
pub(crate) fn read_position(encoded: &[u8]) -> Result<u64, DeserializeError> {
    let mut cursor = 0;
    if take_byte(encoded, &mut cursor)? == TAG_INTEGER {
        if let Ok(position) = u64::try_from(i64::from_le_bytes(take_array(encoded, &mut cursor)?)) {
            return Ok(position);
        }
    }
    Err(DeserializeError::Unsupported("a row position".to_string()))
}

/// A value of a container, and where its attribute starts if it is a tuple's.
struct Place {
    start: usize,
    value: Range<usize>,
}

enum Found {
    /// The values that the step names, in order. A tuple can have several of a name.
    Values(Vec<Place>),
    /// None. A new one goes here.
    End(usize),
}

/// What `step` names in the container at byte `at` of `row`. `container` names it for an error.
fn find(
    row: &[u8],
    at: usize,
    step: &UpdateStep,
    container: &dyn Fn() -> String,
) -> Result<Found, EditError> {
    let mut cursor = at;
    let tag = take_byte(row, &mut cursor)?;
    let mut places = vec![];
    match step {
        UpdateStep::Key(name) => {
            if tag != TAG_TUPLE {
                let why = format!("{} is {}, not a tuple", container(), kind(tag));
                return Err(EditError::Target(why));
            }
            let matcher = name.matcher();
            for _ in 0..take_u32(row, &mut cursor)? {
                let start = cursor;
                let len = take_u32(row, &mut cursor)?;
                let matches = matcher.matches(take_str(row, &mut cursor, len)?);
                let value = cursor;
                skip_value(row, &mut cursor, 0)?;
                if matches {
                    let value = value..cursor;
                    places.push(Place { start, value });
                }
            }
        }
        UpdateStep::Index(index) => {
            if tag != TAG_LIST {
                let why = format!("{} is {}, not a list", container(), kind(tag));
                return Err(EditError::Target(why));
            }
            let count = u64::from(take_u32(row, &mut cursor)?);
            if *index > count {
                return Err(EditError::Target(format!(
                    "index {index} is past the end of {}, a list of {count} elements",
                    container()
                )));
            }
            for _ in 0..*index {
                skip_value(row, &mut cursor, 0)?;
            }
            if *index < count {
                let start = cursor;
                skip_value(row, &mut cursor, 0)?;
                let value = start..cursor;
                places.push(Place { start, value });
            }
        }
        _ => return Err(EditError::Target("a SET target has an unknown step".into())),
    }
    Ok(match places.is_empty() {
        true => Found::End(cursor),
        false => Found::Values(places),
    })
}

fn add_to_count(
    row: &mut [u8],
    container: usize,
    change: i64,
    target: &UpdateTarget,
) -> Result<(), EditError> {
    let max = match row[container] {
        TAG_TUPLE => MAX_FIELDS_PER_ROW,
        _ => MAX_CONTAINER_ELEMENTS,
    };
    let count = take_u32(row, &mut (container + 1))?;
    let count = u32::try_from(i64::from(count) + change).unwrap_or(u32::MAX);
    if count > max && change > 0 {
        let why =
            format!("{target} cannot be added: its tuple or list may have at most {max} values");
        return Err(EditError::Target(why));
    }
    row[container + 1..container + CONTAINER_HEADER].copy_from_slice(&count.to_le_bytes());
    Ok(())
}

/// The first `steps` steps of `target`, its attribute counted, for an error.
fn place(target: &UpdateTarget, steps: usize) -> String {
    match steps.checked_sub(1) {
        None => "a row".to_string(),
        Some(inner) => UpdateTarget {
            attribute: target.attribute.clone(),
            steps: target.steps[..inner].to_vec(),
        }
        .to_string(),
    }
}

/// What a value with `tag` is, for an error.
fn kind(tag: u8) -> &'static str {
    match tag {
        TAG_NULL => "NULL",
        TAG_MISSING => "MISSING",
        TAG_TUPLE => "a tuple",
        TAG_LIST => "a list",
        TAG_BAG => "a bag",
        TAG_GRAPH => "a graph",
        TAG_JSON => "a value of type JSON",
        _ => "a scalar",
    }
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, DeserializeError> {
    Ok(u32::from_le_bytes(take_array(bytes, cursor)?))
}

/// Moves `cursor` past `len` bytes.
fn skip(bytes: &[u8], cursor: &mut usize, len: usize) -> Result<(), DeserializeError> {
    let end = cursor.checked_add(len).ok_or(DeserializeError::Truncated)?;
    if end > bytes.len() {
        return Err(DeserializeError::Truncated);
    }
    *cursor = end;
    Ok(())
}

/// Moves `cursor` past the value at it, which is inside `depth` containers.
fn skip_value(bytes: &[u8], cursor: &mut usize, depth: u32) -> Result<(), DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    match take_byte(bytes, cursor)? {
        TAG_NULL | TAG_MISSING => Ok(()),
        TAG_BOOL => skip(bytes, cursor, 1),
        TAG_DATE => skip(bytes, cursor, 4),
        TAG_INTEGER | TAG_FLOAT => skip(bytes, cursor, 8),
        TAG_TIME | TAG_TIMESTAMP => skip(bytes, cursor, 11),
        TAG_DECIMAL => skip(bytes, cursor, 20),
        TAG_STRING | TAG_BYTES | TAG_JSON => {
            let len = take_u32(bytes, cursor)?;
            skip(bytes, cursor, len as usize)
        }
        TAG_TUPLE => {
            for _ in 0..take_u32(bytes, cursor)? {
                let len = take_u32(bytes, cursor)?;
                skip(bytes, cursor, len as usize)?;
                skip_value(bytes, cursor, depth + 1)?;
            }
            Ok(())
        }
        TAG_LIST | TAG_BAG => {
            for _ in 0..take_u32(bytes, cursor)? {
                skip_value(bytes, cursor, depth + 1)?;
            }
            Ok(())
        }
        TAG_GRAPH => skip_graph(bytes, cursor, depth),
        tag => Err(DeserializeError::UnknownTag(tag)),
    }
}

/// Moves `cursor` past a graph's payload, whose layout `graph_codec` describes.
fn skip_graph(bytes: &[u8], cursor: &mut usize, depth: u32) -> Result<(), DeserializeError> {
    let nodes = take_u32(bytes, cursor)?;
    let edges = take_u32(bytes, cursor)?;
    for _ in 0..take_u32(bytes, cursor)? {
        let len = take_u32(bytes, cursor)?;
        skip(bytes, cursor, len as usize)?;
    }
    for element in 0..u64::from(nodes) + u64::from(edges) {
        let id = take_u32(bytes, cursor)?;
        skip(bytes, cursor, id as usize)?;
        let labels = take_u32(bytes, cursor)?;
        skip(bytes, cursor, labels as usize * size_of::<u32>())?;
        if take_byte(bytes, cursor)? != 0 {
            skip_value(bytes, cursor, depth + 1)?;
        }
        if element >= u64::from(nodes) {
            // The direction and the two ends
            skip(bytes, cursor, 1 + 2 * size_of::<u32>())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Vec<u8> {
        [&(s.len() as u32).to_le_bytes(), s.as_bytes()].concat()
    }

    fn int(i: i64) -> Vec<u8> {
        [&[TAG_INTEGER][..], &i.to_le_bytes()].concat()
    }

    fn list(elements: &[Vec<u8>]) -> Vec<u8> {
        let count = (elements.len() as u32).to_le_bytes();
        [&[TAG_LIST][..], &count, &elements.concat()].concat()
    }

    fn tuple(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let count = (fields.len() as u32).to_le_bytes();
        let fields: Vec<_> = fields
            .iter()
            .map(|(k, v)| [text(k), v.clone()].concat())
            .collect();
        [&[TAG_TUPLE][..], &count, &fields.concat()].concat()
    }

    /// `depth` lists, one in the other.
    fn nested(depth: u32) -> Vec<u8> {
        (0..depth).fold(int(1), |inner, _| list(&[inner]))
    }

    fn target(attribute: &str, steps: Vec<UpdateStep>) -> UpdateTarget {
        let attribute = BindingsName::CaseInsensitive(attribute.to_string().into());
        UpdateTarget { attribute, steps }
    }

    fn set(row: &[u8], at: &UpdateTarget, value: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut changed = row.to_vec();
        set_value(&mut changed, at, value).map_err(|e| e.to_string())?;
        Ok(changed)
    }

    /// One value of each type, with the bytes after its tag.
    fn every_type() -> Vec<(&'static str, Vec<u8>)> {
        let u32s = |ns: &[u32]| ns.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>();
        let sized = |tag: u8, len: usize| [vec![tag], vec![7; len]].concat();
        let string = |tag: u8| [vec![tag], text("ab")].concat();
        let mut bag = list(&[int(1), int(2)]);
        bag[0] = TAG_BAG;
        // A node with a label and a payload, and an edge from it to itself
        let graph = [
            vec![TAG_GRAPH],
            u32s(&[1, 1, 1]),
            text("L"),
            text("n"),
            u32s(&[1, 0]),
            vec![1],
            tuple(&[("k", int(1))]),
            text("e"),
            u32s(&[0]),
            vec![0, 0],
            u32s(&[0, 0]),
        ];
        vec![
            ("null", vec![TAG_NULL]),
            ("bool", sized(TAG_BOOL, 1)),
            ("integer", int(1)),
            ("float", sized(TAG_FLOAT, 8)),
            ("decimal", sized(TAG_DECIMAL, 20)),
            ("string", string(TAG_STRING)),
            ("bytes", string(TAG_BYTES)),
            ("json", string(TAG_JSON)),
            ("date", sized(TAG_DATE, 4)),
            ("time", sized(TAG_TIME, 11)),
            ("timestamp", sized(TAG_TIMESTAMP, 11)),
            ("list", list(&[int(1), vec![TAG_MISSING]])),
            ("bag", bag),
            ("tuple", tuple(&[("a", int(1)), ("b", list(&[]))])),
            ("graph", graph.concat()),
        ]
    }

    #[test]
    fn a_change_steps_over_every_type() {
        let fields = every_type();
        let row = tuple(&fields);
        for (i, (name, _)) in fields.iter().enumerate() {
            let mut expected = fields.clone();
            expected[i].1 = int(5);
            let at = target(name, vec![]);
            assert_eq!(
                set(&row, &at, Some(&int(5))),
                Ok(tuple(&expected)),
                "{name}"
            );
            expected.remove(i);
            assert_eq!(set(&row, &at, None), Ok(tuple(&expected)), "{name}");
        }
        let mut added = fields;
        added.push(("New", int(5)));
        let at = target("New", vec![]);
        assert_eq!(set(&row, &at, Some(&int(5))), Ok(tuple(&added)));
    }

    #[test]
    fn a_damaged_row_is_an_error() {
        let row = tuple(&every_type());
        let at = target("new", vec![]);
        for len in 0..row.len() {
            set(&row[..len], &at, Some(&int(5))).unwrap_err();
        }
        let unknown = tuple(&[("a", vec![0xEE])]);
        set(&unknown, &at, Some(&int(5))).unwrap_err();
    }

    #[test]
    fn a_change_keeps_the_limits_of_a_row() {
        let names: Vec<String> = (0..MAX_FIELDS_PER_ROW).map(|i| format!("f{i}")).collect();
        let fields: Vec<_> = names.iter().map(|n| (n.as_str(), int(0))).collect();
        let full = tuple(&fields);
        let new = target("new", vec![]);
        let error = set(&full, &new, Some(&int(1))).unwrap_err();
        assert!(error.contains("at most 1024 values"), "{error}");
        let less = set(&full, &target("f3", vec![]), None).unwrap();
        set(&less, &new, Some(&int(1))).unwrap();

        let elements = vec![vec![TAG_NULL]; MAX_CONTAINER_ELEMENTS as usize];
        let full = tuple(&[("l", list(&elements))]);
        let at = |i| target("l", vec![UpdateStep::Index(i)]);
        let end = u64::from(MAX_CONTAINER_ELEMENTS);
        let error = set(&full, &at(end), Some(&int(1))).unwrap_err();
        assert!(error.contains("at most 65536 values"), "{error}");
        set(&full, &at(end - 1), Some(&int(1))).unwrap();
    }

    #[test]
    fn an_added_name_keeps_the_limit_of_a_name() {
        let row = tuple(&[]);
        let named = |len: usize| {
            let steps = vec![];
            let attribute = BindingsName::CaseSensitive("x".repeat(len).into());
            UpdateTarget { attribute, steps }
        };
        let longest = MAX_NAME_LEN_BYTES as usize;
        let changed = set(&row, &named(longest), Some(&int(1))).expect("the longest name");
        assert_eq!(changed, tuple(&[(&"x".repeat(longest), int(1))]));
        let error = set(&row, &named(longest + 1), Some(&int(1))).expect_err("a longer name");
        assert!(error.contains("1048577 bytes is longer"), "{error}");
    }

    #[test]
    fn several_attributes_can_match_a_name() {
        let row = tuple(&[("a", int(1)), ("b", int(2)), ("A", int(3))]);
        let unquoted = UpdateTarget {
            attribute: BindingsName::CaseInsensitive("a".into()),
            steps: vec![],
        };
        let changed = tuple(&[("a", int(9)), ("b", int(2)), ("A", int(3))]);
        assert_eq!(set(&row, &unquoted, Some(&int(9))), Ok(changed));
        assert_eq!(set(&row, &unquoted, None), Ok(tuple(&[("b", int(2))])));
    }

    /// A value within the depth limit can pass it in its place.
    #[test]
    fn a_value_too_deep_in_its_place_is_an_error() {
        let row = tuple(&[("l", nested(100))]);
        let at = target("l", vec![UpdateStep::Index(0); 100]);
        // The row's tuple and the 100 lists are around it
        set(&row, &at, Some(&nested(MAX_RECURSION_DEPTH - 101))).unwrap();
        let error = set(&row, &at, Some(&nested(MAX_RECURSION_DEPTH - 100))).unwrap_err();
        assert!(error.contains("row decode failed"), "{error}");
    }
}
