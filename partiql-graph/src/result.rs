use crate::plan::{BindSpec, ValueFilter};
use crate::types::GraphTypes;

/// The index of a variable in a searched path pattern's table of binders.
pub type Slot = u16;

/// A result that is a node,edge,node.
#[derive(Debug, Clone)]
pub struct Triple<GT: GraphTypes> {
    pub lhs: GT::NodeId,
    pub e: GT::EdgeId,
    pub rhs: GT::NodeId,
}

/// One path of [`Paths`].
#[derive(Debug, Hash, Eq, PartialEq)]
pub struct PathPatternNodes<'p, GT: GraphTypes> {
    pub head: &'p GT::NodeId,
    pub tail: &'p [(GT::EdgeId, GT::NodeId)],
    /// For a path found by a search (a path pattern with quantifiers or inner path modes), the
    /// named variables it binds: each position of the path, from 0, and the slot of a variable
    /// bound there, in path order. A position can bind several, or none. Empty for other paths,
    /// whose binders are fixed by position.
    pub names: &'p [(u32, Slot)],
    /// For a searched path, the first position each slot binds, if any.
    pub firsts: &'p [Option<u32>],
}

impl<GT: GraphTypes> Clone for PathPatternNodes<'_, GT> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<GT: GraphTypes> Copy for PathPatternNodes<'_, GT> {}

/// The paths of one path pattern, one after the other in shared buffers, so that a path takes no
/// allocation of its own.
#[derive(Debug, Clone)]
pub struct Paths<GT: GraphTypes> {
    /// The number of slots of a searched path pattern, or 0.
    slots: usize,
    heads: Vec<GT::NodeId>,
    /// Where the steps and the names of each path end.
    ends: Vec<(usize, usize)>,
    tail: Vec<(GT::EdgeId, GT::NodeId)>,
    names: Vec<(u32, Slot)>,
    /// `slots` entries for each path.
    firsts: Vec<Option<u32>>,
}

impl<GT: GraphTypes> Paths<GT> {
    /// No paths, of a path pattern with `slots` slots, or 0 when its binders are fixed by position.
    pub(crate) fn new(slots: usize) -> Self {
        Paths {
            slots,
            heads: vec![],
            ends: vec![],
            tail: vec![],
            names: vec![],
            firsts: vec![],
        }
    }

    pub fn len(&self) -> usize {
        self.heads.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<PathPatternNodes<'_, GT>> {
        let head = self.heads.get(index)?;
        let (from, to) = (self.starts(index), self.ends[index]);
        Some(PathPatternNodes {
            head,
            tail: &self.tail[from.0..to.0],
            names: &self.names[from.1..to.1],
            firsts: &self.firsts[index * self.slots..(index + 1) * self.slots],
        })
    }

    /// The path added last.
    pub(crate) fn last(&self) -> Option<PathPatternNodes<'_, GT>> {
        self.get(self.len().checked_sub(1)?)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = PathPatternNodes<'_, GT>> {
        let mut from = (0, 0);
        self.heads.iter().enumerate().map(move |(index, head)| {
            let to = self.ends[index];
            let path = PathPatternNodes {
                head,
                tail: &self.tail[from.0..to.0],
                names: &self.names[from.1..to.1],
                firsts: &self.firsts[index * self.slots..(index + 1) * self.slots],
            };
            from = to;
            path
        })
    }

    /// Where the steps and the names of path `index` start.
    fn starts(&self, index: usize) -> (usize, usize) {
        match index.checked_sub(1) {
            Some(before) => self.ends[before],
            None => (0, 0),
        }
    }

    /// Adds a step to the path that [`Self::end_path`] will add.
    pub(crate) fn push_step(&mut self, edge: GT::EdgeId, node: GT::NodeId) {
        self.tail.push((edge, node));
    }

    /// Binds `slot` at `position` of the path that [`Self::end_path`] will add.
    pub(crate) fn push_name(&mut self, position: u32, slot: Slot) {
        self.names.push((position, slot));
    }

    /// Adds the path from `head` with the steps and the names pushed since the last one.
    pub(crate) fn end_path(&mut self, head: GT::NodeId) {
        let (_, names) = self.starts(self.heads.len());
        let firsts = self.firsts.len();
        self.firsts.resize(firsts + self.slots, None);
        for (position, slot) in &self.names[names..] {
            if let Some(first) = self.firsts.get_mut(firsts + usize::from(*slot)) {
                first.get_or_insert(*position);
            }
        }
        self.heads.push(head);
        self.ends.push((self.tail.len(), self.names.len()));
    }

    /// Adds the path of `tail` from `head`, with no names.
    pub(crate) fn push(&mut self, head: &GT::NodeId, tail: &[(GT::EdgeId, GT::NodeId)]) {
        self.tail.extend_from_slice(tail);
        self.end_path(head.clone());
    }

    /// Removes the last path.
    pub(crate) fn pop(&mut self) {
        if self.heads.pop().is_some() {
            self.ends.pop();
            let (tail, names) = self.starts(self.heads.len());
            self.tail.truncate(tail);
            self.names.truncate(names);
            self.firsts.truncate(self.heads.len() * self.slots);
        }
    }

    /// Keeps the paths for which `keep` is true, in order.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(PathPatternNodes<'_, GT>) -> bool) {
        let mut kept = Paths::new(self.slots);
        for path in self.iter().filter(|path| keep(*path)) {
            kept.names.extend_from_slice(path.names);
            kept.push(path.head, path.tail);
        }
        *self = kept;
    }

    /// Adds every path of `other`, of the same path pattern.
    pub(crate) fn append(&mut self, other: Self) {
        if self.is_empty() {
            *self = other;
            return;
        }
        for path in other.iter() {
            self.names.extend_from_slice(path.names);
            self.push(path.head, path.tail);
        }
    }
}

/// A graph 'element'; either a node or an edge.
#[derive(Debug, PartialEq, Eq, Hash, Clone)]
#[non_exhaustive]
pub enum GraphElement<'a, GT: GraphTypes> {
    Node(&'a GT::NodeId),
    Edge(&'a GT::EdgeId),
}

/// A node or an edge, owned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Item<GT: GraphTypes> {
    Node(GT::NodeId),
    Edge(GT::EdgeId),
}

impl<GT: GraphTypes> Item<GT> {
    pub fn element(&self) -> GraphElement<'_, GT> {
        match self {
            Item::Node(n) => GraphElement::Node(n),
            Item::Edge(e) => GraphElement::Edge(e),
        }
    }
}

impl<'p, GT: GraphTypes> PathPatternNodes<'p, GT> {
    pub fn len(&self) -> usize {
        1 + (self.tail.len() * 2)
    }

    #[allow(dead_code)] // TODO remove once graph planning is implemented
    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn iter(&self) -> impl Iterator<Item = GraphElement<'p, GT>> {
        let head = std::iter::once(GraphElement::Node(self.head));
        let tail = self
            .tail
            .iter()
            .flat_map(|(e, n)| [GraphElement::Edge(e), GraphElement::Node(n)].into_iter());
        head.chain(tail)
    }

    /// The last node of the path.
    pub(crate) fn last(&self) -> &'p GT::NodeId {
        self.tail.last().map_or(self.head, |(_, node)| node)
    }

    /// The nodes of the path, from its head.
    pub fn nodes(&self) -> impl Iterator<Item = &'p GT::NodeId> {
        std::iter::once(self.head).chain(self.tail.iter().map(|(_, n)| n))
    }

    /// The element at `position`: the head at 0, then each edge and the node after it.
    pub fn element(&self, position: usize) -> Option<GraphElement<'p, GT>> {
        match position {
            0 => Some(GraphElement::Node(self.head)),
            p if p % 2 == 1 => self.tail.get(p / 2).map(|(e, _)| GraphElement::Edge(e)),
            p => self.tail.get(p / 2 - 1).map(|(_, n)| GraphElement::Node(n)),
        }
    }
}

/// The variables of the paths of a searched path pattern: each slot's binder, and whether it is
/// a group variable, which binds a list, where the whole path is seen.
#[derive(Debug, Clone)]
pub struct PathSlots {
    pub group: Vec<bool>,
}

/// Tests of the paths of one path pattern that read variables of others, so only a joined row can
/// answer them.
#[derive(Debug, Clone)]
pub(crate) struct WaitingTests<GT: GraphTypes> {
    /// The WHERE of each group, and the variables of other path patterns it reads.
    pub wheres: Vec<(ValueFilter, Vec<BindSpec<GT>>)>,
    /// For each path, the ways it was found that differ in which repetitions ran, each with the
    /// tests of those repetitions. The path passes when all the tests of one way are true: a WHERE
    /// is tested before equal paths become one (SQL/PGQ §10.4 GR 9a and GR 14).
    pub ways: Vec<Vec<Vec<RepetitionTest<GT>>>>,
}

/// The test of one repetition of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepetitionTest<GT: GraphTypes> {
    /// The index of the group's WHERE in [`WaitingTests::wheres`].
    pub group: usize,
    /// The elements of its own path pattern that the WHERE sees, by slot, and the lists.
    pub singles: Vec<(Slot, Item<GT>)>,
    pub groups: Vec<(Slot, Vec<Item<GT>>)>,
}

/// A result of matching against a [`PathPatternMatch`]
#[derive(Debug, Clone)]
pub struct PathPatternBinding<GT: GraphTypes> {
    /// The binder at each position of a path; for a searched path pattern, the binder of each
    /// slot.
    pub binders: Vec<BindSpec<GT>>,
    /// Its paths, each once.
    pub bindings: Paths<GT>,
    /// For a searched path pattern, its slots; `None` when binders are fixed by position.
    pub slots: Option<PathSlots>,
    /// The tests of its paths that wait for the join, if any.
    pub(crate) waiting: Option<WaitingTests<GT>>,
}

impl<GT: GraphTypes> PathPatternBinding<GT> {
    /// The element of `path` that binder `index` binds first: by position for a fixed path
    /// pattern, by slot for a searched one.
    pub fn first_element<'p>(
        &self,
        path: PathPatternNodes<'p, GT>,
        index: usize,
    ) -> Option<GraphElement<'p, GT>> {
        match self.slots {
            None => path.element(index),
            Some(_) => match path.firsts.get(index) {
                Some(Some(pos)) => path.element(*pos as usize),
                _ => None,
            },
        }
    }

    /// The singleton and the group variables `path` binds, by the index of their binder: each
    /// named binder with its first element, and each group binder with all of its elements in
    /// path order. A fixed path pattern binds every position, anonymous ones included; a later
    /// position with the same name is a join and binds the same element.
    ///
    /// They replace what `bound` has. A caller passes one `bound` for many paths, so that no path
    /// takes an allocation of its own unless it has a group variable.
    pub fn bind<'p>(
        &self,
        path: PathPatternNodes<'p, GT>,
        bound: &mut Bound<'p, GT>,
    ) -> Result<(), &'static str> {
        bound.singles.clear();
        bound.groups.clear();
        let Some(slots) = &self.slots else {
            bound.singles.extend(path.iter().enumerate());
            return Ok(());
        };
        // Each slot's place among the groups, or whether a single slot is bound yet: one step
        // per name.
        bound.group_at.clear();
        bound.single_seen.clear();
        bound.single_seen.resize(slots.group.len(), false);
        for (slot, group) in slots.group.iter().enumerate() {
            bound.group_at.push(group.then_some(bound.groups.len()));
            if *group {
                bound.groups.push((slot, vec![]));
            }
        }
        for (pos, slot) in path.names {
            let slot = usize::from(*slot);
            let element = path
                .element(*pos as usize)
                .ok_or("a variable bound at a position the path does not have")?;
            match bound.group_at.get(slot) {
                Some(Some(at)) => bound.groups[*at].1.push(element),
                Some(None) => {
                    if !bound.single_seen[slot] {
                        bound.single_seen[slot] = true;
                        bound.singles.push((slot, element));
                    }
                }
                None => return Err("a variable with a slot the program does not have"),
            }
        }
        Ok(())
    }
}

/// The variables of one path, by the index of their binder, from [`PathPatternBinding::bind`].
#[derive(Debug)]
pub struct Bound<'p, GT: GraphTypes> {
    pub singles: Vec<(usize, GraphElement<'p, GT>)>,
    pub groups: Vec<(usize, Vec<GraphElement<'p, GT>>)>,
    group_at: Vec<Option<usize>>,
    single_seen: Vec<bool>,
}

impl<GT: GraphTypes> Default for Bound<'_, GT> {
    fn default() -> Self {
        Bound {
            singles: vec![],
            groups: vec![],
            group_at: vec![],
            single_seen: vec![],
        }
    }
}
