//! Typed relational operators (`Rel`).
//!
//! One [`RelOp`] variant per kind of relational operator: scan, iterate, unpivot, filter,
//! project, join, correlate, aggregate, distinct, sort, limit, offset, union, intersect,
//! except, EXCLUDE, window and WITH.

use crate::refs::RoutineRef;
use crate::rex::Rex;
use partiql_types::PartiqlShape;

/// A typed relational operator: an operator and the schema of the rows it produces.
///
/// Immutable: the fields are private and there are no setters (see [`Rex`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rel {
    ty: RelType,
    op: RelOp,
}

/// The schema of a [`Rel`]: its fields in order, and whether its rows are ordered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelType {
    fields: Vec<RelField>,
    ordered: bool,
}

impl RelType {
    pub fn new(fields: Vec<RelField>, ordered: bool) -> Self {
        RelType { fields, ordered }
    }

    pub fn fields(&self) -> &[RelField] {
        &self.fields
    }

    /// The number of fields.
    pub fn degree(&self) -> usize {
        self.fields.len()
    }

    pub fn is_ordered(&self) -> bool {
        self.ordered
    }

    pub fn into_parts(self) -> (Vec<RelField>, bool) {
        (self.fields, self.ordered)
    }
}

/// A named field of a [`RelType`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelField {
    name: String,
    ty: PartiqlShape,
}

impl RelField {
    pub fn new(name: impl Into<String>, ty: PartiqlShape) -> Self {
        RelField {
            name: name.into(),
            ty,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn ty(&self) -> &PartiqlShape {
        &self.ty
    }
    pub fn into_parts(self) -> (String, PartiqlShape) {
        (self.name, self.ty)
    }
}

/// The operator of a [`Rel`].
///
/// Variants are `#[non_exhaustive]` so that fields can be added; construct them through the
/// [`Rel`] constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelOp {
    /// `GROUP BY` and aggregation: `measures` then `groups`.
    #[non_exhaustive]
    Aggregate {
        input: Box<Rel>,
        measures: Vec<Measure>,
        groups: Vec<Rex>,
    },
    /// A lateral join: `right` may refer to `left`'s fields.
    #[non_exhaustive]
    Correlate {
        left: Box<Rel>,
        right: Box<Rel>,
        join_type: JoinType,
    },
    #[non_exhaustive]
    Distinct { input: Box<Rel> },
    /// `left EXCEPT [ALL] right`; `OUTER EXCEPT` when `outer`.
    #[non_exhaustive]
    Except {
        left: Box<Rel>,
        right: Box<Rel>,
        all: bool,
        outer: bool,
    },
    /// `EXCLUDE` paths.
    #[non_exhaustive]
    Exclude {
        input: Box<Rel>,
        exclusions: Vec<Exclusion>,
    },
    #[non_exhaustive]
    Filter { input: Box<Rel>, predicate: Rex },
    /// `left INTERSECT [ALL] right`; `OUTER INTERSECT` when `outer`.
    #[non_exhaustive]
    Intersect {
        left: Box<Rel>,
        right: Box<Rel>,
        all: bool,
        outer: bool,
    },
    /// Iterates a collection, binding each element (`FROM x AS v` over a non-table value).
    #[non_exhaustive]
    Iterate { rex: Rex },
    /// A join of `left` and `right` on `condition`. Whether `right` and `condition` see
    /// `left`'s fields as an outer scope is fixed with the typed planner (see
    /// [`crate::RexOp::Var`]).
    #[non_exhaustive]
    Join {
        left: Box<Rel>,
        right: Box<Rel>,
        condition: Rex,
        join_type: JoinType,
    },
    #[non_exhaustive]
    Limit { input: Box<Rel>, limit: Rex },
    #[non_exhaustive]
    Offset { input: Box<Rel>, offset: Rex },
    #[non_exhaustive]
    Project {
        input: Box<Rel>,
        projections: Vec<Rex>,
    },
    /// Scans a collection, binding each element.
    #[non_exhaustive]
    Scan { rex: Rex },
    #[non_exhaustive]
    Sort {
        input: Box<Rel>,
        collations: Vec<Collation>,
    },
    /// `left UNION [ALL] right`; `OUTER UNION` when `outer`.
    #[non_exhaustive]
    Union {
        left: Box<Rel>,
        right: Box<Rel>,
        all: bool,
        outer: bool,
    },
    /// `UNPIVOT`: binds each (value, key) of a struct.
    #[non_exhaustive]
    Unpivot { rex: Rex },
    /// EXPERIMENTAL: may change.
    ///
    /// Window functions over `input`, partitioned by `partitions` and sorted by `collations`;
    /// `bindings` name the functions' outputs; a typer may take them from the last field names
    /// of the input schema, so there can be fewer bindings than functions.
    #[non_exhaustive]
    Window {
        input: Box<Rel>,
        name: Option<String>,
        bindings: Vec<String>,
        functions: Vec<WindowFunction>,
        collations: Vec<Collation>,
        partitions: Vec<Rex>,
    },
    /// `WITH name AS (..), .. input`.
    ///
    /// A producer either inlines each reference to an element, so that no variable refers to the
    /// elements, or plans references as variables (the typed planner's `inline_with` option):
    /// the `RelWith` then opens a scope whose `offset` indexes `elements` (each binding typed as
    /// its element's query), seen by `input` and by each later element, not by itself or an
    /// earlier one, outside the scopes they open. The plan does not record which, so a consumer
    /// relies on its producer's setting.
    #[non_exhaustive]
    With {
        input: Box<Rel>,
        elements: Vec<WithElement>,
    },
}

/// The join type of [`RelOp::Join`] and [`RelOp::Correlate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
}

/// A sort key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collation {
    column: Rex,
    order: Order,
    nulls: Nulls,
}

impl Collation {
    pub fn new(column: Rex, order: Order, nulls: Nulls) -> Self {
        Collation {
            column,
            order,
            nulls,
        }
    }
    pub fn column(&self) -> &Rex {
        &self.column
    }
    pub fn order(&self) -> Order {
        self.order
    }
    pub fn nulls(&self) -> Nulls {
        self.nulls
    }
    pub fn into_parts(self) -> (Rex, Order, Nulls) {
        (self.column, self.order, self.nulls)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Order {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Nulls {
    First,
    Last,
}

/// An aggregation of [`RelOp::Aggregate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measure {
    agg: RoutineRef,
    args: Vec<Rex>,
    distinct: bool,
}

impl Measure {
    pub fn new(agg: RoutineRef, args: Vec<Rex>, distinct: bool) -> Self {
        Measure {
            agg,
            args,
            distinct,
        }
    }
    /// The resolved aggregation.
    pub fn agg(&self) -> &RoutineRef {
        &self.agg
    }
    pub fn args(&self) -> &[Rex] {
        &self.args
    }
    pub fn is_distinct(&self) -> bool {
        self.distinct
    }
    pub fn into_parts(self) -> (RoutineRef, Vec<Rex>, bool) {
        (self.agg, self.args, self.distinct)
    }
}

/// One `EXCLUDE` path: a variable and the steps below it.
///
/// The variable is always a [`crate::RexOp::Var`] and the path has at least one step: the
/// constructors enforce both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exclusion {
    var: Rex,
    items: Vec<ExclusionItem>,
}

/// An [`Exclusion`] could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ExclusionError {
    /// The path has no steps.
    EmptyPath,
    /// The variable is not a [`crate::RexOp::Var`].
    NotAVariable,
}

impl std::fmt::Display for ExclusionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExclusionError::EmptyPath => write!(f, "an EXCLUDE path needs at least one step"),
            ExclusionError::NotAVariable => write!(f, "an EXCLUDE path must start at a variable"),
        }
    }
}

impl std::error::Error for ExclusionError {}

impl Exclusion {
    /// The path `items` below the variable at `scope`/`offset` (see [`crate::RexOp::Var`]),
    /// typed `ty`; an error if `items` is empty.
    pub fn new(
        ty: PartiqlShape,
        scope: u32,
        offset: u32,
        items: Vec<ExclusionItem>,
    ) -> Result<Self, ExclusionError> {
        Exclusion::from_var(Rex::var(ty, scope, offset), items)
    }

    /// Like [`Exclusion::new`], from a variable expression (e.g. one taken apart with
    /// [`Exclusion::into_parts`]); an error if `var` is not a [`crate::RexOp::Var`] or `items`
    /// is empty.
    pub fn from_var(var: Rex, items: Vec<ExclusionItem>) -> Result<Self, ExclusionError> {
        if !matches!(var.op(), crate::RexOp::Var { .. }) {
            return Err(ExclusionError::NotAVariable);
        }
        if items.is_empty() {
            return Err(ExclusionError::EmptyPath);
        }
        Ok(Exclusion { var, items })
    }

    /// The variable the path starts at; always a [`crate::RexOp::Var`].
    pub fn var(&self) -> &Rex {
        &self.var
    }
    /// The path's steps; never empty.
    pub fn items(&self) -> &[ExclusionItem] {
        &self.items
    }
    pub fn into_parts(self) -> (Rex, Vec<ExclusionItem>) {
        (self.var, self.items)
    }
}

/// A step of an [`Exclusion`] path and the steps below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ExclusionItem {
    /// `[index]`
    #[non_exhaustive]
    CollIndex {
        index: i32,
        items: Vec<ExclusionItem>,
    },
    /// `[*]`
    #[non_exhaustive]
    CollWildcard { items: Vec<ExclusionItem> },
    /// `['key']` (case-sensitive)
    #[non_exhaustive]
    StructKey {
        key: String,
        items: Vec<ExclusionItem>,
    },
    /// `.symbol` (case-insensitive)
    #[non_exhaustive]
    StructSymbol {
        symbol: String,
        items: Vec<ExclusionItem>,
    },
    /// `.*`
    #[non_exhaustive]
    StructWildcard { items: Vec<ExclusionItem> },
}

impl ExclusionItem {
    pub fn coll_index(index: i32, items: Vec<ExclusionItem>) -> Self {
        ExclusionItem::CollIndex { index, items }
    }
    pub fn coll_wildcard(items: Vec<ExclusionItem>) -> Self {
        ExclusionItem::CollWildcard { items }
    }
    pub fn struct_key(key: impl Into<String>, items: Vec<ExclusionItem>) -> Self {
        ExclusionItem::StructKey {
            key: key.into(),
            items,
        }
    }
    pub fn struct_symbol(symbol: impl Into<String>, items: Vec<ExclusionItem>) -> Self {
        ExclusionItem::StructSymbol {
            symbol: symbol.into(),
            items,
        }
    }
    pub fn struct_wildcard(items: Vec<ExclusionItem>) -> Self {
        ExclusionItem::StructWildcard { items }
    }

    /// The steps below this one.
    pub fn items(&self) -> &[ExclusionItem] {
        match self {
            ExclusionItem::CollIndex { items, .. }
            | ExclusionItem::CollWildcard { items }
            | ExclusionItem::StructKey { items, .. }
            | ExclusionItem::StructSymbol { items, .. }
            | ExclusionItem::StructWildcard { items } => items,
        }
    }
}

/// EXPERIMENTAL: may change. A window function call of [`RelOp::Window`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowFunction {
    signature: WindowSignature,
    args: Vec<Rex>,
}

impl WindowFunction {
    pub fn new(signature: WindowSignature, args: Vec<Rex>) -> Self {
        WindowFunction { signature, args }
    }
    pub fn signature(&self) -> &WindowSignature {
        &self.signature
    }
    pub fn args(&self) -> &[Rex] {
        &self.args
    }
    pub fn into_parts(self) -> (WindowSignature, Vec<Rex>) {
        (self.signature, self.args)
    }
}

/// EXPERIMENTAL: may change. The signature of a [`WindowFunction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSignature {
    name: String,
    params: Vec<PartiqlShape>,
    returns: PartiqlShape,
    ignore_nulls: bool,
}

impl WindowSignature {
    pub fn new(
        name: impl Into<String>,
        params: Vec<PartiqlShape>,
        returns: PartiqlShape,
        ignore_nulls: bool,
    ) -> Self {
        WindowSignature {
            name: name.into(),
            params,
            returns,
            ignore_nulls,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn params(&self) -> &[PartiqlShape] {
        &self.params
    }
    pub fn returns(&self) -> &PartiqlShape {
        &self.returns
    }
    pub fn is_ignore_nulls(&self) -> bool {
        self.ignore_nulls
    }
    pub fn into_parts(self) -> (String, Vec<PartiqlShape>, PartiqlShape, bool) {
        (self.name, self.params, self.returns, self.ignore_nulls)
    }
}

/// A `name AS (representation)` element of [`RelOp::With`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithElement {
    name: String,
    representation: Rex,
}

impl WithElement {
    pub fn new(name: impl Into<String>, representation: Rex) -> Self {
        WithElement {
            name: name.into(),
            representation,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn representation(&self) -> &Rex {
        &self.representation
    }
    pub fn into_parts(self) -> (String, Rex) {
        (self.name, self.representation)
    }
}

fn boxed(rel: Rel) -> Box<Rel> {
    Box::new(rel)
}

impl Rel {
    /// Builds a `Rel` from a schema and an operator, e.g. the parts returned by
    /// [`Rel::into_parts`].
    pub fn from_parts(ty: RelType, op: RelOp) -> Self {
        Rel { ty, op }
    }

    /// The schema of the rows this operator produces.
    pub fn ty(&self) -> &RelType {
        &self.ty
    }

    pub fn op(&self) -> &RelOp {
        &self.op
    }

    /// Takes the operator apart, to build a changed copy with [`Rel::from_parts`].
    pub fn into_parts(self) -> (RelType, RelOp) {
        (self.ty, self.op)
    }

    pub fn aggregate(ty: RelType, input: Rel, measures: Vec<Measure>, groups: Vec<Rex>) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Aggregate {
                input: boxed(input),
                measures,
                groups,
            },
        )
    }

    pub fn correlate(ty: RelType, left: Rel, right: Rel, join_type: JoinType) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Correlate {
                left: boxed(left),
                right: boxed(right),
                join_type,
            },
        )
    }

    pub fn distinct(ty: RelType, input: Rel) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Distinct {
                input: boxed(input),
            },
        )
    }

    /// `left EXCEPT [ALL] right` (for `OUTER EXCEPT`, see [`Rel::outer_except`]).
    pub fn except(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Except {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: false,
            },
        )
    }

    /// `left OUTER EXCEPT [ALL] right`.
    pub fn outer_except(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Except {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: true,
            },
        )
    }

    pub fn exclude(ty: RelType, input: Rel, exclusions: Vec<Exclusion>) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Exclude {
                input: boxed(input),
                exclusions,
            },
        )
    }

    pub fn filter(ty: RelType, input: Rel, predicate: Rex) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Filter {
                input: boxed(input),
                predicate,
            },
        )
    }

    /// `left INTERSECT [ALL] right` (for `OUTER INTERSECT`, see [`Rel::outer_intersect`]).
    pub fn intersect(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Intersect {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: false,
            },
        )
    }

    /// `left OUTER INTERSECT [ALL] right`.
    pub fn outer_intersect(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Intersect {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: true,
            },
        )
    }

    pub fn iterate(ty: RelType, rex: Rex) -> Self {
        Rel::from_parts(ty, RelOp::Iterate { rex })
    }

    pub fn join(ty: RelType, left: Rel, right: Rel, condition: Rex, join_type: JoinType) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Join {
                left: boxed(left),
                right: boxed(right),
                condition,
                join_type,
            },
        )
    }

    pub fn limit(ty: RelType, input: Rel, limit: Rex) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Limit {
                input: boxed(input),
                limit,
            },
        )
    }

    pub fn offset(ty: RelType, input: Rel, offset: Rex) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Offset {
                input: boxed(input),
                offset,
            },
        )
    }

    pub fn project(ty: RelType, input: Rel, projections: Vec<Rex>) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Project {
                input: boxed(input),
                projections,
            },
        )
    }

    pub fn scan(ty: RelType, rex: Rex) -> Self {
        Rel::from_parts(ty, RelOp::Scan { rex })
    }

    pub fn sort(ty: RelType, input: Rel, collations: Vec<Collation>) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Sort {
                input: boxed(input),
                collations,
            },
        )
    }

    /// `left UNION [ALL] right` (for `OUTER UNION`, see [`Rel::outer_union`]).
    pub fn union(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Union {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: false,
            },
        )
    }

    /// `left OUTER UNION [ALL] right`.
    pub fn outer_union(ty: RelType, left: Rel, right: Rel, all: bool) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Union {
                left: boxed(left),
                right: boxed(right),
                all,
                outer: true,
            },
        )
    }

    pub fn unpivot(ty: RelType, rex: Rex) -> Self {
        Rel::from_parts(ty, RelOp::Unpivot { rex })
    }

    /// Arguments after the schema: name, input, bindings, functions, collations, partitions.
    pub fn window(
        ty: RelType,
        name: Option<String>,
        input: Rel,
        bindings: Vec<String>,
        functions: Vec<WindowFunction>,
        collations: Vec<Collation>,
        partitions: Vec<Rex>,
    ) -> Self {
        Rel::from_parts(
            ty,
            RelOp::Window {
                input: boxed(input),
                name,
                bindings,
                functions,
                collations,
                partitions,
            },
        )
    }

    pub fn with(ty: RelType, input: Rel, elements: Vec<WithElement>) -> Self {
        Rel::from_parts(
            ty,
            RelOp::With {
                input: boxed(input),
                elements,
            },
        )
    }
}
