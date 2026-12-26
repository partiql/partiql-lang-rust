//! What a test of a store needs: the checks of every rule of [`GraphStore`], and
//! [`ShardedTestStore`], a small store that is as unlike a graph in memory as the rules allow.

use crate::{
    Adjacent, EdgeDirection, EdgeEnds, EdgeShape, Elem, ElemKey, ElemKind, GraphStore, NoNative,
    PropRead, ScalarRef, SeedKey, StoreElem, StoreError, StoreKey,
};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// A property value of [`ShardedTestStore`].
#[derive(Debug, Clone, PartialEq)]
pub enum TestValue {
    Int(i64),
    Float(f64),
    Str(String),
    /// Any other scalar, as it is read.
    Scalar(ScalarRef<'static>),
    Null,
}

impl TestValue {
    fn scalar(&self) -> Option<ScalarRef<'static>> {
        Some(match self {
            TestValue::Int(i) => ScalarRef::Int(*i),
            TestValue::Float(f) => ScalarRef::Float(*f),
            // Text comes from behind the shard's lock, so it cannot be lent.
            TestValue::Str(s) => ScalarRef::Str(Cow::Owned(s.clone())),
            TestValue::Scalar(s) => s.clone(),
            TestValue::Null => return None,
        })
    }
}

/// Where a node or an edge lives: the shard in the high bits, so keys are wide and have gaps.
const SHARD_SHIFT: u32 = 52;

/// The keys' order is that of their shards, not that of insertion.
fn key(shard: usize, at: usize) -> u64 {
    ((shard as u64 + 1) << SHARD_SHIFT) | at as u64
}

fn place(key: u64) -> (usize, usize) {
    (
        (key >> SHARD_SHIFT) as usize - 1,
        (key & ((1 << SHARD_SHIFT) - 1)) as usize,
    )
}

#[derive(Debug)]
struct Node {
    id: String,
    labels: Vec<u32>,
    /// The values of each property. Several are a bag.
    /// Each property with its values, in the order they were given.
    props: Vec<(u32, Vec<TestValue>)>,
    /// The edge, its label, and the node at the other end.
    out: Vec<(u64, u32, u64)>,
    into: Vec<(u64, u32, u64)>,
}

impl Node {
    /// The values of `prop`, if the node has it.
    fn values(&self, prop: u32) -> Option<&[TestValue]> {
        let (_, values) = self.props.iter().find(|(p, _)| *p == prop)?;
        Some(values)
    }
}

#[derive(Debug, Default)]
struct Shard {
    nodes: Vec<Node>,
    /// The edges whose source is in this shard: the source, the label and the destination.
    edges: Vec<(u64, u32, u64)>,
}

/// A store of directed labeled edges with no properties, split over shards by the hash of each
/// node's id. Each shard is behind a lock that a call takes and drops, so the store panics when
/// it is called from inside a callback. A property may have several values.
#[derive(Debug)]
pub struct ShardedTestStore {
    shards: Vec<Mutex<Shard>>,
    ids: HashMap<String, u64>,
    names: Vec<String>,
    calls: AtomicU64,
    /// How many calls succeed.
    max_calls: u64,
    /// The call that panics, from 0.
    panics_at: Option<u64>,
    /// Whether every element says it has a label, which breaks a rule.
    all_labeled: bool,
    /// Whether [`GraphStore::seed`] answers, and whether it breaks its order.
    seeds: bool,
    seeds_backwards: bool,
    /// Whether [`GraphStore::for_each_labeled_node`] answers.
    label_lists: bool,
    /// How its lists by label break a rule.
    wrong_lists: Option<WrongList>,
    /// Whether [`GraphStore::degree`] answers, and whether the store says that it reads each edge
    /// for it.
    degrees: bool,
    degree_reads_edges: bool,
    /// Whether the store counts its elements by label, and whether it counts one too many.
    counts: bool,
    miscounts: Option<ElemKind>,
    /// Whether every second list of an element's properties is backward, which breaks a rule, and
    /// how many there were.
    shifting_props: bool,
    shifts: AtomicU64,
}

/// How a [`ShardedTestStore`] lists the nodes of a label wrongly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WrongList {
    /// It leaves out the first node.
    Short,
    /// It gives the nodes in the reverse order.
    Backward,
    /// It goes on after a break.
    Unstoppable,
    /// It has no list for the label `Q`.
    Partial,
}

impl ShardedTestStore {
    /// An empty store with `shards` shards.
    pub fn new(shards: usize) -> Self {
        ShardedTestStore {
            shards: (0..shards.max(1)).map(|_| Mutex::default()).collect(),
            ids: HashMap::new(),
            names: vec![],
            calls: AtomicU64::new(0),
            max_calls: u64::MAX,
            panics_at: None,
            all_labeled: false,
            seeds: false,
            seeds_backwards: false,
            label_lists: false,
            wrong_lists: None,
            degrees: false,
            degree_reads_edges: true,
            counts: false,
            miscounts: None,
            shifting_props: false,
            shifts: AtomicU64::new(0),
        }
    }

    /// The store with an index over every property.
    pub fn with_seeds(mut self) -> Self {
        self.seeds = true;
        self
    }

    /// The store with an index that gives nodes in the wrong order, which breaks a rule.
    pub fn with_backward_seeds(mut self) -> Self {
        self.seeds_backwards = true;
        self.with_seeds()
    }

    /// The store with a list of the nodes of each label.
    pub fn with_label_lists(mut self) -> Self {
        self.label_lists = true;
        self
    }

    /// The store with lists by label that break a rule.
    pub fn with_wrong_label_lists(mut self, wrong: WrongList) -> Self {
        self.wrong_lists = Some(wrong);
        self.with_label_lists()
    }

    /// The store with the number of edges of each node, which says that it reads each edge for it.
    pub fn with_degrees(mut self) -> Self {
        self.degrees = true;
        self
    }

    /// The store with the number of edges of each node, which says that it reads no edge for it.
    pub fn with_kept_degrees(mut self) -> Self {
        self.degree_reads_edges = false;
        self.with_degrees()
    }

    /// The store with counts of its elements by label. It gives a group per element, so the same
    /// labels come many times. A real store that could do no better would keep no counts.
    pub fn with_label_counts(mut self) -> Self {
        self.counts = true;
        self
    }

    /// The store with counts by label that are wrong for `kind`, which breaks a rule: it counts
    /// each node twice, or takes each self-loop for another edge and the reverse.
    pub fn with_wrong_label_counts(mut self, kind: ElemKind) -> Self {
        self.miscounts = Some(kind);
        self.with_label_counts()
    }

    /// The store, with the properties of an element in another order each time they are listed, which
    /// breaks a rule.
    pub fn with_shifting_props(mut self) -> Self {
        self.shifting_props = true;
        self
    }

    /// The store, failing every call after the first `calls`.
    pub fn failing_after(mut self, calls: u64) -> Self {
        self.max_calls = calls;
        self
    }

    /// The store, with a panic in call `call`, from 0. The calls after it succeed.
    pub fn panicking_at(mut self, call: u64) -> Self {
        self.panics_at = Some(call);
        self
    }

    fn name(&mut self, name: &str) -> u32 {
        let at = self.names.iter().position(|n| n == name);
        at.unwrap_or_else(|| {
            self.names.push(name.to_string());
            self.names.len() - 1
        }) as u32
    }

    /// The store with the node `id`. A property named more than once has all of the values.
    pub fn node(mut self, id: &str, labels: &[&str], props: &[(&str, TestValue)]) -> Self {
        let labels = labels.iter().map(|l| self.name(l)).collect();
        let mut values: Vec<(u32, Vec<TestValue>)> = vec![];
        for (name, value) in props {
            let name = self.name(name);
            match values.iter_mut().find(|(n, _)| *n == name) {
                Some((_, all)) => all.push(value.clone()),
                None => values.push((name, vec![value.clone()])),
            }
        }
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let at = (hasher.finish() % self.shards.len() as u64) as usize;
        let shard = self.shards[at].get_mut().expect("a shard");
        let node = key(at, shard.nodes.len());
        shard.nodes.push(Node {
            id: id.to_string(),
            labels,
            props: values,
            out: vec![],
            into: vec![],
        });
        assert!(
            self.ids.insert(id.to_string(), node).is_none(),
            "a second node {id}"
        );
        self
    }

    /// The store with an edge from node `from` to node `to`.
    pub fn edge(mut self, from: &str, label: &str, to: &str) -> Self {
        let label = self.name(label);
        let (from, to) = (self.ids[from], self.ids[to]);
        let (shard, at) = place(from);
        let source = self.shards[shard].get_mut().expect("a shard");
        let edge = key(shard, source.edges.len());
        source.edges.push((from, label, to));
        source.nodes[at].out.push((edge, label, to));
        let (shard, at) = place(to);
        let target = self.shards[shard].get_mut().expect("a shard");
        target.nodes[at].into.push((edge, label, from));
        self
    }

    fn call(&self) -> Result<(), StoreError> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        assert_ne!(Some(call), self.panics_at, "the store panics");
        if call < self.max_calls {
            Ok(())
        } else {
            Err(StoreError::Failed)
        }
    }

    fn shard(&self, at: usize) -> MutexGuard<'_, Shard> {
        self.shards[at]
            .try_lock()
            .expect("the store was called from inside a callback")
    }

    fn known(&self, name: &str) -> Option<u32> {
        self.names
            .iter()
            .position(|n| n == name)
            .map(|at| at as u32)
    }
}

fn read_values(values: &[TestValue]) -> PropRead<'static, NoNative> {
    match values {
        [one] => one.scalar().map_or(PropRead::Null, PropRead::Scalar),
        many => PropRead::Bag(many.iter().filter_map(TestValue::scalar).collect()),
    }
}

impl GraphStore for ShardedTestStore {
    type Node = u64;
    type Edge = u64;
    type Label = u32;
    type Prop = u32;
    type Native = NoNative;

    fn node_count(&self) -> u64 {
        self.ids.len() as u64
    }

    fn label(&self, name: &str, _: ElemKind) -> Result<Option<u32>, StoreError> {
        self.call()?;
        Ok(self.known(name))
    }

    fn prop(&self, name: &str) -> Result<Option<u32>, StoreError> {
        self.call()?;
        Ok(self.known(name))
    }

    fn for_each_prop_name<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        self.call()?;
        for (name, key) in self.names.iter().zip(0..) {
            if f(name, key).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn has_label(&self, elem: ElemKey, label: u32) -> Result<bool, StoreError> {
        self.call()?;
        Ok(match elem {
            Elem::Node(node) => {
                let (shard, at) = place(node);
                self.shard(shard).nodes[at].labels.contains(&label)
            }
            Elem::Edge(edge) => {
                let (shard, at) = place(edge);
                self.shard(shard).edges[at].1 == label
            }
        })
    }

    fn has_any_label(&self, elem: ElemKey) -> Result<bool, StoreError> {
        self.call()?;
        Ok(match elem {
            Elem::Node(node) => {
                let (shard, at) = place(node);
                self.all_labeled || !self.shard(shard).nodes[at].labels.is_empty()
            }
            Elem::Edge(_) => true,
        })
    }

    fn ends(&self, edge: u64) -> Result<EdgeEnds<u64>, StoreError> {
        self.call()?;
        let (shard, at) = place(edge);
        let (from, _, to) = self.shard(shard).edges[at];
        Ok(EdgeEnds {
            from,
            to,
            direction: EdgeDirection::Directed,
        })
    }

    fn for_each_node<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        self.call()?;
        for shard in 0..self.shards.len() {
            let nodes = self.shard(shard);
            for at in 0..nodes.nodes.len() {
                if f(key(shard, at)).is_break() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn for_each_labeled_node<F>(&self, label: u32, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        let wrong = self.wrong_lists;
        let partial = wrong == Some(WrongList::Partial) && self.names[label as usize] == "Q";
        if !self.label_lists || partial {
            return None;
        }
        // The list is made here, in one call. A store would keep it.
        let mut nodes = vec![];
        for shard in 0..self.shards.len() {
            for (at, node) in self.shard(shard).nodes.iter().enumerate() {
                if node.labels.contains(&label) {
                    nodes.push(key(shard, at));
                }
            }
        }
        match wrong {
            Some(WrongList::Short) => drop(nodes.drain(..1.min(nodes.len()))),
            Some(WrongList::Backward) => nodes.reverse(),
            _ => {}
        }
        for node in nodes {
            if f(node).is_break() && wrong != Some(WrongList::Unstoppable) {
                break;
            }
        }
        Some(self.call())
    }

    fn for_each_neighbor<F>(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u32>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u64, u64) -> ControlFlow<()>,
    {
        self.call()?;
        let (shard, at) = place(node);
        let shard = self.shard(shard);
        let steps = match dir {
            Adjacent::Out => &shard.nodes[at].out,
            Adjacent::In => &shard.nodes[at].into,
            Adjacent::Undirected => return Ok(()),
        };
        // The edges that end at a node come in another order than those that start there.
        let last = steps.len().saturating_sub(1);
        for at in 0..steps.len() {
            let at = if dir == Adjacent::In { last - at } else { at };
            let (edge, has, other) = steps[at];
            if label.is_none_or(|label| label == has) && f(edge, other).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn degree_reads_edges(&self) -> bool {
        self.degree_reads_edges
    }

    fn read(&self, elem: ElemKey, prop: u32) -> Result<PropRead<'_, NoNative>, StoreError> {
        self.call()?;
        let Elem::Node(node) = elem else {
            return Ok(PropRead::Missing);
        };
        let (shard, at) = place(node);
        Ok(self.shard(shard).nodes[at]
            .values(prop)
            .map_or(PropRead::Missing, read_values))
    }

    fn for_each_prop<F>(&self, elem: ElemKey, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        self.call()?;
        if let Elem::Node(node) = elem {
            let (shard, at) = place(node);
            let backward =
                self.shifting_props && self.shifts.fetch_add(1, Ordering::Relaxed) % 2 == 1;
            let shard = self.shard(shard);
            let props = &shard.nodes[at].props;
            for i in 0..props.len() {
                let (prop, values) = &props[if backward { props.len() - 1 - i } else { i }];
                if f(&self.names[*prop as usize], read_values(values)).is_break() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn degree(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u32>,
    ) -> Option<Result<u64, StoreError>> {
        self.degrees.then(|| {
            let mut steps = 0;
            self.for_each_neighbor(node, dir, label, |_, _| {
                steps += 1;
                ControlFlow::Continue(())
            })?;
            Ok(steps)
        })
    }

    fn element_id(&self, elem: ElemKey) -> Result<Cow<'_, str>, StoreError> {
        self.call()?;
        Ok(match elem {
            Elem::Node(node) => {
                let (shard, at) = place(node);
                Cow::Owned(self.shard(shard).nodes[at].id.clone())
            }
            Elem::Edge(edge) => Cow::Owned(format!("edge {edge:x}")),
        })
    }

    fn seed<F>(&self, prop: u32, seed: SeedKey<'_>, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        if !self.seeds {
            return None;
        }
        if let Err(e) = self.call() {
            return Some(Err(e));
        }
        let mut found = vec![];
        for shard in 0..self.shards.len() {
            for (at, node) in self.shard(shard).nodes.iter().enumerate() {
                if let Some([one]) = node.values(prop) {
                    if one.scalar().is_some_and(|s| equals(&s, seed)) {
                        found.push(key(shard, at));
                    }
                }
            }
        }
        if self.seeds_backwards {
            found.reverse();
        }
        for node in found {
            if f(node).is_break() {
                break;
            }
        }
        Some(Ok(()))
    }

    fn count_nodes_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[u32], u64) -> ControlFlow<()>,
    {
        if !self.counts {
            return None;
        }
        if let Err(e) = self.call() {
            return Some(Err(e));
        }
        let each = 1 + u64::from(self.miscounts == Some(ElemKind::Node));
        for shard in 0..self.shards.len() {
            for node in &self.shard(shard).nodes {
                if f(&node.labels, each).is_break() {
                    return Some(Ok(()));
                }
            }
        }
        Some(Ok(()))
    }

    fn count_edges_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[u32], EdgeShape, u64) -> ControlFlow<()>,
    {
        if !self.counts {
            return None;
        }
        if let Err(e) = self.call() {
            return Some(Err(e));
        }
        let wrong = self.miscounts == Some(ElemKind::Edge);
        for shard in 0..self.shards.len() {
            for (from, label, to) in &self.shard(shard).edges {
                let shape = EdgeShape {
                    direction: EdgeDirection::Directed,
                    self_loop: (from == to) != wrong,
                };
                if f(&[*label], shape, 1).is_break() {
                    return Some(Ok(()));
                }
            }
        }
        Some(Ok(()))
    }
}

/// Whether a query's `value = key` is true.
fn equals(value: &ScalarRef<'_>, key: SeedKey<'_>) -> bool {
    match (value, key) {
        (ScalarRef::Str(s), SeedKey::Str(key)) => s == key,
        (ScalarRef::Int(i), SeedKey::Int(key)) => *i == key,
        (ScalarRef::UInt(u), SeedKey::Int(key)) => u64::try_from(key) == Ok(*u),
        // Exact: `key` is a float only if it reads back.
        (ScalarRef::Float(f), SeedKey::Int(key)) => *f == key as f64 && *f as i64 == key,
        (ScalarRef::Decimal { mantissa, scale }, SeedKey::Int(key)) => 10i128
            .checked_pow(*scale)
            .and_then(|unit| i128::from(key).checked_mul(unit))
            .is_some_and(|scaled| scaled == *mantissa),
        _ => false,
    }
}

/// Fails with the text when the condition does not hold.
macro_rules! ensure {
    ($holds:expr, $($text:tt)*) => {
        if !$holds {
            return Err(format!($($text)*));
        }
    };
}

fn ok<T>(read: Result<T, StoreError>) -> Result<T, String> {
    read.map_err(|e| e.to_string())
}

fn key_reads_back<K: StoreKey>(key: K) -> Result<(), String> {
    ensure!(
        K::from_u64(key.to_u64()) == Some(key),
        "{key:?} does not read back"
    );
    Ok(())
}

/// Checks `store` against the rules of [`GraphStore`], over the whole graph. `labels` must have
/// every label of the graph, and may have others. `values` are what to ask an index for. `Err`
/// says which rule the store breaks. Give a small graph that has parallel
/// edges, self-loops, nodes with no label, and a property that some nodes do not have.
pub fn check_store<S: GraphStore>(
    store: &S,
    labels: &[&str],
    values: &[SeedKey<'_>],
) -> Result<(), String> {
    let nodes = nodes_of(store)?;
    ensure!(
        nodes.len() as u64 == store.node_count(),
        "node_count is {}, and for_each_node gives {}",
        store.node_count(),
        nodes.len()
    );
    ensure!(
        nodes_of(store)? == nodes,
        "for_each_node gives another order the second time"
    );
    let mut sorted = nodes.clone();
    sorted.sort();
    ensure!(
        sorted.windows(2).all(|w| w[0].to_u64() < w[1].to_u64()),
        "a node comes twice, or keys and their numbers order differently"
    );
    let edges = check_edges(store, &nodes, labels)?;
    let elems: Vec<StoreElem<S>> = nodes
        .iter()
        .map(|n| Elem::Node(*n))
        .chain(edges.iter().map(|e| Elem::Edge(*e)))
        .collect();
    let mut ids = HashSet::new();
    for elem in &elems {
        let id = ok(store.element_id(*elem))?;
        ensure!(
            ids.insert(id.to_string()),
            "two elements have the id of {elem:?}"
        );
    }
    check_labels(store, &elems, labels)?;
    check_label_lists(store, &nodes, labels)?;
    check_counts(store, &elems, labels)?;
    check_props(store, &elems, &nodes, values)
}

fn check_labels<S: GraphStore>(
    store: &S,
    elems: &[StoreElem<S>],
    labels: &[&str],
) -> Result<(), String> {
    for elem in elems {
        let kind = match elem {
            Elem::Node(_) => ElemKind::Node,
            Elem::Edge(_) => ElemKind::Edge,
        };
        let mut labeled = false;
        for name in labels {
            if let Some(label) = ok(store.label(name, kind))? {
                key_reads_back(label)?;
                labeled |= ok(store.has_label(*elem, label))?;
            }
        }
        ensure!(
            ok(store.has_any_label(*elem))? == labeled,
            "`has_any_label` of {elem:?} is {}, and it has {} of the labels {labels:?}",
            !labeled,
            if labeled { "one" } else { "none" }
        );
    }
    Ok(())
}

fn check_label_lists<S: GraphStore>(
    store: &S,
    nodes: &[S::Node],
    labels: &[&str],
) -> Result<(), String> {
    let mut lists = None;
    for name in labels {
        let Some(label) = ok(store.label(name, ElemKind::Node))? else {
            continue;
        };
        let mut listed = vec![];
        let read = store.for_each_labeled_node(label, |n| {
            listed.push(n);
            ControlFlow::Continue(())
        });
        ensure!(
            *lists.get_or_insert(read.is_some()) == read.is_some(),
            "for_each_labeled_node lists the nodes of some labels and not of {name}, or the reverse"
        );
        let Some(read) = read else {
            continue;
        };
        ok(read)?;
        let mut expected = vec![];
        for node in nodes {
            if ok(store.has_label(Elem::Node(*node), label))? {
                expected.push(*node);
            }
        }
        ensure!(
            listed == expected,
            "the nodes listed for {name} are {listed:?}, not {expected:?} in node order"
        );
        let mut calls = 0;
        let read = store.for_each_labeled_node(label, |_| {
            calls += 1;
            ControlFlow::Break(())
        });
        read.map_or(Ok(()), ok)?;
        ensure!(calls <= 1, "for_each_labeled_node goes on after a break");
    }
    Ok(())
}

/// How many elements have each list of labels and, for edges, each shape.
type LabelCounts = BTreeMap<(Vec<u64>, Option<EdgeShape>), u64>;

/// Checks the counts of elements by label, where the store keeps them, against its elements.
fn check_counts<S: GraphStore>(
    store: &S,
    elems: &[StoreElem<S>],
    labels: &[&str],
) -> Result<(), String> {
    let mut expected: [LabelCounts; 2] = Default::default();
    for elem in elems {
        let (at, kind, shape) = match elem {
            Elem::Node(_) => (0, ElemKind::Node, None),
            Elem::Edge(edge) => {
                let ends = ok(store.ends(*edge))?;
                let shape = EdgeShape {
                    direction: ends.direction,
                    self_loop: ends.from == ends.to,
                };
                (1, ElemKind::Edge, Some(shape))
            }
        };
        let mut has = BTreeSet::new();
        for name in labels {
            if let Some(label) = ok(store.label(name, kind))? {
                if ok(store.has_label(*elem, label))? {
                    has.insert(label.to_u64());
                }
            }
        }
        let group = (has.into_iter().collect(), shape);
        *expected[at].entry(group).or_default() += 1;
    }
    let mut found: [LabelCounts; 2] = Default::default();
    let [nodes, edges] = &mut found;
    let add = |to: &mut LabelCounts, labels: &[S::Label], shape, count| {
        if count > 0 {
            let mut labels: Vec<u64> = labels.iter().map(|l| l.to_u64()).collect();
            labels.sort_unstable();
            *to.entry((labels, shape)).or_default() += count;
        }
        ControlFlow::Continue(())
    };
    let of_nodes = store.count_nodes_by_labels(|labels, count| add(nodes, labels, None, count));
    let of_edges =
        store.count_edges_by_labels(|labels, shape, count| add(edges, labels, Some(shape), count));
    for (answer, found, expected, what) in [
        (of_nodes, &found[0], &expected[0], "nodes"),
        (of_edges, &found[1], &expected[1], "edges"),
    ] {
        if let Some(answer) = answer {
            ok(answer)?;
            ensure!(
                found == expected,
                "the counts of {what} by label are {found:?}, not {expected:?}"
            );
        }
    }
    Ok(())
}

fn nodes_of<S: GraphStore>(store: &S) -> Result<Vec<S::Node>, String> {
    let mut nodes = vec![];
    ok(store.for_each_node(|n| {
        nodes.push(n);
        ControlFlow::Continue(())
    }))?;
    let mut calls = 0;
    ok(store.for_each_node(|_| {
        calls += 1;
        ControlFlow::Break(())
    }))?;
    ensure!(calls <= 1, "for_each_node goes on after a break");
    nodes.iter().try_for_each(|n| key_reads_back(*n))?;
    Ok(nodes)
}

type Steps<S> = Vec<(<S as GraphStore>::Edge, <S as GraphStore>::Node)>;

fn steps_of<S: GraphStore>(
    store: &S,
    node: S::Node,
    dir: Adjacent,
    label: Option<S::Label>,
) -> Result<Steps<S>, String> {
    let mut steps = vec![];
    ok(store.for_each_neighbor(node, dir, label, |e, n| {
        steps.push((e, n));
        ControlFlow::Continue(())
    }))?;
    let mut calls = 0;
    ok(store.for_each_neighbor(node, dir, label, |_, _| {
        calls += 1;
        ControlFlow::Break(())
    }))?;
    ensure!(calls <= 1, "for_each_neighbor goes on after a break");
    if let Some(degree) = store.degree(node, dir, label) {
        ensure!(
            ok(degree)? == steps.len() as u64,
            "the degree of {node:?} {dir:?} is not its number of edges"
        );
    }
    Ok(steps)
}

/// Checks each node's edges, and gives every edge once.
fn check_edges<S: GraphStore>(
    store: &S,
    nodes: &[S::Node],
    labels: &[&str],
) -> Result<BTreeSet<S::Edge>, String> {
    let known: HashSet<S::Node> = nodes.iter().copied().collect();
    let mut keys = vec![];
    for name in labels {
        keys.extend(ok(store.label(name, ElemKind::Edge))?);
    }
    // For each edge, the nodes it was read from in each direction.
    let mut seen: BTreeMap<S::Edge, Vec<(S::Node, Adjacent)>> = BTreeMap::new();
    for node in nodes {
        for dir in [Adjacent::Out, Adjacent::In, Adjacent::Undirected] {
            let steps = steps_of(store, *node, dir, None)?;
            ensure!(
                steps == steps_of(store, *node, dir, None)?,
                "the edges of {node:?} come in another order the second time"
            );
            for (edge, other) in &steps {
                key_reads_back(*edge)?;
                ensure!(known.contains(other), "{edge:?} leads to no node");
                let ends = ok(store.ends(*edge))?;
                let fits = match (dir, ends.direction) {
                    (Adjacent::Out, EdgeDirection::Directed) => {
                        (ends.from, ends.to) == (*node, *other)
                    }
                    (Adjacent::In, EdgeDirection::Directed) => {
                        (ends.from, ends.to) == (*other, *node)
                    }
                    (Adjacent::Undirected, EdgeDirection::Undirected) => {
                        (ends.from, ends.to) == (*node, *other)
                            || (ends.from, ends.to) == (*other, *node)
                    }
                    _ => false,
                };
                ensure!(
                    fits,
                    "{edge:?} read {dir:?} at {node:?} has the ends {ends:?}"
                );
                seen.entry(*edge).or_default().push((*node, dir));
            }
            for label in &keys {
                let mut filtered = vec![];
                for (edge, other) in &steps {
                    if ok(store.has_label(Elem::Edge(*edge), *label))? {
                        filtered.push((*edge, *other));
                    }
                }
                let mut labeled = steps_of(store, *node, dir, Some(*label))?;
                labeled.sort();
                filtered.sort();
                ensure!(
                    labeled == filtered,
                    "the edges of {node:?} with the label {label:?} are not those that have it"
                );
            }
        }
    }
    for (edge, from) in &seen {
        let ends = ok(store.ends(*edge))?;
        let mut expected = match ends.direction {
            EdgeDirection::Directed => vec![(ends.from, Adjacent::Out), (ends.to, Adjacent::In)],
            EdgeDirection::Undirected => vec![
                (ends.from, Adjacent::Undirected),
                (ends.to, Adjacent::Undirected),
            ],
        };
        expected.sort();
        expected.dedup();
        let mut from = from.clone();
        from.sort();
        ensure!(
            from == expected,
            "{edge:?} was read from {from:?}, not from {expected:?}"
        );
    }
    Ok(seen.into_keys().collect())
}

fn check_props<S: GraphStore>(
    store: &S,
    elems: &[StoreElem<S>],
    nodes: &[S::Node],
    values: &[SeedKey<'_>],
) -> Result<(), String> {
    let mut props: BTreeMap<String, S::Prop> = BTreeMap::new();
    let mut twice = None;
    ok(store.for_each_prop_name(|name, key| {
        if props.insert(name.to_string(), key).is_some() {
            twice = Some(name.to_string());
        }
        ControlFlow::Continue(())
    }))?;
    ensure!(twice.is_none(), "the property name {twice:?} comes twice");
    for (name, key) in &props {
        key_reads_back(*key)?;
        ensure!(
            ok(store.prop(name))? == Some(*key),
            "`prop` does not find {name}"
        );
    }
    for elem in elems {
        let mut listed = BTreeMap::new();
        let mut twice = None;
        let mut order = vec![];
        ok(store.for_each_prop(*elem, |name, value| {
            order.push(name.to_string());
            if listed
                .insert(name.to_string(), format!("{value:?}"))
                .is_some()
            {
                twice = Some(name.to_string());
            }
            ControlFlow::Continue(())
        }))?;
        ensure!(twice.is_none(), "{elem:?} has the property {twice:?} twice");
        let mut again = vec![];
        ok(store.for_each_prop(*elem, |name, _| {
            again.push(name.to_string());
            ControlFlow::Continue(())
        }))?;
        ensure!(
            order == again,
            "{elem:?} lists its properties in the order {order:?}, then {again:?}"
        );
        ensure!(
            listed.keys().all(|name| props.contains_key(name)),
            "{elem:?} has a property that for_each_prop_name does not give"
        );
        for (name, key) in &props {
            let read = match ok(store.read(*elem, *key))? {
                PropRead::Missing => None,
                value => Some(format!("{value:?}")),
            };
            ensure!(
                read.as_ref() == listed.get(name),
                "{name} of {elem:?} reads as {read:?}, and is listed as {:?}",
                listed.get(name)
            );
        }
    }
    for (name, prop) in &props {
        for value in values {
            let mut found = vec![];
            let answer = store.seed(*prop, *value, |n| {
                found.push(n);
                ControlFlow::Continue(())
            });
            let Some(answer) = answer else {
                continue;
            };
            ok(answer)?;
            let mut expected = vec![];
            for node in nodes {
                if let PropRead::Scalar(read) = ok(store.read(Elem::Node(*node), *prop))? {
                    if equals(&read, *value) {
                        expected.push(*node);
                    }
                }
            }
            expected.sort();
            ensure!(
                found == expected,
                "the seed of {name} = {value:?} gives {found:?}, not {expected:?}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GraphStoreHandle;

    fn store() -> ShardedTestStore {
        let int = |name, i| (name, TestValue::Int(i));
        let mut store = ShardedTestStore::new(3).with_seeds();
        for i in 0..12 {
            let labels: &[&str] = if i % 4 == 0 {
                &[]
            } else {
                &["P", "Q"][..i % 3]
            };
            store = store.node(&format!("n{i}"), labels, &[int("k", i as i64 % 5)]);
        }
        store = store
            .node("bag", &["P"], &[int("k", 1), int("k", 2)])
            .node("other", &["P"], &[("k", TestValue::Float(2.0))])
            .node("null", &[], &[("k", TestValue::Null)]);
        for i in 0..12 {
            store = store.edge(&format!("n{i}"), "E", &format!("n{}", (i * 5 + 1) % 12));
        }
        store
            .edge("n0", "E", "n0")
            .edge("n1", "E", "n2")
            .edge("n1", "E", "n2")
            .edge("n1", "F", "n2")
            .edge("bag", "F", "null")
    }

    const LABELS: &[&str] = &["E", "F", "P", "Q", "Other"];
    const VALUES: &[SeedKey<'_>] = &[SeedKey::Int(1), SeedKey::Int(2), SeedKey::Str("x")];

    #[test]
    fn the_sharded_store_keeps_the_rules() {
        assert_eq!(check_store(&store(), LABELS, VALUES), Ok(()));
        let listed = || store().with_label_lists();
        assert_eq!(check_store(&listed(), LABELS, VALUES), Ok(()));
        let handle = GraphStoreHandle::new(listed());
        assert_eq!(check_store(&handle, LABELS, VALUES), Ok(()));
        // And so does a handle to it.
        let handle = GraphStoreHandle::new(store().with_label_counts());
        assert_eq!(check_store(&handle, LABELS, VALUES), Ok(()));
        let keys = nodes_of(&handle).expect("nodes");
        assert!(keys.iter().all(|k| *k > u64::from(u32::MAX)));
    }

    #[test]
    fn a_broken_rule_is_found() {
        let backwards = store().with_backward_seeds();
        let error = check_store(&backwards, LABELS, VALUES).expect_err("a broken rule");
        assert!(error.contains("the seed of k = Int(1)"), "{error}");
        for (kind, what) in [(ElemKind::Node, "nodes"), (ElemKind::Edge, "edges")] {
            let miscounts = store().with_wrong_label_counts(kind);
            let error = check_store(&miscounts, LABELS, VALUES).expect_err("a broken rule");
            assert!(
                error.contains(&format!("the counts of {what} by label")),
                "{error}"
            );
        }
        for (wrong, what) in [
            (WrongList::Short, "the nodes listed for"),
            (WrongList::Backward, "the nodes listed for"),
            (WrongList::Unstoppable, "goes on after a break"),
            (WrongList::Partial, "lists the nodes of some labels"),
        ] {
            let store = store().with_wrong_label_lists(wrong);
            let error = check_store(&store, LABELS, VALUES).expect_err("a broken rule");
            assert!(error.contains(what), "{wrong:?}: {error}");
        }
        let error = check_store(&store().failing_after(40), LABELS, VALUES);
        assert_eq!(error, Err("the graph store failed".to_string()));
        let two = [("k", TestValue::Int(1)), ("m", TestValue::Int(2))];
        let shifting = store().node("two", &[], &two);
        assert_eq!(check_store(&shifting, LABELS, VALUES), Ok(()));
        let shifting = shifting.with_shifting_props();
        let error = check_store(&shifting, LABELS, VALUES).expect_err("a broken rule");
        assert!(
            error.contains("lists its properties in the order"),
            "{error}"
        );
        let mut labeled = store();
        labeled.all_labeled = true;
        let error = check_store(&labeled, LABELS, VALUES).expect_err("a broken rule");
        assert!(error.contains("`has_any_label` of Node"), "{error}");
    }

    #[test]
    fn handles_are_equal_when_they_share_a_store() {
        let (a, b) = (
            GraphStoreHandle::new(store()),
            GraphStoreHandle::new(store()),
        );
        assert_eq!(a, a.clone());
        assert_ne!(a, b);
        assert_ne!(a < b, b < a);
    }
}
