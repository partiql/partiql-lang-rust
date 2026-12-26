use crate::engine::{kept_path_cost, GraphEngine, Steps, Stop};
use crate::kernel::{CmpOp, Operable, Operand};
use crate::result::{
    GraphElement, Item, PathPatternBinding, PathPatternNodes, RepetitionTest, Slot,
};
use partiql_logical::graph::bind_name::BindNameExt;

use crate::plan::{
    BindSpec, GraphPatternMatch, MatchMode, NodeMatch, PathElement, PathGroup, PathMode,
    PathPatternMatch, SearchPrefix, TripleStepMatch, ValueFilter,
};
use crate::search::{PathProgram, Search};
use crate::string_graph::StringGraphTypes;
use crate::types::GraphTypes;
use crate::unroll::Unrolled;
use indexmap::{IndexMap, IndexSet};
use partiql_value::{Bag, BindingsName, List, Tuple, Value};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use smallvec::{smallvec, SmallVec};
use std::borrow::Cow;
use std::marker::PhantomData;

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;
type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;

/// The plan groups the matches by a variable that its pattern does not bind.
const UNKNOWN_GROUP: &str = "an unknown group";

/// An evaluator for [`PathPatternMatch`]s over a graph.
pub struct GraphEvaluator<GT: GraphTypes, G: GraphEngine<GT>> {
    graph: G,
    ends_only: bool,
    phantom: PhantomData<GT>,
}

/// The most rows a counted match may give: `eval_matches` gives each path a `u32` row index.
const MAX_COUNTED_ROWS: u64 = u32::MAX as u64 + 1;

impl<GT: GraphTypes, G: GraphEngine<GT>> GraphEvaluator<GT, G> {
    pub fn new(graph: G) -> Self {
        Self {
            graph,
            ends_only: false,
            phantom: PhantomData,
        }
    }

    /// The same evaluator for a caller that reads no whole path: [`Self::visit_rows`] gives
    /// `None` for each. A path that the query reads only through its ends
    /// ([`PathPatternMatch::Reach`] and [`PathPatternMatch::SelectiveEnds`]) is then not built, which saves work.
    #[must_use]
    pub fn with_ends_only(mut self) -> Self {
        self.ends_only = true;
        self
    }

    /// Matches `matcher` and returns one tuple per match, from each named variable to its
    /// payload, which `payload` reads. A variable whose element has no payload, or a `MISSING`
    /// one, is left out.
    pub fn eval<'v>(
        &self,
        matcher: &PathPatternMatch<StringGraphTypes>,
        payload: impl Fn(&GraphElement<'_, GT>) -> Option<Cow<'v, Value>>,
    ) -> Value {
        self.eval_rows(matcher, |named, groups, _| {
            let mut kvs: Tuple = named
                .iter()
                .filter_map(|(name, elt)| match payload(elt) {
                    None => None,
                    Some(v) if matches!(*v, Value::Missing) => None,
                    Some(v) => Some((*name, v.into_owned())),
                })
                .collect();
            // A group variable is the list of its elements' payloads, in path order (RFC-0033),
            // MISSING for an element with none, as PartiQL's absent value.
            for (name, elements) in groups {
                let list: List = elements
                    .iter()
                    .map(|elt| payload(elt).map_or(Value::Missing, Cow::into_owned))
                    .collect();
                kvs.insert(name, Value::from(list));
            }
            Value::from(kvs)
        })
    }

    /// Matches `matcher` and returns a bag of one row per match. `row` builds each row from the
    /// match's named variables and their elements, in the order the pattern declares them, from
    /// its group variables, each with its elements in path order, and from the number of edges
    /// of each path pattern's path, in pattern order, `None` when the row has no path for it
    /// (for path variables, SQL/PGQ §6.10).
    pub fn eval_rows<F>(&self, matcher: &PathPatternMatch<StringGraphTypes>, mut row: F) -> Value
    where
        F: FnMut(
            &[(&str, GraphElement<'_, GT>)],
            &[(&str, Vec<GraphElement<'_, GT>>)],
            &[Option<usize>],
        ) -> Value,
    {
        // encode plan
        let matcher = self.graph.convert_pathpattern_match(matcher);
        // query for the matches
        let Ok(matches) = self.eval_matches(matcher) else {
            // The engine has recorded why it stopped.
            return Value::Missing;
        };
        let mut results = Vec::with_capacity(matches.rows.len());
        match self.emit_rows(&matches, true, |named, groups, lengths, _| {
            results.push(row(named, groups, lengths));
        }) {
            Ok(()) => Value::from(Bag::from(results)),
            Err(Stop) => Value::Missing,
        }
    }

    /// Matches `matcher` and calls `row` once per match, in order, with what
    /// [`Self::eval_rows`] passes its `row`, for a caller that keeps its rows in its own
    /// values. It does the same work and stops at the same point. `false` when matching
    /// stopped; the engine has recorded why.
    /// `row` also gets each path pattern's whole path, in pattern order, with the elements that
    /// no variable names. It is `None` when the row has no path for it, and always for an evaluator
    /// built with [`Self::with_ends_only`].
    pub fn visit_rows<F>(&self, matcher: &PathPatternMatch<StringGraphTypes>, row: F) -> bool
    where
        F: FnMut(
            &[(&str, GraphElement<'_, GT>)],
            &[(&str, Vec<GraphElement<'_, GT>>)],
            &[Option<usize>],
            &[Option<&PathPatternNodes<GT>>],
        ),
    {
        let matcher = self.graph.convert_pathpattern_match(matcher);
        match self.eval_matches(matcher) {
            Ok(matches) => self.emit_rows(&matches, true, row).is_ok(),
            Err(Stop) => false,
        }
    }

    /// The number of rows [`Self::eval_rows`] returns for `matcher`, for a caller that reads no
    /// column of a row. `None` when matching stopped; the engine has recorded why.
    ///
    /// A single node pattern counts the nodes that match, from the graph's own counts by label
    /// when it has no WHERE ([`count_nodes`](crate::engine::GraphExpand::count_nodes)), and one
    /// step that tests only its edge's label counts edges the same way
    /// ([`count_edges`](crate::engine::GraphExpand::count_edges)).
    ///
    /// A series of steps with no filter on the whole path counts its last level instead of
    /// keeping it, since a series yields distinct paths:
    /// [`expand`](crate::engine::GraphExpand::expand) returns each `(edge, node)` step once.
    /// Other patterns match as for [`Self::eval_rows`], and only the rows are not built. Both do
    /// the same work, keep the same counts and stop at the same point as [`Self::eval_rows`],
    /// except where a count replaces matching: the counts by label above, a last step that
    /// [`count_steps`](crate::engine::GraphExpand::count_steps) counts per path, and a
    /// two-step series that [`count_two_steps`](crate::engine::GraphExpand::count_two_steps)
    /// counts per middle node, and one quantified edge that [`Unrolled`] counts level by level.
    /// Those charge only the work they do (see
    /// [`GraphExpand`](crate::engine::GraphExpand)), which can be less or, on a sparse graph,
    /// more than matching charges. The results and errors are the same.
    pub fn count_rows(&self, matcher: &PathPatternMatch<StringGraphTypes>) -> Option<usize> {
        let matcher = self.graph.convert_pathpattern_match(matcher);
        // A small bounded quantifier is counted level by level, not searched. Like the counts
        // above, it charges the work it does (see `Unrolled::count`).
        if let Some(unrolled) = Unrolled::of(&matcher) {
            self.graph.set_pattern(0, 1);
            let rows = unrolled.count(&self.graph).ok()?;
            return Some(rows);
        }
        if let PathPatternMatch::Node(node) = &matcher {
            self.graph.set_pattern(0, 1);
            let nodes = match self.graph.count_nodes(node) {
                Some(nodes) => nodes,
                None => self.graph.heads(node).map(|heads| heads.len()),
            };
            return nodes
                .and_then(|nodes| add_counted_rows(&self.graph, 0, nodes))
                .ok();
        }
        if !counts_last_level(&matcher) {
            let matches = self.eval_matches(matcher).ok()?;
            self.emit_rows(&matches, false, |_, _, _, _| {}).ok()?;
            return Some(matches.rows.len());
        }
        self.graph.set_pattern(0, 1);
        let mut count = Count::default();
        self.eval_path_pattern(matcher, false, Some(&mut count))
            .ok()?;
        Some(count.rows)
    }

    /// Matches `matcher` and calls `group` once per element that `variable`, a named variable of
    /// it that is not a group variable, binds, with the number of matches where it does. The
    /// elements come in the order of their first matches, and the numbers add up to
    /// [`Self::count_rows`]. `false` when matching stopped; the engine has recorded why.
    ///
    /// A series of steps with no filter on the whole path does not keep its last level, and
    /// counts it with [`count_steps`](crate::engine::GraphExpand::count_steps) where it can, as
    /// [`Self::count_rows`] does, for the same charges. Other patterns match as for
    /// [`Self::eval_rows`].
    pub fn visit_groups<F>(
        &self,
        matcher: &PathPatternMatch<StringGraphTypes>,
        variable: &str,
        mut group: F,
    ) -> bool
    where
        F: FnMut(GraphElement<'_, GT>, i64),
    {
        let matcher = self.graph.convert_pathpattern_match(matcher);
        let mut count = Count {
            rows: 0,
            groups: Some(Groups {
                variable,
                matches: FxIndexMap::default(),
                last: None,
            }),
        };
        let done = if counts_last_level(&matcher) {
            self.graph.set_pattern(0, 1);
            self.eval_path_pattern(matcher, false, Some(&mut count))
                .map(drop)
        } else {
            let mut unbound = false;
            self.eval_matches(matcher)
                .and_then(|matches| {
                    self.emit_rows(&matches, true, |named, _, _, _| {
                        let bound = named.iter().find(|(name, _)| *name == variable);
                        match (bound, &mut count.groups) {
                            (Some((_, element)), Some(groups)) => groups.add(element, 1),
                            _ => unbound = true,
                        }
                    })
                })
                .and_then(|()| match unbound {
                    true => Err(self.graph.invalid_plan(UNKNOWN_GROUP)),
                    false => Ok(()),
                })
        };
        if done.is_err() {
            return false;
        }
        for (element, matches) in count.groups.into_iter().flat_map(|g| g.matches) {
            // At most `MAX_COUNTED_ROWS` in all, so it always fits.
            let Ok(matches) = i64::try_from(matches) else {
                self.graph.too_large();
                return false;
            };
            match &element {
                GroupElement::Node(n) => group(GraphElement::Node(n), matches),
                GroupElement::Edge(e) => group(GraphElement::Edge(e), matches),
            }
        }
        true
    }

    /// Adds `found` paths, where the variable of the groups binds `element`, to `count`. Stops
    /// as too large when the sum passes the rows a join can index, [`MAX_COUNTED_ROWS`], or a
    /// `usize`, as matching the paths would, so the count never wraps or saturates. With groups
    /// and no `element`, the plan is not valid: the groups would add up to fewer than the paths.
    fn add_count(
        &self,
        count: &mut Count<'_, GT>,
        element: Option<GraphElement<'_, GT>>,
        found: usize,
    ) -> Result<(), Stop> {
        count.rows = add_counted_rows(&self.graph, count.rows, found)?;
        match (&mut count.groups, element) {
            (Some(groups), Some(element)) if found > 0 => groups.add(&element, found),
            (Some(_), None) => return Err(self.graph.invalid_plan(UNKNOWN_GROUP)),
            _ => {}
        }
        Ok(())
    }

    /// Calls `row` once per match, in order, with what [`Self::eval_rows`] passes its `row`.
    /// With `build` false, `row` reads no argument, so a match of path patterns that were not
    /// searched is not decoded, and `row` is not called: the caller reads the number of rows
    /// from `matches`. A searched path pattern still charges the reading of each row's
    /// variables.
    fn emit_rows<F>(&self, matches: &Matches<GT>, build: bool, mut row: F) -> Result<(), Stop>
    where
        F: FnMut(
            &[(&str, GraphElement<'_, GT>)],
            &[(&str, Vec<GraphElement<'_, GT>>)],
            &[Option<usize>],
            &[Option<&PathPatternNodes<GT>>],
        ),
    {
        // decode binders to tuple keys for result tuples, path pattern by path pattern
        let keys: Vec<Vec<String>> = matches
            .paths
            .iter()
            .map(|p| {
                p.binders
                    .iter()
                    .map(|b| self.graph.binder_name(b))
                    .collect()
            })
            .collect();

        // Each named variable once, at its first position: (path pattern, position, name).
        // Computed once, so each row costs its width, not its width squared.
        let mut firsts: Vec<(usize, usize, &str)> = vec![];
        for (p, keys) in keys.iter().enumerate() {
            for (pos, key) in keys.iter().enumerate() {
                if !key.is_anon() && firsts.iter().all(|(_, _, name)| name != key) {
                    firsts.push((p, pos, key.as_str()));
                }
            }
        }

        // The number of edges of each path pattern's path in a row: the length of its stored
        // path, read in O(1). A path's edges were charged when it was stored.
        let mut lengths: Vec<Option<usize>> = vec![None; matches.paths.len()];
        let mut whole: Vec<Option<&PathPatternNodes<GT>>> = vec![None; matches.paths.len()];
        if matches.paths.iter().any(|p| p.slots.is_some()) {
            // A searched path pattern binds its variables by slot, not by position.
            let mut singles = vec![];
            let mut groups = vec![];
            for match_row in &matches.rows {
                let mut named: Vec<(&str, GraphElement<'_, GT>)> = vec![];
                let mut grouped: Vec<(&str, Vec<GraphElement<'_, GT>>)> = vec![];
                for (p, (path, row)) in matches.paths.iter().zip(match_row).enumerate() {
                    lengths[p] = None;
                    whole[p] = None;
                    let Some(nodes) = path.bindings.get_index(*row as usize) else {
                        continue;
                    };
                    lengths[p] = Some(nodes.tail.len());
                    whole[p] = (!self.ends_only).then_some(nodes);
                    singles.clear();
                    groups.clear();
                    // Sorting the path's names into variables reads each one: charged first.
                    self.graph.set_pattern(p, matches.paths.len());
                    let reading = nodes
                        .names
                        .len()
                        .saturating_add(path.slots.as_ref().map_or(0, |s| s.group.len()));
                    if self.graph.charge(reading).is_err() {
                        return Err(Stop);
                    }
                    if let Err(what) = path.bound(nodes, &mut singles, &mut groups) {
                        let _ = self.graph.invalid_plan(what);
                        return Err(Stop);
                    }
                    for (index, element) in singles.drain(..) {
                        let name = keys[p][index].as_str();
                        if !name.is_anon() && named.iter().all(|(n, _)| *n != name) {
                            named.push((name, element));
                        }
                    }
                    // Each list of a group variable is read once per row, to aggregate it or
                    // list its payloads, so it costs its length.
                    let entries = groups
                        .iter()
                        .fold(0usize, |n, (_, e)| n.saturating_add(e.len()));
                    if entries > 0 {
                        self.graph.set_pattern(p, matches.paths.len());
                        if self.graph.charge(entries).is_err() {
                            return Err(Stop);
                        }
                    }
                    for (index, elements) in groups.drain(..) {
                        grouped.push((keys[p][index].as_str(), elements));
                    }
                }
                row(&named, &grouped, &lengths, &whole);
            }
            return Ok(());
        }
        if !build {
            return Ok(());
        }
        let mut elements: Vec<Vec<GraphElement<'_, GT>>> = vec![vec![]; matches.paths.len()];
        for match_row in &matches.rows {
            for (p, ((path, row), elements)) in matches
                .paths
                .iter()
                .zip(match_row)
                .zip(&mut elements)
                .enumerate()
            {
                elements.clear();
                lengths[p] = None;
                whole[p] = None;
                if let Some(nodes) = path.bindings.get_index(*row as usize) {
                    debug_assert_eq!(keys[p].len(), nodes.len());
                    elements.extend(nodes.iter());
                    lengths[p] = Some(nodes.tail.len());
                    whole[p] = (!self.ends_only).then_some(nodes);
                }
            }
            let named: Vec<(&str, GraphElement<'_, GT>)> = firsts
                .iter()
                .filter_map(|(p, pos, name)| elements[*p].get(*pos).map(|e| (*name, e.clone())))
                .collect();
            row(&named, &[], &lengths, &whole);
        }
        Ok(())
    }

    /// `i` as the index of a path in a join's rows.
    fn row_index(&self, i: usize) -> Result<u32, Stop> {
        u32::try_from(i).map_err(|_| self.graph.too_large())
    }

    /// The matches of `matcher`: for one path pattern, each of its paths; for several, each
    /// joined row of their paths.
    fn eval_matches(&self, matcher: PathPatternMatch<GT>) -> Result<Matches<GT>, Stop> {
        match matcher {
            PathPatternMatch::Graph(g) => self.eval_graph_pattern(g),
            other => {
                self.graph.set_pattern(0, 1);
                let path = self.eval_path_pattern(other, false, None)?;
                if path.waiting.is_some() {
                    return Err(self.graph.invalid_plan(UNKNOWN_VARIABLE));
                }
                let rows = (0..path.bindings.len())
                    .map(|i| Ok(smallvec![self.row_index(i)?]))
                    .collect::<Result<_, Stop>>()?;
                Ok(Matches {
                    paths: vec![path],
                    rows,
                })
            }
        }
    }

    /// Matches each path pattern of `g` on its own, then joins them on the variables they
    /// share with a hash join, or crosses them when they share none (SQL/PGQ §4.7.6, §10.4
    /// GR 6 and 7). Then the match mode and the graph pattern's WHERE reduce the rows.
    fn eval_graph_pattern(&self, g: GraphPatternMatch<GT>) -> Result<Matches<GT>, Stop> {
        let GraphPatternMatch {
            patterns,
            filter,
            match_mode,
            join,
        } = g;
        let count = patterns.len();
        let different_edges = match_mode == MatchMode::DifferentEdges;
        // The path patterns that are not selective go first, in written order, so that a
        // selective one can start from the vertices an earlier one binds to its left boundary
        // variable (§10.5 SR 5, NOTE 127). Selection is per partition, so the joined rows are the same.
        let mut slots: Vec<Option<PathPatternBinding<GT>>> = vec![None; count];
        let mut selective = vec![];
        for (i, pattern) in patterns.into_iter().enumerate() {
            let (prefix, group, ends_only) = match pattern {
                PathPatternMatch::Selective(prefix, group) => (prefix, group, false),
                PathPatternMatch::SelectiveEnds(prefix, group) => (prefix, group, self.ends_only),
                pattern => {
                    self.graph.set_pattern(i, count);
                    slots[i] = Some(self.eval_path_pattern(pattern, different_edges, None)?);
                    continue;
                }
            };
            selective.push((i, prefix, group, ends_only));
        }
        for (i, prefix, group, ends_only) in selective {
            self.graph.set_pattern(i, count);
            let seeds = self.boundary_seeds(&slots, &group)?;
            slots[i] =
                Some(self.eval_selective(prefix, group, different_edges, seeds, ends_only)?);
        }
        let paths: Vec<PathPatternBinding<GT>> = slots
            .into_iter()
            .map(|p| p.ok_or(()))
            .collect::<Result<_, ()>>()
            .map_err(|_| {
                self.graph
                    .invalid_plan("a path pattern that was not matched")
            })?;

        // A row holds, for each path pattern in written order, the index of its path.
        let unset = u32::MAX;
        let mut rows: Vec<MatchRow> = vec![];
        for (n, step) in join.iter().enumerate() {
            self.graph.set_pattern(step.pattern, count);
            let added = &paths[step.pattern];
            let size = self.row_index(added.bindings.len())?;
            if n == 0 {
                rows = (0..size)
                    .map(|i| {
                        let mut row: MatchRow = smallvec![unset; count];
                        row[step.pattern] = i;
                        row
                    })
                    .collect();
                continue;
            }
            let mut joined = vec![];
            if step.keys.is_empty() {
                // No shared variable: the cross product, checked against the budget before
                // it is built.
                self.graph
                    .reserve_product(rows.len(), (size as usize).saturating_mul(count))?;
                for row in &rows {
                    for i in 0..size {
                        self.graph.charge(count)?;
                        let mut row = row.clone();
                        row[step.pattern] = i;
                        joined.push(row);
                    }
                }
            } else {
                // Finding a key's elements reads each path up to the key's position.
                let insert_cost = step
                    .keys
                    .iter()
                    .fold(0usize, |c, k| c.saturating_add(k.added).saturating_add(1));
                let probe_cost = step.keys.iter().fold(0usize, |c, k| {
                    c.saturating_add(k.joined.1).saturating_add(1)
                });
                let mut table: FxHashMap<JoinKeyValue<'_, GT>, SmallVec<[u32; 1]>> =
                    FxHashMap::default();
                for (i, path) in added.bindings.iter().enumerate() {
                    self.graph.charge(insert_cost)?;
                    self.graph.count_join_row_built();
                    let key = step
                        .keys
                        .iter()
                        .map(|k| added.first_element(path, k.added))
                        .collect::<Option<JoinKeyValue<'_, GT>>>();
                    if let Some(key) = key {
                        table.entry(key).or_default().push(self.row_index(i)?);
                    }
                }
                for row in &rows {
                    self.graph.charge(probe_cost)?;
                    self.graph.count_join_row_probed();
                    let key = step
                        .keys
                        .iter()
                        .map(|k| {
                            let (pattern, position) = k.joined;
                            paths[pattern]
                                .bindings
                                .get_index(row[pattern] as usize)
                                .and_then(|p| paths[pattern].first_element(p, position))
                        })
                        .collect::<Option<JoinKeyValue<'_, GT>>>();
                    let Some(matched) = key.as_ref().and_then(|k| table.get(k)) else {
                        continue;
                    };
                    for i in matched {
                        self.graph.charge(count)?;
                        let mut row = row.clone();
                        row[step.pattern] = *i;
                        joined.push(row);
                    }
                }
            }
            rows = joined;
        }

        let path_of = |row: &MatchRow, p: usize| paths[p].bindings.get_index(row[p] as usize);
        if match_mode == MatchMode::DifferentEdges {
            // §10.4 GR 4 and 8: no edge is bound at two positions, among every edge of the
            // match: named, anonymous and the elements of group variables. Each edge read costs
            // one unit.
            let mut stopped = false;
            rows.retain(|row| {
                let mut edges: SmallVec<[&GT::EdgeId; 8]> = SmallVec::new();
                for p in 0..count {
                    if let Some(path) = path_of(row, p) {
                        edges.extend(path.tail.iter().map(|(e, _)| e));
                    }
                }
                if stopped || self.graph.charge(edges.len()).is_err() {
                    stopped = true;
                    return false;
                }
                if edges.len() <= 8 {
                    (1..edges.len()).all(|i| !edges[..i].contains(&edges[i]))
                } else {
                    let mut seen = FxHashSet::default();
                    edges.iter().all(|e| seen.insert(*e))
                }
            });
            if stopped {
                return Err(Stop);
            }
        }
        for p in 0..count {
            self.test_waiting(&paths, p, &mut rows)?;
        }
        if let ValueFilter::Filter(_) = filter {
            // §10.4 GR 9b: the graph pattern's WHERE sees every variable of the match.
            let mut singles_at = vec![];
            let mut groups_at = vec![];
            let mut stopped = false;
            rows.retain(|row| {
                let mut singles: Vec<(&BindSpec<GT>, GraphElement<'_, GT>)> = vec![];
                let mut groups: Vec<(&BindSpec<GT>, Vec<GraphElement<'_, GT>>)> = vec![];
                for (p, binding) in paths.iter().enumerate() {
                    let Some(path) = path_of(row, p) else {
                        continue;
                    };
                    singles_at.clear();
                    groups_at.clear();
                    let reading = path
                        .names
                        .len()
                        .saturating_add(binding.slots.as_ref().map_or(0, |s| s.group.len()));
                    if stopped || self.graph.charge(reading).is_err() {
                        stopped = true;
                        return false;
                    }
                    if let Err(what) = binding.bound(path, &mut singles_at, &mut groups_at) {
                        let _ = self.graph.invalid_plan(what);
                        stopped = true;
                        return false;
                    }
                    singles.extend(singles_at.drain(..).map(|(i, e)| (&binding.binders[i], e)));
                    groups.extend(groups_at.drain(..).map(|(i, e)| (&binding.binders[i], e)));
                }
                self.graph.filter_bound(&singles, &groups, &filter)
            });
            if stopped {
                return Err(Stop);
            }
        }
        Ok(Matches { paths, rows })
    }

    /// Keeps the rows where the WHERE clauses inside path pattern `p` that read variables of
    /// other path patterns hold ([`WaitingTests`]).
    fn test_waiting(
        &self,
        paths: &[PathPatternBinding<GT>],
        p: usize,
        rows: &mut Vec<MatchRow>,
    ) -> Result<(), Stop> {
        let own = &paths[p];
        let Some(waiting) = &own.waiting else {
            return Ok(());
        };
        // Where each variable of another path pattern is bound: the path pattern and its slot.
        let mut foreign: Vec<Vec<(&BindSpec<GT>, usize, usize)>> = vec![];
        for (_, binders) in &waiting.wheres {
            let mut found = vec![];
            for binder in binders {
                let at = paths.iter().enumerate().find_map(|(q, path)| {
                    let at = path.binders.iter().position(|b| b == binder)?;
                    let single = path.slots.as_ref().is_none_or(|s| !s.group[at]);
                    (q != p && single).then_some((binder, q, at))
                });
                found.push(at.ok_or_else(|| self.graph.invalid_plan(UNKNOWN_VARIABLE))?);
            }
            foreign.push(found);
        }
        let holds = |row: &MatchRow, test: &RepetitionTest<GT>| {
            let own = |slot: &Slot| &own.binders[usize::from(*slot)];
            let outside = foreign[test.group].iter().filter_map(|(binder, q, at)| {
                let path = paths[*q].bindings.get_index(row[*q] as usize)?;
                Some((*binder, paths[*q].first_element(path, *at)?))
            });
            let singles: Vec<_> = (test.singles.iter())
                .map(|(slot, item)| (own(slot), item.element()))
                .chain(outside)
                .collect();
            let groups: Vec<_> = (test.groups.iter())
                .map(|(slot, items)| (own(slot), items.iter().map(Item::element).collect()))
                .collect();
            let (filter, _) = &waiting.wheres[test.group];
            self.graph.filter_bound(&singles, &groups, filter)
        };
        let mut stopped = false;
        rows.retain(|row| {
            let ways = &waiting.ways[row[p] as usize];
            let tests = ways.iter().fold(1usize, |n, w| n.saturating_add(w.len()));
            stopped = stopped || self.graph.charge(tests).is_err();
            !stopped && ways.iter().any(|way| way.iter().all(|t| holds(row, t)))
        });
        match stopped {
            true => Err(Stop),
            false => Ok(()),
        }
    }

    /// The bindings of a path pattern: a node, or a series of steps.
    ///
    /// With `count`, `matcher` is a series ([`counts_last_level`]), whose last level is counted
    /// into `count` as [`Self::eval_series`] counts it, and the binding has no paths.
    fn eval_path_pattern(
        &self,
        matcher: PathPatternMatch<GT>,
        different_edges: bool,
        count: Option<&mut Count<'_, GT>>,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        match matcher {
            PathPatternMatch::Group(_)
            | PathPatternMatch::Selective(..)
            | PathPatternMatch::SelectiveEnds(..)
            | PathPatternMatch::Reach(_)
            | PathPatternMatch::Node(_)
                if count.is_some() =>
            {
                Err(self
                    .graph
                    .invalid_plan("a counted pattern that is not a series"))
            }
            PathPatternMatch::Group(group) => {
                let program = PathProgram::compile(&group, &self.graph)
                    .map_err(|what| self.graph.invalid_plan(what))?;
                self.graph.charge(program.size())?;
                Search::new(&program, &self.graph, different_edges).run()
            }
            PathPatternMatch::Reach(group) => {
                let program = PathProgram::compile(&group, &self.graph)
                    .map_err(|what| self.graph.invalid_plan(what))?;
                self.graph.charge(program.size())?;
                Search::new(&program, &self.graph, different_edges).run_reach(self.ends_only)
            }
            PathPatternMatch::Selective(prefix, group) => {
                self.eval_selective(prefix, group, different_edges, None, false)
            }
            PathPatternMatch::SelectiveEnds(prefix, group) => {
                self.eval_selective(prefix, group, different_edges, None, self.ends_only)
            }
            PathPatternMatch::Node(n) => {
                let binding = self.graph.heads(&n)?;
                Ok(PathPatternBinding {
                    slots: None,
                    waiting: None,
                    binders: vec![n.binder],
                    bindings: binding
                        .into_iter()
                        .map(|head| PathPatternNodes {
                            head,
                            tail: vec![],
                            names: vec![],
                            firsts: vec![],
                        })
                        .collect(),
                })
            }
            PathPatternMatch::Match(m) => {
                let mode = m.path_mode;
                self.eval_series(vec![m], vec![], mode, count)
            }
            PathPatternMatch::Concat(parts, filter, path_mode) => {
                // Each part is a series of steps that starts where the one before it ends;
                // together they are one path.
                let mut steps = vec![];
                let mut filters = vec![filter];
                flatten_series(parts, &mut steps, &mut filters)
                    .map_err(|what| self.graph.invalid_plan(what))?;
                self.eval_series(steps, filters, path_mode, count)
            }
            // Planning rejects a graph pattern nested in another (see `plan.rs`), so only a
            // hand-built eval plan reaches this.
            PathPatternMatch::Graph(_) => Err(self
                .graph
                .invalid_plan("a graph pattern inside a path pattern")),
        }
    }

    /// The paths a selective path pattern selects (SQL/PGQ §9.8), from `seeds` when given. With
    /// `ends_only`, what is between the ends of a path may be left out.
    fn eval_selective(
        &self,
        prefix: SearchPrefix,
        group: PathGroup<GT>,
        different_edges: bool,
        seeds: Option<Vec<GT::NodeId>>,
        ends_only: bool,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        let program = PathProgram::compile(&group, &self.graph)
            .map_err(|what| self.graph.invalid_plan(what))?;
        self.graph.charge(program.size())?;
        Search::new(&program, &self.graph, different_edges).run_selective(prefix, seeds, ends_only)
    }

    /// The sources of a selective path pattern whose first node binds a variable that a path
    /// pattern already matched binds too: that pattern's distinct vertices for it, in the
    /// order they first appear. `None` when there is no such pattern, so every node is a
    /// source. Reading each path costs one unit.
    fn boundary_seeds(
        &self,
        matched: &[Option<PathPatternBinding<GT>>],
        group: &PathGroup<GT>,
    ) -> Result<Option<Vec<GT::NodeId>>, Stop> {
        let Some(PathElement::Node(first)) = group.elements.first() else {
            return Ok(None);
        };
        let name = self.graph.binder_name(&first.binder);
        if name.is_anon() {
            return Ok(None);
        }
        for binding in matched.iter().flatten() {
            let Some(index) = binding.binders.iter().position(|b| *b == first.binder) else {
                continue;
            };
            self.graph.charge(binding.bindings.len())?;
            let mut seeds: FxIndexSet<&GT::NodeId> = FxIndexSet::default();
            for path in &binding.bindings {
                if let Some(GraphElement::Node(node)) = binding.first_element(path, index) {
                    seeds.insert(node);
                }
            }
            return Ok(Some(seeds.into_iter().cloned().collect()));
        }
        Ok(None)
    }

    /// Matches a path of `steps`, each starting at the node the one before it ends at. The
    /// path starts at every node that matches the first step's left-hand node, and each step
    /// extends every path so far from its last node, through the graph's adjacency index.
    /// `filters` then apply to each whole path.
    ///
    /// With `count`, the paths of the last level are counted into it, not kept, and the
    /// binding has no paths. The caller passes it only when [`counts_last_level`] holds.
    ///
    /// A path is followed to its end before the next one starts, not after every path has the
    /// same length ([`Self::extend_series`]). The rows and the errors that a WHERE records are
    /// the same in both orders. The order of the store reads, the charges and the counts is not.
    /// So a query that has two reasons to stop, of a budget that runs out, a store that fails and
    /// a count that is too large, may stop for either.
    fn eval_series(
        &self,
        steps: Vec<TripleStepMatch<GT>>,
        filters: Vec<ValueFilter>,
        path_mode: PathMode,
        mut count: Option<&mut Count<'_, GT>>,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        let Some(first) = steps.first() else {
            return Ok(PathPatternBinding {
                binders: vec![],
                bindings: Default::default(),
                slots: None,
                waiting: None,
            });
        };
        let head = NodeMatch {
            binder: first.binders.0.clone(),
            spec: first.spec.triple.lhs.clone(),
        };
        let mut binders = vec![head.binder.clone()];
        for step in &steps {
            binders.push(step.binders.1.clone());
            binders.push(step.binders.2.clone());
        }
        // For each position, the first earlier position with the same named binder: a variable
        // declared twice binds one element.
        let earlier: Vec<Option<usize>> = binders
            .iter()
            .enumerate()
            .map(|(i, b)| {
                // Anonymous binders are fresh names, so they never repeat.
                binders[..i].iter().position(|x| x == b)
            })
            .collect();

        // The position of the variable whose elements the count is grouped by, if any.
        let grouped = match count.as_ref().and_then(|c| c.groups.as_ref()) {
            Some(groups) => {
                let named = |b: &BindSpec<GT>| self.graph.binder_name(b) == groups.variable;
                let position = binders.iter().position(named);
                Some(position.ok_or_else(|| self.graph.invalid_plan(UNKNOWN_GROUP))?)
            }
            None => None,
        };

        // A counted series of one or two steps from every node, with no variable repeated, no
        // path mode to check and no WHERE, is counted from the graph's counts of its edges, or
        // per middle node, when the engine can, with no head scanned and no path kept. It charges
        // the work it does, not the work of matching.
        if let Some(count) = count.as_deref_mut() {
            if grouped.is_none()
                && path_mode == PathMode::Walk
                && filters.iter().all(|f| matches!(f, ValueFilter::Always))
                && earlier.iter().all(Option::is_none)
            {
                let found = match steps.as_slice() {
                    [only] => self.graph.count_edges(&head, only),
                    [first, second] => self.graph.count_two_steps(&head, first, second),
                    _ => None,
                };
                if let Some(found) = found {
                    self.add_count(count, None, found?)?;
                    return Ok(PathPatternBinding {
                        binders,
                        bindings: Default::default(),
                        slots: None,
                        waiting: None,
                    });
                }
            }
        }

        let heads = self
            .graph
            .heads(&head)?
            .into_iter()
            .map(|head| PathPatternNodes {
                head,
                tail: vec![],
                names: vec![],
                firsts: vec![],
            })
            .collect();
        let series = Series {
            steps: &steps,
            earlier: &earlier,
            path_mode,
        };
        let bindings = self.extend_series(&series, heads, &binders, &filters, grouped, count)?;
        Ok(PathPatternBinding {
            binders,
            bindings,
            slots: None,
            waiting: None,
        })
    }

    /// The paths of `series` from `heads` that pass `filters`, or none with `count`, into which
    /// they are counted. `grouped` is the position of the variable its groups are of.
    ///
    /// The steps up to the last one with a WHERE extend every path before the next step starts,
    /// so that each WHERE records its errors in that order. The rest follows one path at a time
    /// to its end, and keeps no path on the way. Both give the paths in the same order.
    ///
    /// A WHERE that compares properties ([`ValueFilter::Compare`]) is tested as soon as its last
    /// variable is bound. A path it rejects before its last step charges what keeping it
    /// charges, and nothing for the paths it would have become. From the first path whose
    /// comparisons may record an error on, every path not rejected before its last step is kept
    /// whole, and the WHERE is evaluated on those at the end, as any other WHERE is. A path that
    /// is rejected early records no error. So the WHERE records the same errors in the same
    /// order, and `used()` never passes what evaluating it at the end charges.
    fn extend_series(
        &self,
        series: &Series<'_, GT>,
        heads: Vec<PathPatternNodes<GT>>,
        binders: &[BindSpec<GT>],
        filters: &[ValueFilter],
        grouped: Option<usize>,
        mut count: Option<&mut Count<'_, GT>>,
    ) -> Result<FxIndexSet<PathPatternNodes<GT>>, Stop> {
        let (steps, last_step) = (series.steps, series.steps.len() - 1);
        let last_where = steps.iter().rposition(|step| !step.has_no_where());
        let start = last_where.map_or(0, |k| k + 1).min(last_step);

        let mut paths = heads;
        for (k, step) in steps.iter().enumerate().take(start) {
            let mut extended = vec![];
            for path in &paths {
                let from = path.nodes().last().unwrap_or(&path.head);
                for (e, n) in self.graph.expand(from, step)? {
                    if !series.extends(path, k, &e, &n) {
                        continue;
                    }
                    self.graph.charge(kept_path_cost(path.tail.len()))?;
                    let mut path = path.clone();
                    path.tail.push((e, n));
                    extended.push(path);
                }
            }
            paths = extended;
        }

        let wheres = filters.iter().filter(|f| !matches!(f, ValueFilter::Always));
        let wheres: SmallVec<[&ValueFilter; 1]> = wheres.collect();
        // The errors that a WHERE of the last step records come before the test of any path.
        let test = match wheres.as_slice() {
            [only] if last_where != Some(last_step) => PathTest::new(&self.graph, only, binders),
            _ => None,
        };
        let untested = !wheres.is_empty() && test.is_none();
        // A counted last step with no variable repeated and no path mode to check needs only the
        // number of its steps from each path, when the engine can count them. It charges the
        // count read, not the paths counted. With a WHERE that could be more than the paths
        // charge, where most have no last step.
        let last_edge = 2 * last_step + 1;
        let factored = count.is_some()
            && wheres.is_empty()
            && series.path_mode == PathMode::Walk
            && series.earlier[last_edge].is_none()
            && series.earlier[last_edge + 1].is_none()
            // The last step binds no element that the count is grouped by.
            && grouped.is_none_or(|p| p < last_edge);

        // The paths found, when they are not counted, and the whole paths that wait for a WHERE
        // that is evaluated: all of them, or those from the first whose test may record an error.
        let (mut kept, mut waiting) = (vec![], vec![]);
        // The whole paths tested in place.
        let mut tested = 0usize;
        // The steps found at each step of the path being followed, and the next one to take.
        let mut levels: Vec<(Steps<GT>, usize)> = vec![(vec![], 0); steps.len() - start];
        for mut path in paths {
            // The number of steps after which the test could not answer, if it could not.
            let mut unsure = None;
            if let Some(test) = test.as_ref().filter(|test| test.steps <= start) {
                match test.answer(&self.graph, &path) {
                    Some(true) => {}
                    Some(false) => continue,
                    None => unsure = Some(start),
                }
            }
            let mut k = start;
            let mut arrived = true;
            loop {
                let (found, next) = &mut levels[k - start];
                if arrived {
                    arrived = false;
                    found.clear();
                    *next = 0;
                    let from = path.nodes().last().unwrap_or(&path.head);
                    let counted = match factored && k == last_step {
                        true => self.graph.count_steps(from, &steps[k]).transpose()?,
                        false => None,
                    };
                    match (counted, count.as_deref_mut(), series.target(&path, k)) {
                        (Some(steps), Some(count), _) => {
                            let element = grouped.and_then(|p| path.element(p));
                            self.add_count(count, element, steps)?;
                        }
                        (_, count, Some(to)) => {
                            // The order of the steps shows in the rows, in the groups of their
                            // edges, and in the errors of a WHERE.
                            let ordered =
                                count.is_none() || !wheres.is_empty() || grouped == Some(2 * k + 1);
                            self.graph.expand_to(from, &steps[k], to, ordered, found)?;
                        }
                        _ => self.graph.expand_into(from, &steps[k], found)?,
                    }
                }
                let Some((e, n)) = found.get(*next).cloned() else {
                    if k == start {
                        break;
                    }
                    k -= 1;
                    path.tail.pop();
                    unsure = unsure.filter(|at| *at <= k);
                    continue;
                };
                *next += 1;
                if !series.extends(&path, k, &e, &n) {
                    continue;
                }
                // A kept path costs its length.
                self.graph.charge(kept_path_cost(k))?;
                path.tail.push((e, n));
                let mut pass = true;
                if let Some(test) = test.as_ref().filter(|test| test.steps == k + 1) {
                    match test.answer(&self.graph, &path) {
                        Some(answer) => pass = answer,
                        None => unsure = Some(k + 1),
                    }
                }
                if pass && k < last_step {
                    k += 1;
                    arrived = true;
                    continue;
                }
                if k == last_step {
                    if untested || unsure.is_some() || !waiting.is_empty() {
                        waiting.push(path.clone());
                    } else {
                        tested += 1;
                        match (pass, count.as_deref_mut()) {
                            (false, _) => {}
                            (true, Some(count)) => {
                                let element = grouped.and_then(|p| path.element(p));
                                self.add_count(count, element, 1)?;
                            }
                            (true, None) => kept.push(path.clone()),
                        }
                    }
                }
                path.tail.pop();
                unsure = unsure.filter(|at| *at <= k);
            }
        }

        if let ([only], true) = (wheres.as_slice(), test.is_some()) {
            self.graph.charge_where(only, tested)?;
        }
        // `expand` returns each step once, so a series yields distinct paths, which is what lets
        // `count` count them without a set. This checks it only for the paths kept. Tests
        // compare counted and built rows over self-loops, parallel edges and edges with two
        // labels.
        let distinct = |paths: Vec<PathPatternNodes<GT>>| {
            let found = paths.len();
            let set: FxIndexSet<_> = paths.into_iter().collect();
            debug_assert_eq!(set.len(), found, "a series yielded a path twice");
            set
        };
        let mut waiting = distinct(waiting);
        for filter in wheres {
            waiting = self.graph.filter_path_nodes(binders, filter, waiting);
        }
        let Some(count) = count else {
            if kept.is_empty() {
                return Ok(waiting);
            }
            let mut kept = distinct(kept);
            kept.extend(waiting);
            return Ok(kept);
        };
        for path in &waiting {
            let element = grouped.and_then(|p| path.element(p));
            self.add_count(count, element, 1)?;
        }
        Ok(Default::default())
    }
}

/// What every step of a series of steps is matched by.
struct Series<'a, GT: GraphTypes> {
    steps: &'a [TripleStepMatch<GT>],
    /// For each position of a path, the first earlier position with the same variable.
    earlier: &'a [Option<usize>],
    path_mode: PathMode,
}

impl<GT: GraphTypes> Series<'_, GT> {
    /// Whether `path`, of `k` steps, and the step `(e, n)` that step `k` found are a path: each
    /// variable binds one element, and the path mode holds.
    #[inline]
    fn extends(
        &self,
        path: &PathPatternNodes<GT>,
        k: usize,
        e: &GT::EdgeId,
        n: &GT::NodeId,
    ) -> bool {
        let same = |position: usize, element: GraphElement<'_, GT>| match self.earlier[position] {
            Some(p) => path.element(p) == Some(element),
            None => true,
        };
        if !same(2 * k + 1, GraphElement::Edge(e)) || !same(2 * k + 2, GraphElement::Node(n)) {
            return false;
        }
        match self.path_mode {
            PathMode::Walk => true,
            // No repeated edges.
            PathMode::Trail => path.tail.iter().all(|(pe, _)| pe != e),
            // No repeated nodes.
            PathMode::Acyclic => !path.nodes().any(|pn| pn == n),
            // No repeated nodes, except that the last may be the first.
            PathMode::Simple => {
                !path.nodes().any(|pn| pn == n)
                    || (k == self.steps.len() - 1
                        && path.head == *n
                        && !path.tail.iter().any(|(_, tn)| tn == n))
            }
        }
    }

    /// The node that step `k` must reach from `path`, of `k` steps, when its variable is bound.
    fn target<'p>(&self, path: &'p PathPatternNodes<GT>, k: usize) -> Option<&'p GT::NodeId> {
        match path.element(self.earlier[2 * k + 2]?)? {
            GraphElement::Node(n) => Some(n),
            GraphElement::Edge(_) => None,
        }
    }
}

/// The comparisons of a path's WHERE, with each variable found in the path.
struct PathTest<'f> {
    /// The number of steps after which every variable is bound.
    steps: usize,
    all: Vec<(TestSide<'f>, CmpOp, TestSide<'f>)>,
}

enum TestSide<'f> {
    /// A property of the element at a position of the path.
    At(usize, &'f BindingsName<'static>),
    Literal(Operable<'f>),
}

impl<'f> PathTest<'f> {
    /// The test of `filter`. `None` when `filter` is any other WHERE, or reads a variable that
    /// is not one of `binders`.
    fn new<GT: GraphTypes, G: GraphEngine<GT>>(
        graph: &G,
        filter: &'f ValueFilter,
        binders: &[BindSpec<GT>],
    ) -> Option<Self> {
        let ValueFilter::Compare(_, all) = filter else {
            return None;
        };
        let names: Vec<String> = binders.iter().map(|b| graph.binder_name(b)).collect();
        let mut last = 0;
        let mut side = |operand: &'f Operand| {
            Some(match operand {
                Operand::Literal(lit) => TestSide::Literal(lit.into()),
                Operand::Property { variable, key } => {
                    let is_named = |name: &String| variable.matcher().matches(name);
                    let at = names.iter().position(is_named)?;
                    // Names that differ only in case are two variables, and the WHERE's own
                    // lookup decides between them.
                    if names
                        .iter()
                        .any(|name| is_named(name) && *name != names[at])
                    {
                        return None;
                    }
                    last = last.max(at);
                    TestSide::At(at, key)
                }
            })
        };
        let all = all
            .iter()
            .map(|c| Some((side(&c.left)?, c.op, side(&c.right)?)))
            .collect::<Option<_>>()?;
        Some(PathTest {
            steps: last.div_ceil(2),
            all,
        })
    }

    /// Whether every comparison is true for `path`, or `None` when one of them may record an
    /// error. All are read, since the WHERE evaluates every operand of an `AND`.
    #[inline]
    fn answer<GT: GraphTypes, G: GraphEngine<GT>>(
        &self,
        graph: &G,
        path: &PathPatternNodes<GT>,
    ) -> Option<bool> {
        let mut pass = true;
        for (left, op, right) in &self.all {
            let read = |side: &TestSide<'f>| match side {
                TestSide::At(position, key) => graph.property(&path.element(*position)?, key),
                TestSide::Literal(lit) => Some(*lit),
            };
            pass &= op.compare(read(left)?, read(right)?)?;
        }
        Some(pass)
    }
}

/// `count + found`, or too large when the sum passes the rows a join can index,
/// [`MAX_COUNTED_ROWS`], or a `usize`, as matching the paths would. Every count that replaces
/// matching adds through it.
pub(crate) fn add_counted_rows<GT: GraphTypes, G: GraphEngine<GT>>(
    graph: &G,
    count: usize,
    found: usize,
) -> Result<usize, Stop> {
    match count.checked_add(found) {
        Some(sum) if (sum as u64) <= MAX_COUNTED_ROWS => Ok(sum),
        _ => Err(graph.too_large()),
    }
}

/// The number of matches found so far, for a caller that reads no match, or only one variable of
/// each.
struct Count<'v, GT: GraphTypes> {
    rows: usize,
    groups: Option<Groups<'v, GT>>,
}

impl<GT: GraphTypes> Default for Count<'_, GT> {
    fn default() -> Self {
        Count {
            rows: 0,
            groups: None,
        }
    }
}

/// The number of matches for each element that `variable` binds, in the order they are found.
struct Groups<'v, GT: GraphTypes> {
    variable: &'v str,
    matches: FxIndexMap<GroupElement<GT>, usize>,
    /// The position in `matches` of the group added to last, if any.
    last: Option<usize>,
}

impl<GT: GraphTypes> Groups<'_, GT> {
    /// Adds `found` matches of `element`. The caller has checked that their sum fits.
    fn add(&mut self, element: &GraphElement<'_, GT>, found: usize) {
        // The paths from one head come together, so the group is often the last one.
        let last = self.last.and_then(|at| self.matches.get_index_mut(at));
        if let Some((last, matches)) = last {
            let same = match (last, element) {
                (GroupElement::Node(last), GraphElement::Node(n)) => last == *n,
                (GroupElement::Edge(last), GraphElement::Edge(e)) => last == *e,
                _ => false,
            };
            if same {
                *matches += found;
                return;
            }
        }
        let entry = self.matches.entry(match *element {
            GraphElement::Node(n) => GroupElement::Node(n.clone()),
            GraphElement::Edge(e) => GroupElement::Edge(e.clone()),
        });
        self.last = Some(entry.index());
        *entry.or_default() += found;
    }
}

/// A [`GraphElement`] that a group keeps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GroupElement<GT: GraphTypes> {
    Node(GT::NodeId),
    Edge(GT::EdgeId),
}

/// What is wrong with a plan whose WHERE reads a variable that no path pattern binds to one
/// element.
const UNKNOWN_VARIABLE: &str = "a WHERE that reads a variable no path pattern binds";

/// The paths of each path pattern of a graph pattern, and its matches as rows of path indexes.
struct Matches<GT: GraphTypes> {
    paths: Vec<PathPatternBinding<GT>>,
    rows: Vec<MatchRow>,
}

/// One match of a graph pattern: for each path pattern, in written order, the index of its path.
type MatchRow = SmallVec<[u32; 4]>;

/// The elements a join compares, one per shared variable.
type JoinKeyValue<'a, GT> = SmallVec<[GraphElement<'a, GT>; 2]>;

/// Whether `matcher` is a series of steps whose last level [`GraphEvaluator::count_rows`] counts
/// without keeping it: one with no filter on the whole path, or only a WHERE that compares
/// properties.
fn counts_last_level<GT: GraphTypes>(matcher: &PathPatternMatch<GT>) -> bool {
    fn parts<GT: GraphTypes>(all: &[PathPatternMatch<GT>]) -> bool {
        all.iter().all(|p| match p {
            PathPatternMatch::Match(_) | PathPatternMatch::Node(_) => true,
            PathPatternMatch::Concat(inner, ValueFilter::Always, _) => parts(inner),
            _ => false,
        })
    }
    match matcher {
        PathPatternMatch::Match(_) => true,
        // A series with a WHERE that compares properties is counted when it is the whole pattern.
        PathPatternMatch::Concat(only, ValueFilter::Always, _)
            if matches!(
                only.as_slice(),
                [PathPatternMatch::Concat(_, ValueFilter::Compare(..), _)]
            ) =>
        {
            only.iter().all(|p| match p {
                PathPatternMatch::Concat(inner, ..) => parts(inner),
                _ => false,
            })
        }
        PathPatternMatch::Concat(inner, ValueFilter::Always, _) => parts(inner),
        _ => false,
    }
}

/// Appends the steps of `parts`, each a step or a series of steps, to `steps`, and their
/// series filters to `filters`.
/// A graph pattern inside a path is a plan the planner never builds, so it is an error.
fn flatten_series<GT: GraphTypes>(
    parts: Vec<PathPatternMatch<GT>>,
    steps: &mut Vec<TripleStepMatch<GT>>,
    filters: &mut Vec<ValueFilter>,
) -> Result<(), &'static str> {
    for part in parts {
        match part {
            PathPatternMatch::Match(m) => steps.push(m),
            PathPatternMatch::Concat(inner, filter, _) => {
                filters.push(filter);
                flatten_series(inner, steps, filters)?;
            }
            // A node part adds no step: the series already starts or ends at a node.
            PathPatternMatch::Node(_) => {}
            PathPatternMatch::Graph(_) => return Err("a graph pattern inside a path pattern"),
            PathPatternMatch::Group(_)
            | PathPatternMatch::Selective(..)
            | PathPatternMatch::SelectiveEnds(..)
            | PathPatternMatch::Reach(_) => return Err("a group inside a path of steps"),
        }
    }
    Ok(())
}

impl<GT: GraphTypes, G: GraphEngine<GT>> GraphEvaluator<GT, G> {
    /// The engine, which knows why matching stopped and how much work it did.
    pub fn engine(&self) -> &G {
        &self.graph
    }
}

/// Counts of the work matching does, not timings: expansion reads only a node's own edges.
#[cfg(test)]
pub(crate) mod count_tests {
    use super::*;
    use crate::engine::{GROUP_COUNT_COST, TWO_STEP_COUNT_COST};
    use crate::plan::{
        DirectionFilter, EdgeFilter, LabelFilter, NodeFilter, TripleFilter, TripleStepFilter, Where,
    };
    use crate::simple_graph::engine::SimpleGraphEngine;
    use crate::test_host::TestHost;
    use partiql_graph_store::GraphStore;
    use partiql_value::{EdgeDirection, GraphBuilder, SimpleGraph};
    use std::ops::ControlFlow;
    use std::rc::Rc;

    pub(crate) fn node(label: Option<&str>) -> NodeFilter<StringGraphTypes> {
        NodeFilter {
            label: label.map_or(LabelFilter::Always, |l| LabelFilter::Named(l.to_string())),
            filter: ValueFilter::Always,
        }
    }

    pub(crate) fn step(
        binders: (&str, &str, &str),
        lhs: Option<&str>,
        edge: Option<&str>,
    ) -> TripleStepMatch<StringGraphTypes> {
        let b = |s: &str| BindSpec(s.to_string());
        TripleStepMatch {
            binders: (b(binders.0), b(binders.1), b(binders.2)),
            spec: TripleStepFilter {
                dir: DirectionFilter::R,
                triple: TripleFilter {
                    lhs: node(lhs),
                    e: EdgeFilter {
                        label: edge
                            .map_or(LabelFilter::Always, |l| LabelFilter::Named(l.to_string())),
                        filter: ValueFilter::Always,
                    },
                    rhs: node(None),
                },
            },
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        }
    }

    /// A hub `h` with `spokes` edges labeled `SPOKE` and `others` labeled `OTHER` to spoke
    /// nodes, each spoke with one edge onward, and `noise` unrelated edges in a chain.
    pub(crate) fn hub(spokes: usize, others: usize, noise: usize) -> SimpleGraph {
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new().node("h", ["Hub"], None);
        for i in 0..spokes + others {
            g = g
                .node(format!("s{i}"), none(), None)
                .node(format!("t{i}"), none(), None);
            let label = if i < spokes { "SPOKE" } else { "OTHER" };
            g = g
                .edge(
                    format!("hs{i}"),
                    "h",
                    format!("s{i}"),
                    [label],
                    None,
                    EdgeDirection::Directed,
                )
                .edge(
                    format!("st{i}"),
                    format!("s{i}"),
                    format!("t{i}"),
                    none(),
                    None,
                    EdgeDirection::Directed,
                );
        }
        for i in 0..=noise {
            g = g.node(format!("n{i}"), none(), None);
        }
        for i in 0..noise {
            g = g.edge(
                format!("nn{i}"),
                format!("n{i}"),
                format!("n{}", i + 1),
                none(),
                None,
                EdgeDirection::Directed,
            );
        }
        g.build().expect("graph")
    }

    /// Matches `matcher` over `graph` and returns the number of rows and the engine's counts.
    pub(crate) fn run(
        graph: SimpleGraph,
        matcher: PathPatternMatch<StringGraphTypes>,
    ) -> (usize, crate::stats::MatchStats) {
        let (rows, stats, error) = run_with_limit(graph, matcher, usize::MAX);
        assert!(error.is_none(), "{error:?}");
        (rows.expect("rows"), stats)
    }

    /// Matches `matcher` over `graph` with at most `limit` units of work, and returns the
    /// number of rows (`None` when it stopped), the engine's counts and the error.
    pub(crate) fn run_with_limit(
        graph: SimpleGraph,
        matcher: PathPatternMatch<StringGraphTypes>,
        limit: usize,
    ) -> (Option<usize>, crate::stats::MatchStats, Option<String>) {
        run_with_host(graph, matcher, &TestHost::new(limit))
    }

    /// Matches `matcher` over `graph`, run by `host`, and returns the number of rows (`None`
    /// when it stopped), the engine's counts and the error.
    pub(crate) fn run_with_host(
        graph: SimpleGraph,
        matcher: PathPatternMatch<StringGraphTypes>,
        host: &TestHost,
    ) -> (Option<usize>, crate::stats::MatchStats, Option<String>) {
        let engine = SimpleGraphEngine::new(graph.topology(), host);
        let evaluator = GraphEvaluator::new(engine);
        let rows = match evaluator.eval(&matcher, |_| None) {
            Value::Bag(b) => Some(b.len()),
            _ => None,
        };
        let error = evaluator.engine().stop_error().map(|e| e.to_string());
        (rows, evaluator.engine().stats.clone(), error)
    }

    /// [`GraphEvaluator::count_rows`] over `graph` with at most `limit` units of work: the
    /// count, the engine's counts and the error, as [`run_with_limit`] gives them.
    fn count_with_limit(
        graph: SimpleGraph,
        matcher: &PathPatternMatch<StringGraphTypes>,
        limit: usize,
    ) -> (Option<usize>, crate::stats::MatchStats, Option<String>) {
        let host = TestHost::new(limit);
        let evaluator = GraphEvaluator::new(SimpleGraphEngine::new(graph.topology(), &host));
        let rows = evaluator.count_rows(matcher);
        let error = evaluator.engine().stop_error().map(|e| e.to_string());
        (rows, evaluator.engine().stats.clone(), error)
    }

    fn series(steps: Vec<TripleStepMatch<StringGraphTypes>>) -> PathPatternMatch<StringGraphTypes> {
        PathPatternMatch::Concat(
            steps.into_iter().map(PathPatternMatch::Match).collect(),
            ValueFilter::Always,
            PathMode::Walk,
        )
    }

    #[test]
    fn counting_rows_does_the_work_of_building_them() {
        let mut trail = step(("s", "f", "t"), None, None);
        trail.path_mode = PathMode::Trail;
        let mut repeated = step(("s", "e", "t"), None, None);
        repeated.binders.1 = BindSpec("e".to_string());
        let matchers = [
            // A label the graph does not have: the last step reads nothing, counted or not.
            PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), Some("NONE"))),
            // Counted, step by step.
            series(vec![step(("h", "e", "s"), None, None), repeated]),
            PathPatternMatch::Concat(
                vec![
                    PathPatternMatch::Match(step(("h", "e", "s"), None, None)),
                    PathPatternMatch::Match(trail),
                ],
                ValueFilter::Always,
                PathMode::Trail,
            ),
        ];
        for matcher in &matchers {
            let (_, all, _) = run_with_limit(hub(5, 3, 4), matcher.clone(), usize::MAX);
            for limit in (0..=all.work.get() + 1).chain([usize::MAX]) {
                let (rows, stats, error) = run_with_limit(hub(5, 3, 4), matcher.clone(), limit);
                let (counted, counted_stats, counted_error) =
                    count_with_limit(hub(5, 3, 4), matcher, limit);
                assert_eq!((counted, &counted_error), (rows, &error), "{limit}");
                assert_eq!(counted_stats.work.get(), stats.work.get(), "{limit}");
                assert_eq!(counted_stats.steps_read.get(), stats.steps_read.get());
                assert_eq!(counted_stats.nodes_tested.get(), stats.nodes_tested.get());
                assert_eq!(counted_stats.paths.get(), stats.paths.get());
            }
        }
    }

    #[test]
    fn a_factored_last_step_charges_one_unit_per_path() {
        // Each counted pattern, with the pattern that matches its paths up to the last step.
        // The head's label keeps the middle node from being factored too.
        let node_pattern = PathPatternMatch::Node(NodeMatch {
            binder: BindSpec("h".to_string()),
            spec: node(Some("Hub")),
        });
        let cases = [
            (
                series(vec![
                    step(("h", "e", "s"), Some("Hub"), Some("SPOKE")),
                    step(("s", "f", "t"), None, None),
                ]),
                PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), Some("SPOKE"))),
            ),
            (
                PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), Some("OTHER"))),
                node_pattern.clone(),
            ),
            (
                PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), None)),
                node_pattern,
            ),
        ];
        for (matcher, prefix) in &cases {
            let (rows, _) = run(hub(5, 3, 4), matcher.clone());
            let (prefix_rows, prefix_stats) = run(hub(5, 3, 4), prefix.clone());
            let (counted, stats, error) = count_with_limit(hub(5, 3, 4), matcher, usize::MAX);
            assert_eq!((counted, error), (Some(rows), None), "{matcher:?}");
            // The prefix's work, and one unit per prefix path for the step count it reads.
            let work = prefix_stats.work.get() + prefix_rows;
            assert_eq!(stats.work.get(), work, "{matcher:?}");
            assert_eq!(stats.steps_read.get(), prefix_stats.steps_read.get());
            assert_eq!(stats.nodes_tested.get(), prefix_stats.nodes_tested.get());
            assert_eq!(stats.paths.get(), prefix_stats.paths.get());
            // Below that work the count stops with the budget error, at every limit.
            for limit in 0..work {
                let (counted, _, error) = count_with_limit(hub(5, 3, 4), matcher, limit);
                assert_eq!(counted, None, "{limit}");
                assert!(
                    error.is_some_and(|e| e.contains(&format!("limit of {limit} "))),
                    "{limit}"
                );
            }
            let (counted, _, _) = count_with_limit(hub(5, 3, 4), matcher, work);
            assert_eq!(counted, Some(rows));
        }
    }

    /// A graph for the factored middle node: labeled and unlabeled nodes, parallel edges,
    /// directed and undirected self-loops, undirected edges, and edges labeled E, F or both.
    /// The nodes of [`mixed`].
    const MIXED_NODES: usize = 12;

    fn mixed() -> SimpleGraph {
        let mut g = GraphBuilder::new();
        for i in 0..MIXED_NODES {
            let labels: &[&str] = match i % 3 {
                0 => &["A"],
                1 => &["B"],
                _ => &[],
            };
            g = g.node(format!("n{i}"), labels.iter().copied(), None);
        }
        let mut x: u64 = 7;
        for k in 0..60 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let src = ((x >> 33) % 12) as usize;
            let dst = if k % 9 == 0 {
                src
            } else {
                ((x >> 13) % 12) as usize
            };
            let labels: &[&str] = match k % 5 {
                0 => &["F"],
                1 => &["E", "F"],
                _ => &["E"],
            };
            let direction = if k % 4 == 0 {
                EdgeDirection::Undirected
            } else {
                EdgeDirection::Directed
            };
            g = g.edge(
                format!("e{k}"),
                format!("n{src}"),
                format!("n{dst}"),
                labels.iter().copied(),
                None,
                direction,
            );
        }
        g.build().expect("graph")
    }

    /// `(a) -[first]- (m) -[second]- (b)`, as a series of two steps from every node.
    fn two_steps(
        first: (DirectionFilter, Option<&str>),
        middle: Option<&str>,
        second: (DirectionFilter, Option<&str>),
    ) -> PathPatternMatch<StringGraphTypes> {
        let mut one = step(("a", "e", "m"), None, first.1);
        one.spec.dir = first.0;
        one.spec.triple.rhs = node(middle);
        let mut two = step(("m", "f", "b"), None, second.1);
        two.spec.dir = second.0;
        PathPatternMatch::Concat(
            vec![PathPatternMatch::Match(one), PathPatternMatch::Match(two)],
            ValueFilter::Always,
            PathMode::Walk,
        )
    }

    #[test]
    fn a_factored_middle_node_counts_what_matching_finds() {
        use DirectionFilter::{L, R, U};
        let nodes = MIXED_NODES;
        let mut cases = vec![];
        for first in [(R, None), (L, Some("E")), (U, None), (R, Some("F"))] {
            for second in [(R, Some("E")), (L, None), (U, Some("F"))] {
                for middle in [None, Some("A"), Some("X")] {
                    cases.push(two_steps(first, middle, second));
                }
            }
        }
        for matcher in &cases {
            let (rows, _, error) = run_with_limit(mixed(), matcher.clone(), usize::MAX);
            assert_eq!(error, None);
            let (counted, stats, error) = count_with_limit(mixed(), matcher, usize::MAX);
            assert_eq!((counted, error), (rows, None), "{matcher:?}");
            // One unit per node and one per step count read, two per node.
            assert_eq!(stats.work.get(), 3 * nodes);
            assert_eq!(stats.nodes_tested.get(), nodes);
            assert_eq!(stats.steps_read.get(), 0);
            assert_eq!(stats.paths.get(), 0);
            // The charge is made at once, so the count stops at any smaller limit.
            for limit in [0, 3 * nodes - 1] {
                let (counted, _, error) = count_with_limit(mixed(), matcher, limit);
                assert_eq!(counted, None);
                assert!(error.is_some_and(|e| e.contains(&format!("limit of {limit} "))));
            }
            let (counted, _, _) = count_with_limit(mixed(), matcher, 3 * nodes);
            assert_eq!(counted, rows);
        }
    }

    #[test]
    fn a_count_finds_each_step_once() {
        // `count_rows` counts paths without a set, so it relies on `expand` returning each
        // step once. `mixed` has directed and undirected self-loops, parallel edges and edges
        // with two labels.
        use DirectionFilter::{L, LR, LUR, R, U};
        let mut cases = vec![];
        for dir in [LUR, U, R, L, LR] {
            for label in [None, Some("E"), Some("F")] {
                let mut one = step(("a", "e", "b"), None, label);
                one.spec.dir = dir;
                // `-[e]-> (a)`: a step back to its own start, which only a self-loop makes.
                let mut back = one.clone();
                back.binders.2 = BindSpec("a".to_string());
                let mut onward = step(("b", "f", "c"), None, label);
                onward.spec.dir = dir;
                // One step is counted from the counts of edges by label, and in one direction a
                // two-step series is counted per middle node. Each charges the work it does, not
                // matching's.
                let factored = matches!(dir, R | L | U);
                cases.push((PathPatternMatch::Match(one.clone()), true));
                cases.push((PathPatternMatch::Match(back), false));
                cases.push((
                    PathPatternMatch::Concat(
                        vec![
                            PathPatternMatch::Match(one),
                            PathPatternMatch::Match(onward),
                        ],
                        ValueFilter::Always,
                        PathMode::Walk,
                    ),
                    factored,
                ));
            }
        }
        let mut groups = 0;
        let counts = mixed().count_edges_by_labels(|_, _, _| {
            groups += 1;
            ControlFlow::Continue(())
        });
        assert_eq!(counts, Some(Ok(())));
        for (matcher, factored) in &cases {
            let (rows, stats, error) = run_with_limit(mixed(), matcher.clone(), usize::MAX);
            assert_eq!(error, None, "{matcher:?}");
            let (counted, counted_stats, counted_error) =
                count_with_limit(mixed(), matcher, usize::MAX);
            assert_eq!((counted, counted_error), (rows, None), "{matcher:?}");
            if *factored {
                // One step: one unit per group of edges. Two steps: three units per node of the
                // graph.
                let work = match matcher {
                    PathPatternMatch::Match(_) => groups * GROUP_COUNT_COST,
                    _ => MIXED_NODES * TWO_STEP_COUNT_COST,
                };
                assert_eq!(counted_stats.work.get(), work, "{matcher:?}");
            } else if matches!(matcher, PathPatternMatch::Match(m) if m.binders.0 == m.binders.2) {
                // A count needs no order of the steps back to a bound node, so it may read less.
                assert!(counted_stats.work.get() <= stats.work.get(), "{matcher:?}");
            } else {
                assert_eq!(counted_stats.work.get(), stats.work.get(), "{matcher:?}");
            }
        }
    }

    #[test]
    fn a_tested_head_step_or_last_node_is_not_factored() {
        let mut labeled_head = step(("a", "e", "m"), Some("A"), None);
        labeled_head.spec.dir = DirectionFilter::R;
        let mut any_direction = step(("a", "e", "m"), None, None);
        any_direction.spec.dir = DirectionFilter::LR;
        let mut labeled_last = step(("m", "f", "b"), None, None);
        labeled_last.spec.triple.rhs = node(Some("A"));
        let mut repeated = step(("m", "f", "a"), None, None);
        repeated.binders.2 = BindSpec("a".to_string());
        let onward = step(("m", "f", "b"), None, None);
        let plain = step(("a", "e", "m"), None, None);
        // The fourth field says whether the last step is still counted, one unit per path it
        // extends.
        for (first, second, mode, last_counted) in [
            (labeled_head, onward.clone(), PathMode::Walk, true),
            (any_direction, onward.clone(), PathMode::Walk, true),
            (plain.clone(), labeled_last, PathMode::Walk, false),
            (plain.clone(), repeated, PathMode::Walk, false),
            (plain.clone(), onward.clone(), PathMode::Trail, false),
            // A label the graph does not have.
            (
                step(("a", "e", "m"), None, Some("X")),
                onward,
                PathMode::Walk,
                false,
            ),
            (
                plain,
                step(("m", "f", "b"), None, Some("X")),
                PathMode::Walk,
                false,
            ),
        ] {
            let prefix = PathPatternMatch::Match(first.clone());
            let matcher = PathPatternMatch::Concat(
                vec![
                    PathPatternMatch::Match(first),
                    PathPatternMatch::Match(second),
                ],
                ValueFilter::Always,
                mode,
            );
            let (rows, stats, error) = run_with_limit(mixed(), matcher.clone(), usize::MAX);
            let (counted, counted_stats, counted_error) =
                count_with_limit(mixed(), &matcher, usize::MAX);
            assert_eq!((counted, counted_error), (rows, error));
            let work = if last_counted {
                let (prefix_rows, prefix_stats) = run(mixed(), prefix);
                prefix_stats.work.get() + prefix_rows
            } else {
                stats.work.get()
            };
            assert_eq!(counted_stats.work.get(), work, "{matcher:?}");
        }
    }

    #[test]
    fn a_factored_count_past_a_join_row_index_is_too_large() {
        // 65,537 edges into `m` and 65,537 out of it: 2^32 + 2^17 + 1 paths, one more than a
        // `u32` row index holds, as matching them would find.
        let fan = 65_537;
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new().node("m", none(), None);
        for i in 0..fan {
            g = g
                .node(format!("s{i}"), ["S"], None)
                .node(format!("t{i}"), none(), None)
                .edge(
                    format!("i{i}"),
                    format!("s{i}"),
                    "m",
                    none(),
                    None,
                    EdgeDirection::Directed,
                )
                .edge(
                    format!("o{i}"),
                    "m",
                    format!("t{i}"),
                    none(),
                    None,
                    EdgeDirection::Directed,
                );
        }
        let g = Rc::new(g.build().expect("graph"));
        let matcher = two_steps((DirectionFilter::R, None), None, (DirectionFilter::R, None));
        // The same paths with the last step counted per path: the head's label keeps the
        // middle node from being factored, so 65,537 paths each count 65,537 steps.
        let mut labeled = step(("a", "e", "m"), Some("S"), None);
        labeled.spec.dir = DirectionFilter::R;
        let last = series(vec![labeled, step(("m", "f", "b"), None, None)]);
        for matcher in [matcher, last] {
            let host = TestHost::new(usize::MAX);
            let evaluator = GraphEvaluator::new(SimpleGraphEngine::new(g.topology(), &host));
            let counted = evaluator.count_rows(&matcher);
            let error = evaluator.engine().stop_error().map(|e| e.to_string());
            assert_eq!(counted, None, "{matcher:?}");
            assert!(
                error.is_some_and(|e| e.contains("more than a graph pattern join can hold")),
                "{matcher:?}"
            );
        }
    }

    #[test]
    fn expansion_reads_only_a_nodes_own_edges() {
        // (h:Hub) -> (s) -> (t), with 100 spokes and 1,000 unrelated edges among 1,001 nodes.
        let matcher = PathPatternMatch::Concat(
            vec![PathPatternMatch::Concat(
                vec![
                    PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), None)),
                    PathPatternMatch::Match(step(("s", "f", "t"), None, None)),
                ],
                ValueFilter::Always,
                PathMode::Walk,
            )],
            ValueFilter::Always,
            PathMode::Walk,
        );
        let (rows, stats) = run(hub(100, 0, 1_000), matcher);
        assert_eq!(rows, 100);
        // Only the hub is read: it is the one node in the list of its label.
        assert_eq!(stats.nodes_tested.get(), 1);
        // 100 steps from the hub and one from each spoke; a scan of every edge per step would
        // read 2 * 1,200.
        assert_eq!(stats.steps_read.get(), 200);
    }

    #[test]
    fn a_label_reads_only_its_edges() {
        // (h:Hub) -[:SPOKE]-> (s), with 100 SPOKE and 900 OTHER edges at the hub.
        let matcher = PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), Some("SPOKE")));
        let (rows, stats) = run(hub(100, 900, 0), matcher);
        assert_eq!(rows, 100);
        assert_eq!(stats.steps_read.get(), 100);
    }

    /// Two path patterns of `n` paths each, every path of one sharing `f` with one path of
    /// the other.
    fn chains(n: usize) -> SimpleGraph {
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new();
        for i in 0..n {
            g = g
                .node(format!("d{i}"), none(), None)
                .node(format!("f{i}"), none(), None)
                .node(format!("s{i}"), none(), None)
                .edge(
                    format!("x{i}"),
                    format!("d{i}"),
                    format!("f{i}"),
                    ["X"],
                    None,
                    EdgeDirection::Directed,
                )
                .edge(
                    format!("y{i}"),
                    format!("f{i}"),
                    format!("s{i}"),
                    ["Y"],
                    None,
                    EdgeDirection::Directed,
                );
        }
        g.build().expect("graph")
    }

    #[test]
    fn a_join_probes_once_per_row() {
        // (d) -[:X]-> (f), (f) -[:Y]-> (s): 1,000 paths each, joined on f.
        use crate::plan::{GraphPatternMatch, MatchMode};
        use partiql_logical::graph::{JoinKey, JoinStep};
        let matcher = PathPatternMatch::Graph(GraphPatternMatch {
            patterns: vec![
                PathPatternMatch::Match(step(("d", "x", "f"), None, Some("X"))),
                PathPatternMatch::Match(step(("f", "y", "s"), None, Some("Y"))),
            ],
            filter: ValueFilter::Always,
            match_mode: MatchMode::RepeatableElements,
            join: vec![
                JoinStep::new(0, vec![]),
                JoinStep::new(1, vec![JoinKey::new((0, 2), 0)]),
            ],
        });
        let (rows, stats) = run(chains(1_000), matcher);
        assert_eq!(rows, 1_000);
        // A cartesian product would compare 1,000,000 pairs.
        assert_eq!(
            stats.join_rows_built.get() + stats.join_rows_probed.get(),
            2_000
        );
    }

    fn path(steps: Vec<TripleStepMatch<StringGraphTypes>>) -> PathPatternMatch<StringGraphTypes> {
        PathPatternMatch::Concat(
            vec![PathPatternMatch::Concat(
                steps.into_iter().map(PathPatternMatch::Match).collect(),
                ValueFilter::Always,
                PathMode::Walk,
            )],
            ValueFilter::Always,
            PathMode::Walk,
        )
    }

    #[test]
    fn the_budget_counts_work_with_no_output() {
        // (s:Src) -> (h) -[e WHERE false]-> (t), with a hub of 100,000 out-edges: no path
        // survives, but reading the hub's edges, and evaluating the edge's WHERE on each, is
        // work, and it stops partway.
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new()
            .node("s", ["Src"], None)
            .node("h", none(), None)
            .edge("sh", "s", "h", none(), None, EdgeDirection::Directed);
        for i in 0..100_000 {
            g = g.node(format!("t{i}"), none(), None).edge(
                format!("ht{i}"),
                "h",
                format!("t{i}"),
                none(),
                None,
                EdgeDirection::Directed,
            );
        }
        let mut host = TestHost::new(50_000);
        let never = host.add(Box::new(|_, _| false));
        let mut last = step(("h", "e", "t"), None, None);
        last.spec.triple.e.filter = ValueFilter::Filter(Where::new(Box::new([never]), 1));
        let matcher = path(vec![step(("s", "d", "h"), Some("Src"), None), last]);
        let (rows, stats, error) = run_with_host(g.build().expect("graph"), matcher, &host);
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 50000 units of work (max_graph_bindings) at path pattern 1 of 1")
        );
        // The head is the one node read, then the hub's list ran out the budget: each step
        // read costs one unit, and its WHERE one more.
        assert_eq!(stats.nodes_tested.get(), 1);
        assert!(
            stats.steps_read.get() > 1 && stats.steps_read.get() < 50_000,
            "{stats:?}"
        );
        let work = stats.work.get();
        assert!((50_001..=50_002).contains(&work), "{stats:?}");
        // Besides the head and the first step, every unit beyond the node scan and the steps
        // read is a WHERE evaluated on one of the hub's edges.
        let where_units = work - stats.nodes_tested.get() - stats.steps_read.get();
        assert!(where_units + 2 >= stats.steps_read.get(), "{stats:?}");
    }

    #[test]
    fn a_cross_product_is_checked_before_it_is_built() {
        // (a), (b) on 2,000 nodes: each pattern costs 2,000 nodes tested and 2,000 paths, and
        // the 4,000,000-row product is refused before any row is built.
        use crate::plan::{GraphPatternMatch, MatchMode, NodeMatch};
        use crate::DEFAULT_MAX_GRAPH_BINDINGS;
        use partiql_logical::graph::JoinStep;
        let mut g = GraphBuilder::new();
        for i in 0..2_000 {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        let any = |b: &str| {
            PathPatternMatch::Node(NodeMatch {
                binder: BindSpec(b.to_string()),
                spec: node(None),
            })
        };
        let matcher = PathPatternMatch::Graph(GraphPatternMatch {
            patterns: vec![any("a"), any("b")],
            filter: ValueFilter::Always,
            match_mode: MatchMode::RepeatableElements,
            join: vec![JoinStep::new(0, vec![]), JoinStep::new(1, vec![])],
        });
        let (rows, stats, error) = run_with_limit(
            g.build().expect("graph"),
            matcher,
            DEFAULT_MAX_GRAPH_BINDINGS,
        );
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) at path pattern 2 of 2")
        );
        assert_eq!(stats.work.get(), 8_000);
    }

    #[test]
    fn a_node_scan_costs_two_units_per_matching_node() {
        // (x) on 1,000 nodes: one unit to test each node and one to keep it.
        use crate::plan::NodeMatch;
        let scan = || {
            let mut g = GraphBuilder::new();
            for i in 0..1_000 {
                g = g.node(format!("n{i}"), Vec::<String>::new(), None);
            }
            let matcher = PathPatternMatch::Node(NodeMatch {
                binder: BindSpec("x".to_string()),
                spec: node(None),
            });
            (g.build().expect("graph"), matcher)
        };
        let (g, matcher) = scan();
        let (rows, stats, error) = run_with_limit(g, matcher, 2_000);
        assert_eq!((rows, error), (Some(1_000), None));
        assert_eq!(stats.work.get(), 2_000);

        let (g, matcher) = scan();
        let (rows, _, error) = run_with_limit(g, matcher, 1_999);
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 1999 units of work (max_graph_bindings) at path pattern 1 of 1")
        );

        // `0` allows no work; it is not "no limit".
        let (g, matcher) = scan();
        let (rows, stats, _) = run_with_limit(g, matcher, 0);
        assert_eq!(rows, None);
        assert_eq!(stats.work.get(), 1);
    }

    #[test]
    fn a_hot_join_key_stops_partway() {
        // (d) -[:X]-> (f), (f) -[:Y]-> (s), where all 2,000 paths of each meet at one f: the
        // join would emit 4,000,000 rows, and stops as each is emitted.
        use crate::plan::{GraphPatternMatch, MatchMode};
        use crate::DEFAULT_MAX_GRAPH_BINDINGS;
        use partiql_logical::graph::{JoinKey, JoinStep};
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new().node("f", none(), None);
        for i in 0..2_000 {
            g = g
                .node(format!("d{i}"), none(), None)
                .node(format!("s{i}"), none(), None)
                .edge(
                    format!("x{i}"),
                    format!("d{i}"),
                    "f",
                    ["X"],
                    None,
                    EdgeDirection::Directed,
                )
                .edge(
                    format!("y{i}"),
                    "f",
                    format!("s{i}"),
                    ["Y"],
                    None,
                    EdgeDirection::Directed,
                );
        }
        let matcher = PathPatternMatch::Graph(GraphPatternMatch {
            patterns: vec![
                PathPatternMatch::Match(step(("d", "x", "f"), None, Some("X"))),
                PathPatternMatch::Match(step(("f", "y", "s"), None, Some("Y"))),
            ],
            filter: ValueFilter::Always,
            match_mode: MatchMode::RepeatableElements,
            join: vec![
                JoinStep::new(0, vec![]),
                JoinStep::new(1, vec![JoinKey::new((0, 2), 0)]),
            ],
        });
        let (rows, stats, error) = run_with_limit(
            g.build().expect("graph"),
            matcher,
            DEFAULT_MAX_GRAPH_BINDINGS,
        );
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) at path pattern 2 of 2")
        );
        // It stopped partway through the probes, on the row that passed the limit.
        assert!(stats.join_rows_probed.get() < 2_000, "{stats:?}");
        // Each joined row costs its width, 2.
        assert!(stats.work.get() > DEFAULT_MAX_GRAPH_BINDINGS, "{stats:?}");
        assert!(
            stats.work.get() <= DEFAULT_MAX_GRAPH_BINDINGS + 2,
            "{stats:?}"
        );
    }

    #[test]
    fn a_row_costs_its_width() {
        // (a), (b), (c) on 10 nodes: each pattern costs 10 nodes tested and 10 paths; the
        // first cross product builds 100 rows of width 3, and the second 1,000.
        use crate::plan::{GraphPatternMatch, MatchMode, NodeMatch};
        use partiql_logical::graph::JoinStep;
        let mut g = GraphBuilder::new();
        for i in 0..10 {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        let any = |b: &str| {
            PathPatternMatch::Node(NodeMatch {
                binder: BindSpec(b.to_string()),
                spec: node(None),
            })
        };
        let matcher = PathPatternMatch::Graph(GraphPatternMatch {
            patterns: vec![any("a"), any("b"), any("c")],
            filter: ValueFilter::Always,
            match_mode: MatchMode::RepeatableElements,
            join: vec![
                JoinStep::new(0, vec![]),
                JoinStep::new(1, vec![]),
                JoinStep::new(2, vec![]),
            ],
        });
        let (rows, stats) = run(g.build().expect("graph"), matcher);
        assert_eq!(rows, 1_000);
        assert_eq!(stats.work.get(), 3 * 20 + 100 * 3 + 1_000 * 3);
    }
}

/// Counts of the work a search does, not timings.
#[cfg(test)]
mod search_count_tests {
    use super::count_tests::{node, run, run_with_limit};
    use crate::plan::{
        BindSpec, DirectionFilter, EdgeFilter, EdgeStep, LabelFilter, NodeMatch, PathElement,
        PathGroup, PathMode, PathPatternMatch, ValueFilter,
    };
    use crate::string_graph::StringGraphTypes;
    use crate::DEFAULT_MAX_GRAPH_BINDINGS;
    use partiql_value::{EdgeDirection, GraphBuilder, SimpleGraph};

    type Element = PathElement<StringGraphTypes>;

    fn n(name: &str, label: Option<&str>) -> Element {
        PathElement::Node(NodeMatch {
            binder: BindSpec(name.to_string()),
            spec: node(label),
        })
    }

    fn e(name: &str, label: Option<&str>) -> Element {
        PathElement::Edge(EdgeStep {
            binder: BindSpec(name.to_string()),
            dir: DirectionFilter::R,
            edge: EdgeFilter {
                label: label.map_or(LabelFilter::Always, |l| LabelFilter::Named(l.to_string())),
                filter: ValueFilter::Always,
            },
        })
    }

    fn group(
        elements: Vec<Element>,
        mode: PathMode,
        quantifier: Option<(u32, Option<u32>)>,
    ) -> PathGroup<StringGraphTypes> {
        PathGroup {
            elements,
            mode,
            filter: ValueFilter::Always,
            quantifier,
            outside: vec![],
        }
    }

    /// `(a) (() -[e]-> ()){lower,upper} (b)` under `mode`, with fresh anonymous nodes.
    fn repeated_edge(
        mode: PathMode,
        lower: u32,
        upper: Option<u32>,
        label: Option<&str>,
        head: Option<&str>,
    ) -> PathPatternMatch<StringGraphTypes> {
        use partiql_logical::graph::bind_name::FreshBinder;
        let fresh = FreshBinder::default();
        let body = group(
            vec![
                n(&fresh.node(), None),
                e("e", label),
                n(&fresh.node(), None),
            ],
            PathMode::Walk,
            Some((lower, upper)),
        );
        PathPatternMatch::Group(group(
            vec![
                n("a", head),
                PathElement::Group(Box::new(body)),
                n("b", None),
            ],
            mode,
            None,
        ))
    }

    /// A graph of `nodes` and directed labeled `edges`; the first node is labeled `Head`.
    fn directed(nodes: &[String], edges: &[(String, String, String, &str)]) -> SimpleGraph {
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new();
        for (i, node) in nodes.iter().enumerate() {
            let labels = if i == 0 {
                vec!["Head".to_string()]
            } else {
                none()
            };
            g = g.node(node.clone(), labels, None);
        }
        for (id, from, to, label) in edges {
            g = g.edge(
                id.clone(),
                from.clone(),
                to.clone(),
                [*label],
                None,
                EdgeDirection::Directed,
            );
        }
        g.build().expect("graph")
    }

    #[test]
    fn a_chain_reads_each_step_once() {
        // A 50-edge chain labeled S among 1,000 other edges: from its head, TRAIL `{0,50}`
        // reads exactly the 50 steps of the chain and finds 51 paths.
        let mut nodes: Vec<String> = (0..=50).map(|i| format!("d{i}")).collect();
        nodes.extend((0..1_001).map(|i| format!("o{i}")));
        nodes.push("h".to_string());
        let mut edges: Vec<(String, String, String, &str)> = (0..50)
            .map(|i| (format!("s{i}"), format!("d{i}"), format!("d{}", i + 1), "S"))
            .collect();
        edges.extend(
            (0..1_000).map(|i| (format!("x{i}"), format!("o{i}"), format!("o{}", i + 1), "O")),
        );
        let g = directed(&nodes, &edges);
        let matcher = repeated_edge(PathMode::Trail, 0, Some(50), Some("S"), Some("Head"));
        let (rows, stats) = run(g, matcher);
        assert_eq!(rows, 51);
        assert_eq!(stats.steps_read.get(), 50);
    }

    #[test]
    fn storing_paths_is_charged_per_entry() {
        // A 2-cycle, WALK `{1,1000}`: 1,000 steps read from each start, and paths of 1 to
        // 1,000 edges, which hold 1,002,000 entries per start.
        let nodes = vec!["p".to_string(), "q".to_string()];
        let edges = vec![
            ("pq".to_string(), "p".to_string(), "q".to_string(), "T"),
            ("qp".to_string(), "q".to_string(), "p".to_string(), "T"),
        ];
        let matcher = || repeated_edge(PathMode::Walk, 1, Some(1_000), None, None);
        let (rows, stats) = run(directed(&nodes, &edges), matcher());
        assert_eq!(rows, 2_000);
        assert_eq!(stats.steps_read.get(), 2_000);
        assert_eq!(stats.entries_stored.get(), 2_004_000);
        // So the default limit stops it, although it reads few steps.
        let (rows, _, error) = run_with_limit(
            directed(&nodes, &edges),
            matcher(),
            DEFAULT_MAX_GRAPH_BINDINGS,
        );
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 1000000 units of work (max_graph_bindings) at path pattern 1 of 1")
        );
    }

    #[test]
    fn acyclic_paths_on_a_complete_graph() {
        // On a complete directed graph of 6 nodes, `ACYCLIC (a) -[]->* (b)` finds the 326
        // simple paths from each node, 1,956 in all, and reads the 5 steps from the end of each.
        let nodes: Vec<String> = (0..6).map(|i| format!("k{i}")).collect();
        let mut edges = vec![];
        for i in 0..6 {
            for j in 0..6 {
                if i != j {
                    edges.push((format!("k{i}k{j}"), format!("k{i}"), format!("k{j}"), "K"));
                }
            }
        }
        let (rows, stats) = run(
            directed(&nodes, &edges),
            repeated_edge(PathMode::Acyclic, 0, None, None, None),
        );
        assert_eq!(rows, 1_956);
        assert_eq!(stats.steps_read.get(), 9_780);
    }

    #[test]
    fn a_deep_search_keeps_its_choices_on_the_heap() {
        // Two parallel edges each way between two nodes: every step is a choice of two, so the
        // stack of choices grows with the path, here to 1,000 deep, with no recursion.
        let nodes = vec!["p".to_string(), "q".to_string()];
        let edges = vec![
            ("pq1".to_string(), "p".to_string(), "q".to_string(), "T"),
            ("pq2".to_string(), "p".to_string(), "q".to_string(), "T"),
            ("qp1".to_string(), "q".to_string(), "p".to_string(), "T"),
            ("qp2".to_string(), "q".to_string(), "p".to_string(), "T"),
        ];
        let (rows, stats, error) = run_with_limit(
            directed(&nodes, &edges),
            repeated_edge(PathMode::Walk, 1, Some(1_000), None, None),
            3_000_000,
        );
        assert_eq!(rows, None);
        assert_eq!(
            error.as_deref(),
            Some("the query's graph matching passed its limit of 3000000 units of work (max_graph_bindings) at path pattern 1 of 1")
        );
        // One open choice per step, the other of its two edges, so the stack is as deep as the
        // path is long when it reaches its upper bound of 1,000 repetitions.
        assert_eq!(stats.max_depth.get(), 1_000, "{stats:?}");
        // Nested fixed quantifiers: one path of 10,000 edges from each node of a 2-cycle.
        use partiql_logical::graph::bind_name::FreshBinder;
        let fresh = FreshBinder::default();
        let inner = group(
            vec![n(&fresh.node(), None), e("e", None), n(&fresh.node(), None)],
            PathMode::Walk,
            Some((100, Some(100))),
        );
        let outer = group(
            vec![PathElement::Group(Box::new(inner))],
            PathMode::Walk,
            Some((100, Some(100))),
        );
        let matcher = PathPatternMatch::Group(group(
            vec![
                n("a", None),
                PathElement::Group(Box::new(outer)),
                n("b", None),
            ],
            PathMode::Walk,
            None,
        ));
        let cycle = vec![
            ("pq".to_string(), "p".to_string(), "q".to_string(), "T"),
            ("qp".to_string(), "q".to_string(), "p".to_string(), "T"),
        ];
        let (rows, stats) = run(directed(&nodes, &cycle), matcher);
        assert_eq!(rows, 2);
        assert_eq!(stats.entries_stored.get(), 2 * 20_001);
    }

    #[test]
    fn step_four_counts_stay_exact() {
        // A path with no quantifier keeps step 4's expansion and its counts: a head costs one
        // unit to test and one to keep.
        let (rows, stats) = run(
            super::count_tests::hub(100, 0, 1_000),
            PathPatternMatch::Concat(
                vec![PathPatternMatch::Concat(
                    vec![
                        PathPatternMatch::Match(super::count_tests::step(
                            ("h", "e", "s"),
                            Some("Hub"),
                            None,
                        )),
                        PathPatternMatch::Match(super::count_tests::step(
                            ("s", "f", "t"),
                            None,
                            None,
                        )),
                    ],
                    ValueFilter::Always,
                    PathMode::Walk,
                )],
                ValueFilter::Always,
                PathMode::Walk,
            ),
        );
        assert_eq!(rows, 100);
        assert_eq!(stats.nodes_tested.get(), 1);
        assert_eq!(stats.steps_read.get(), 200);
        assert_eq!(stats.node_checks.get(), 0);
    }
}
