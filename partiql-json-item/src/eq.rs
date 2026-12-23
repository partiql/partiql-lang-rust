//! `Eq`, `Hash` and `Ord` on SQL/JSON items.
//!
//! Two items are equal by PLK's matcher rule (`runner/util/ResultMatch.kt:98-138`): the same kind, objects as
//! multisets of members that count repeated keys, arrays in order, and scalars by type and value. A DECIMAL is
//! compared by value and scale, so `10.5` is not `10.50`, and its declared precision is ignored. A datetime is
//! compared by every field, offset included.
//!
//! `Ord` is the canonical order, which `==` agrees with:
//! 1. The kind: SQL/JSON null, then a scalar, then an array, then an object, as PLK's `JsonKind` numbers them.
//! 2. Two scalars: the tag, then the value's bytes on the tape, precision left out. Inside a tag this is not a
//!    numeric order, and nothing needs it to be: SQL refuses to compare values of type JSON.
//! 3. Two arrays: element by element, then the count.
//! 4. Two objects: each object's members sorted by key bytes and then value, compared member by member, then the
//!    count.
//!
//! No walk recurses. Sorting members inside every comparison would be quadratic in nodes, so an item with an
//! object of two or more members is compared by ranks, level by level, as `partiql-value`'s `forest.rs` does for
//! bags.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;
use std::{mem, ptr};

use crate::item::JsonItem;
use crate::tape::{is_container, node_len, scalar_parts, TAG_NULL, TAG_OBJECT};
use crate::view::JsonView;
use crate::walk::{Token, Walker};
use crate::MAX_DEPTH;

/// The fingerprint key, drawn once per process, so that colliding objects can't be prepared in advance.
fn hasher() -> DefaultHasher {
    static STATE: OnceLock<RandomState> = OnceLock::new();
    STATE.get_or_init(RandomState::new).build_hasher()
}

fn scalar_fingerprint(node: &[u8]) -> u64 {
    let mut h = hasher();
    match node.first() {
        Some(&TAG_NULL) | None => h.write_u8(0),
        Some(&tag) => {
            let (a, b) = scalar_parts(node);
            h.write_u8(1);
            h.write_u8(tag);
            h.write(a);
            h.write(b);
        }
    }
    h.finish()
}

enum FpFrame<'a> {
    Array {
        key: Option<&'a [u8]>,
        hasher: DefaultHasher,
    },
    Object {
        key: Option<&'a [u8]>,
        count: u32,
        sum: u64,
    },
}

/// The item's fingerprint, and whether it holds an object of two or more members.
///
/// Null is `H(0)`, a scalar `H(1, tag, value bytes)`, an array `H(2, count, the element fingerprints in order)`,
/// and an object `H(3, count, the wrapping sum of H(key, value fingerprint))`. The sum ignores member order and
/// counts repeats.
fn fingerprint(node: &[u8]) -> (u64, bool) {
    let mut stack: Vec<FpFrame<'_>> = Vec::new();
    let mut root = 0u64;
    let mut wide_object = false;

    fn deliver(stack: &mut [FpFrame<'_>], root: &mut u64, key: Option<&[u8]>, fp: u64) {
        match stack.last_mut() {
            None => *root = fp,
            Some(FpFrame::Array { hasher, .. }) => hasher.write_u64(fp),
            Some(FpFrame::Object { sum, .. }) => {
                let mut h = hasher();
                let k = key.unwrap_or(&[]);
                h.write_usize(k.len());
                h.write(k);
                h.write_u64(fp);
                *sum = sum.wrapping_add(h.finish());
            }
        }
    }

    for token in Walker::new(node) {
        match token {
            Token::Scalar { key, node } => {
                deliver(&mut stack, &mut root, key, scalar_fingerprint(node))
            }
            Token::Begin {
                key, tag, count, ..
            } if tag == TAG_OBJECT => {
                wide_object |= count >= 2;
                stack.push(FpFrame::Object { key, count, sum: 0 });
            }
            Token::Begin { key, count, .. } => {
                let mut h = hasher();
                h.write_u8(2);
                h.write_u32(count);
                stack.push(FpFrame::Array { key, hasher: h });
            }
            Token::End => {
                let (key, fp) = match stack.pop() {
                    Some(FpFrame::Array { key, hasher }) => (key, hasher.finish()),
                    Some(FpFrame::Object { key, count, sum }) => {
                        let mut h = hasher();
                        h.write_u8(3);
                        h.write_u32(count);
                        h.write_u64(sum);
                        (key, h.finish())
                    }
                    None => continue,
                };
                deliver(&mut stack, &mut root, key, fp);
            }
        }
    }
    (root, wide_object)
}

/// A scalar token's parts that the order reads: its tag and value bytes.
fn scalar_key(node: &[u8]) -> (u8, (&[u8], &[u8])) {
    (node.first().copied().unwrap_or(0), scalar_parts(node))
}

/// One step of the lockstep walk. An end sorts first, because a container that ends first is a prefix of the
/// other. Otherwise the member key, the tag, and a scalar's value bytes, in that order.
type TokenParts<'a> = (Option<&'a [u8]>, u8, (&'a [u8], &'a [u8]));

fn token_parts(t: Token<'_>) -> TokenParts<'_> {
    match t {
        Token::Begin { key, tag, .. } => (key, tag, (&[], &[])),
        Token::Scalar { key, node } => {
            let (tag, value) = scalar_key(node);
            (key, tag, value)
        }
        Token::End => (None, 0, (&[], &[])),
    }
}

fn token_cmp(x: Token<'_>, y: Token<'_>) -> Ordering {
    let parts = token_parts;
    match (x, y) {
        (Token::End, Token::End) => Ordering::Equal,
        (Token::End, _) => Ordering::Less,
        (_, Token::End) => Ordering::Greater,
        _ => parts(x).cmp(&parts(y)),
    }
}

/// The order when no object has two or more members, so the order of members never matters. O(depth) memory.
fn lockstep_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let mut wa = Walker::new(a);
    let mut wb = Walker::new(b);
    loop {
        match (wa.next(), wb.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match token_cmp(x, y) {
                Ordering::Equal => {}
                ord => return ord,
            },
        }
    }
}

/// Whether the item holds an object of two or more members.
fn has_wide_object(node: &[u8]) -> bool {
    Walker::new(node)
        .any(|t| matches!(t, Token::Begin { tag, count, .. } if tag == TAG_OBJECT && count >= 2))
}

/// The most bytes per node that the rank path allocates, a test checks.
#[cfg(test)]
const RANK_BYTES_PER_NODE: usize = 32;

/// What the rank path did, for the tests: how many keys it compared and how many bytes it allocated.
#[derive(Default)]
struct RankStats {
    compares: u64,
    bytes: usize,
}

/// The nodes of two items, as flat arrays of `u32`, so that each node costs 29 bytes.
///
/// Nodes are numbered in pre-order, the first item's from 0 and the second's from `split`. A node is the
/// position where it starts on its own tape and the position where its member key starts (its own start when it
/// is not a member), so its key is the bytes between the two.
struct Ranks<'a> {
    a: &'a [u8],
    b: &'a [u8],
    split: usize,
    node: Vec<u32>,
    key: Vec<u32>,
    /// Node i's children are `children[child_start[i]..child_start[i + 1]]`.
    child_start: Vec<u32>,
    children: Vec<u32>,
    rank: Vec<u32>,
}

impl<'a> Ranks<'a> {
    fn tape(&self, i: usize) -> &'a [u8] {
        if i < self.split {
            self.a
        } else {
            self.b
        }
    }

    fn node_bytes(&self, i: usize) -> &'a [u8] {
        let tape = self.tape(i);
        let rest = tape.get(self.node[i] as usize..).unwrap_or(&[]);
        match node_len(rest) {
            Some(len) => &rest[..len],
            None => rest,
        }
    }

    fn key_bytes(&self, i: usize) -> &'a [u8] {
        self.tape(i)
            .get(self.key[i] as usize..self.node[i] as usize)
            .unwrap_or(&[])
    }

    fn kids(&self, i: usize) -> &[u32] {
        let range = self.child_start[i] as usize..self.child_start[i + 1] as usize;
        self.children.get(range).unwrap_or(&[])
    }

    /// A child as its parent's key sees it: the member key and the child's rank.
    fn child_key(&self, c: u32) -> (&'a [u8], u32) {
        (self.key_bytes(c as usize), self.rank[c as usize])
    }

    /// Compares two nodes of one level. Their children's ranks are final, and an object's children are sorted.
    fn node_cmp(&self, x: usize, y: usize) -> Ordering {
        let (nx, ny) = (self.node_bytes(x), self.node_bytes(y));
        let (tx, ty) = (nx.first().copied(), ny.first().copied());
        if tx != ty {
            return tx.cmp(&ty);
        }
        if !tx.is_some_and(is_container) {
            return scalar_parts(nx).cmp(&scalar_parts(ny));
        }
        let (kx, ky) = (self.kids(x), self.kids(y));
        for (&cx, &cy) in kx.iter().zip(ky) {
            match self.child_key(cx).cmp(&self.child_key(cy)) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        kx.len().cmp(&ky.len())
    }
}

fn offset_in(base: &[u8], part: &[u8]) -> u32 {
    // `part` is a sub-slice of `base`, so the difference of the addresses is its offset. The caller checked that
    // every offset in `base` fits in a `u32`.
    (part.as_ptr() as usize - base.as_ptr() as usize) as u32
}

fn count_nodes(node: &[u8]) -> usize {
    Walker::new(node)
        .filter(|t| !matches!(t, Token::End))
        .count()
}

const _: () = assert!(
    crate::MAX_DEPTH <= u8::MAX as usize,
    "`collect` keeps a depth in a u8"
);

/// Appends the nodes of one item: their positions, their depths and their parents.
fn collect(tape: &[u8], r: &mut Ranks<'_>, depth: &mut Vec<u8>, parent: &mut Vec<u32>) {
    let mut open: Vec<u32> = Vec::new();
    for token in Walker::new(tape) {
        let (key, at, is_open) = match token {
            Token::End => {
                open.pop();
                continue;
            }
            Token::Begin { key, at, .. } => (key, at as u32, true),
            Token::Scalar { key, node } => (key, offset_in(tape, node), false),
        };
        let idx = r.node.len() as u32;
        r.node.push(at);
        r.key.push(key.map_or(at, |k| offset_in(tape, k)));
        // A walk holds at most MAX_DEPTH frames, which fits.
        depth.push(open.len().min(u8::MAX as usize) as u8);
        parent.push(open.last().copied().unwrap_or(u32::MAX));
        if is_open {
            open.push(idx);
        }
    }
}

/// The order by ranks, level by level from the deepest. In each level, every object's children are sorted by key
/// and rank, the level's nodes are sorted with [`Ranks::node_cmp`], and equal nodes get equal ranks. Children are
/// always one level deeper, so their ranks are final when their parent is ranked, and ranks order nodes as the
/// canonical order does. O(B log n) for B bytes and n nodes, with no recursion, and 29 bytes per node, which a
/// test holds under 32.
fn rank_cmp(a: &[u8], b: &[u8], stats: &mut RankStats) -> Ordering {
    if u32::try_from(a.len()).is_err() || u32::try_from(b.len()).is_err() {
        // A valid item is at most MAX_TAPE_BYTES. Only bytes that were never validated get here.
        return a.cmp(b);
    }
    let (na, nb) = (count_nodes(a), count_nodes(b));
    let n = na + nb;
    if na == 0 || nb == 0 {
        return na.cmp(&nb);
    }
    let mut r = Ranks {
        a,
        b,
        split: na,
        node: Vec::with_capacity(n),
        key: Vec::with_capacity(n),
        child_start: vec![0; n + 1],
        children: vec![0; n],
        rank: vec![0; n],
    };
    let mut depth: Vec<u8> = Vec::with_capacity(n);
    let mut parent: Vec<u32> = Vec::with_capacity(n);
    collect(a, &mut r, &mut depth, &mut parent);
    collect(b, &mut r, &mut depth, &mut parent);

    // Children of each node, in order, as one flat list.
    for &p in &parent {
        if p != u32::MAX {
            r.child_start[p as usize + 1] += 1;
        }
    }
    for i in 0..n {
        r.child_start[i + 1] += r.child_start[i];
    }
    // `rank` is free until the levels are ranked, so it holds each node's next child slot.
    r.rank[..n].copy_from_slice(&r.child_start[..n]);
    for (i, &p) in parent.iter().enumerate() {
        if p != u32::MAX {
            let slot = &mut r.rank[p as usize];
            r.children[*slot as usize] = i as u32;
            *slot += 1;
        }
    }
    let parent_bytes = parent.capacity() * 4;
    drop(parent);

    // Nodes by depth, by counting.
    let mut level_start = [0u32; MAX_DEPTH + 2];
    for &d in &depth {
        level_start[d as usize + 1] += 1;
    }
    for d in 0..=MAX_DEPTH {
        level_start[d + 1] += level_start[d];
    }
    let mut order = vec![0u32; n];
    let mut fill = level_start;
    for (i, &d) in depth.iter().enumerate() {
        order[fill[d as usize] as usize] = i as u32;
        fill[d as usize] += 1;
    }
    stats.bytes = r.node.capacity() * 4
        + r.key.capacity() * 4
        + r.child_start.capacity() * 4
        + r.children.capacity() * 4
        + r.rank.capacity() * 4
        + depth.capacity()
        + parent_bytes
        + order.capacity() * 4;
    drop(depth);

    let compares = Cell::new(0u64);
    // Only a test reads the count.
    let count = || {
        if cfg!(test) {
            compares.set(compares.get() + 1);
        }
    };
    for d in (0..=MAX_DEPTH).rev() {
        let level = &mut order[level_start[d] as usize..level_start[d + 1] as usize];
        if level.is_empty() {
            continue;
        }
        // Sort each object's children by key and rank. The children's ranks are final.
        let mut children = mem::take(&mut r.children);
        for &i in level.iter() {
            let i = i as usize;
            if r.node_bytes(i).first() == Some(&TAG_OBJECT) {
                let range = r.child_start[i] as usize..r.child_start[i + 1] as usize;
                if let Some(kids) = children.get_mut(range) {
                    kids.sort_unstable_by(|&x, &y| {
                        count();
                        r.child_key(x).cmp(&r.child_key(y))
                    });
                }
            }
        }
        r.children = children;

        level.sort_unstable_by(|&x, &y| {
            count();
            r.node_cmp(x as usize, y as usize)
        });
        let mut next = 0u32;
        for j in 0..level.len() {
            if j > 0 {
                count();
                if r.node_cmp(level[j - 1] as usize, level[j] as usize) != Ordering::Equal {
                    next += 1;
                }
            }
            r.rank[level[j] as usize] = next;
        }
    }
    stats.compares = compares.get();
    r.rank[0].cmp(&r.rank[na])
}

pub(crate) fn json_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        // Reordering members keeps every length, and the precision field has a fixed size.
        return false;
    }
    if ptr::eq(a, b) || a == b {
        return true;
    }
    let (fa, wide_a) = fingerprint(a);
    let (fb, wide_b) = fingerprint(b);
    if fa != fb {
        return false;
    }
    if !wide_a && !wide_b {
        lockstep_cmp(a, b) == Ordering::Equal
    } else {
        rank_cmp(a, b, &mut RankStats::default()) == Ordering::Equal
    }
}

pub(crate) fn json_cmp(a: &[u8], b: &[u8]) -> Ordering {
    if ptr::eq(a, b) || a == b {
        return Ordering::Equal;
    }
    if !has_wide_object(a) && !has_wide_object(b) {
        lockstep_cmp(a, b)
    } else {
        rank_cmp(a, b, &mut RankStats::default())
    }
}

impl PartialEq for JsonView<'_> {
    fn eq(&self, other: &Self) -> bool {
        json_eq(self.as_bytes(), other.as_bytes())
    }
}

impl Eq for JsonView<'_> {}

impl PartialOrd for JsonView<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The canonical order (see the crate docs). It is not an SQL order.
impl Ord for JsonView<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        json_cmp(self.as_bytes(), other.as_bytes())
    }
}

impl Hash for JsonView<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(fingerprint(self.as_bytes()).0);
    }
}

impl PartialEq for JsonItem {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

impl Eq for JsonItem {}

impl PartialOrd for JsonItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The canonical order (see the crate docs). It is not an SQL order.
impl Ord for JsonItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.view().cmp(&other.view())
    }
}

impl Hash for JsonItem {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.view().hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BuildError, JsonBuilder};

    fn object(members: &[(&str, i32)]) -> JsonItem {
        let mut b = JsonBuilder::new();
        b.begin_object().unwrap();
        for (k, v) in members {
            b.key(k).unwrap();
            b.int(*v).unwrap();
        }
        b.end().unwrap();
        b.finish().unwrap()
    }

    fn build(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> JsonItem {
        let mut b = JsonBuilder::new();
        f(&mut b).unwrap();
        b.finish().unwrap()
    }

    fn bytes(i: &JsonItem) -> &[u8] {
        i.view().as_bytes()
    }

    fn rank_eq(a: &JsonItem, b: &JsonItem) -> bool {
        rank_cmp(bytes(a), bytes(b), &mut RankStats::default()) == Ordering::Equal
    }

    /// The fingerprint usually settles inequality first, so the two slow paths are checked on their own.
    #[test]
    fn slow_paths_without_the_fingerprint() {
        let pairs = [
            (
                object(&[("a", 1), ("b", 2)]),
                object(&[("b", 2), ("a", 1)]),
                true,
            ),
            (
                object(&[("a", 1), ("a", 1), ("b", 2)]),
                object(&[("a", 1), ("b", 2), ("b", 2)]),
                false,
            ),
            (
                object(&[("a", 1), ("b", 2)]),
                object(&[("a", 2), ("b", 1)]),
                false,
            ),
            (
                object(&[("a", 1), ("b", 2)]),
                object(&[("a", 1), ("c", 2)]),
                false,
            ),
        ];
        for (a, b, eq) in &pairs {
            assert_eq!(*eq, rank_eq(a, b), "{a} {b}");
        }
        let one = object(&[("a", 1)]);
        let other = object(&[("a", 2)]);
        assert_eq!(lockstep_cmp(bytes(&one), bytes(&one)), Ordering::Equal);
        assert_eq!(lockstep_cmp(bytes(&one), bytes(&other)), Ordering::Less);
        assert!(!rank_eq(&one, &other));
    }

    /// The two paths give the same order for items that both can compare.
    #[test]
    fn lockstep_and_rank_paths_agree() {
        let items = [
            object(&[]),
            object(&[("a", 1)]),
            object(&[("a", 2)]),
            object(&[("b", 0)]),
            build(|b| b.null()),
            build(|b| b.int(3)),
            build(|b| {
                b.begin_array()?;
                b.int(1)?;
                b.end()
            }),
            build(|b| {
                b.begin_array()?;
                b.int(1)?;
                b.int(1)?;
                b.end()
            }),
        ];
        let nested = [
            "[[1], 2]",
            "[[1, 2]]",
            "[[1], [2]]",
            "[[]]",
            "[[], 1]",
            "[1]",
            "[[[1]]]",
        ]
        .map(|text| {
            build(|b| {
                for c in text.chars() {
                    match c {
                        '[' => b.begin_array()?,
                        ']' => b.end()?,
                        _ => c.to_digit(10).map_or(Ok(()), |d| b.int(d as i32))?,
                    }
                }
                Ok(())
            })
        });
        let member = [1, 2].map(|n| {
            build(|b| {
                b.begin_object()?;
                b.key("a")?;
                b.begin_array()?;
                for _ in 0..n {
                    b.int(1)?;
                }
                b.end()?;
                b.end()
            })
        });
        let items: Vec<&JsonItem> = items.iter().chain(&nested).chain(&member).collect();
        for x in &items {
            for y in &items {
                assert_eq!(
                    lockstep_cmp(bytes(x), bytes(y)),
                    rank_cmp(bytes(x), bytes(y), &mut RankStats::default()),
                    "{x} {y}"
                );
            }
        }
    }

    /// A full binary tree of objects `{"k": t, "k": t'}`, `depth` levels deep, with distinct leaves. With `swap`,
    /// the members are swapped at every level.
    fn tree(b: &mut JsonBuilder, depth: u32, leaf: i32, swap: bool) -> Result<(), BuildError> {
        if depth == 0 {
            return b.int(leaf);
        }
        b.begin_object()?;
        let (x, y) = if swap { (1, 0) } else { (0, 1) };
        b.key("k")?;
        tree(b, depth - 1, 2 * leaf + x, swap)?;
        b.key("k")?;
        tree(b, depth - 1, 2 * leaf + y, swap)?;
        b.end()
    }

    /// The rank path's cost, as `forest.rs`'s `full_tree` test measures it: comparisons within `4 n (depth + 2)`
    /// for n nodes, where sorting inside every comparison would take about 4^depth, and at most
    /// `RANK_BYTES_PER_NODE` bytes per node.
    #[test]
    fn rank_path_cost() {
        const DEPTH: u32 = 14;
        let a = build(|b| tree(b, DEPTH, 0, false));
        let b = build(|b| tree(b, DEPTH, 0, true));
        assert_ne!(bytes(&a), bytes(&b));
        let mut stats = RankStats::default();
        assert_eq!(rank_cmp(bytes(&a), bytes(&b), &mut stats), Ordering::Equal);
        let n = (count_nodes(bytes(&a)) + count_nodes(bytes(&b))) as u64;
        assert_eq!(n, 2 * ((1 << (DEPTH + 1)) - 1));
        let bound = 4 * n * (u64::from(DEPTH) + 2);
        assert!(stats.compares <= bound, "{} > {bound}", stats.compares);
        assert!(
            stats.bytes <= RANK_BYTES_PER_NODE * n as usize,
            "{} bytes for {n} nodes",
            stats.bytes
        );
        let c = build(|b| tree(b, DEPTH, 1, false));
        assert_ne!(rank_cmp(bytes(&a), bytes(&c), &mut stats), Ordering::Equal);
    }

    /// `{'a': 1, 'b': [null, ...]}` against the same members reordered: the case that cost about 150 bytes per
    /// node before.
    #[test]
    fn rank_path_memory_on_tiny_nodes() {
        const N: usize = 10_000;
        let build = |a_first: bool| {
            build(|b| {
                b.begin_object()?;
                let a = |b: &mut JsonBuilder| -> Result<(), BuildError> {
                    b.key("a")?;
                    b.int(1)
                };
                if a_first {
                    a(b)?;
                }
                b.key("b")?;
                b.begin_array()?;
                for _ in 0..N {
                    b.null()?;
                }
                b.end()?;
                if !a_first {
                    a(b)?;
                }
                b.end()
            })
        };
        let (x, y) = (build(true), build(false));
        let mut stats = RankStats::default();
        assert_eq!(rank_cmp(bytes(&x), bytes(&y), &mut stats), Ordering::Equal);
        let n = count_nodes(bytes(&x)) + count_nodes(bytes(&y));
        assert!(
            stats.bytes <= RANK_BYTES_PER_NODE * n,
            "{} bytes for {n} nodes",
            stats.bytes
        );
        assert_eq!(x, y);
    }
}
