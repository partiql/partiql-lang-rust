//! Running graph matches: `GraphMatch`, `GraphGroup` and `GraphCall`.
//!
//! `GraphMatch` runs `partiql-graph`'s matcher, the one `partiql-eval` runs, through
//! [`VmHost`]. The matcher asks the host for each WHERE it tests, and the host runs the
//! WHERE's routine in a nested run of the dispatch loop, which ends at the routine's
//! `GraphYield`. Each match then runs the routine of the columns the same way, inside the
//! matcher's row callback, as `partiql-eval` evaluates them. Both engines so run the same
//! search with the same charges, and stop at the same point.
//!
//! The variables of the current match or candidate are a [`GraphFrame`], one per graph match
//! being run, innermost last. The graph functions read its elements, and each variable an
//! expression reads by name has its payload written to a register before a routine runs.

use super::{Exit, QueryIterator};
use crate::arena::{Arena, SlotId};
use crate::catalog::MATCH_ELEMENTS;
use crate::compare::type_name;
use crate::error::{EngineError, Result};
use crate::graph_match::{GraphFunc, GraphSiteCode, Routine, SeedHint, SiteOutput, VarReg};
use crate::plan::{copy_value_ref_to_bank, EvaluationMode};
use crate::value::{from_value, ElemField, GraphHandle, ValueOwned, VmGraph};
use crate::value::{variant, ValueRef};
use crate::value::{TupleField, TupleRef};
use partiql_graph::element::{self, ElementError, ElementValue};
use partiql_graph::evaluator::GraphEvaluator;
use partiql_graph::kernel::{self, Operable, ProvenKernels};
use partiql_graph::plan::FilterId;
use partiql_graph::result::{GraphElement, PathPatternNodes};
use partiql_graph::seed::{SeedIndexes, SeedKey, SeedRead, SeedValue};
use partiql_graph::store_engine::StoreEngine;
use partiql_graph::store_read::StoreReader;
use partiql_graph::store_types::StoreTypes;
use partiql_graph::{GraphError, GraphHost, GraphWork};
use partiql_graph_store::{Elem, ElemKey, GraphStore, StoreError, StoreKey};
use partiql_value::{BindingsName, GNodeId, GraphPayload};
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::Arc;

/// The variables of one graph match being run: the graph, and what each declared variable
/// binds where an expression of the match is evaluated.
pub(crate) struct GraphFrame {
    graph: FrameGraph,
    vars: Vec<FrameVar>,
}

impl GraphFrame {
    /// The register to write the payload of a variable to before a routine reads it, if any.
    fn writes(&self, var_reg: Option<VarReg>) -> Option<SlotId> {
        let stored = matches!(self.graph, FrameGraph::Store(_));
        var_reg
            .filter(|var| var.payload || stored)
            .map(|var| var.reg)
    }
}

/// The graph of a match.
#[derive(Clone)]
enum FrameGraph {
    Value(Arc<VmGraph>),
    Store(Arc<StoreReader>),
}

/// What a declared variable binds, as `partiql-eval`'s match bindings have it.
#[derive(Clone, Debug)]
enum FrameVar {
    /// Declared, but not bound here (an element WHERE sees only its own element).
    Unbound,
    One(ElemKey),
    /// A variable under a quantifier, seen from outside it: its elements in path order.
    Group(Vec<ElemKey>),
    /// A path variable: the number of edges of its path.
    Path(usize),
}

/// A register slice seen with the lifetime the VM's registers have.
pub(super) fn as_static<'r>(regs: &'r mut [ValueRef<'_>]) -> &'r mut [ValueRef<'static>] {
    // SAFETY: the registers hold values of the VM's banks, which the VM keeps alive as the
    // dispatch loop's own transmute assumes.
    unsafe { std::mem::transmute::<&mut [ValueRef<'_>], &mut [ValueRef<'static>]>(regs) }
}

/// A value of `arena` with the lifetime the VM's registers have.
pub(super) fn to_static(value: ValueRef<'_>) -> ValueRef<'static> {
    // SAFETY: as for `as_static`; each caller writes into an arena that lives as long as the
    // registers that will read the value.
    unsafe { std::mem::transmute::<ValueRef<'_>, ValueRef<'static>>(value) }
}

/// The error of a graph function argument that names no element: only a plan that the graph
/// analysis pass never builds causes it.
fn no_binding(name: &str) -> EngineError {
    EngineError::IllegalState(format!("element variable `{name}` has no element binding"))
}

impl QueryIterator<'_> {
    /// Run `routine` in a nested run of the dispatch loop, and give its value.
    pub(super) fn call_routine(
        &mut self,
        regs: &mut [ValueRef<'static>],
        routine: Routine,
    ) -> Result<ValueRef<'static>> {
        let ip = self.vm.ip;
        let floors = self.vm.scratch_floors.len();
        self.vm.ip = routine.entry as usize;
        let exit = self.dispatch_nested(regs);
        self.vm.ip = ip;
        let error = match exit {
            Some(Ok(Exit::Yield)) => return Ok(regs[routine.result as usize]),
            Some(Err(e)) => e,
            _ => EngineError::IllegalState("a graph routine ended without GraphYield".to_string()),
        };
        // A subquery that stopped between its ScratchEnter and ScratchLeave leaves its floor
        // pushed; drop it, as a caller may go on matching
        self.vm.scratch_floors.truncate(floors);
        Err(error)
    }

    /// The bank graph match `site` keeps its rows in, and group aggregate `site` its lists.
    fn site_bank(&self, site: usize) -> usize {
        self.vm.graph_banks + site
    }

    fn group_bank(&self, site: usize) -> usize {
        self.vm.graph_banks + self.vm.compiled.program.graph.sites.len() + site
    }

    /// `GraphMatch`: match the graph in `src` into `dst`. A value that is no graph gives what
    /// `partiql-eval` gives: MISSING stays MISSING, NULL stays NULL, and anything else is
    /// MISSING, or an error in STRICT mode.
    #[inline(never)]
    pub(super) fn graph_match(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: u16,
        src: SlotId,
        dst: SlotId,
    ) -> Result<()> {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = site as usize;
        let code =
            compiled.program.graph.sites.get(site).ok_or_else(|| {
                EngineError::IllegalState(format!("graph match {site} not bound"))
            })?;
        let strict = compiled.mode == EvaluationMode::Strict;
        let counted = matches!(code.output, SiteOutput::Count);
        let graph = match variant::lower(regs[src as usize], &self.vm.banks[1])? {
            ValueRef::Graph(g) => match g.to_handle() {
                GraphHandle::Value(g) => FrameGraph::Value(g),
                GraphHandle::Store(store) => {
                    let work = Some(&*self.vm.graph_work);
                    let reader = StoreReader::new(store.as_ref().clone(), &code.reads, work);
                    FrameGraph::Store(Arc::new(reader.map_err(EngineError::Graph)?))
                }
            },
            // A value that is no graph is one row when counted, as a FROM clause reads it
            ValueRef::Null | ValueRef::Missing if counted => {
                regs[dst as usize] = ValueRef::I64(1);
                return Ok(());
            }
            _ if counted && !strict => {
                regs[dst as usize] = ValueRef::I64(1);
                return Ok(());
            }
            ValueRef::Null => {
                regs[dst as usize] = ValueRef::Null;
                return Ok(());
            }
            ValueRef::Missing => {
                regs[dst as usize] = ValueRef::Missing;
                return Ok(());
            }
            other if strict => {
                return Err(EngineError::IllegalState(format!(
                    "expected a graph, found `{}`",
                    type_name(&other)
                )))
            }
            _ => {
                regs[dst as usize] = ValueRef::Missing;
                return Ok(());
            }
        };
        if self.vm.graph_frames.len() != code.depth as usize {
            return Err(EngineError::IllegalState(
                "a graph match run outside the matches around it".to_string(),
            ));
        }
        // A FROM cursor may read the last run's rows in place from this bank
        // (`MaterializeCursor { borrow }`). That cursor is done before this site runs again:
        // the site is one subquery, which only its own scan evaluates, before its loop. Where
        // code is emitted twice (a FULL JOIN's sides), the two copies run one after the other.
        let bank = self.site_bank(site);
        self.vm.banks[bank].reset();
        self.vm.graph_frames.push(GraphFrame {
            graph: graph.clone(),
            vars: vec![FrameVar::Unbound; code.declared.len()],
        });
        let outcome = match &graph {
            FrameGraph::Value(g) => self.run_match(regs, code, &**g.topology(), &graph, bank),
            FrameGraph::Store(s) => self.run_match(regs, code, s.store(), &graph, bank),
        };
        self.vm.graph_frames.pop();
        regs[dst as usize] = outcome?;
        Ok(())
    }

    /// Matches `code` over `store`, whose elements' payloads `graph` reads, and gives the bag of
    /// the rows, made in `bank`, or their number.
    fn run_match<S: GraphStore>(
        &mut self,
        regs: &mut [ValueRef<'static>],
        code: &GraphSiteCode,
        store: &S,
        graph: &FrameGraph,
        bank: usize,
    ) -> Result<ValueRef<'static>> {
        let work = Rc::clone(&self.vm.graph_work);
        let strict = self.vm.compiled.mode == EvaluationMode::Strict;
        let whole_paths = self.vm.match_elements;
        let cx = RefCell::new(Cx {
            it: &mut *self,
            regs: &mut *regs,
        });
        let host = VmHost {
            cx: &cx,
            code,
            work: &work,
            error: RefCell::new(None),
            failed: Cell::new(false),
            kept: RefCell::new(vec![None; code.filters.len()]),
            graph,
            proven: match graph {
                FrameGraph::Value(g) if !code.kernels.is_empty() => {
                    kernel::prove(&**g, &code.kernels, code.filters.len())
                }
                _ => ProvenKernels::default(),
            },
            strict,
        };
        let mut evaluator = GraphEvaluator::new(StoreEngine::new(store, &host));
        if !whole_paths {
            evaluator = evaluator.with_ends_only();
        }
        let mut rows: Vec<ValueRef<'static>> = vec![];
        let mut count = None;
        let matched = match code.output {
            SiteOutput::Count => {
                count = evaluator.count_rows(&code.plan);
                count.is_some()
            }
            _ => {
                let mut add = |named: &[(&str, GraphElement<'_, StoreTypes<S>>)],
                               groups: &[(&str, Vec<GraphElement<'_, StoreTypes<S>>>)],
                               lengths: &[Option<usize>],
                               paths: &[Option<&PathPatternNodes<StoreTypes<S>>>],
                               matches: Option<(&str, i64)>| {
                    if host.failed.get() {
                        return;
                    }
                    let made = cx
                        .borrow_mut()
                        .row(code, bank, named, groups, lengths, paths, matches);
                    match made {
                        Ok(row) => rows.push(row),
                        Err(e) => host.fail(e),
                    }
                };
                let grouped = code
                    .group
                    .as_ref()
                    .filter(|group| match (&group.proof, graph) {
                        (None, _) => true,
                        (Some(proof), FrameGraph::Value(g)) => proof.holds(&**g),
                        (Some(_), FrameGraph::Store(_)) => false,
                    });
                // One match, where the match may give a row for many. A row with no number of
                // matches counts as one too, but reading the number is an error in strict mode
                let one = code.group.as_ref().filter(|_| strict);
                let one = one.map(|group| (group.matches.as_str(), 1));
                match grouped {
                    Some(group) => {
                        evaluator.visit_groups(&code.plan, &group.variable, |element, matches| {
                            let named = [(group.variable.as_str(), element)];
                            add(
                                &named,
                                &[],
                                &[],
                                &[],
                                Some((group.matches.as_str(), matches)),
                            );
                        })
                    }
                    None => evaluator.visit_rows(&code.plan, |named, groups, lengths, paths| {
                        add(named, groups, lengths, paths, one);
                    }),
                }
            }
        };
        let stopped = evaluator.engine().stop_error();
        if let Some(error) = host.error.take() {
            return Err(error);
        }
        match (stopped, matched, count) {
            (Some(stopped), ..) => Err(EngineError::Graph(stopped)),
            (None, false, _) => Err(EngineError::IllegalState(
                "a graph match stopped with no error".to_string(),
            )),
            // At most 2^32 rows (`MAX_COUNTED_ROWS`)
            (None, true, Some(count)) => {
                Ok(ValueRef::I64(i64::try_from(count).unwrap_or(i64::MAX)))
            }
            (None, true, None) => {
                let cx = cx.borrow();
                let bank = &cx.it.vm.banks[bank];
                Ok(to_static(ValueRef::Bag(bank.alloc_slice(&rows))))
            }
        }
    }

    /// `GraphGroup`: the list of an aggregate's argument for each element of a group
    /// variable, into `dst`. Each aggregate pays for the length of its list, as in
    /// `partiql-eval`.
    #[inline(never)]
    pub(super) fn graph_group(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: u16,
        dst: SlotId,
    ) -> Result<()> {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = site as usize;
        let code = compiled.program.graph.groups.get(site).ok_or_else(|| {
            EngineError::IllegalState(format!("group aggregate {site} not bound"))
        })?;
        let no_group = || {
            EngineError::IllegalState(format!(
                "group variable `{}` has no group binding",
                code.name
            ))
        };
        let depth = code.depth as usize;
        let elements = match self
            .vm
            .graph_frames
            .get(depth)
            .and_then(|frame| frame.vars.get(code.var))
        {
            Some(FrameVar::Group(elements)) => elements.clone(),
            _ => return Err(no_group()),
        };
        let bank = self.group_bank(site);
        self.vm.banks[bank].reset();
        let work = Rc::clone(&self.vm.graph_work);
        // Past the limit the query has already stopped; an empty list adds no error
        if work.exceeded() {
            regs[dst as usize] = ValueRef::List(&[]);
            return Ok(());
        }
        if !work.charge(elements.len()) {
            return Err(EngineError::Graph(GraphError::AggregateLimitExceeded {
                limit: work.limit(),
            }));
        }
        let mut values = Vec::with_capacity(elements.len());
        let mut result = Ok(());
        // The variable's register holds the group's list for the rest of the row; each element
        // is written over it, and the list is put back after
        let var_reg = self.vm.graph_frames[depth].writes(code.var_reg);
        let saved = var_reg.map(|reg| regs[reg as usize]);
        for element in &elements {
            let mark = self.vm.banks[1].mark();
            let frame = &mut self.vm.graph_frames[depth];
            frame.vars[code.var] = FrameVar::One(*element);
            if let Some(reg) = var_reg {
                match payload_ref(frame, &code.name, *element, &self.vm.banks[1]) {
                    Ok(payload) => regs[reg as usize] = to_static(payload),
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            match self.call_routine(regs, code.routine) {
                Ok(value) => values.push(to_static(copy_value_ref_to_bank(
                    value,
                    &self.vm.banks[bank],
                ))),
                Err(e) => result = Err(e),
            }
            self.vm.banks[1].rewind(mark);
            if result.is_err() {
                break;
            }
        }
        if let (Some(reg), Some(list)) = (var_reg, saved) {
            regs[reg as usize] = list;
        }
        if let Some(frame) = self.vm.graph_frames.get_mut(depth) {
            frame.vars[code.var] = FrameVar::Group(elements);
        }
        result?;
        regs[dst as usize] = to_static(ValueRef::List(self.vm.banks[bank].alloc_slice(&values)));
        Ok(())
    }

    /// `GraphCall`: a graph function or predicate of the current match, into `dst`.
    #[inline(never)]
    pub(super) fn graph_call(
        &mut self,
        regs: &mut [ValueRef<'static>],
        call: u16,
        dst: SlotId,
    ) -> Result<()> {
        let compiled = Arc::clone(&self.vm.compiled);
        let code = compiled
            .program
            .graph
            .calls
            .get(call as usize)
            .ok_or_else(|| EngineError::IllegalState(format!("graph function {call} not bound")))?;
        let Some(frame) = self.vm.graph_frames.get(code.depth as usize) else {
            return Err(EngineError::IllegalState(
                "a graph function outside a graph match".to_string(),
            ));
        };
        let value = match &code.func {
            GraphFunc::Property { name, reg, step } => {
                let (arg, var) = code.args.first().ok_or_else(|| no_binding("argument 1"))?;
                let var = frame.vars.get(*var).ok_or_else(|| no_binding(arg))?;
                let scratch = &self.vm.banks[1];
                let payload = match (&frame.graph, var) {
                    (FrameGraph::Store(_), _) => regs[*reg as usize],
                    (FrameGraph::Value(graph), FrameVar::One(element)) => {
                        let field = Elem::from_key(*element).map(|e| graph.field(e, name));
                        if let Some(ElemField::Value(value)) = field {
                            regs[dst as usize] = to_static(ValueRef::from_owned(value, scratch));
                            return Ok(());
                        }
                        payload_of(frame, arg, var, scratch)?
                    }
                    _ => payload_of(frame, arg, var, scratch)?,
                };
                let mut value = [variant::lower(payload, scratch)?];
                let program = &compiled.program;
                program.eval_decoded(step, scratch, &mut value, None)?;
                to_static(value[0])
            }
            GraphFunc::PathLength => {
                let (name, var) = code.args.first().ok_or_else(|| no_binding("argument 1"))?;
                let Some(FrameVar::Path(edges)) = frame.vars.get(*var) else {
                    return Err(EngineError::IllegalState(format!(
                        "path variable `{name}` has no path binding"
                    )));
                };
                let edges = i64::try_from(*edges).map_err(|_| {
                    EngineError::IllegalState(format!(
                        "path variable `{name}` has more edges than PATH_LENGTH can count"
                    ))
                })?;
                ValueRef::I64(edges)
            }
            GraphFunc::Element(func, property) => {
                let mut elems = Vec::with_capacity(code.args.len());
                for (name, var) in &code.args {
                    elems.push(match frame.vars.get(*var) {
                        Some(FrameVar::One(e)) => Some(*e),
                        Some(FrameVar::Unbound) => None,
                        _ => return Err(no_binding(name)),
                    });
                }
                let result = match &frame.graph {
                    FrameGraph::Value(graph) => {
                        let has_property = |elem| match (property, Elem::from_key(elem)) {
                            (Some(name), Some(elem)) => {
                                graph.payload(elem).is_some_and(|p| p.has_field(name))
                            }
                            _ => false,
                        };
                        element::call(func, &**graph.topology(), &elems, has_property)
                    }
                    FrameGraph::Store(reader) => {
                        // `PROPERTY_EXISTS` reads its one argument
                        let has = match (property, code.args.first(), elems.first()) {
                            (Some(property), Some((var, _)), Some(Some(elem))) => reader
                                .payload(var, *elem)
                                .map_err(EngineError::Graph)?
                                .is_some_and(|p| p.has_field(property)),
                            _ => false,
                        };
                        element::call(func, reader.store(), &elems, |_| has)
                    }
                };
                match result {
                    Ok(ElementValue::Bool(b)) => ValueRef::Bool(b),
                    Ok(ElementValue::Id(id)) => {
                        let bytes = self.vm.banks[1].alloc_slice(id.as_bytes());
                        // SAFETY: the bytes are a copy of a `str`
                        to_static(ValueRef::Str(unsafe {
                            std::str::from_utf8_unchecked(bytes)
                        }))
                    }
                    Ok(_) => ValueRef::Null,
                    Err(ElementError::NoArgument(i)) => {
                        return Err(no_binding(&format!("argument {}", i + 1)))
                    }
                    Err(ElementError::Unbound(i)) => {
                        return Err(no_binding(code.args.get(i).map_or("argument", |a| &a.0)))
                    }
                    Err(ElementError::Store(e)) => {
                        return Err(EngineError::Graph(GraphError::StoreReadFailed(e)))
                    }
                    Err(_) => return Err(no_binding("argument")),
                }
            }
        };
        regs[dst as usize] = value;
        Ok(())
    }
}

/// The number of `element` among the graph's nodes or edges, or NULL past an INT8.
fn element_number<S: GraphStore>(element: GraphElement<'_, StoreTypes<S>>) -> ValueRef<'static> {
    let (ElemKey::Node(n) | ElemKey::Edge(n)) = ElemKey::from(&element);
    i64::try_from(n).map_or(ValueRef::Null, ValueRef::I64)
}

/// The payload the variable `var` reads at `element`, as a value of `scratch`: MISSING when it
/// has none.
fn payload_ref<'a>(
    frame: &'a GraphFrame,
    var: &str,
    element: ElemKey,
    scratch: &'a Arena,
) -> Result<ValueRef<'a>> {
    let reader = match &frame.graph {
        FrameGraph::Value(graph) => {
            let payload = Elem::from_key(element).and_then(|e| graph.payload(e));
            return Ok(match payload {
                Some(payload) => ValueRef::from_owned(payload, scratch),
                None => ValueRef::Missing,
            });
        }
        FrameGraph::Store(reader) => reader,
    };
    let Some(payload) = reader.payload(var, element).map_err(EngineError::Graph)? else {
        return Ok(ValueRef::Missing);
    };
    let payload =
        from_value(&payload).map_err(|why| EngineError::Graph(GraphError::StoreValue(why)))?;
    // The store's value lives only here, so its text is copied to the arena
    Ok(copy_value_ref_to_bank(
        ValueRef::from_owned(&payload, scratch),
        scratch,
    ))
}

/// What a read of the variable `name`, which binds `var`, gives.
fn payload_of<'a>(
    frame: &'a GraphFrame,
    name: &str,
    var: &FrameVar,
    scratch: &'a Arena,
) -> Result<ValueRef<'a>> {
    match var {
        FrameVar::One(element) => payload_ref(frame, name, *element, scratch),
        FrameVar::Group(elements) => payload_list(frame, name, elements, scratch),
        FrameVar::Unbound | FrameVar::Path(_) => Ok(ValueRef::Missing),
    }
}

/// The list of the payloads the group variable `var` reads at `elements`.
fn payload_list<'a>(
    frame: &'a GraphFrame,
    var: &str,
    elements: &[ElemKey],
    scratch: &'a Arena,
) -> Result<ValueRef<'a>> {
    let payloads: Vec<ValueRef<'_>> = elements
        .iter()
        .map(|e| payload_ref(frame, var, *e, scratch))
        .collect::<Result<_>>()?;
    Ok(ValueRef::List(scratch.alloc_slice(&payloads)))
}

/// The VM while a graph match runs: the iterator and its registers, which the host and the
/// row callback take turns to borrow.
struct Cx<'c, 'vm> {
    it: &'c mut QueryIterator<'vm>,
    regs: &'c mut [ValueRef<'static>],
}

impl Cx<'_, '_> {
    /// Bind the innermost frame's variables: each of `singles` to its element (the first
    /// binding of a name wins), each of `groups` to its list, and the path variables of
    /// `lengths`; the others are unbound.
    fn bind<'n>(
        &mut self,
        code: &GraphSiteCode,
        singles: impl IntoIterator<Item = (&'n str, ElemKey)>,
        groups: &[(&str, Vec<ElemKey>)],
        lengths: &[Option<usize>],
    ) {
        let Some(frame) = self.it.vm.graph_frames.last_mut() else {
            return;
        };
        frame.vars.fill(FrameVar::Unbound);
        let position = |name: &str| code.declared.iter().position(|d| d == name);
        for (name, element) in singles {
            if let Some(i) = position(name) {
                if let FrameVar::Unbound = frame.vars[i] {
                    frame.vars[i] = FrameVar::One(element);
                }
            }
        }
        for (name, elements) in groups {
            if let Some(i) = position(name) {
                frame.vars[i] = FrameVar::Group(elements.clone());
            }
        }
        for &(var, pattern) in &code.paths {
            if let (Some(Some(edges)), Some(slot)) = (lengths.get(pattern), frame.vars.get_mut(var))
            {
                *slot = FrameVar::Path(*edges);
            }
        }
    }

    /// Write the payload of each variable an expression reads by name into its register:
    /// an element's payload, MISSING for an unbound variable or an element with none, and
    /// for a group the list of its payloads, MISSING for an element with none.
    fn write_vars(&mut self, code: &GraphSiteCode) -> Result<()> {
        let vm = &mut *self.it.vm;
        let (Some(frame), scratch) = (vm.graph_frames.last(), &vm.banks[1]) else {
            return Ok(());
        };
        for ((var, reg), name) in frame.vars.iter().zip(&code.var_regs).zip(&code.declared) {
            let Some(reg) = frame.writes(*reg) else {
                continue;
            };
            self.regs[reg as usize] = to_static(payload_of(frame, name, var, scratch)?);
        }
        Ok(())
    }

    /// Whether each WHERE of `filters` is true, in order, for a candidate.
    fn filter(
        &mut self,
        code: &GraphSiteCode,
        filters: &[FilterId],
        singles: &[(&str, ElemKey)],
        groups: &[(&str, &[ElemKey])],
    ) -> Result<bool> {
        let groups: Vec<(&str, Vec<ElemKey>)> = groups
            .iter()
            .map(|(name, elements)| (*name, elements.to_vec()))
            .collect();
        self.bind(code, singles.iter().copied(), &groups, &[]);
        let mark = self.it.vm.banks[1].mark();
        let pass = self
            .write_vars(code)
            .and_then(|()| self.filters_pass(code, filters));
        self.it.vm.banks[1].rewind(mark);
        pass
    }

    /// Whether each WHERE of `filters` is true, in order, with the variables bound.
    fn filters_pass(&mut self, code: &GraphSiteCode, filters: &[FilterId]) -> Result<bool> {
        for id in filters {
            let Some(routine) = code.filters.get(id.0 as usize) else {
                return Err(EngineError::IllegalState(format!(
                    "invalid graph pattern plan: WHERE {} is not in the plan",
                    id.0
                )));
            };
            let value = self.it.call_routine(self.regs, *routine)?;
            let value = variant::lower(value, &self.it.vm.banks[1])?;
            // A WHERE that is not TRUE is false
            if !matches!(value, ValueRef::Bool(true)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What WHERE `id` gives with only `variable` bound to `node`, or `None` when it raises an
    /// error there, which is not reported: a test of the node in place reports it.
    fn node_test(
        &mut self,
        code: &GraphSiteCode,
        id: FilterId,
        variable: &str,
        node: u64,
    ) -> Option<bool> {
        let routine = *code.filters.get(id.0 as usize)?;
        self.bind(code, [(variable, ElemKey::Node(node))], &[], &[]);
        let mark = self.it.vm.banks[1].mark();
        let answer = self
            .write_vars(code)
            .and_then(|()| self.it.call_routine(self.regs, routine))
            .and_then(|value| variant::lower(value, &self.it.vm.banks[1]))
            .ok()
            .map(|value| matches!(value, ValueRef::Bool(true)));
        self.it.vm.banks[1].rewind(mark);
        answer
    }

    /// One match's row, made in `bank`. With `matches`, it is the row of that many matches, whose
    /// number it holds under that name. `paths` are the match's paths, for
    /// [`crate::ExecutionContext::with_match_elements`].
    #[allow(clippy::too_many_arguments)]
    fn row<S: GraphStore>(
        &mut self,
        code: &GraphSiteCode,
        bank: usize,
        named: &[(&str, GraphElement<'_, StoreTypes<S>>)],
        groups: &[(&str, Vec<GraphElement<'_, StoreTypes<S>>>)],
        lengths: &[Option<usize>],
        paths: &[Option<&PathPatternNodes<StoreTypes<S>>>],
        matches: Option<(&str, i64)>,
    ) -> Result<ValueRef<'static>> {
        let groups: Vec<(&str, Vec<ElemKey>)> = groups
            .iter()
            .map(|(name, elements)| (*name, elements.iter().map(ElemKey::from).collect()))
            .collect();
        let singles = named.iter().map(|(name, e)| (*name, ElemKey::from(e)));
        self.bind(code, singles, &groups, lengths);
        let mark = self.it.vm.banks[1].mark();
        let mut fields: Vec<(&str, ValueRef<'_>)> = vec![];
        match &code.output {
            // A tuple from each named variable to its payload, leaving out one with none or
            // a MISSING one; a group variable is the list of its payloads, MISSING for none.
            SiteOutput::Payloads => {
                let vm = &*self.it.vm;
                let (Some(frame), scratch) = (vm.graph_frames.last(), &vm.banks[1]) else {
                    vm.banks[1].rewind(mark);
                    return Err(EngineError::IllegalState("no graph frame".to_string()));
                };
                for (name, element) in named {
                    let value = payload_ref(frame, name, ElemKey::from(element), scratch)
                        .inspect_err(|_| scratch.rewind(mark))?;
                    if !matches!(value, ValueRef::Missing) {
                        fields.push((name, to_static(value)));
                    }
                }
                for (name, elements) in &groups {
                    let list = payload_list(frame, name, elements, scratch)
                        .inspect_err(|_| scratch.rewind(mark))?;
                    fields.push((name, to_static(list)));
                }
            }
            SiteOutput::Count => {}
            SiteOutput::Columns { routine, columns } => {
                let ran = self
                    .write_vars(code)
                    .and_then(|()| self.it.call_routine(self.regs, *routine));
                if let Err(e) = ran {
                    self.it.vm.banks[1].rewind(mark);
                    return Err(e);
                }
                for (name, reg) in columns {
                    let value = self.regs[*reg as usize];
                    // A MISSING value leaves its attribute out, as in SELECT
                    if !matches!(value, ValueRef::Missing) {
                        fields.push((name.as_str(), value));
                    }
                }
            }
        }
        if let Some((name, matches)) = matches {
            fields.push((name, ValueRef::I64(matches)));
        }
        if self.it.vm.match_elements {
            let scratch = &self.it.vm.banks[1];
            let paths: Vec<ValueRef<'_>> = paths
                .iter()
                .map(|path| {
                    let elements = path.iter().flat_map(|path| path.iter());
                    let elements: Vec<ValueRef<'_>> = elements.map(element_number).collect();
                    ValueRef::List(scratch.alloc_slice(&elements))
                })
                .collect();
            fields.push((
                MATCH_ELEMENTS,
                to_static(ValueRef::List(scratch.alloc_slice(&paths))),
            ));
        }
        let bank = &self.it.vm.banks[bank];
        let fields: Vec<TupleField<'_>> = fields
            .into_iter()
            .map(|(name, value)| {
                let name = bank.alloc_slice(name.as_bytes());
                TupleField {
                    // SAFETY: the bytes are a copy of a `str`
                    name: unsafe { std::str::from_utf8_unchecked(name) },
                    value: copy_value_ref_to_bank(value, bank),
                }
            })
            .collect();
        let fields = bank.alloc_slice(&fields);
        let row = to_static(ValueRef::Tuple(bank.alloc_tuple_ref(TupleRef { fields })));
        self.it.vm.banks[1].rewind(mark);
        Ok(row)
    }
}

/// The [`GraphHost`] of the VM: the budget is the VM's, and each WHERE runs its routine.
struct VmHost<'h, 'c, 'vm> {
    cx: &'h RefCell<Cx<'c, 'vm>>,
    code: &'h GraphSiteCode,
    work: &'h GraphWork,
    /// The first error of a routine, which stops the match.
    error: RefCell<Option<EngineError>>,
    failed: Cell<bool>,
    /// For each node WHERE whose result can be kept, what it gave at each node so far.
    kept: RefCell<Vec<Option<KeptTable>>>,
    graph: &'h FrameGraph,
    /// The node WHERE expressions whose kernel is proven over this graph, by `FilterId`.
    proven: ProvenKernels,
    strict: bool,
}

/// What a node WHERE gave at a node, kept for the rest of one run of a match, as
/// `partiql-eval` keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Unknown,
    True,
    False,
    /// It raises an error at this node, so it is evaluated at every test.
    Errors,
}

/// What one node WHERE gave at each node so far.
#[derive(Debug, Clone)]
enum KeptTable {
    /// By the position of the node, for a graph value.
    Dense(Box<[Kept]>),
    /// By the node's key, for a store.
    Sparse(FxHashMap<u64, Kept>),
}

impl VmHost<'_, '_, '_> {
    fn fail(&self, error: EngineError) {
        if !self.failed.replace(true) {
            *self.error.borrow_mut() = Some(error);
        }
    }

    /// Whether WHERE `id`'s result at a node can be kept when only `variable` is bound.
    fn keeps(&self, id: FilterId, variable: &str) -> bool {
        self.code
            .node_only
            .get(id.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|reads| reads.iter().all(|r| r.matcher().matches(variable)))
    }

    /// What kept WHERE `id` gives at `node`, bound to `variable`, as `partiql-eval` answers
    /// it: from its proven kernel, from its table, or by testing it once. `None` when it
    /// raises an error at `node`; the caller then evaluates it in place, which reports it.
    fn kept_test(&self, id: FilterId, variable: &str, node: u64) -> Option<bool> {
        if let (Some(Some(kernel)), FrameGraph::Value(graph), Some(node)) = (
            self.proven.get(id.0 as usize),
            self.graph,
            GNodeId::from_u64(node),
        ) {
            if let Some(result) = kernel.test(&**graph, node) {
                return Some(result);
            }
        }
        let index = id.0 as usize;
        let known = match &self.kept.borrow()[index] {
            Some(KeptTable::Dense(table)) => table[node as usize],
            Some(KeptTable::Sparse(table)) => table.get(&node).copied().unwrap_or(Kept::Unknown),
            None => Kept::Unknown,
        };
        let kept = match known {
            Kept::Unknown => {
                let answer = self
                    .cx
                    .borrow_mut()
                    .node_test(self.code, id, variable, node);
                let kept = match answer {
                    Some(true) => Kept::True,
                    Some(false) => Kept::False,
                    None => Kept::Errors,
                };
                let mut tables = self.kept.borrow_mut();
                let table = tables[index].get_or_insert_with(|| match self.graph {
                    FrameGraph::Value(graph) => {
                        let nodes = graph.topology().node_count();
                        KeptTable::Dense(vec![Kept::Unknown; nodes].into_boxed_slice())
                    }
                    FrameGraph::Store(_) => KeptTable::Sparse(FxHashMap::default()),
                });
                match table {
                    KeptTable::Dense(table) => table[node as usize] = kept,
                    KeptTable::Sparse(table) => {
                        table.insert(node, kept);
                    }
                }
                kept
            }
            known => known,
        };
        match kept {
            Kept::True => Some(true),
            Kept::False => Some(false),
            Kept::Errors | Kept::Unknown => None,
        }
    }

    /// The seed of WHERE `filter` when `variable` is the head it reads, unless the match has
    /// failed.
    fn seed_hint(&self, variable: &str, filter: FilterId) -> Option<&SeedHint> {
        if self.failed.get() {
            return None;
        }
        let hint = self.code.seeds.iter().find(|hint| hint.filter == filter)?;
        hint.var.matcher().matches(variable).then_some(hint)
    }

    /// What seed read `read` gives at `node`, as the VM's path step reads it with only the
    /// head bound: the index is exact only where the step raises no error.
    fn seed_value(&self, graph: &VmGraph, read: &SeedRead, node: GNodeId) -> SeedValue {
        let field = match read {
            SeedRead::ElementId => {
                return match graph.topology().id(Elem::Node(node)) {
                    Some(id) => SeedValue::Key(SeedKey::Str(id.to_string())),
                    None => SeedValue::Inexact,
                }
            }
            SeedRead::Property(key) => graph.field(Elem::Node(node), key),
        };
        match field {
            ElemField::Value(ValueOwned::I64(i)) => SeedValue::Key(SeedKey::Int(*i)),
            ElemField::Value(ValueOwned::String(s)) => SeedValue::Key(SeedKey::Str(s.clone())),
            ElemField::Value(ValueOwned::Null) => SeedValue::Null,
            ElemField::Value(ValueOwned::Missing) => SeedValue::Missing,
            ElemField::Value(_) => SeedValue::Inexact,
            // A step on NULL finds MISSING with no error
            ElemField::Null => SeedValue::Missing,
            // A step that finds no value is an error in strict mode
            ElemField::NoPayload | ElemField::NotStruct | ElemField::Absent if self.strict => {
                SeedValue::Inexact
            }
            ElemField::NoPayload | ElemField::NotStruct | ElemField::Absent => SeedValue::Missing,
        }
    }
}

impl GraphHost for VmHost<'_, '_, '_> {
    fn declared_variables(&self) -> usize {
        self.code.declared.len()
    }

    fn max_graph_bindings(&self) -> usize {
        self.work.limit()
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        Some(self.work)
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, ElemKey)],
        groups: &[(&str, &[ElemKey])],
    ) -> bool {
        if self.failed.get() {
            return false;
        }
        // A node bound alone: a WHERE that reads only it gives what it gave at the node
        // before, as in `partiql-eval`
        if let ([(name, ElemKey::Node(node))], []) = (singles, groups) {
            for (at, id) in filters.iter().enumerate() {
                let answer = match self.keeps(*id, name) {
                    true => self.kept_test(*id, name, *node),
                    false => None,
                };
                let pass = match answer {
                    Some(pass) => pass,
                    None => {
                        let answer = self.cx.borrow_mut().filter(
                            self.code,
                            &filters[at..=at],
                            singles,
                            groups,
                        );
                        match answer {
                            Ok(pass) => pass,
                            Err(e) => {
                                self.fail(e);
                                return false;
                            }
                        }
                    }
                };
                if !pass || self.failed.get() {
                    return false;
                }
            }
            return true;
        }
        let answer = self
            .cx
            .borrow_mut()
            .filter(self.code, filters, singles, groups);
        answer.unwrap_or_else(|e| {
            self.fail(e);
            false
        })
    }

    fn failed(&self) -> bool {
        self.failed.get()
    }

    fn property(&self, element: ElemKey, key: &BindingsName<'_>) -> Option<Operable<'_>> {
        let FrameGraph::Value(graph) = self.graph else {
            return None;
        };
        if self.failed.get() {
            return None;
        }
        match graph.field(Elem::from_key(element)?, key) {
            ElemField::Value(ValueOwned::I64(i)) => Some(Operable::Int(*i)),
            ElemField::Value(ValueOwned::String(s)) => Some(Operable::Str(s)),
            ElemField::Value(ValueOwned::Null) => Some(Operable::Absent),
            // A step that finds no value is an error in strict mode
            ElemField::NoPayload | ElemField::Null | ElemField::NotStruct | ElemField::Absent
                if !self.strict =>
            {
                Some(Operable::Absent)
            }
            _ => None,
        }
    }

    fn node_where(&self, variable: &str, filters: &[FilterId], node: u64) -> Option<bool> {
        if self.failed.get() {
            return None;
        }
        if !filters.iter().all(|id| self.keeps(*id, variable)) {
            return None;
        }
        // In order, stopping at the first that is not true, as `filter` does
        for id in filters {
            if !self.kept_test(*id, variable, node)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn proven_where(
        &self,
        variable: &str,
        filters: &[FilterId],
    ) -> Option<impl Fn(u64) -> Option<bool>> {
        let FrameGraph::Value(graph) = self.graph else {
            return None;
        };
        if self.failed.get() || !filters.iter().all(|id| self.keeps(*id, variable)) {
            return None;
        }
        kernel::proven_where(&self.proven, &**graph, filters)
    }

    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<u64>> {
        let FrameGraph::Value(graph) = self.graph else {
            return None;
        };
        let hint = self.seed_hint(variable, filter)?;
        let index = SeedIndexes::answer(&**graph, &hint.read, self.strict, |node| {
            self.seed_value(graph, &hint.read, node)
        })
        .index()?;
        index
            .lookup(&hint.key)
            .map(|nodes| nodes.iter().map(|n| n.to_u64()).collect())
    }

    /// Only in permissive mode: a strict read of a property that a node does not have is an
    /// error, which the scan reports.
    fn store_seed(
        &self,
        variable: &str,
        filter: FilterId,
        each: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<std::result::Result<(), StoreError>> {
        let FrameGraph::Store(reader) = self.graph else {
            return None;
        };
        let hint = self.seed_hint(variable, filter)?;
        match &hint.read {
            SeedRead::Property(name) if !self.strict => reader.seed(name, &hint.key, each),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! A graph match end to end, small enough for Miri: the nested runs of the dispatch loop
    //! reborrow the registers and banks the outer run holds.
    use crate::catalog::{CatalogScans, CompilationCatalog, ExecutionCatalog};
    use crate::source::{
        BufferStability, DataSource, DataSourceHandle, DataSourceMetadata, PhysicalType,
        RegisterWriter, ScanId, ScanSource,
    };
    use crate::value::{FieldShape, RowShape, ValueType, ValueView, VmGraph};
    use crate::{
        CompilationContext, EvaluationMode, ExecutionContext, ExecutionResult, PartiQLVM,
        PlanCompiler, MATCH_ELEMENTS,
    };
    use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
    use partiql_common::catalog::EntryId;
    use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
    use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
    use partiql_value::{tuple, BindingsName, EdgeDirection, GraphBuilder, Value};
    use std::sync::Arc;

    struct One;

    impl DataSourceMetadata for One {
        fn buffer_stability(&self) -> BufferStability {
            BufferStability::UntilNext
        }

        fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
            Some(ScanSource::field(field, PhysicalType::Dynamic))
        }

        fn is_collection(&self) -> bool {
            false
        }
    }

    /// `g`, a single value.
    struct Names;

    impl CompilationCatalog for Names {
        fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
            matches!(path, [BindingsName::CaseInsensitive(n)] if n == "g")
                .then(|| DataSourceHandle::new(EntryId::from(0u64), Arc::new(One)))
        }
    }

    struct Source {
        graph: Arc<VmGraph>,
        done: bool,
    }

    impl DataSource for Source {
        fn open(&mut self) -> crate::Result<()> {
            self.done = false;
            Ok(())
        }

        fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> crate::Result<bool> {
            if std::mem::replace(&mut self.done, true) {
                return Ok(false);
            }
            writer.write_graph(0, Arc::clone(&self.graph))?;
            Ok(true)
        }

        fn close(&mut self) -> crate::Result<()> {
            Ok(())
        }
    }

    struct Sources(Arc<VmGraph>);

    impl ExecutionCatalog for Sources {
        fn prepare(&mut self, _scans: &CatalogScans) {}

        fn create(&self, _scan: ScanId) -> crate::Result<Box<dyn DataSource>> {
            Ok(Box::new(Source {
                graph: Arc::clone(&self.0),
                done: false,
            }))
        }
    }

    /// The strings of `query`'s rows of one string column `c`, over a three-node path.
    fn run(query: &str) -> Vec<String> {
        run_on(query, false, ExecutionContext::new())
    }

    /// The text of a string, an integer, or a list of them.
    fn shown(view: &mut ValueView<'_>) -> String {
        match view.get_type() {
            ValueType::String => view.get_str().expect("a string").to_string(),
            ValueType::Integer => view.get_i64().expect("an integer").to_string(),
            ValueType::List => {
                view.step_in().expect("a value in the list");
                let mut items = vec![shown(view)];
                while view.advance().expect("the next value") {
                    items.push(shown(view));
                }
                view.step_out().expect("the list");
                format!("[{}]", items.join(" "))
            }
            other => format!("{other:?}"),
        }
    }

    /// As [`run`] in the context `exec`, on a clone of the compiled plan when `cloned`, with the
    /// original dropped before the clone runs.
    fn run_on(query: &str, cloned: bool, mut exec: ExecutionContext) -> Vec<String> {
        let w = |n: i64| Some(Value::from(tuple![("w", n)]));
        let graph = GraphBuilder::new()
            .node("a", ["P"], Some(Value::from(tuple![("name", "Ann")])))
            .node("b", ["P"], Some(Value::from(tuple![("name", "Bob")])))
            .node("c", ["P"], Some(Value::from(tuple![("name", "Cy")])))
            .edge("e1", "a", "b", ["K"], w(1), EdgeDirection::Directed)
            .edge("e2", "b", "c", ["K"], w(2), EdgeDirection::Directed)
            .build()
            .expect("graph");
        let graph = VmGraph::try_from_simple(&graph).expect("a VM graph");
        let mut catalog = PartiqlCatalog::default();
        let mut shapes = PartiqlShapeBuilder::default();
        let open = shapes.new_struct(StructType::new(
            [StructConstraint::Open(true)].into_iter().collect(),
        ));
        catalog
            .add_type_entry(TypeEnvEntry::new("g", &[], open))
            .expect("g");
        let catalog = catalog.to_shared_catalog();
        let parsed = partiql_parser::Parser::default()
            .parse(query)
            .expect("parse");
        let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
        let logical = planner.lower(&parsed).expect("lower");
        let mut context = CompilationContext::new();
        let id = context.add_catalog("default", Arc::new(Names));
        let mut compiled = PlanCompiler::new(&context, EvaluationMode::Strict)
            .compile(&logical)
            .expect("compile");
        if cloned {
            let original = compiled;
            compiled = original.clone();
            drop(original);
        }
        exec.add_catalog(id, Box::new(Sources(graph)));
        let mut vm = PartiQLVM::new(compiled, &exec).expect("VM");
        let RowShape::Struct(fields) = vm.shape().row_shape().clone() else {
            panic!("rows of columns");
        };
        let [FieldShape {
            value: RowShape::Register(c, _),
            ..
        }] = fields.as_slice()
        else {
            panic!("one column");
        };
        let c = *c;
        let ExecutionResult::Query(mut rows) = vm.execute().expect("execute");
        let mut out = vec![];
        while let Some(row) = rows.next() {
            let row = row.expect("a row");
            out.push(shown(&mut row.get_value_view(c).expect("column c")));
        }
        out.sort();
        out
    }

    #[test]
    fn a_match_runs_its_where_and_columns_in_nested_runs() {
        // A WHERE with a subquery, a column with a group aggregate, and an element function
        let rows = run(
            "SELECT r.c FROM GRAPH_TABLE (g MATCH (x WHERE x.name IN (SELECT VALUE v FROM <<'Ann'>> AS v)) \
             -[e]->{1,2} (y) COLUMNS (ELEMENT_ID(y) AS c, SUM(e.w) AS s)) AS r WHERE r.s = 3",
        );
        assert_eq!(rows, ["c"]);
    }

    #[test]
    fn a_match_inside_a_where_nests_two_frames() {
        let rows = run(
            "SELECT r.c FROM GRAPH_TABLE (g MATCH (x WHERE EXISTS (SELECT 1 FROM \
             GRAPH_TABLE (g MATCH (z) -> (x2) COLUMNS (1 AS k)) AS s)) -> (y) \
             COLUMNS (ELEMENT_ID(x) AS c)) AS r",
        );
        assert_eq!(rows, ["a", "b"]);
    }

    /// A clone of a plan keeps its own string constants: the WHERE's `'a'` still reads after
    /// the original plan is dropped.
    #[test]
    fn a_cloned_plan_owns_its_constants() {
        let query = "SELECT r.c FROM GRAPH_TABLE (g MATCH (x WHERE ELEMENT_ID(x) = 'a') -> (y) \
                     COLUMNS (ELEMENT_ID(y) AS c)) AS r";
        assert_eq!(run_on(query, true, ExecutionContext::new()), ["b"]);
    }

    /// Two borrowed cursors over graph sites, one re-opened for each row of the other, and a
    /// FULL JOIN that reads the right side again for its unmatched rows.
    #[test]
    fn a_full_join_of_two_matches_reads_both_sites() {
        let query = "SELECT COALESCE(r.c, s.d) AS c \
                     FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (ELEMENT_ID(x) AS c)) AS r \
                     FULL JOIN GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (ELEMENT_ID(y) AS d)) AS s \
                     ON r.c = s.d";
        assert_eq!(run(query), ["a", "b", "c"]);
    }

    /// With `with_match_elements`, a row has every element of its paths, by number and in path
    /// order: unnamed ones, the inside of a quantifier, and one list for each path pattern.
    #[test]
    fn a_match_gives_the_elements_of_its_paths() {
        let elements = |from: &str| {
            let query = format!("SELECT r['{MATCH_ELEMENTS}'] AS c FROM {from} AS r");
            let on = ExecutionContext::new().with_match_elements();
            run_on(&query, false, on)
        };
        for (from, expected) in [
            ("(g MATCH (x) -> (y))", vec!["[[0 0 1]]", "[[1 1 2]]"]),
            ("(g MATCH () <- ())", vec!["[[1 0 0]]", "[[2 1 1]]"]),
            ("(g MATCH ANY (x) -[e]->{2} (y))", vec!["[[0 0 1 1 2]]"]),
            ("(g MATCH (x) (-> (n)){2,3})", vec!["[[0 0 1 1 2]]"]),
            (
                "(g MATCH (x WHERE x.name = 'Ann'), (y WHERE y.name = 'Cy'))",
                vec!["[[0] [2]]"],
            ),
            (
                "GRAPH_TABLE (g MATCH (x) -> (y) -> (z) COLUMNS (ELEMENT_ID(z) AS d))",
                vec!["[[0 0 1 1 2]]"],
            ),
        ] {
            assert_eq!(elements(from), expected, "{from}");
        }
        // A query that reads only the two ends still gives the path between them
        let query = format!(
            "SELECT DISTINCT r['{MATCH_ELEMENTS}'] AS c FROM GRAPH_TABLE (g MATCH TRAIL (x) ->+ (y) \
             COLUMNS (ELEMENT_ID(y) AS d)) AS r"
        );
        let on = ExecutionContext::new().with_match_elements();
        assert_eq!(
            run_on(&query, false, on),
            ["[[0 0 1 1 2]]", "[[0 0 1]]", "[[1 1 2]]"]
        );
        // Without it a row has only its variables, and with it they are the same
        let query = "SELECT r.c FROM GRAPH_TABLE (g MATCH (x) -> (y) \
                     COLUMNS (ELEMENT_ID(y) AS c)) AS r";
        let on = ExecutionContext::new().with_match_elements();
        assert_eq!(run(query), run_on(query, false, on));
    }
}
