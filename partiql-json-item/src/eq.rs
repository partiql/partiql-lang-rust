//! `Eq` and `Hash` on SQL/JSON items.
//!
//! Two items are equal by PLK's matcher rule (`runner/util/ResultMatch.kt:98-138`): the same kind, objects as
//! multisets of members that count repeated keys, arrays in order, and scalars by type and value. A DECIMAL is
//! compared by value and scale, so `10.5` is not `10.50`, and its declared precision is ignored. A datetime is
//! compared by every field, offset included.
//!
//! Neither walk recurses. Sorting members inside every comparison would be quadratic in nodes, so an item with an
//! object of two or more members is compared by ranks, level by level, as `partiql-value`'s `forest.rs` does for
//! bags.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;

use crate::item::JsonItem;
use crate::tape::{scalar_parts, TAG_NULL, TAG_OBJECT};
use crate::view::JsonView;
use crate::walk::{Token, Walker};

/// The fingerprint key, drawn once per process, so that colliding objects can't be prepared in advance.
fn hasher() -> std::collections::hash_map::DefaultHasher {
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
        hasher: std::collections::hash_map::DefaultHasher,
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
            Token::Begin { key, tag, count } if tag == TAG_OBJECT => {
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

/// One token of the lockstep walk, with a scalar's precision field left out.
#[derive(PartialEq)]
struct StepKey<'a> {
    /// 0 for a container start, 1 for a scalar, 2 for an end.
    step: u8,
    key: Option<&'a [u8]>,
    count: u32,
    tag: u8,
    a: &'a [u8],
    b: &'a [u8],
}

fn step_key(t: Token<'_>) -> StepKey<'_> {
    match t {
        Token::Begin { key, tag, count } => StepKey {
            step: 0,
            key,
            count,
            tag,
            a: &[],
            b: &[],
        },
        Token::Scalar { key, node } => {
            let (a, b) = scalar_parts(node);
            StepKey {
                step: 1,
                key,
                count: 0,
                tag: node.first().copied().unwrap_or(0),
                a,
                b,
            }
        }
        Token::End => StepKey {
            step: 2,
            key: None,
            count: 0,
            tag: 0,
            a: &[],
            b: &[],
        },
    }
}

/// Equality when no object has two or more members, so the order of members never matters. O(depth) memory.
fn lockstep_eq(a: &[u8], b: &[u8]) -> bool {
    let mut wa = Walker::new(a);
    let mut wb = Walker::new(b);
    loop {
        match (wa.next(), wb.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if step_key(x) == step_key(y) => {}
            _ => return false,
        }
    }
}

struct Node<'a> {
    depth: usize,
    parent: u32,
    key: &'a [u8],
    tag: u8,
    a: &'a [u8],
    b: &'a [u8],
}

const NO_PARENT: u32 = u32::MAX;

fn collect_nodes<'a>(node: &'a [u8], nodes: &mut Vec<Node<'a>>) {
    let mut open: Vec<u32> = Vec::new();
    for token in Walker::new(node) {
        let (key, tag, a, b, is_container) = match token {
            Token::End => {
                open.pop();
                continue;
            }
            Token::Begin { key, tag, .. } => (key, tag, &[][..], &[][..], true),
            Token::Scalar { key, node } => {
                let (a, b) = scalar_parts(node);
                (key, node.first().copied().unwrap_or(0), a, b, false)
            }
        };
        let idx = nodes.len() as u32;
        nodes.push(Node {
            depth: open.len(),
            parent: open.last().copied().unwrap_or(NO_PARENT),
            key: key.unwrap_or(&[]),
            tag,
            a,
            b,
        });
        if is_container {
            open.push(idx);
        }
    }
}

/// A node's key for ranking. Tags order kinds as PLK's `JsonKind` does, so comparing keys compares items.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RankKey<'a> {
    tag: u8,
    a: &'a [u8],
    b: &'a [u8],
    /// The children as (key, rank) pairs: in order for an array, sorted for an object.
    children: Vec<(&'a [u8], u32)>,
}

/// Equality by ranks, level by level from the deepest. Each node gets a key made of its own bytes and its
/// children's ranks, the keys of a level are sorted, and equal keys get equal ranks. Children are always one
/// level deeper, so their ranks are final when their parent is ranked. O(B log n) for B bytes and n nodes.
fn rank_eq(a: &[u8], b: &[u8]) -> bool {
    let mut nodes = Vec::new();
    collect_nodes(a, &mut nodes);
    let root_b = nodes.len();
    collect_nodes(b, &mut nodes);
    if root_b == 0 || root_b == nodes.len() {
        return root_b == nodes.len();
    }

    // Children of each node, in order, as one flat list.
    let n = nodes.len();
    let mut child_start = vec![0u32; n + 1];
    for node in &nodes {
        if node.parent != NO_PARENT {
            child_start[node.parent as usize + 1] += 1;
        }
    }
    for i in 0..n {
        child_start[i + 1] += child_start[i];
    }
    let mut fill = child_start.clone();
    let mut children = vec![0u32; n];
    for (i, node) in nodes.iter().enumerate() {
        if node.parent != NO_PARENT {
            let p = node.parent as usize;
            children[fill[p] as usize] = i as u32;
            fill[p] += 1;
        }
    }

    // Nodes by depth.
    let max_depth = nodes.iter().map(|n| n.depth).max().unwrap_or(0);
    let mut levels: Vec<Vec<u32>> = vec![Vec::new(); max_depth + 1];
    for (i, node) in nodes.iter().enumerate() {
        levels[node.depth].push(i as u32);
    }

    let mut rank = vec![0u32; n];
    for level in levels.iter().rev() {
        let mut keyed: Vec<(RankKey<'_>, u32)> = level
            .iter()
            .map(|&i| {
                let node = &nodes[i as usize];
                let range = child_start[i as usize] as usize..child_start[i as usize + 1] as usize;
                let mut kids: Vec<(&[u8], u32)> = children[range]
                    .iter()
                    .map(|&c| (nodes[c as usize].key, rank[c as usize]))
                    .collect();
                if node.tag == TAG_OBJECT {
                    kids.sort_unstable();
                }
                (
                    RankKey {
                        tag: node.tag,
                        a: node.a,
                        b: node.b,
                        children: kids,
                    },
                    i,
                )
            })
            .collect();
        keyed.sort_unstable_by(|x, y| x.0.cmp(&y.0));
        let mut r = 0u32;
        for j in 0..keyed.len() {
            if j > 0 && keyed[j].0 != keyed[j - 1].0 {
                r += 1;
            }
            rank[keyed[j].1 as usize] = r;
        }
    }
    rank[0] == rank[root_b]
}

pub(crate) fn json_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        // Reordering members keeps every length, and the precision field has a fixed size.
        return false;
    }
    if std::ptr::eq(a, b) || a == b {
        return true;
    }
    let (fa, wide_a) = fingerprint(a);
    let (fb, wide_b) = fingerprint(b);
    if fa != fb {
        return false;
    }
    if !wide_a && !wide_b {
        lockstep_eq(a, b)
    } else {
        rank_eq(a, b)
    }
}

impl PartialEq for JsonView<'_> {
    fn eq(&self, other: &Self) -> bool {
        json_eq(self.as_bytes(), other.as_bytes())
    }
}

impl Eq for JsonView<'_> {}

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

impl Hash for JsonItem {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.view().hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonBuilder;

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
            assert_eq!(
                *eq,
                rank_eq(a.view().as_bytes(), b.view().as_bytes()),
                "{a} {b}"
            );
        }
        let one = object(&[("a", 1)]);
        let other = object(&[("a", 2)]);
        assert!(lockstep_eq(one.view().as_bytes(), one.view().as_bytes()));
        assert!(!lockstep_eq(one.view().as_bytes(), other.view().as_bytes()));
        assert!(!rank_eq(one.view().as_bytes(), other.view().as_bytes()));
    }
}
