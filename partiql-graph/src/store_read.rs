//! Reading the properties of matched elements from a store another engine owns. A match names the
//! properties it reads, so an engine asks the store for those and no others. Both engines read
//! through here, so they give the same values and errors.

use crate::error::GraphError;
use crate::reach::{children, names};
use crate::seed::SeedKey;
use crate::work::GraphWork;
use partiql_graph_store::{
    ElemKey, GraphStore, GraphStoreHandle, SeedKey as StoreSeedKey, StoreError, StoreKey,
};
use partiql_logical::graph::{PathElement, PathGroup, PathPatternMatch, TripleMatch, ValueFilter};
use partiql_logical::{GraphElementFn, GraphMatchExpr, GraphMatchOutput, PathComponent, ValueExpr};
use partiql_value::{property_value, BindingsName, Tuple, Value};
use std::ops::ControlFlow;

/// What the expressions of one graph match read of each variable's element.
#[derive(Debug, Clone, Default)]
pub struct StoreReads {
    /// The names that properties are read by. An element that is read whole may have more.
    names: Vec<BindingsName<'static>>,
    /// Each variable that is read, with the properties it is read for, as positions in `names`,
    /// or `None` when an expression reads the whole element.
    vars: Vec<(String, Option<Vec<usize>>)>,
    /// Whether `vars` has every read. If not, it is empty, and every element is read whole.
    known: bool,
    /// How many path patterns the match has.
    patterns: usize,
}

impl StoreReads {
    /// What the WHERE clauses and the columns of `graph_match` read. The `(g MATCH ...)` form
    /// reads every element whole.
    pub fn of(graph_match: &GraphMatchExpr) -> Self {
        let columns = match &graph_match.output {
            GraphMatchOutput::Columns(columns) => Some(columns),
            _ => None,
        };
        let mut reads = StoreReads {
            known: columns.is_some(),
            patterns: match &graph_match.pattern {
                PathPatternMatch::Graph(graph) => graph.patterns.len(),
                _ => 1,
            },
            ..StoreReads::default()
        };
        let mut walk = Walk {
            variables: &graph_match.variables,
            reads: &mut reads,
        };
        for column in columns.into_iter().flatten() {
            walk.add(&column.expr);
        }
        walk.pattern(&graph_match.pattern);
        if !reads.known {
            reads.vars.clear();
        }
        reads
    }
}

/// The walk that finds what a match reads.
struct Walk<'a> {
    /// The variables the pattern declares.
    variables: &'a [String],
    reads: &'a mut StoreReads,
}

impl Walk<'_> {
    /// What the WHERE clauses of `pattern` read. Every engine plans a match with this, in
    /// memory too, so it walks the pattern and lowers nothing.
    fn pattern(&mut self, pattern: &PathPatternMatch) {
        match pattern {
            PathPatternMatch::Node(node) => self.filter(&node.spec.filter),
            PathPatternMatch::Match(triple) => self.triple(triple),
            PathPatternMatch::Concat(series, _) => {
                for part in series {
                    part.triples.iter().for_each(|t| self.triple(t));
                    self.filter(&part.filter);
                }
            }
            PathPatternMatch::Graph(graph) => {
                graph.patterns.iter().for_each(|p| self.pattern(p));
                self.filter(&graph.filter);
            }
            PathPatternMatch::Group(group) | PathPatternMatch::Selective(_, group) => {
                self.group(group);
            }
            // A pattern this pass does not know may read anything.
            _ => self.reads.known = false,
        }
    }

    fn triple(&mut self, triple: &TripleMatch) {
        let step = &triple.spec.triple;
        for filter in [
            &step.lhs.filter,
            &step.e.filter,
            &step.rhs.filter,
            &triple.filter,
        ] {
            self.filter(filter);
        }
    }

    fn group(&mut self, group: &PathGroup) {
        for element in &group.elements {
            match element {
                PathElement::Node(node) => self.filter(&node.spec.filter),
                PathElement::Edge(_, edge) => self.filter(&edge.spec.filter),
                PathElement::Group(inner) => self.group(inner),
                _ => self.reads.known = false,
            }
        }
        self.filter(&group.filter);
    }

    fn filter(&mut self, filter: &ValueFilter) {
        if let ValueFilter::Filter(exprs) = filter {
            exprs.iter().for_each(|e| self.add(e));
        }
    }

    fn add(&mut self, expr: &ValueExpr) {
        match expr {
            ValueExpr::VarRef(name, _) => self.var(name, None),
            ValueExpr::Path(base, steps) => match steps.as_slice() {
                [PathComponent::Key(key), rest @ ..] => {
                    self.key(base, key);
                    for step in rest {
                        if let PathComponent::KeyExpr(e) | PathComponent::IndexExpr(e) = step {
                            self.add(e);
                        }
                    }
                }
                _ => self.add_children(expr),
            },
            ValueExpr::GraphElementCall(call) => {
                if let GraphElementFn::PropertyExists(key) = &call.func {
                    for arg in &call.args {
                        let name = BindingsName::CaseSensitive(arg.name.clone().into());
                        self.var(&name, Some(key));
                    }
                }
            }
            ValueExpr::GraphGroup(group) => self.add(&group.element),
            _ => self.add_children(expr),
        }
    }

    /// Notes the reads of `base.key`.
    fn key(&mut self, base: &ValueExpr, key: &BindingsName<'static>) {
        match base {
            ValueExpr::VarRef(name, _) => self.var(name, Some(key)),
            ValueExpr::DynamicLookup(lookups) => lookups.iter().for_each(|b| self.key(b, key)),
            _ => self.add(base),
        }
    }

    /// An expression this pass does not look into, such as a subquery, may read any variable.
    fn add_children(&mut self, expr: &ValueExpr) {
        match children(expr) {
            Some(children) => children.into_iter().for_each(|e| self.add(e)),
            None => self.reads.known = false,
        }
    }

    /// Notes a read of `key` of the variables `name` finds, or of the whole element.
    fn var(&mut self, name: &BindingsName<'_>, key: Option<&BindingsName<'static>>) {
        for variable in self.variables.iter().filter(|v| names(name, v)) {
            let StoreReads { names, vars, .. } = &mut *self.reads;
            let key = key.map(|key| {
                names.iter().position(|n| n == key).unwrap_or_else(|| {
                    names.push(key.clone());
                    names.len() - 1
                })
            });
            let at = vars
                .iter()
                .position(|(v, _)| v == variable)
                .unwrap_or_else(|| {
                    vars.push((variable.clone(), Some(vec![])));
                    vars.len() - 1
                });
            let reads = &mut vars[at].1;
            match (key, reads.as_mut()) {
                (Some(key), Some(keys)) if !keys.contains(&key) => keys.push(key),
                (None, _) => *reads = None,
                _ => {}
            }
        }
    }
}

fn unreadable(what: &'static str) -> GraphError {
    GraphError::StoreValue(what.to_string())
}

/// A property a match reads: its name in the store, and its key.
type Prop = (String, u64);

/// The properties that a match reads of one variable's element.
#[derive(Debug, Clone, Default)]
struct VarProps {
    props: Vec<Prop>,
    /// Whether an unquoted name can find several of `props`. It then reads the first one the
    /// element has, so [`StoreReader::payload`] keeps them in the element's order.
    in_order: bool,
}

/// A store for the time of one match, with the properties the match reads looked up once.
#[derive(Debug)]
pub struct StoreReader {
    store: GraphStoreHandle,
    /// Each name the match reads a property by, and the properties of the store it matches: more
    /// than one only for an unquoted name, such as `name` over `name` and `Name`.
    names: Vec<(BindingsName<'static>, Vec<Prop>)>,
    /// Each variable that is read, with its properties, or `None` when it is read whole.
    vars: Vec<(String, Option<VarProps>)>,
    /// Whether `vars` has every read. If not, every element is read whole.
    known: bool,
}

impl StoreReader {
    /// A reader of `store` for a match that reads `reads`. An unquoted name is looked for among
    /// all the store's property names, and each of them charges one unit to `work`.
    ///
    /// # Errors
    /// A failure of the store, and [`GraphError::LimitExceeded`].
    pub fn new(
        store: GraphStoreHandle,
        reads: &StoreReads,
        work: Option<&GraphWork>,
    ) -> Result<Self, GraphError> {
        let mut names: Vec<(BindingsName<'static>, Vec<Prop>)> =
            reads.names.iter().map(|n| (n.clone(), vec![])).collect();
        let mut folded = vec![];
        for (i, (name, props)) in names.iter_mut().enumerate() {
            match name {
                BindingsName::CaseSensitive(exact) => {
                    let key = store.prop(exact).map_err(GraphError::StoreReadFailed)?;
                    props.extend(key.map(|key| (exact.to_string(), key)));
                }
                _ => folded.push(i),
            }
        }
        if !folded.is_empty() {
            let mut stopped = None;
            store
                .for_each_prop_name(|found, key| {
                    if let Some(work) = work.filter(|work| !work.charge(1)) {
                        stopped = Some(GraphError::LimitExceeded {
                            limit: work.limit(),
                            pattern: 1,
                            patterns: reads.patterns,
                        });
                        return ControlFlow::Break(());
                    }
                    for i in &folded {
                        let (name, props) = &mut names[*i];
                        if name.matcher().matches(found) {
                            props.push((found.to_string(), key));
                        }
                    }
                    ControlFlow::Continue(())
                })
                .map_err(GraphError::StoreReadFailed)?;
            if let Some(stopped) = stopped {
                return Err(stopped);
            }
        }
        let vars = reads
            .vars
            .iter()
            .map(|(var, reads)| {
                let props = reads.as_ref().map(|keys| {
                    let mut read = VarProps::default();
                    for (_, found) in keys.iter().map(|at| &names[*at]) {
                        read.in_order |= found.len() > 1;
                        for prop in found {
                            if !read.props.contains(prop) {
                                read.props.push(prop.clone());
                            }
                        }
                    }
                    read
                });
                (var.clone(), props)
            })
            .collect();
        Ok(StoreReader {
            store,
            names,
            vars,
            known: reads.known,
        })
    }

    /// The store.
    pub fn store(&self) -> &GraphStoreHandle {
        &self.store
    }

    /// The payload the variable `var` reads at `elem`: a tuple of its properties, only of those
    /// the match reads when it names them all. `None` for an element read whole that has no
    /// property.
    ///
    /// A name then reads the tuple as it reads a graph value's: an unquoted one the first property
    /// that matches ignoring case, in the element's order, and a quoted one exactly. Kotlin's rows
    /// do the same, and one node's properties never make a read of another node fail.
    pub fn payload(&self, var: &str, elem: ElemKey) -> Result<Option<Value>, GraphError> {
        let mut tuple = Tuple::new();
        let props = match self.vars.iter().find(|(name, _)| name == var) {
            _ if !self.known => None,
            Some((_, props)) => props.as_ref(),
            None => return Ok(Some(Value::from(tuple))),
        };
        if let Some(VarProps {
            props,
            in_order: false,
        }) = props
        {
            for (name, prop) in props {
                let read = self
                    .store
                    .read(elem, *prop)
                    .map_err(GraphError::StoreReadFailed)?;
                if let Some(value) = property_value(read).map_err(unreadable)? {
                    tuple.insert(name, value);
                }
            }
            return Ok(Some(Value::from(tuple)));
        }
        let mut failed = None;
        self.store
            .for_each_prop(elem, |name, read| {
                if props.is_some_and(|p| p.props.iter().all(|(read, _)| read != name)) {
                    return ControlFlow::Continue(());
                }
                match property_value(read) {
                    Ok(value) => {
                        if let Some(value) = value {
                            tuple.insert(name, value);
                        }
                        ControlFlow::Continue(())
                    }
                    Err(what) => {
                        failed = Some(unreadable(what));
                        ControlFlow::Break(())
                    }
                }
            })
            .map_err(GraphError::StoreReadFailed)?;
        match failed {
            Some(error) => Err(error),
            None => Ok((props.is_some() || !tuple.is_empty()).then(|| Value::from(tuple))),
        }
    }

    /// Calls `each` with every node whose property `name` equals `key`, from an index of the
    /// store ([`GraphStore::seed`]). `None` when there is none, or when `name` finds several
    /// properties: an index of one of them does not know which one a node has first.
    pub fn seed(
        &self,
        name: &BindingsName<'_>,
        key: &SeedKey,
        each: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        let (_, props) = self.names.iter().find(|(n, _)| n == name)?;
        let prop = match props.as_slice() {
            // No element has the property, so no node matches.
            [] => return Some(Ok(())),
            [(_, prop)] => prop,
            _ => return None,
        };
        let key = match key {
            SeedKey::Int(i) => StoreSeedKey::Int(*i),
            SeedKey::Str(s) => StoreSeedKey::Str(s),
        };
        self.store.seed(*prop, key, |node| each(node.to_u64()))
    }
}
