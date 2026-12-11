//! Invariants of a typed plan produced by the typed planner.
//!
//! The typed planner's types have no unions, no nullability and no identity. So in its output
//! every attached shape, and every shape nested in one,
//! - is built without a node id (`PartiqlNoIdShapeBuilder`, id 0), so that equality is
//!   structural;
//! - is not an `AnyOf` union (unions are typed `DYNAMIC`);
//! - is nullable;
//! - is in the typed planner's type set: not `Int` (unbounded), `Decimal` (unparameterized),
//!   `DateTime` or `Graph`; a struct is a row (`ROW`) or `StructType::new_any()` (`STRUCT`),
//!   and has no optional fields. So a typer normalizes catalog schemas (e.g. an open struct
//!   with known fields) to these forms before it puts them in a plan.
//!
//! `Undefined` is the bottom type, "no present value". `NULL` and `MISSING` are
//! absent values, not types: the typer types a `NULL` or `MISSING` literal `Undefined`, and a
//! literal typed `Undefined` must hold an absent value. The other direction is not checked: an
//! absent-value literal may carry a concrete type, because typed plans contain such literals in
//! several places that a positional rule would have to track (the `NULL` / `MISSING` branches of
//! `CASE` and arguments of `COALESCE`, retyped as the supertype, also after a constant `CASE` is
//! folded into its first branch; the `INT` length `NULL` of `x IS VARCHAR`). The typer types the
//! `NULL` and `MISSING` literals a query writes `Undefined`.
//!
//! `Undefined` may appear wherever an absent value's type flows: on an expression that can only
//! produce absent values (a variable or path reading one, a supertype of only absent values),
//! nested in rows, collections and map values (`SELECT NULL AS a`, `[NULL]`; not map keys, see
//! below), in schemas, in resolved routine signatures (a function resolved for a `NULL` argument
//! has an `Undefined` parameter), and nested in a cast target (a set operation or map constructor
//! coerces `NULL` to the supertype, e.g. `ARRAY<Undefined>`). It may not be a cast target itself,
//! nor the type of a constructor, a table reference, a non-scalar subquery or `EXISTS`/`UNIQUE`,
//! which always produce a present value. An absent value is `Datum::is_absent`, so a null variant
//! counts. A `RexError` (a failed expression) is typed `Dynamic`, never `Undefined`. Some failed
//! expressions (e.g. an unresolved path or field) are typed `Undefined` while typing, and that type
//! propagates into their parents (e.g. a row field of an unresolved path); the parents keep it,
//! while the error node itself is then typed `Dynamic`, so a parent's `Undefined` may come from a
//! `Dynamic` error child. A conformance comparison maps the error nodes themselves. Not checked: a
//! literal whose type only nests `Undefined` against the value's elements.
//!
//! Two nodes whose type is derived in the node itself agree with it, including
//! unspecified-parameter flags: a `RexCast`'s type is its target, and a `RexMap`'s type is the
//! map of its key and value types, whose key is neither `DYNAMIC` nor `Undefined`, nor a union
//! with such a member, as `MapType::new` requires (the MAP type RFC disallows NULL and MISSING
//! keys); so `MAP{NULL: 1}` has no map type, and a typer reports such a map as an error. Other
//! types (e.g. a `RexCall`'s) are set by the typer and are only checked for their kind, below.
//!
//! A node whose operator fixes its type's kind has a type of that kind, and not `DYNAMIC` (but
//! for a spread): `EXISTS`/`UNIQUE`, `IN` and quantified comparisons with a subquery are `BOOL`;
//! struct, spread and pivot constructors are structs (or rows), and a spread one of whose
//! arguments is no struct may also be `DYNAMIC`, as the reference typing results type it (e.g.
//! `SELECT *` over a value that is not a row); array and bag constructors are an `ARRAY` and a
//! `BAG`; `SELECT` and a non-scalar subquery are a `BAG` or `ARRAY`. A literal with a present
//! value has a type that can hold it: `DYNAMIC` holds any value, an integer may be typed as any
//! numeric type, a tuple as a struct or map, and a variant (an embedded document) as any type;
//! an absent literal may have any type. Integer ranges and datetime precision are not checked.
//!
//! An `Exclusion` always has a `RexVar` variable and at least one item: its constructors enforce
//! that. A `RelWindow`'s `bindings` are not checked (see [`crate::RelOp::Window`]): there may be
//! fewer of them than functions.
//!
//! A plan nesting deeper than [`MAX_DEPTH`] (counting `Rex`/`Rel` nodes, nested shapes, nested
//! literal values and EXCLUDE path steps) is rejected before anything else is checked, without
//! recursing past that depth.
//!
//! Not checked (left to the typer, whose scoping rules define them): that a `RexVar`'s scope and
//! offset are in range, and that a `Rel`'s schema matches its operator.

use crate::plan::Plan;
use crate::print::{is_canonical_struct, name_text, tree, Attr, NodeType, Source, TreeNode};
use crate::rel::{Rel, RelOp};
use crate::rex::{Rex, RexOp};
use crate::visit::{walk_rel, walk_rex, Visitor};
use partiql_types::{
    PartiqlNoIdShapeBuilder, PartiqlShape, ShapeResultError, Static, StructConstraint, StructField,
};
use partiql_value::datum::Datum;
use partiql_value::{DateTime, Graph, Value};
use std::collections::HashMap;
use std::fmt::{Display, Formatter, Write};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::marker::PhantomData;

/// One broken invariant, at a path from the plan root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    path: String,
    kind: ViolationKind,
}

impl Violation {
    /// Where: the roles from the plan root to the node, then the shape's place in the node
    /// (`.type` or `.<attr>`, then for each nested shape `.fields[<i>:<name>]`, `.element`,
    /// `.key`, `.value` or `.any_of[<i>]`). E.g. `action.rex.input.rex.type.element.fields[1:b]`.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn kind(&self) -> &ViolationKind {
        &self.kind
    }
}

impl Display for Violation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.kind)
    }
}

/// The kind a [`ViolationKind::KindMismatch`] node's type should have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ExpectedKind {
    /// `BOOL` (subquery tests, IN and quantified comparisons).
    Bool,
    /// A struct or row (struct, spread and pivot; a spread of an argument that is no struct may
    /// also be `DYNAMIC`).
    Struct,
    /// `ARRAY` (array constructors).
    Array,
    /// `BAG` (bag constructors).
    Bag,
    /// A `BAG` or `ARRAY` (SELECT and non-scalar subqueries).
    Collection,
    /// A type that can hold the literal's value.
    LiteralValue,
}

impl Display for ExpectedKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ExpectedKind::Bool => "BOOL",
            ExpectedKind::Struct => "a struct or row",
            ExpectedKind::Array => "an ARRAY",
            ExpectedKind::Bag => "a BAG",
            ExpectedKind::Collection => "a BAG or ARRAY",
            ExpectedKind::LiteralValue => "able to hold the literal's value",
        })
    }
}

/// What invariant is broken.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ViolationKind {
    /// A shape built with a node id (not a no-id shape).
    ShapeWithId { id: u32 },
    /// An `AnyOf` union.
    AnyOf,
    /// `Undefined` where no absent value can be: a cast target, a literal with a present value,
    /// or a constructor, table reference, non-scalar subquery or `EXISTS`/`UNIQUE`.
    Undefined,
    /// The plan nests deeper than the limit ([`MAX_DEPTH`] by default), counting `Rex`/`Rel`
    /// nodes, nested shapes, nested literal values and EXCLUDE path steps; nothing else was
    /// checked. Its path is always the plan root (`action`).
    TooDeep { max: usize },
    /// A `RexError` not typed `Dynamic`.
    ErrorNotDynamic,
    /// A non-nullable shape.
    NotNullable,
    /// A shape with no canonical form in the typed plan: outside the typed planner's type set
    /// (see the module docs), e.g. `Int`, a non-row closed struct, or an optional field.
    NoCanonicalForm,
    /// A shape kind this crate does not know (`PartiqlShape` and `Static` are non-exhaustive).
    UnsupportedShape,
    /// A `RexCast` whose type is not its target.
    CastTypeNotTarget,
    /// A `RexMap` whose type is not the map of its key and value types.
    MapTypeNotDeclared,
    /// A node whose type is not of the kind its operator produces (e.g. `EXISTS` typed other
    /// than `BOOL`), or a literal whose type cannot hold its value. `expected` names the kind.
    KindMismatch { expected: ExpectedKind },
    /// A `RexMap` whose key type is `DYNAMIC` (or a union with that member).
    DynamicMapKey,
    /// A `RexMap` whose key type is `Undefined` (or a union with that member); the MAP type RFC
    /// disallows NULL and MISSING keys.
    UndefinedMapKey,
}

impl Display for ViolationKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ViolationKind::ShapeWithId { id } => write!(f, "shape has node id {id}"),
            ViolationKind::AnyOf => write!(f, "AnyOf union"),
            ViolationKind::Undefined => write!(f, "Undefined where no absent value can be"),
            ViolationKind::TooDeep { max } => write!(
                f,
                "plan nests deeper than {max} levels (nodes, nested types, nested literal values and EXCLUDE path steps)"
            ),
            ViolationKind::ErrorNotDynamic => write!(f, "error node is not typed DYNAMIC"),
            ViolationKind::NotNullable => write!(f, "non-nullable shape"),
            ViolationKind::NoCanonicalForm => {
                write!(f, "shape has no canonical form in the typed plan")
            }
            ViolationKind::UnsupportedShape => write!(f, "unsupported shape kind"),
            ViolationKind::CastTypeNotTarget => write!(f, "cast type is not its target"),
            ViolationKind::MapTypeNotDeclared => {
                write!(f, "map type is not MAP<key_type, value_type>")
            }
            ViolationKind::KindMismatch { expected } => write!(f, "type is not {expected}"),
            ViolationKind::DynamicMapKey => write!(f, "map key type is DYNAMIC"),
            ViolationKind::UndefinedMapKey => {
                write!(f, "map key type is Undefined")
            }
        }
    }
}

/// Checks `plan` against the invariants above; returns every violation, in tree order.
pub fn validate(plan: &Plan) -> Result<(), Vec<Violation>> {
    validate_with_max_depth(plan, MAX_DEPTH)
}

/// [`validate`] with a different depth limit, for callers whose stack allows deeper plans
/// (e.g. a release build or a larger thread stack; see [`MAX_DEPTH`]).
pub fn validate_with_max_depth(plan: &Plan, max_depth: usize) -> Result<(), Vec<Violation>> {
    // Bound the depth first, with a walk that stops descending past the limit, so that the
    // recursive checks below (and a caller's `dump`) cannot overflow the stack.
    if exceeds_depth(plan, max_depth) {
        return Err(vec![Violation {
            path: "action".to_string(),
            kind: ViolationKind::TooDeep { max: max_depth },
        }]);
    }
    let mut out = vec![];
    check_node(&tree(plan), "", &mut out);
    if out.is_empty() {
        Ok(())
    } else {
        Err(out)
    }
}

/// The deepest nesting [`validate`] accepts, counting `Rex`/`Rel` nodes, nested container
/// shapes, nested literal values (collections, tuples, graph element values) and EXCLUDE path
/// steps; a deeper plan is rejected with [`ViolationKind::TooDeep`] before any recursive check
/// runs, and [`crate::Plan::dump`] prints a notice instead of it. Chosen so that validating and
/// printing a plan of this depth fits a 2 MiB thread stack (Rust's default for spawned threads)
/// in a debug build. Measured with chains of nested calls, the printer reaches about 190 levels
/// there and about 1500 in a release build; nodes that print an intermediate level (a CASE
/// branch, a struct field, a map entry) use more stack per level. Use
/// [`validate_with_max_depth`] and [`crate::Plan::dump_with_max_depth`] to raise it.
pub const MAX_DEPTH: usize = 128;

/// Finds whether a plan nests deeper than `max`, recursing at most that deep.
#[derive(Default)]
struct Depth {
    max: usize,
    depth: usize,
    too_deep: bool,
    /// Heights of graph literal values already measured (reference-counted, maybe shared).
    graph_heights: HashMap<*const partiql_value::SimpleGraph, usize>,
}

impl Depth {
    fn enter(&mut self, f: impl FnOnce(&mut Self)) {
        if self.too_deep {
            return;
        }
        self.depth += 1;
        if self.depth > self.max {
            self.too_deep = true;
        } else {
            f(self);
        }
        self.depth -= 1;
    }
}

impl Visitor for Depth {
    fn visit_rex(&mut self, rex: &Rex) {
        self.enter(|d| {
            // Literal values nest too (`[[..]]`), and the printer recurses into them.
            if let RexOp::Lit { value } = rex.op() {
                // Graph heights are memoised at the full limit, so they compare at any depth.
                if value_height(value, d.max, &mut d.graph_heights) > d.max - d.depth {
                    d.too_deep = true;
                    return;
                }
            }
            walk_rex(d, rex)
        })
    }
    fn visit_rel(&mut self, rel: &Rel) {
        self.enter(|d| {
            // EXCLUDE paths nest too, and the checks and the printer recurse into them.
            if let RelOp::Exclude { exclusions, .. } = rel.op() {
                let budget = d.max - d.depth;
                if exclusions
                    .iter()
                    .any(|e| items_deeper_than(e.items(), budget))
                {
                    d.too_deep = true;
                    return;
                }
            }
            walk_rel(d, rel)
        })
    }
    // Shapes nest too (`ARRAY<ARRAY<..>>`), and the shape checks and printer recurse into them.
    fn visit_shape(&mut self, shape: &PartiqlShape) {
        if !self.too_deep && shape_deeper_than(shape, self.max - self.depth) {
            self.too_deep = true;
        }
    }
}

/// Whether `shape` nests containers (rows, collections, maps, unions) deeper than `budget`
/// levels; a leaf shape costs nothing. Recurses at most `budget + 1` deep.
fn shape_deeper_than(shape: &PartiqlShape, budget: usize) -> bool {
    let mut children = nested_shapes(shape).peekable();
    match budget.checked_sub(1) {
        // No budget left: too deep if there is any child.
        None => children.peek().is_some(),
        Some(b) => children.any(|(_, t)| shape_deeper_than(t, b)),
    }
}

/// Where a shape nested in another sits, for violation paths.
#[derive(Clone, Copy)]
enum Nested<'a> {
    AnyOf(usize),
    Field(usize, &'a str),
    Element,
    Key,
    Value,
}

/// The shapes nested directly in `shape` (union members, struct fields, collection elements, map
/// keys and values), in order; empty for scalars and for kinds this crate does not know (which
/// `check_shape` reports as unsupported).
fn nested_shapes(
    shape: &PartiqlShape,
) -> Box<dyn Iterator<Item = (Nested<'_>, &PartiqlShape)> + '_> {
    // Lazy, so callers that stop at the first hit do not walk the rest.
    match shape {
        PartiqlShape::AnyOf(a) => {
            Box::new(a.types().enumerate().map(|(i, t)| (Nested::AnyOf(i), t)))
        }
        PartiqlShape::Static(st) => match st.ty() {
            Static::Struct(s) => Box::new(
                s.fields()
                    .enumerate()
                    .map(|(i, f)| (Nested::Field(i, f.name()), f.ty())),
            ),
            Static::Bag(b) => Box::new(std::iter::once((Nested::Element, b.element_type()))),
            Static::Array(a) => Box::new(std::iter::once((Nested::Element, a.element_type()))),
            Static::Map(m) => {
                Box::new([(Nested::Key, m.key_type()), (Nested::Value, m.value_type())].into_iter())
            }
            _ => Box::new(std::iter::empty()),
        },
        _ => Box::new(std::iter::empty()),
    }
}

/// The nesting height of literal `value` (collections, tuples and graph element values; a
/// scalar is 0), or `cap + 1` if it is above `cap`; recurses at most `cap + 1` deep. Graphs are
/// reference-counted and may be shared, so each distinct graph's height is computed once and
/// kept in `heights`; the caller compares the height with the remaining budget at every
/// occurrence, so the bound holds wherever the printer prints a graph in full.
fn value_height(
    value: &Value,
    cap: usize,
    heights: &mut HashMap<*const partiql_value::SimpleGraph, usize>,
) -> usize {
    let Some(child_cap) = cap.checked_sub(1) else {
        // Any container is above a cap of 0.
        return usize::from(matches!(
            value,
            Value::List(_) | Value::Bag(_) | Value::Tuple(_) | Value::Graph(_)
        ));
    };
    match value {
        Value::List(l) => children_height(&mut l.iter(), child_cap, heights),
        Value::Bag(b) => children_height(&mut b.iter(), child_cap, heights),
        Value::Tuple(t) => children_height(&mut t.values(), child_cap, heights),
        Value::Graph(g) => match g.as_ref() {
            Graph::Simple(g) => {
                let key = std::rc::Rc::as_ptr(g);
                if let Some(h) = heights.get(&key) {
                    return *h;
                }
                let mut values = g
                    .nodes
                    .iter()
                    .chain(&g.edges)
                    .filter_map(|e| e.value.as_ref());
                let h = children_height(&mut values, child_cap, heights);
                heights.insert(key, h);
                h
            }
            _ => 0,
        },
        _ => 0,
    }
}

/// One more than the tallest of `values` (see [`value_height`]), stopping once above `cap`.
fn children_height(
    values: &mut dyn Iterator<Item = &Value>,
    cap: usize,
    heights: &mut HashMap<*const partiql_value::SimpleGraph, usize>,
) -> usize {
    let mut h = 0;
    for v in values {
        h = h.max(value_height(v, cap, heights));
        if h > cap {
            break;
        }
    }
    h + 1
}

/// Whether exclusion `items` nest deeper than `budget` levels; recurses at most `budget + 1`.
fn items_deeper_than(items: &[crate::rel::ExclusionItem], budget: usize) -> bool {
    if items.is_empty() {
        return false;
    }
    let Some(budget) = budget.checked_sub(1) else {
        return true;
    };
    items.iter().any(|i| items_deeper_than(i.items(), budget))
}

/// Whether `plan` nests deeper than `max` (counting `Rex`/`Rel` nodes, nested shapes, nested
/// literal values and EXCLUDE path steps), recursing at most that deep.
pub(crate) fn exceeds_depth(plan: &Plan, max: usize) -> bool {
    let mut depth = Depth {
        max,
        ..Depth::default()
    };
    depth.visit_plan(plan);
    depth.too_deep
}

fn join(path: &str, role: &str) -> String {
    if path.is_empty() {
        role.to_string()
    } else {
        format!("{path}.{role}")
    }
}

fn push(out: &mut Vec<Violation>, path: String, kind: ViolationKind) {
    out.push(Violation { path, kind });
}

fn check_node(node: &TreeNode<'_>, path: &str, out: &mut Vec<Violation>) {
    match node.ty {
        Some(NodeType::Rex(t)) => check_shape(t, &mut join(path, "type"), out),
        Some(NodeType::Rel(t)) => {
            for (i, f) in t.fields().iter().enumerate() {
                let mut p = join(path, &format!("type.fields[{i}:{}]", name_text(f.name())));
                check_shape(f.ty(), &mut p, out);
            }
        }
        None => {}
    }
    for (name, attr) in &node.attrs {
        if let Attr::Shape(s) = attr {
            check_shape(s, &mut join(path, name), out);
        }
    }
    // Constructors, table references, non-scalar subqueries and EXISTS/UNIQUE always produce a
    // present value.
    if let Some(Source::Rex(rex)) = node.source {
        let present = matches!(
            rex.op(),
            RexOp::Array { .. }
                | RexOp::Bag { .. }
                | RexOp::Struct { .. }
                | RexOp::Map { .. }
                | RexOp::MapDynamic { .. }
                | RexOp::Spread { .. }
                | RexOp::Select { .. }
                | RexOp::Pivot { .. }
                | RexOp::Table { .. }
                | RexOp::TableRef { .. }
                | RexOp::SubqueryTest { .. }
                // A non-scalar subquery builds a collection; a scalar one yields a field value,
                // which may be absent.
                | RexOp::Subquery { scalar: false, .. }
        );
        if present && rex.ty().is_undefined() {
            push(out, join(path, "type"), ViolationKind::Undefined)
        }
        if let Some(expected) = kind_mismatch(rex) {
            push(
                out,
                join(path, "type"),
                ViolationKind::KindMismatch { expected },
            )
        }
    }
    match node.source {
        Some(Source::Rex(rex)) => match rex.op() {
            RexOp::Lit { value } => {
                if rex.ty().is_undefined() && !value.is_absent() {
                    push(out, join(path, "type"), ViolationKind::Undefined)
                }
            }
            RexOp::Error {} if !rex.ty().is_dynamic() => {
                push(out, join(path, "type"), ViolationKind::ErrorNotDynamic)
            }
            RexOp::Cast { target, .. } => {
                if target.is_undefined() {
                    push(out, join(path, "target"), ViolationKind::Undefined)
                }
                // Shapes with ids are reported above; comparing them would add false mismatches.
                if !has_id(rex.ty()) && !has_id(target) && !same_type(rex.ty(), target) {
                    push(out, join(path, "type"), ViolationKind::CastTypeNotTarget)
                }
            }
            RexOp::Map {
                key_type,
                value_type,
                ..
            } => {
                // `new_map` is the authority on valid keys (partiql-types follows the MAP type
                // RFC): a key that is `DYNAMIC` or `Undefined` (or a union with such a member) has no
                // map type.
                let declared = PartiqlNoIdShapeBuilder::default()
                    .new_map(key_type.clone(), value_type.clone());
                match declared {
                    Err(ShapeResultError::DynamicMapKey) => {
                        push(out, join(path, "key_type"), ViolationKind::DynamicMapKey)
                    }
                    Err(ShapeResultError::UndefinedMapKey) => {
                        push(out, join(path, "key_type"), ViolationKind::UndefinedMapKey)
                    }
                    Ok(d) if has_id(rex.ty()) || has_id(&d) || same_type(&d, rex.ty()) => {}
                    _ => push(out, join(path, "type"), ViolationKind::MapTypeNotDeclared),
                }
            }
            _ => {}
        },
        Some(Source::Rel(_)) => {}
        None => {}
    }
    for (role, child) in &node.children {
        check_node(child, &join(path, role), out);
    }
}

/// Whether `ty` is a struct (open or closed, a row too).
fn is_struct(ty: &PartiqlShape) -> bool {
    matches!(ty, PartiqlShape::Static(st) if matches!(st.ty(), Static::Struct(_)))
}

/// The kind `rex`'s operator fixes, if its type is not of that kind; `None` when the type fits,
/// the operator fixes no kind, or the type is `Undefined` or a union (reported elsewhere).
fn kind_mismatch(rex: &Rex) -> Option<ExpectedKind> {
    let ty = rex.ty();
    if ty.is_undefined() || matches!(ty, PartiqlShape::AnyOf(_)) {
        return None;
    }
    let st = match ty {
        PartiqlShape::Static(st) => Some(st.ty()),
        _ => None,
    };
    let is = |f: fn(&Static) -> bool| st.is_some_and(f);
    let (ok, expected) = match rex.op() {
        RexOp::SubqueryTest { .. } | RexOp::SubqueryIn { .. } | RexOp::SubqueryComp { .. } => {
            (is(|s| matches!(s, Static::Bool)), ExpectedKind::Bool)
        }
        RexOp::Struct { .. } | RexOp::Pivot { .. } => {
            (is(|s| matches!(s, Static::Struct(_))), ExpectedKind::Struct)
        }
        // A spread may be `DYNAMIC` when an argument is no struct (`DYNAMIC`, a scalar), as the
        // reference typing results type it; a spread of structs alone is a struct.
        RexOp::Spread { args } => (
            is(|s| matches!(s, Static::Struct(_)))
                || (matches!(ty, PartiqlShape::Dynamic) && args.iter().any(|a| !is_struct(a.ty()))),
            ExpectedKind::Struct,
        ),
        RexOp::Array { .. } => (is(|s| matches!(s, Static::Array(_))), ExpectedKind::Array),
        RexOp::Bag { .. } => (is(|s| matches!(s, Static::Bag(_))), ExpectedKind::Bag),
        RexOp::Select { .. } | RexOp::Subquery { scalar: false, .. } => (
            is(|s| matches!(s, Static::Bag(_) | Static::Array(_))),
            ExpectedKind::Collection,
        ),
        RexOp::Lit { value } => (literal_fits(value, ty), ExpectedKind::LiteralValue),
        _ => return None,
    };
    (!ok).then_some(expected)
}

/// Whether a literal with `value` may be typed `ty`: an absent value fits any type (typed plans
/// carry typed absent literals), `DYNAMIC` holds anything, and otherwise the value's kind must
/// be the type's kind (an integer may also be typed as any numeric type, a tuple as a map with
/// a string key type, and a variant as any type; a datetime must have its own datetime kind,
/// e.g. a TIME value is not a DATE).
fn literal_fits(value: &Value, ty: &PartiqlShape) -> bool {
    if value.is_absent() {
        return true;
    }
    let st = match ty {
        PartiqlShape::Dynamic => return true,
        PartiqlShape::Static(st) => st.ty(),
        _ => return true,
    };
    // A VARIANT may hold any value (e.g. a decoded embedded document).
    if matches!(st, Static::Variant(_)) {
        return true;
    }
    match value {
        Value::Boolean(_) => matches!(st, Static::Bool),
        Value::Integer(_) => matches!(
            st,
            Static::Float32
                | Static::Float64
                | Static::Int
                | Static::Int8
                | Static::Int16
                | Static::Int32
                | Static::Int64
                | Static::Decimal
                | Static::DecimalP(..)
                | Static::NumericP(..)
        ),
        Value::Real(_) => matches!(st, Static::Float32 | Static::Float64),
        Value::Decimal(_) => {
            matches!(
                st,
                Static::Decimal | Static::DecimalP(..) | Static::NumericP(..)
            )
        }
        Value::String(_) => matches!(
            st,
            Static::String | Static::StringFixed(_) | Static::StringVarying(_) | Static::Clob(_)
        ),
        Value::Blob(_) => matches!(st, Static::Blob(_)),
        Value::DateTime(d) => match **d {
            DateTime::Date(_) => matches!(st, Static::Date),
            DateTime::Time(_) => matches!(st, Static::Time(_)),
            DateTime::TimeWithTz(..) => matches!(st, Static::TimeTz(_)),
            DateTime::Timestamp(_) => matches!(st, Static::Timestamp(_)),
            DateTime::TimestampWithTz(_) => matches!(st, Static::TimestampTz(_)),
            // `DateTime` is non-exhaustive: a kind added later is not checked.
            _ => true,
        },
        Value::List(_) => matches!(st, Static::Array(_)),
        Value::Bag(_) => matches!(st, Static::Bag(_)),
        // A tuple's keys are strings, so only a map with a string key type can hold it.
        Value::Tuple(_) => match st {
            Static::Struct(_) => true,
            Static::Map(m) => matches!(
                m.key_type(),
                PartiqlShape::Static(k) if matches!(
                    k.ty(),
                    Static::String | Static::StringFixed(_) | Static::StringVarying(_)
                )
            ),
            _ => false,
        },
        Value::Graph(_) => matches!(st, Static::Graph()),
        // An embedded document may be typed by its content.
        Value::Variant(_) => true,
        // `Value` is non-exhaustive: a kind added later is not checked.
        _ => true,
    }
}

/// Equal (`==`) and with equal unspecified-parameter flags, which `==` ignores.
fn same_type(a: &PartiqlShape, b: &PartiqlShape) -> bool {
    ShapeEq::default().shape(a, b) && same_params(a, b)
}

/// `a == b` for shapes, in time linear in their size. `==` looks a struct's field list (and a
/// union's members) up in a hashed set, which hashes the whole subtree below it, at every level:
/// comparing two deep rows with it is quadratic in their depth. `ShapeEq` walks every shape
/// that nests others itself (structs, unions, collections and maps) and compares sets as
/// `IndexSet` equality does (same size, and every element of one equal to one of the other),
/// pairing elements by a structural hash computed once per shape, so that only pairs whose
/// hashes agree are walked. Leaves (scalars, `DYNAMIC`, `Undefined`) are compared with `==`.
///
/// This is a second definition of shape equality and hashing beside the derived `PartialEq` and
/// `Hash` of `partiql-types`, and must agree with them (`cast_check_agrees_with_shape_equality`
/// tests that it does). `PartiqlShape::==` itself is still quadratic in nesting depth for any
/// other caller.
// TODO: once `partiql-types` compares and hashes shapes in linear time itself (for example by
// caching a structural hash), replace `ShapeEq` with `==`.
#[derive(Default)]
struct ShapeEq<'a> {
    /// Structural hashes of the shapes hashed so far, by address. Every shape compared or
    /// hashed is borrowed for `'a`, and the map can only be read while `'a` lasts, so a cached
    /// shape cannot be freed (and its address reused) before the last read.
    hashes: HashMap<*const PartiqlShape, u64>,
    shapes: PhantomData<&'a PartiqlShape>,
    /// Calls of `shape` and `shape_hash` so far: the work done, for the tests.
    #[cfg(test)]
    steps: usize,
}

impl<'a> ShapeEq<'a> {
    fn shape(&mut self, a: &'a PartiqlShape, b: &'a PartiqlShape) -> bool {
        #[cfg(test)]
        {
            self.steps += 1;
        }
        match (a, b) {
            (PartiqlShape::AnyOf(x), PartiqlShape::AnyOf(y)) => set_eq(
                self,
                &x.types().collect::<Vec<_>>(),
                &y.types().collect::<Vec<_>>(),
                Self::shape,
                Self::shape_hash,
            ),
            (PartiqlShape::Static(x), PartiqlShape::Static(y)) => {
                x.ty_id() == y.ty_id()
                    && x.is_nullable() == y.is_nullable()
                    && match (x.ty(), y.ty()) {
                        (Static::Bag(s), Static::Bag(t)) => {
                            self.shape(s.element_type(), t.element_type())
                        }
                        (Static::Array(s), Static::Array(t)) => {
                            self.shape(s.element_type(), t.element_type())
                        }
                        (Static::Map(s), Static::Map(t)) => {
                            self.shape(s.key_type(), t.key_type())
                                && self.shape(s.value_type(), t.value_type())
                        }
                        (Static::Struct(s), Static::Struct(t)) => set_eq(
                            self,
                            &s.constraints().iter().collect::<Vec<_>>(),
                            &t.constraints().iter().collect::<Vec<_>>(),
                            Self::constraint,
                            Self::constraint_hash,
                        ),
                        // Scalars, or two different kinds (`==` compares the variant first).
                        (s, t) => s == t,
                    }
            }
            // Leaves, or two different kinds.
            _ => a == b,
        }
    }

    fn constraint(&mut self, c: &'a StructConstraint, d: &'a StructConstraint) -> bool {
        match (c, d) {
            (StructConstraint::FieldList(v), StructConstraint::FieldList(w)) => {
                v.len() == w.len() && v.iter().zip(w).all(|(f, g)| self.field(f, g))
            }
            (StructConstraint::Fields(v), StructConstraint::Fields(w)) => set_eq(
                self,
                &v.iter().collect::<Vec<_>>(),
                &w.iter().collect::<Vec<_>>(),
                Self::field,
                Self::field_hash,
            ),
            // Flags, or two different kinds (`==` compares the variant first).
            (c, d) => c == d,
        }
    }

    fn field(&mut self, f: &'a StructField, g: &'a StructField) -> bool {
        f.name() == g.name() && f.is_optional() == g.is_optional() && self.shape(f.ty(), g.ty())
    }

    /// A hash of `shape` that agrees with [`ShapeEq::shape`]: equal shapes hash equally
    /// (sets hash independently of their order). Each shape is hashed once.
    fn shape_hash(&mut self, shape: &'a PartiqlShape) -> u64 {
        #[cfg(test)]
        {
            self.steps += 1;
        }
        let key: *const PartiqlShape = shape;
        if let Some(h) = self.hashes.get(&key) {
            return *h;
        }
        let mut h = DefaultHasher::new();
        std::mem::discriminant(shape).hash(&mut h);
        match shape {
            PartiqlShape::AnyOf(a) => {
                let members: Vec<u64> = a.types().map(|t| self.shape_hash(t)).collect();
                unordered(&members).hash(&mut h);
            }
            PartiqlShape::Static(st) => {
                st.ty_id().hash(&mut h);
                st.is_nullable().hash(&mut h);
                std::mem::discriminant(st.ty()).hash(&mut h);
                match st.ty() {
                    Static::Bag(b) => self.shape_hash(b.element_type()).hash(&mut h),
                    Static::Array(a) => self.shape_hash(a.element_type()).hash(&mut h),
                    Static::Map(m) => {
                        self.shape_hash(m.key_type()).hash(&mut h);
                        self.shape_hash(m.value_type()).hash(&mut h);
                    }
                    Static::Struct(s) => {
                        let cs: Vec<u64> = s
                            .constraints()
                            .iter()
                            .map(|c| self.constraint_hash(c))
                            .collect();
                        unordered(&cs).hash(&mut h);
                    }
                    // Scalars: their own hash agrees with their `==`.
                    other => other.hash(&mut h),
                }
            }
            other => other.hash(&mut h),
        }
        let h = h.finish();
        self.hashes.insert(key, h);
        h
    }

    fn constraint_hash(&mut self, c: &'a StructConstraint) -> u64 {
        let mut h = DefaultHasher::new();
        std::mem::discriminant(c).hash(&mut h);
        match c {
            StructConstraint::FieldList(v) => {
                for f in v {
                    self.field_hash(f).hash(&mut h);
                }
            }
            StructConstraint::Fields(v) => {
                let fs: Vec<u64> = v.iter().map(|f| self.field_hash(f)).collect();
                unordered(&fs).hash(&mut h);
            }
            other => other.hash(&mut h),
        }
        h.finish()
    }

    fn field_hash(&mut self, f: &'a StructField) -> u64 {
        let mut h = DefaultHasher::new();
        f.name().hash(&mut h);
        f.is_optional().hash(&mut h);
        self.shape_hash(f.ty()).hash(&mut h);
        h.finish()
    }
}

/// An order-independent combination of element hashes (as `partiql-types` hashes a set).
fn unordered(hashes: &[u64]) -> (usize, u64, u64) {
    let (mut sum, mut xor) = (0u64, 0u64);
    for h in hashes {
        sum = sum.wrapping_add(*h);
        xor ^= h;
    }
    (hashes.len(), sum, xor)
}

/// `IndexSet` equality of two sets (as slices of distinct elements) under `eq`: the same size,
/// and every element of `xs` equal to one of `ys`. Every element is hashed (by `hash`, which
/// agrees with `eq`), and `eq` runs only on pairs whose hashes agree, so a comparison that
/// fails never walks a subtree and each element is walked against its partner alone. While the
/// sets are in the same order each element is paired with the one at its position; from the
/// first that differs, the rest of `xs` is looked up among the rest of `ys` by hash. (The
/// elements before it are matched pairwise, and a set's elements are distinct, so none of the
/// rest equals one of them.)
fn set_eq<'a, T: ?Sized>(
    cx: &mut ShapeEq<'a>,
    xs: &[&'a T],
    ys: &[&'a T],
    eq: fn(&mut ShapeEq<'a>, &'a T, &'a T) -> bool,
    hash: fn(&mut ShapeEq<'a>, &'a T) -> u64,
) -> bool {
    if xs.len() != ys.len() {
        return false;
    }
    let hx: Vec<u64> = xs.iter().map(|x| hash(cx, x)).collect();
    let hy: Vec<u64> = ys.iter().map(|y| hash(cx, y)).collect();
    let Some(first) = (0..xs.len()).find(|&i| !(hx[i] == hy[i] && eq(cx, xs[i], ys[i]))) else {
        return true;
    };
    let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
    for (k, h) in hy.iter().enumerate().skip(first) {
        by_hash.entry(*h).or_default().push(k);
    }
    (first..xs.len()).all(|i| {
        by_hash.get(&hx[i]).is_some_and(|ks| {
            ks.iter()
                // `xs[first]` was already compared with `ys[first]` if their hashes agree.
                .any(|&k| !(i == first && k == first) && eq(cx, xs[i], ys[k]))
        })
    })
}

/// Compares the `TypeParams` of two shapes that are `==`, position by position.
fn same_params(a: &PartiqlShape, b: &PartiqlShape) -> bool {
    let (PartiqlShape::Static(x), PartiqlShape::Static(y)) = (a, b) else {
        return true;
    };
    if x.params() != y.params() {
        return false;
    }
    match (x.ty(), y.ty()) {
        // Only rows keep field order; equal field sets may iterate in different orders.
        (Static::Struct(s), Static::Struct(t)) if s.is_row() && t.is_row() => s
            .fields()
            .zip(t.fields())
            .all(|(f, g)| same_params(f.ty(), g.ty())),
        (Static::Bag(s), Static::Bag(t)) => same_params(s.element_type(), t.element_type()),
        (Static::Array(s), Static::Array(t)) => same_params(s.element_type(), t.element_type()),
        (Static::Map(s), Static::Map(t)) => {
            same_params(s.key_type(), t.key_type()) && same_params(s.value_type(), t.value_type())
        }
        _ => true,
    }
}

/// Whether `shape` or a shape nested in it has a node id.
fn has_id(shape: &PartiqlShape) -> bool {
    let own = matches!(shape, PartiqlShape::Static(st) if st.ty_id().0 != 0);
    own || nested_shapes(shape).any(|(_, t)| has_id(t))
}

/// Checks `shape` and every shape nested in it. `path` is the shape's place; it is extended for
/// each nested shape and restored afterwards, so a path string is built only for a violation.
fn check_shape(shape: &PartiqlShape, path: &mut String, out: &mut Vec<Violation>) {
    let here = |out: &mut Vec<Violation>, path: &str, kind| push(out, path.to_string(), kind);
    match shape {
        PartiqlShape::Dynamic => {}
        PartiqlShape::AnyOf(_) => here(out, path, ViolationKind::AnyOf),
        // The bottom type; where it may not appear is checked per node (see the module docs).
        PartiqlShape::Undefined => {}
        PartiqlShape::Static(st) => {
            let id = st.ty_id().0;
            if id != 0 {
                here(out, path, ViolationKind::ShapeWithId { id });
            }
            if st.is_not_nullable() {
                here(out, path, ViolationKind::NotNullable);
            }
            match st.ty() {
                Static::Int8
                | Static::Int16
                | Static::Int32
                | Static::Int64
                | Static::Bool
                | Static::DecimalP(..)
                | Static::NumericP(..)
                | Static::Float32
                | Static::Float64
                | Static::String
                | Static::StringFixed(_)
                | Static::StringVarying(_)
                | Static::Blob(_)
                | Static::Clob(_)
                | Static::Date
                | Static::Time(_)
                | Static::TimeTz(_)
                | Static::Timestamp(_)
                | Static::TimestampTz(_)
                | Static::Interval(_)
                | Static::Variant(_)
                | Static::Bag(_)
                | Static::Array(_)
                | Static::Map(_) => {}
                Static::Int | Static::Decimal | Static::DateTime | Static::Graph() => {
                    here(out, path, ViolationKind::NoCanonicalForm)
                }
                Static::Struct(s) => {
                    // `STRUCT` is the one canonical open struct, `StructType::new_any()`.
                    if !is_canonical_struct(s) {
                        here(out, path, ViolationKind::NoCanonicalForm);
                    }
                }
                // `Static` is non-exhaustive: a kind added later may nest shapes this check
                // cannot see, and is not in the typed planner's type set.
                _ => here(out, path, ViolationKind::UnsupportedShape),
            }
        }
        _ => here(out, path, ViolationKind::UnsupportedShape),
    }
    let optional: Vec<bool> = match shape {
        PartiqlShape::Static(st) => match st.ty() {
            Static::Struct(s) => s.fields().map(|f| f.is_optional()).collect(),
            _ => vec![],
        },
        _ => vec![],
    };
    for (nested, t) in nested_shapes(shape) {
        let len = path.len();
        match nested {
            Nested::AnyOf(i) => {
                let _ = write!(path, ".any_of[{i}]");
            }
            Nested::Field(i, name) => {
                let _ = write!(path, ".fields[{i}:{}]", name_text(name));
                if optional[i] {
                    push(out, path.clone(), ViolationKind::NoCanonicalForm);
                }
            }
            Nested::Element => path.push_str(".element"),
            Nested::Key => path.push_str(".key"),
            Nested::Value => path.push_str(".value"),
        }
        check_shape(t, path, out);
        path.truncate(len);
    }
}

#[cfg(test)]
mod tests {
    use super::ShapeEq;
    use partiql_types::{
        PartiqlNoIdShapeBuilder, PartiqlShape, Static, StructConstraint, StructField, StructType,
    };

    fn b() -> PartiqlNoIdShapeBuilder {
        PartiqlNoIdShapeBuilder::default()
    }

    fn int() -> PartiqlShape {
        b().new_static(Static::Int32)
    }

    fn row(name: &str, ty: PartiqlShape) -> PartiqlShape {
        b().new_row([StructField::new(name, ty)])
    }

    fn deep_row(depth: usize) -> PartiqlShape {
        (0..depth).fold(int(), |t, _| row("a", t))
    }

    /// The work (`ShapeEq` steps) to find `x` equal to `y`.
    fn steps(x: &PartiqlShape, y: &PartiqlShape) -> usize {
        let mut eq = ShapeEq::default();
        assert!(eq.shape(x, y));
        eq.steps
    }

    /// Doubling the input at most doubles the work, plus a little: quadratic work would
    /// quadruple it, and walking a subtree twice per level would triple it.
    fn assert_linear(small: usize, large: usize) {
        assert!(
            large <= 2 * small + small / 4,
            "work grew from {small} to {large} when the input doubled"
        );
    }

    /// A deep row, the row in a struct that is not a row, and the row in a union.
    #[test]
    fn deep_shapes_compare_in_linear_work() {
        let shapes = |d: usize| {
            let deep = deep_row(d);
            let in_struct = b().new_struct(StructType::new(
                [
                    StructConstraint::Open(false),
                    StructConstraint::Fields([StructField::new("w", deep.clone())].into()),
                ]
                .into(),
            ));
            let in_union = b().any_of([int(), deep.clone()]);
            [deep, in_struct, in_union]
        };
        for (x, y) in shapes(200).iter().zip(shapes(400).iter()) {
            assert_linear(steps(x, &x.clone()), steps(y, &y.clone()));
        }
    }

    /// A union and the field set of a struct that is not a row, against the same set reversed.
    #[test]
    fn wide_reordered_sets_compare_in_linear_work() {
        let shapes = |n: usize, reversed: bool| {
            let mut names: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
            if reversed {
                names.reverse();
            }
            let union = b().any_of(names.iter().map(|n| row(n, int())));
            let fields = b().new_struct(StructType::new(
                [
                    StructConstraint::Open(false),
                    StructConstraint::Fields(
                        names.iter().map(|n| StructField::new(n, int())).collect(),
                    ),
                ]
                .into(),
            ));
            [union, fields]
        };
        let small = shapes(1_000, false).into_iter().zip(shapes(1_000, true));
        let large = shapes(2_000, false).into_iter().zip(shapes(2_000, true));
        for ((x, x_rev), (y, y_rev)) in small.zip(large) {
            assert_linear(steps(&x, &x_rev), steps(&y, &y_rev));
        }
    }

    /// Unions nested in unions, with the two outer members swapped at every level on one side:
    /// `X(0) = INT`, `X(d) = <<X(d-1) | INT>> | <<X(d-1) | STRING>>`, whose size doubles with
    /// each level.
    #[test]
    fn nested_reordered_unions_compare_in_linear_work() {
        fn x(d: usize, swapped: bool) -> PartiqlShape {
            if d == 0 {
                return int();
            }
            let inner = x(d - 1, swapped);
            let a = b().new_bag_of(b().any_of([inner.clone(), int()]));
            let c = b().new_bag_of(b().any_of([inner, b().new_static(Static::String)]));
            if swapped {
                b().any_of([c, a])
            } else {
                b().any_of([a, c])
            }
        }
        assert_linear(
            steps(&x(9, false), &x(9, true)),
            steps(&x(10, false), &x(10, true)),
        );
    }
}
