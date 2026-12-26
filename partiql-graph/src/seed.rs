//! Seed indexes for the head of a path (EXPERIMENTAL).
//!
//! A head whose only WHERE is one equality between a read of the head's own variable and an
//! integer or string literal, as in `(a:L WHERE a.id = 5)` or `(a WHERE ELEMENT_ID(a) = 'n5')`,
//! need not test every node. The second such head over a graph value, in any plan, reads the
//! value once per node, as the engine evaluates the read with only the head bound, and keeps
//! the nodes by the value read. Later heads look the literal up. The indexes are kept with the
//! graph value ([`NodePayloads::derived`]), so a new plan over the same graph uses them.
//!
//! The index is used only when it is exact: every read gave NULL, MISSING (in permissive mode
//! only) or a value of the literal's kind, and none raised an error. Then the WHERE is true
//! exactly for the nodes whose value equals the literal, and raises no error for the others.
//! Otherwise the head scans every node, and records the errors the scan records. The engine
//! charges the scan's work either way ([`crate::GraphHost::seed`]).

use crate::kernel::NodePayloads;
use partiql_value::{BindingsName, GNodeId, Value};
use rustc_hash::FxHashMap;
#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use unicase::UniCase;

/// What one read gave at one node, as an index keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedValue {
    Null,
    Missing,
    /// An integer or a string.
    Key(SeedKey),
    /// An error, or a value that is neither: the index is not exact.
    Inexact,
}

impl SeedValue {
    /// What a read that gave `value` with no error gave.
    pub fn of(value: &Value) -> SeedValue {
        match value {
            Value::Null => SeedValue::Null,
            Value::Missing => SeedValue::Missing,
            Value::Integer(i) => SeedValue::Key(SeedKey::Int(*i)),
            Value::String(s) => SeedValue::Key(SeedKey::Str(s.to_string())),
            _ => SeedValue::Inexact,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many seed indexes this thread built, exact or not.
    static BUILDS: Cell<usize> = const { Cell::new(0) };
}

/// How many seed indexes this thread built, exact or not.
#[cfg(any(test, feature = "test-support"))]
pub fn builds() -> usize {
    BUILDS.with(Cell::get)
}

fn count_build() {
    #[cfg(any(test, feature = "test-support"))]
    BUILDS.with(|b| b.set(b.get() + 1));
}

/// A literal a seed looks up: an integer or a string. Only these are kept, because equal
/// decimals, floats and integers would need PartiQL's numeric equality in the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SeedKey {
    Int(i64),
    Str(String),
}

impl SeedKey {
    fn kind(&self) -> KeyKind {
        match self {
            SeedKey::Int(_) => KeyKind::Int,
            SeedKey::Str(_) => KeyKind::Str,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Int,
    Str,
}

/// What a seed reads from the head's node. Seeds with the same read share one index.
///
/// Two reads are equal when they read the same values: a case-insensitive name equals another
/// that folds to the same case, as name lookup compares them, so `a.NAME` and `a.name` share
/// one index. A case-sensitive name equals only the same name read case-sensitively.
#[derive(Debug, Clone)]
pub enum SeedRead {
    /// `v.key`.
    Property(BindingsName<'static>),
    /// `ELEMENT_ID(v)`.
    ElementId,
}

impl SeedRead {
    /// Whether a slot may keep this read: its name is at most [`MAX_SEED_NAME_SIZE`] bytes.
    fn fits(&self) -> bool {
        match self {
            SeedRead::ElementId => true,
            SeedRead::Property(BindingsName::CaseSensitive(name))
            | SeedRead::Property(BindingsName::CaseInsensitive(name)) => {
                name.len() <= MAX_SEED_NAME_SIZE
            }
            SeedRead::Property(_) => false,
        }
    }
}

impl PartialEq for SeedRead {
    fn eq(&self, other: &Self) -> bool {
        use BindingsName::{CaseInsensitive, CaseSensitive};
        match (self, other) {
            (SeedRead::ElementId, SeedRead::ElementId) => true,
            (SeedRead::Property(CaseSensitive(a)), SeedRead::Property(CaseSensitive(b))) => a == b,
            (SeedRead::Property(CaseInsensitive(a)), SeedRead::Property(CaseInsensitive(b))) => {
                UniCase::new(a.as_ref()) == UniCase::new(b.as_ref())
            }
            (SeedRead::Property(a), SeedRead::Property(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SeedRead {}

impl Hash for SeedRead {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            SeedRead::ElementId => 0u8.hash(state),
            SeedRead::Property(BindingsName::CaseSensitive(name)) => {
                1u8.hash(state);
                name.hash(state);
            }
            SeedRead::Property(BindingsName::CaseInsensitive(name)) => {
                2u8.hash(state);
                UniCase::new(name.as_ref()).hash(state);
            }
            SeedRead::Property(name) => {
                3u8.hash(state);
                name.hash(state);
            }
        }
    }
}

/// The nodes of one graph by the value one read gives.
#[derive(Debug, Clone)]
pub struct SeedIndex {
    /// The kind of every value read, or `None` when every read gave NULL or MISSING.
    kind: Option<KeyKind>,
    /// Each list is in node order, and none is empty.
    nodes: FxHashMap<SeedKey, Vec<GNodeId>>,
    /// About how much heap memory the keys and the lists hold.
    entry_bytes: usize,
}

/// What an allocator adds to each allocation, in bytes. No graph we measured on macOS took more,
/// with [`ALLOCATION_ROUNDING`]. Another allocator can differ.
const ALLOCATION_OVERHEAD: usize = 16;
/// An allocator rounds sizes up: by at most one part in this many of the size.
const ALLOCATION_ROUNDING: usize = 8;

/// About how much memory an allocation of `bytes` takes, with what the allocator adds
/// (EXPERIMENTAL).
pub fn allocated_bytes(bytes: usize) -> usize {
    match bytes {
        0 => 0,
        _ => bytes + bytes / ALLOCATION_ROUNDING + ALLOCATION_OVERHEAD,
    }
}

impl SeedIndex {
    /// About how much heap memory it holds.
    fn bytes(&self) -> usize {
        // A hash table has a power of two of slots, each an entry and a byte, at most 7/8 full
        let slots = (self.nodes.capacity() * 8).div_ceil(7).next_power_of_two();
        slots * (size_of::<(SeedKey, Vec<GNodeId>)>() + 1) + self.entry_bytes
    }

    fn bytes_of(key: &SeedKey, nodes: &Vec<GNodeId>) -> usize {
        let key = match key {
            SeedKey::Int(_) => 0,
            SeedKey::Str(s) => allocated_bytes(s.capacity()),
        };
        key + allocated_bytes(nodes.capacity() * size_of::<GNodeId>())
    }

    /// Takes the nodes of `gone` out, where each list is in node order.
    fn take_out(&mut self, gone: FxHashMap<SeedKey, Vec<GNodeId>>) {
        for (key, gone) in gone {
            let Entry::Occupied(mut entry) = self.nodes.entry(key) else {
                continue;
            };
            let mut gone = gone.into_iter().peekable();
            let nodes = entry.get_mut();
            nodes.retain(|node| {
                while gone.next_if(|gone| gone.index() < node.index()).is_some() {}
                gone.next_if_eq(node).is_none()
            });
            if nodes.is_empty() {
                let (key, nodes) = entry.remove_entry();
                self.entry_bytes -= Self::bytes_of(&key, &nodes);
            }
        }
        if self.nodes.is_empty() {
            self.kind = None;
        }
    }

    /// Adds the nodes of `new`. False if that makes values of both kinds.
    fn put_in(&mut self, new: FxHashMap<SeedKey, Vec<GNodeId>>) -> bool {
        for (key, new) in new {
            if *self.kind.get_or_insert(key.kind()) != key.kind() {
                return false;
            }
            match self.nodes.entry(key) {
                Entry::Vacant(entry) => {
                    self.entry_bytes += Self::bytes_of(entry.key(), &new);
                    entry.insert(new);
                }
                Entry::Occupied(mut entry) => {
                    self.entry_bytes -= Self::bytes_of(entry.key(), entry.get());
                    let nodes = entry.get_mut();
                    nodes.extend(new);
                    // Two sorted runs, which this merges
                    nodes.sort_by_key(|node| node.index());
                    self.entry_bytes += Self::bytes_of(entry.key(), entry.get());
                }
            }
        }
        true
    }

    /// The nodes whose read equals `key`, in node order, or `None` when the index does not
    /// answer a key of that kind exactly.
    #[inline]
    pub fn lookup(&self, key: &SeedKey) -> Option<&[GNodeId]> {
        if self.kind.is_some_and(|kind| kind != key.kind()) {
            return None;
        }
        Some(self.nodes.get(key).map_or(&[], Vec::as_slice))
    }

    /// The index of `read_node` over the graph's `nodes`, or `None` when it is not exact: a
    /// read is [`SeedValue::Inexact`], or MISSING in strict mode, or the values are of both
    /// kinds.
    pub fn build(
        nodes: impl Iterator<Item = GNodeId>,
        strict: bool,
        mut read_node: impl FnMut(GNodeId) -> SeedValue,
    ) -> Option<SeedIndex> {
        count_build();
        let mut index = SeedIndex {
            kind: None,
            nodes: FxHashMap::default(),
            entry_bytes: 0,
        };
        for node in nodes {
            match read_node(node) {
                SeedValue::Null => {}
                SeedValue::Missing if !strict => {}
                SeedValue::Key(key) => {
                    if *index.kind.get_or_insert(key.kind()) != key.kind() {
                        return None;
                    }
                    index.nodes.entry(key).or_default().push(node);
                }
                SeedValue::Missing | SeedValue::Inexact => return None,
            }
        }
        let entries = index.nodes.iter();
        index.entry_bytes = entries.map(|(key, nodes)| Self::bytes_of(key, nodes)).sum();
        Some(index)
    }
}

/// The most reads whose indexes one graph value keeps in one mode. A read past it scans, and
/// keeps nothing. Each index holds at most one entry per node, so a graph value keeps at most
/// this many node-sized indexes per mode, freed with the value.
pub const MAX_SEED_READS: usize = 16;

/// The longest property name, in bytes, whose index a graph value keeps. A read of a longer
/// name scans and takes no slot, so a slot never holds a copy of a very long name.
pub const MAX_SEED_NAME_SIZE: usize = 1024;

/// The seed indexes of one graph value, by mode and read. They are kept with the graph value
/// ([`SimpleGraph::derived`]), so each index is built at most once per graph value, read and
/// mode, and every plan over the value shares it. A graph never changes, and a read is
/// evaluated with only the head bound, so an index does not depend on the plan that built it. A
/// graph made of this one can take the indexes over ([`SeedEdits`]).
///
/// The first head that asks for a read over a graph gets no index and scans, and the second
/// builds it. Building costs about one scan, so a graph that is matched once pays nothing
/// extra. At most [`MAX_SEED_READS`] reads per mode get a slot, asked or built.
#[derive(Default)]
pub struct SeedIndexes {
    slots: Mutex<ModeSlots>,
}

/// The slots of each mode. A MISSING read makes an index not exact in strict mode only, so
/// the two modes do not share indexes.
#[derive(Default)]
struct ModeSlots {
    permissive: FxHashMap<SeedRead, SeedSlot>,
    strict: FxHashMap<SeedRead, SeedSlot>,
}

impl ModeSlots {
    fn of(&mut self, strict: bool) -> &mut FxHashMap<SeedRead, SeedSlot> {
        if strict {
            &mut self.strict
        } else {
            &mut self.permissive
        }
    }
}

/// The index of one read over one graph.
#[derive(Debug)]
enum SeedSlot {
    /// Asked for once; the next ask builds it.
    Asked,
    /// Built: `None` when the index is not exact.
    Built(Option<Arc<SeedIndex>>),
}

impl SeedIndexes {
    /// About how much heap memory the indexes of `graph` hold, in bytes. It does not count the
    /// slots and their names, at most 2 * [`MAX_SEED_READS`] of [`MAX_SEED_NAME_SIZE`].
    pub fn heap_bytes<G: NodePayloads + ?Sized>(graph: &G) -> usize {
        let indexes = graph.derived::<SeedIndexes>();
        let slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let slots = slots.permissive.values().chain(slots.strict.values());
        slots
            .map(|slot| match slot {
                SeedSlot::Built(Some(index)) => index.bytes(),
                SeedSlot::Built(None) | SeedSlot::Asked => 0,
            })
            .sum()
    }

    /// The index of `read` over `graph`, built the second time it is asked for, or
    /// `None` to scan, and whether that answer is final for this graph value: a built index,
    /// exact or not, or a read past [`MAX_SEED_READS`] or with a name longer than
    /// [`MAX_SEED_NAME_SIZE`]. A first ask is not final, since the
    /// next one builds the index. `read_node` evaluates the read for one node.
    pub fn answer<G: NodePayloads + ?Sized>(
        graph: &G,
        read: &SeedRead,
        strict: bool,
        read_node: impl FnMut(GNodeId) -> SeedValue,
    ) -> SeedAnswer {
        let indexes = graph.derived::<SeedIndexes>();
        {
            let mut slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
            let slots = slots.of(strict);
            match slots.get(read) {
                None if slots.len() >= MAX_SEED_READS || !read.fits() => {
                    return SeedAnswer::Final(None)
                }
                None => {
                    slots.insert(read.clone(), SeedSlot::Asked);
                    return SeedAnswer::Scan;
                }
                Some(SeedSlot::Built(index)) => return SeedAnswer::Final(index.clone()),
                Some(SeedSlot::Asked) => {}
            }
        }
        // Built with the lock released, since the read is a PartiQL expression.
        let index = SeedIndex::build(graph.topology().nodes(), strict, read_node).map(Arc::new);
        let mut slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots
            .of(strict)
            .insert(read.clone(), SeedSlot::Built(index.clone()));
        SeedAnswer::Final(index)
    }
}

/// The indexes of a graph, on their way to a graph with some other nodes. It has those of permissive
/// mode, in which a read depends on the node's payload alone.
#[derive(Debug, Default)]
pub struct SeedEdits(Vec<SeedEdit>);

/// One read of [`SeedEdits`].
#[derive(Debug)]
struct SeedEdit {
    read: SeedRead,
    /// `None` if the next ask builds it: it was only asked for, or it was not exact, which can be
    /// other now.
    index: Option<Arc<SeedIndex>>,
    /// The nodes to take out and then to put in, by their values.
    gone: FxHashMap<SeedKey, Vec<GNodeId>>,
    new: FxHashMap<SeedKey, Vec<GNodeId>>,
}

impl SeedEdit {
    /// Makes the changes. The next ask builds an index that is not exact after them, since another
    /// change can make it exact again.
    fn settle(&mut self) {
        let gone = std::mem::take(&mut self.gone);
        let new = std::mem::take(&mut self.new);
        if gone.is_empty() && new.is_empty() {
            return;
        }
        if let Some(index) = self.index.as_mut().map(Arc::make_mut) {
            index.take_out(gone);
            if !index.put_in(new) {
                self.index = None;
            }
        }
    }
}

impl SeedEdits {
    /// The indexes of `graph`. They are copied only if `graph` is still there when they change.
    pub fn new<G: NodePayloads + ?Sized>(graph: &G) -> Self {
        let indexes = graph.derived::<SeedIndexes>();
        let slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let edit = |(read, slot): (&SeedRead, &SeedSlot)| SeedEdit {
            read: read.clone(),
            index: match (read, slot) {
                (SeedRead::Property(_), SeedSlot::Built(index)) => index.clone(),
                // An id is not in the payload
                (SeedRead::ElementId, _) | (_, SeedSlot::Asked) => None,
            },
            gone: FxHashMap::default(),
            new: FxHashMap::default(),
        };
        SeedEdits(slots.permissive.iter().map(edit).collect())
    }

    /// Whether there is an index to change.
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|edit| edit.index.is_none())
    }

    /// `node` is gone or changes. `value` gives what a read of a property gave there. Until
    /// [`Self::settle`], each node comes after the ones before it.
    pub fn take_out(&mut self, node: GNodeId, value: impl Fn(&BindingsName<'static>) -> SeedValue) {
        for edit in self.0.iter_mut().filter(|edit| edit.index.is_some()) {
            if let SeedRead::Property(name) = &edit.read {
                if let SeedValue::Key(key) = value(name) {
                    edit.gone.entry(key).or_default().push(node);
                }
            }
        }
    }

    /// `node` is new, or has changed. `value` gives what a read of a property gives there. Nodes come
    /// in order, as in [`Self::take_out`].
    pub fn put_in(&mut self, node: GNodeId, value: impl Fn(&BindingsName<'static>) -> SeedValue) {
        for edit in self.0.iter_mut().filter(|edit| edit.index.is_some()) {
            if let SeedRead::Property(name) = &edit.read {
                match value(name) {
                    SeedValue::Key(key) => edit.new.entry(key).or_default().push(node),
                    SeedValue::Null | SeedValue::Missing => {}
                    SeedValue::Inexact => edit.index = None,
                }
            }
        }
    }

    /// Makes the changes so far, so that other nodes can come next.
    pub fn settle(&mut self) {
        self.0.iter_mut().for_each(SeedEdit::settle);
    }

    /// Each node moves to `place`, which keeps their order.
    pub fn shift(&mut self, place: impl Fn(GNodeId) -> GNodeId) {
        self.settle();
        let indexes = self.0.iter_mut().filter_map(|edit| edit.index.as_mut());
        for index in indexes.map(Arc::make_mut) {
            for node in index.nodes.values_mut().flatten() {
                *node = place(*node);
            }
        }
    }

    /// The indexes of the new graph.
    pub fn finish(mut self) -> SeedIndexes {
        self.settle();
        let slot = |edit: SeedEdit| {
            let slot = match edit.index {
                Some(index) => SeedSlot::Built(Some(index)),
                None => SeedSlot::Asked,
            };
            (edit.read, slot)
        };
        let slots = ModeSlots {
            permissive: self.0.into_iter().map(slot).collect(),
            strict: FxHashMap::default(),
        };
        SeedIndexes {
            slots: Mutex::new(slots),
        }
    }
}

/// What [`SeedIndexes::answer`] gives.
#[derive(Debug)]
pub enum SeedAnswer {
    /// Scan this time; a later ask may get an index.
    Scan,
    /// The index for good, or `None` to scan for good: an index that is not exact, or a read
    /// past [`MAX_SEED_READS`] or [`MAX_SEED_NAME_SIZE`].
    Final(Option<Arc<SeedIndex>>),
}

impl SeedAnswer {
    /// The index to use, or `None` to scan.
    pub fn index(self) -> Option<Arc<SeedIndex>> {
        match self {
            SeedAnswer::Scan => None,
            SeedAnswer::Final(index) => index,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{GraphBuilder, SimpleGraph};
    use std::cell::Cell;

    fn build(values: Vec<Value>, strict: bool) -> Option<SeedIndex> {
        let nodes = (0..values.len()).map(|i| GNodeId::new(i as u32));
        SeedIndex::build(nodes, strict, |node| SeedValue::of(&values[node.index()]))
    }

    #[test]
    fn an_index_keeps_nodes_by_value() {
        let values = vec![
            Value::from(3),
            Value::Null,
            Value::from(5),
            Value::Missing,
            Value::from(3),
        ];
        let index = build(values.clone(), false).expect("exact");
        let nodes = |ids: &[u32]| ids.iter().map(|i| GNodeId::new(*i)).collect::<Vec<_>>();
        assert_eq!(
            index.lookup(&SeedKey::Int(3)),
            Some(nodes(&[0, 4]).as_slice())
        );
        assert_eq!(index.lookup(&SeedKey::Int(4)), Some(&[][..]));
        // A string key is not answered by an index of integers.
        assert_eq!(index.lookup(&SeedKey::Str("3".into())), None);
        // MISSING is not exact in strict mode.
        assert!(build(values, true).is_none());
    }

    #[test]
    fn an_index_of_mixed_or_other_values_is_not_exact() {
        assert!(build(vec![Value::from(1), Value::from("1")], false).is_none());
        assert!(build(vec![Value::from(1), Value::from(1.0)], false).is_none());
        let none = build(vec![Value::Null, Value::Missing], false).expect("exact");
        assert_eq!(none.lookup(&SeedKey::Str("x".into())), Some(&[][..]));
        assert_eq!(none.lookup(&SeedKey::Int(1)), Some(&[][..]));
    }

    /// The index [`SeedIndexes::answer`] gives, for tests that do not need to know whether
    /// it is final.
    fn ask_index(
        graph: &SimpleGraph,
        read: &SeedRead,
        strict: bool,
        mut read_node: impl FnMut(GNodeId) -> Value,
    ) -> Option<Arc<SeedIndex>> {
        SeedIndexes::answer(graph, read, strict, |node| SeedValue::of(&read_node(node))).index()
    }

    fn element_id_hint(_key: i64) -> SeedRead {
        SeedRead::ElementId
    }

    fn graph_of(n: u32) -> SimpleGraph {
        let mut g = GraphBuilder::new();
        for i in 0..n {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        g.build().expect("graph")
    }

    #[test]
    fn an_index_is_built_on_the_second_ask_and_kept_with_the_graph() {
        let graph = graph_of(2);
        let hint = element_id_hint(1);
        let reads = Cell::new(0);
        let ask = |strict| {
            ask_index(&graph, &hint, strict, |node| {
                reads.set(reads.get() + 1);
                Value::from(node.index() as i64)
            })
        };
        assert!(ask(false).is_none());
        assert_eq!(reads.get(), 0);
        let index = ask(false).expect("built");
        assert_eq!(index.lookup(&SeedKey::Int(1)), Some(&[GNodeId::new(1)][..]));
        assert_eq!(reads.get(), 2);
        // Any later ask, from this plan or another, gets the same index.
        assert!(Arc::ptr_eq(&ask(false).expect("kept"), &index));
        assert_eq!(reads.get(), 2);
        // Strict mode has its own index, since MISSING makes one not exact there.
        assert!(ask(true).is_none());
        assert!(ask(true).is_some());
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn each_graph_value_has_its_own_indexes() {
        let (a, b) = (graph_of(2), graph_of(3));
        let hint = element_id_hint(2);
        let ask =
            |g: &SimpleGraph| ask_index(g, &hint, false, |node| Value::from(node.index() as i64));
        assert!(ask(&a).is_none());
        let index = ask(&a).expect("built over a");
        assert_eq!(index.lookup(&SeedKey::Int(2)), Some(&[][..]));
        // Another graph starts at the first ask, and gets its own index.
        assert!(ask(&b).is_none());
        let index = ask(&b).expect("built over b");
        assert_eq!(index.lookup(&SeedKey::Int(2)), Some(&[GNodeId::new(2)][..]));
        // The first graph keeps its index.
        assert_eq!(
            ask(&a).expect("kept over a").lookup(&SeedKey::Int(2)),
            Some(&[][..])
        );
    }

    fn property_hint(name: BindingsName<'static>) -> SeedRead {
        SeedRead::Property(name)
    }

    #[test]
    fn case_variants_of_an_insensitive_name_share_one_index() {
        let graph = graph_of(2);
        let builds = Cell::new(0);
        let ask = |name: BindingsName<'static>| {
            ask_index(&graph, &property_hint(name), false, |node| {
                if node.index() == 0 {
                    builds.set(builds.get() + 1);
                }
                Value::from(node.index() as i64)
            })
        };
        let insensitive = |s: &'static str| BindingsName::CaseInsensitive(s.into());
        assert!(ask(insensitive("name")).is_none());
        assert!(ask(insensitive("NAME")).is_some());
        assert!(ask(insensitive("nAmE")).is_some());
        assert_eq!(builds.get(), 1);
        // A case-sensitive name reads only that name, so it has its own index.
        assert!(ask(BindingsName::CaseSensitive("NAME".into())).is_none());
        assert!(ask(BindingsName::CaseSensitive("NAME".into())).is_some());
        assert_eq!(builds.get(), 2);
    }

    #[test]
    fn a_graph_keeps_at_most_max_seed_reads_per_mode() {
        let graph = graph_of(2);
        let reads = Cell::new(0);
        let answer = |i: usize, strict: bool| {
            let name = BindingsName::CaseSensitive(format!("p{i}").into());
            SeedIndexes::answer(&graph, &property_hint(name), strict, |_| {
                reads.set(reads.get() + 1);
                SeedValue::Key(SeedKey::Int(1))
            })
        };
        let ask = |i: usize, strict: bool| answer(i, strict).index();
        for i in 0..MAX_SEED_READS + 4 {
            let (first, second) = (answer(i, false), answer(i, false));
            if i < MAX_SEED_READS {
                assert!(matches!(first, SeedAnswer::Scan), "read {i}");
                assert!(matches!(second, SeedAnswer::Final(Some(_))), "read {i}");
            } else {
                // Past the bound, the first ask is already final: scan for good.
                assert!(matches!(first, SeedAnswer::Final(None)), "read {i}");
                assert!(matches!(second, SeedAnswer::Final(None)), "read {i}");
            }
        }
        // Only the first MAX_SEED_READS reads built an index, over 2 nodes each.
        assert_eq!(reads.get(), 2 * MAX_SEED_READS);
        let indexes = graph.derived::<SeedIndexes>();
        let mut slots = indexes.slots.lock().expect("lock");
        assert_eq!(slots.of(false).len(), MAX_SEED_READS);
        // The bound is per mode: strict mode still has room.
        assert!(slots.of(true).is_empty());
        drop(slots);
        assert!(ask(0, true).is_none());
        assert!(ask(0, true).is_some());
    }

    #[test]
    fn an_answer_says_whether_it_is_final() {
        let graph = graph_of(2);
        let ask = |hint: &SeedRead, values: [Value; 2]| {
            SeedIndexes::answer(&graph, hint, false, |node| {
                SeedValue::of(&values[node.index()])
            })
        };
        let ints = || [Value::from(0), Value::from(1)];
        // A first ask scans, and only then: the second builds an exact index.
        let exact = property_hint(BindingsName::CaseSensitive("exact".into()));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Scan));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Final(Some(_))));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Final(Some(_))));
        // An index that is not exact scans for good.
        let mixed = property_hint(BindingsName::CaseSensitive("mixed".into()));
        let both = || [Value::from(0), Value::from("1")];
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Scan));
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Final(None)));
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Final(None)));
        // A name past MAX_SEED_NAME_SIZE scans for good and takes no slot.
        let long = property_hint(BindingsName::CaseSensitive(
            "n".repeat(MAX_SEED_NAME_SIZE + 1).into(),
        ));
        assert!(matches!(ask(&long, ints()), SeedAnswer::Final(None)));
        let at = property_hint(BindingsName::CaseSensitive(
            "n".repeat(MAX_SEED_NAME_SIZE).into(),
        ));
        assert!(
            matches!(ask(&at, ints()), SeedAnswer::Scan),
            "a name at the limit fits"
        );
        let slots = graph.derived::<SeedIndexes>();
        assert_eq!(slots.slots.lock().expect("lock").of(false).len(), 3);
    }

    #[test]
    fn a_graph_counts_the_indexes_it_keeps() {
        let nodes = 100;
        let graph = graph_of(nodes);
        let ask = |name: &str, text: &str| {
            let hint = property_hint(BindingsName::CaseSensitive(name.to_string().into()));
            ask_index(&graph, &hint, false, |n| {
                Value::from(format!("{text}{}", n.index()))
            })
        };
        assert_eq!(SeedIndexes::heap_bytes(&graph), 0);
        assert!(ask("a", "short").is_none());
        assert_eq!(SeedIndexes::heap_bytes(&graph), 0, "only asked for");
        assert!(ask("a", "short").is_some());
        let one = SeedIndexes::heap_bytes(&graph);
        let slot = size_of::<(SeedKey, Vec<GNodeId>)>();
        assert!(one > nodes as usize * (slot + "short".len()), "{one}");
        let text = "x".repeat(1_000);
        ask("b", &text);
        assert!(ask("b", &text).is_some());
        assert!(SeedIndexes::heap_bytes(&graph) > 2 * one + nodes as usize * text.len());
    }

    #[test]
    fn graphs_that_share_a_topology_do_not_share_indexes() {
        // The same nodes with other payloads, which a property read would read. This read
        // ignores payloads, so only the slots tell the two graphs apart.
        let a = graph_of(2);
        let b = SimpleGraph::try_from_parts(
            a.topology().clone(),
            vec![Some(Value::from(1)), None].into_boxed_slice(),
        )
        .expect("graph");
        let hint = element_id_hint(1);
        let ask =
            |g: &SimpleGraph| ask_index(g, &hint, false, |node| Value::from(node.index() as i64));
        assert!(ask(&a).is_none());
        assert!(ask(&a).is_some());
        assert!(ask(&b).is_none(), "b asks for the first time");
    }
}
