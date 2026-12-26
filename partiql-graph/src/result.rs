use crate::plan::{BindSpec, ValueFilter};
use crate::types::GraphTypes;
use indexmap::IndexSet;
use rustc_hash::FxBuildHasher;

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// The index of a variable in a searched path pattern's table of binders.
pub type Slot = u16;

/// A result that is a node,edge,node.
#[derive(Debug, Clone)]
pub struct Triple<GT: GraphTypes> {
    pub lhs: GT::NodeId,
    pub e: GT::EdgeId,
    pub rhs: GT::NodeId,
}

/// Nodes corresponding to a path pattern
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct PathPatternNodes<GT: GraphTypes> {
    pub head: GT::NodeId,
    pub tail: Vec<(GT::EdgeId, GT::NodeId)>,
    /// For a path found by a search (a path pattern with quantifiers or inner path modes), the
    /// named variables it binds: each position of the path, from 0, and the slot of a variable
    /// bound there, in path order. A position can bind several, or none. Empty for other paths,
    /// whose binders are fixed by position.
    pub names: Vec<(u32, Slot)>,
    /// For a searched path, the first position each slot binds, if any.
    pub firsts: Vec<Option<u32>>,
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

impl<GT: GraphTypes> PathPatternNodes<GT> {
    pub fn len(&self) -> usize {
        1 + (self.tail.len() * 2)
    }

    #[allow(dead_code)] // TODO remove once graph planning is implemented
    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn iter(&self) -> impl Iterator<Item = GraphElement<'_, GT>> {
        let head = std::iter::once(GraphElement::Node(&self.head));
        let tail = self
            .tail
            .iter()
            .flat_map(|(e, n)| [GraphElement::Edge(e), GraphElement::Node(n)].into_iter());
        head.chain(tail)
    }

    /// The nodes of the path, from its head.
    pub fn nodes(&self) -> impl Iterator<Item = &GT::NodeId> {
        std::iter::once(&self.head).chain(self.tail.iter().map(|(_, n)| n))
    }

    /// The element at `position`: the head at 0, then each edge and the node after it.
    pub fn element(&self, position: usize) -> Option<GraphElement<'_, GT>> {
        match position {
            0 => Some(GraphElement::Node(&self.head)),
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
    pub bindings: FxIndexSet<PathPatternNodes<GT>>,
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
        path: &'p PathPatternNodes<GT>,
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
    pub fn bound<'p>(
        &self,
        path: &'p PathPatternNodes<GT>,
        singles: &mut Vec<(usize, GraphElement<'p, GT>)>,
        groups: &mut Vec<(usize, Vec<GraphElement<'p, GT>>)>,
    ) -> Result<(), &'static str> {
        let Some(slots) = &self.slots else {
            singles.extend(path.iter().enumerate());
            return Ok(());
        };
        // Each slot's place among `groups`, or whether a single slot is bound yet: one step
        // per name.
        let mut group_at: Vec<Option<usize>> = vec![None; slots.group.len()];
        let mut single_seen = vec![false; slots.group.len()];
        for (slot, group) in slots.group.iter().enumerate() {
            if *group {
                group_at[slot] = Some(groups.len());
                groups.push((slot, vec![]));
            }
        }
        for (pos, slot) in &path.names {
            let slot = usize::from(*slot);
            let element = path
                .element(*pos as usize)
                .ok_or("a variable bound at a position the path does not have")?;
            match group_at.get(slot) {
                Some(Some(at)) => groups[*at].1.push(element),
                Some(None) => {
                    if !single_seen[slot] {
                        single_seen[slot] = true;
                        singles.push((slot, element));
                    }
                }
                None => return Err("a variable with a slot the program does not have"),
            }
        }
        Ok(())
    }
}
