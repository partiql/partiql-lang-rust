//! Reading the properties of matched elements from a store another engine owns. A match names the
//! properties it reads, so an engine asks the store for those and no others. Both engines read
//! through here, so they give the same values and errors.

use crate::error::GraphError;
use crate::reach::{children, names};
use crate::seed::SeedKey;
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
    /// Each variable that is read, with the names of the properties it is read for, or `None`
    /// when an expression reads the whole element.
    vars: Vec<(String, Option<Vec<BindingsName<'static>>>)>,
    /// Whether `vars` has every read. If not, it is empty, and every element is read whole.
    known: bool,
}

impl StoreReads {
    /// What the WHERE clauses and the columns of `graph_match` read. The `(g MATCH ...)` form
    /// reads every element whole.
    pub fn of(graph_match: &GraphMatchExpr) -> Self {
        let mut reads = StoreReads::default();
        if let GraphMatchOutput::Columns(columns) = &graph_match.output {
            reads.known = true;
            let mut walk = Walk {
                variables: &graph_match.variables,
                reads: &mut reads,
            };
            for column in columns {
                walk.add(&column.expr);
            }
            walk.pattern(&graph_match.pattern);
            if !reads.known {
                reads.vars.clear();
            }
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
            ValueExpr::Path(base, steps) => match (base.as_ref(), steps.as_slice()) {
                (ValueExpr::VarRef(name, _), [PathComponent::Key(key), rest @ ..]) => {
                    self.var(name, Some(key));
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
            let vars = &mut self.reads.vars;
            let at = vars
                .iter()
                .position(|(v, _)| v == variable)
                .unwrap_or_else(|| {
                    vars.push((variable.clone(), Some(vec![])));
                    vars.len() - 1
                });
            let reads = &mut vars[at].1;
            match (key, reads.as_mut()) {
                (Some(key), Some(keys)) if !keys.contains(key) => keys.push(key.clone()),
                (None, _) => *reads = None,
                _ => {}
            }
        }
    }
}

/// A property a match reads: its name in the store, and its key.
type Prop = (String, u64);

/// A store for the time of one match, with the properties the match reads looked up once.
#[derive(Debug)]
pub struct StoreReader {
    store: GraphStoreHandle,
    /// Each name the match reads a property by, and the property, if the store has it.
    names: Vec<(BindingsName<'static>, Option<Prop>)>,
    /// Each variable that is read, with its properties, or `None` when it is read whole.
    vars: Vec<(String, Option<Vec<Prop>>)>,
    /// Whether `vars` has every read. If not, every element is read whole.
    known: bool,
}

impl StoreReader {
    /// A reader of `store` for a match that reads `reads`.
    ///
    /// # Errors
    /// A failure of the store, and [`GraphError::AmbiguousProperty`] for an unquoted name that
    /// several properties match. Which one a query would read could change with the data, so it
    /// is an error even where one of them has exactly that name.
    pub fn new(store: GraphStoreHandle, reads: &StoreReads) -> Result<Self, GraphError> {
        let mut names: Vec<(BindingsName<'static>, Option<Prop>)> = vec![];
        for key in reads.vars.iter().filter_map(|(_, r)| r.as_ref()).flatten() {
            if names.iter().all(|(n, _)| n != key) {
                names.push((key.clone(), None));
            }
        }
        let mut folded: Vec<(usize, Vec<Prop>)> = vec![];
        for (i, (name, prop)) in names.iter_mut().enumerate() {
            match name {
                BindingsName::CaseSensitive(exact) => {
                    *prop = store
                        .prop(exact)
                        .map_err(GraphError::StoreReadFailed)?
                        .map(|key| (exact.to_string(), key));
                }
                _ => folded.push((i, vec![])),
            }
        }
        if !folded.is_empty() {
            store
                .for_each_prop_name(|found, key| {
                    for (i, props) in &mut folded {
                        if names[*i].0.matcher().matches(found) {
                            props.push((found.to_string(), key));
                        }
                    }
                    ControlFlow::Continue(())
                })
                .map_err(GraphError::StoreReadFailed)?;
        }
        for (i, mut props) in folded {
            let (name, prop) = &mut names[i];
            if props.len() > 1 {
                return Err(GraphError::AmbiguousProperty {
                    name: match name {
                        BindingsName::CaseSensitive(n) | BindingsName::CaseInsensitive(n) => {
                            n.to_string()
                        }
                        _ => String::new(),
                    },
                    count: props.len(),
                });
            }
            *prop = props.pop();
        }
        let vars = reads
            .vars
            .iter()
            .map(|(var, reads)| {
                let props = reads.as_ref().map(|keys| {
                    let mut props: Vec<Prop> = vec![];
                    for prop in names
                        .iter()
                        .filter(|(n, _)| keys.contains(n))
                        .filter_map(|(_, p)| p.as_ref())
                    {
                        if !props.contains(prop) {
                            props.push(prop.clone());
                        }
                    }
                    props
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
    pub fn payload(&self, var: &str, elem: ElemKey) -> Result<Option<Value>, GraphError> {
        let mut tuple = Tuple::new();
        let props = match self.vars.iter().find(|(name, _)| name == var) {
            _ if !self.known => None,
            Some((_, props)) => props.as_deref(),
            None => Some(&[][..]),
        };
        if let Some(props) = props {
            for (name, prop) in props {
                let read = self
                    .store
                    .read(elem, *prop)
                    .map_err(GraphError::StoreReadFailed)?;
                if let Some(value) = property_value(read).map_err(GraphError::StoreValue)? {
                    tuple.insert(name, value);
                }
            }
            return Ok(Some(Value::from(tuple)));
        }
        let mut failed = None;
        self.store
            .for_each_prop(elem, |name, read| match property_value(read) {
                Ok(value) => {
                    if let Some(value) = value {
                        tuple.insert(name, value);
                    }
                    ControlFlow::Continue(())
                }
                Err(what) => {
                    failed = Some(GraphError::StoreValue(what));
                    ControlFlow::Break(())
                }
            })
            .map_err(GraphError::StoreReadFailed)?;
        match failed {
            Some(error) => Err(error),
            None => Ok((!tuple.is_empty()).then(|| Value::from(tuple))),
        }
    }

    /// Calls `each` with every node whose property `name` equals `key`, from an index of the
    /// store ([`GraphStore::seed`]). `None` when there is none.
    pub fn seed(
        &self,
        name: &BindingsName<'_>,
        key: &SeedKey,
        each: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        let (_, prop) = self.names.iter().find(|(n, _)| n == name)?;
        let Some((_, prop)) = prop else {
            // No element has the property, so no node matches.
            return Some(Ok(()));
        };
        let key = match key {
            SeedKey::Int(i) => StoreSeedKey::Int(*i),
            SeedKey::Str(s) => StoreSeedKey::Str(s),
        };
        self.store.seed(*prop, key, |node| each(node.to_u64()))
    }
}
