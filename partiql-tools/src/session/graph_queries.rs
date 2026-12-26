//! Element tables whose rows come one by one from the rows of a stored table.
//!
//! [`RowQuery`] takes the query of such an element table apart: a scan of one table with filters
//! and projections, also nested, whose expressions read nothing but the row. It makes a query of it
//! that gives exactly one value for each row of the table, in order: the element table's columns,
//! or NULL for a row that a filter drops. So the row that a value comes from is known without a
//! question to the engine, and any range of rows can have a run of its own, on any thread.
//!
//! It takes only the operators and expressions that it names. It leaves every other query, and one
//! that some later version adds, to the engine.

use std::ops::Range;
use std::sync::Arc;

use partiql_logical::{
    BindingsOp, CallName, DBRef, ElementTableDef, Filter, IsTypeExpr, JsonExpr, Lit, LogicalPlan,
    PathComponent, Pattern, ProjectValue, Scan, SearchedCase, SubQueryExpr, TupleExpr, Type,
    ValueExpr, VarRefType,
};
use partiql_value::{BindingsName, DateTime, Tuple, Value};
use partiql_vm::PartiQLVM;

use crate::catalog::{RowBlock, RowsCatalog};
use crate::session::property_graph::compile;
use crate::session::value::row_to_value_within;

/// The attribute with a nested query's row, in the value that stands for the row.
const ROW: &str = "r";

/// The query of an element table as one value for each stored row.
pub(super) struct RowQuery {
    /// The one table that it reads.
    pub(super) table: BindingsName<'static>,
    /// Whether the whole row, the first of the element table's columns, is the stored row. The
    /// query does not give that column then.
    pub(super) stored_row: bool,
    /// How many columns the element table has.
    columns: usize,
    plan: LogicalPlan<BindingsOp>,
}

impl RowQuery {
    pub(super) fn new(def: &ElementTableDef) -> Option<Self> {
        let Level {
            from,
            row,
            filters,
            output: Output::Columns(mut columns),
        } = Level::new(&def.rows)?
        else {
            return None;
        };
        let count = columns.len();
        let table = table_of(&from)?.clone();
        let is_row = columns
            .first()
            .is_some_and(|(_, expr)| *expr == local(&row));
        let stored_row = is_row && matches!(from, ValueExpr::DBRef(_));
        if stored_row {
            columns.remove(0);
        }
        let output = tuple(columns);
        Some(RowQuery {
            table,
            stored_row,
            columns: count,
            plan: one_for_each_row(from, row, filters, output, true),
        })
    }

    /// Whether the columns can depend on the date. `None` if the engine cannot run the query on the
    /// table named `table`.
    pub(super) fn reads_today(&self, table: &str, now: &DateTime) -> Option<bool> {
        let empty = RowsCatalog::new(table, &Arc::default(), 0..0);
        let (compiled, _) = compile(&self.plan, &empty, now).ok()?;
        Some(compiled.reads_today())
    }

    /// Calls `visit` with the element table's columns for each of `rows`, in order, and with `None`
    /// for a row that a filter drops. A column that is MISSING, and the whole row if it is
    /// [`Self::stored_row`], is MISSING there. `None` if the engine has an error, if a value has no
    /// PartiQL value or takes more than `room` bytes, or once `visit` gives `None`.
    pub(super) fn run(
        &self,
        table: &str,
        (block, rows): (&Arc<RowBlock>, Range<usize>),
        now: &DateTime,
        room: usize,
        mut visit: impl FnMut(Option<Vec<Value>>) -> Option<()>,
    ) -> Option<()> {
        let mut left = rows.len();
        let catalog = RowsCatalog::new(table, block, rows);
        let (compiled, context) = compile(&self.plan, &catalog, now).ok()?;
        let mut vm = PartiQLVM::new(compiled, &context).ok()?;
        let shape = vm.shape().clone();
        let partiql_vm::ExecutionResult::Query(mut results) = vm.execute().ok()?;
        while let Some(row) = results.next() {
            left = left.checked_sub(1)?;
            let row = row_to_value_within(&row.ok()?, &shape, &mut Some(room)).ok()?;
            match row {
                Value::Null => visit(None)?,
                Value::Tuple(row) => visit(Some(self.columns(*row)?))?,
                _ => return None,
            }
        }
        (left == 0).then_some(())
    }

    fn columns(&self, row: Tuple) -> Option<Vec<Value>> {
        let mut values = vec![Value::Missing; self.columns];
        for (name, value) in row.into_pairs() {
            let at = name.strip_prefix('c')?.parse::<usize>().ok()?;
            *values.get_mut(at)? = value;
        }
        Some(values)
    }
}

/// The variable `name`.
fn local(name: &str) -> ValueExpr {
    let name = BindingsName::CaseInsensitive(name.to_string().into());
    ValueExpr::VarRef(name, VarRefType::Local)
}

fn tuple(fields: Vec<(String, ValueExpr)>) -> ValueExpr {
    let (names, values) = fields.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
    let name = |name| ValueExpr::Lit(Box::new(Lit::String(name)));
    let mut tuple = TupleExpr::new();
    tuple.attrs = names.into_iter().map(name).collect();
    tuple.values = values;
    ValueExpr::TupleExpr(tuple)
}

/// The table that a scan of `from` reads, in the end.
fn table_of(from: &ValueExpr) -> Option<&BindingsName<'static>> {
    match from {
        ValueExpr::DBRef(DBRef { path, .. }) => match path.as_slice() {
            [table] => Some(table),
            _ => None,
        },
        ValueExpr::SubQueryExpr(query) => match query.plan.operators().first()? {
            BindingsOp::Scan(scan) => table_of(&scan.expr),
            _ => None,
        },
        _ => None,
    }
}

/// The query of `from AS row` that gives `output` for a row that `filters` keep, and NULL for
/// another. A subquery's plan has no sink.
fn one_for_each_row(
    from: ValueExpr,
    row: String,
    filters: Vec<ValueExpr>,
    output: ValueExpr,
    with_sink: bool,
) -> LogicalPlan<BindingsOp> {
    // One in the other, so that a filter is not evaluated for a row that one before it drops
    let kept = |output, filter| {
        ValueExpr::SearchedCase(SearchedCase {
            cases: vec![(Box::new(filter), Box::new(output))],
            default: None,
        })
    };
    let expr = filters.into_iter().rev().fold(output, kept);
    let mut plan = LogicalPlan::new();
    let scan = plan.add_operator(BindingsOp::Scan(Scan {
        expr: from,
        as_key: row,
        at_key: None,
    }));
    let project = plan.add_operator(BindingsOp::ProjectValue(ProjectValue { expr }));
    plan.add_flow(scan, project);
    if with_sink {
        let sink = plan.add_operator(BindingsOp::Sink);
        plan.add_flow(project, sink);
    }
    plan
}

/// What a query gives for a row.
enum Output {
    Columns(Vec<(String, ValueExpr)>),
    Value(ValueExpr),
}

/// A query of one table, where each row gives at most one.
struct Level {
    /// The table, or a query with one value for each row of it.
    from: ValueExpr,
    /// The variable with the row in `filters` and `output`.
    row: String,
    /// In the order in which they see a row.
    filters: Vec<ValueExpr>,
    output: Output,
}

impl Level {
    fn new(plan: &LogicalPlan<BindingsOp>) -> Option<Self> {
        // The plan of a subquery has no sink
        let (BindingsOp::Sink, operators) = plan.operators().split_last()? else {
            return Self::of(plan, plan.operators());
        };
        Self::of(plan, operators)
    }

    /// That of `operators`, all of `plan` but its sink.
    fn of(plan: &LogicalPlan<BindingsOp>, operators: &[BindingsOp]) -> Option<Self> {
        let [BindingsOp::Scan(scan), filters @ .., output] = operators else {
            return None;
        };
        let line = plan
            .flows()
            .iter()
            .enumerate()
            .all(|(at, (from, to, branch))| {
                from.index() == at + 1 && to.index() == at + 2 && *branch == 0
            });
        if !line || plan.flows().len() + 1 != plan.operators().len() || scan.at_key.is_some() {
            return None;
        }
        let mut level = match &scan.expr {
            ValueExpr::DBRef(_) => Level {
                from: scan.expr.clone(),
                row: scan.as_key.clone(),
                filters: vec![],
                output: Output::Value(local(&scan.as_key)),
            },
            ValueExpr::SubQueryExpr(query) => Level::new(&query.plan)?.nested(&scan.as_key),
            _ => return None,
        };
        let Output::Value(row) = level.output else {
            return None;
        };
        let read = |expr: &ValueExpr| {
            let mut expr = expr.clone();
            read_row(&mut expr, &scan.as_key, &row)?;
            Some(expr)
        };
        for filter in filters {
            let BindingsOp::Filter(Filter { expr }) = filter else {
                return None;
            };
            level.filters.push(read(expr)?);
        }
        level.output = match output {
            BindingsOp::Project(project) => {
                let columns = project.exprs.iter();
                let columns = columns.map(|(name, expr)| Some((name.clone(), read(expr)?)));
                Output::Columns(columns.collect::<Option<_>>()?)
            }
            BindingsOp::ProjectValue(project) => Output::Value(read(&project.expr)?),
            // For a row that is not a tuple this differs. Such a row is an error of the graph,
            // which the engine finds
            BindingsOp::ProjectAll(_) => Output::Value(row),
            _ => return None,
        };
        Some(level)
    }

    /// This as the start of a query that reads its rows as `name`. The value of the result is the
    /// row.
    fn nested(self, name: &str) -> Self {
        let output = match self.output {
            Output::Value(row) if row == local(&self.row) => {
                return Level {
                    output: Output::Value(row),
                    ..self
                }
            }
            Output::Value(value) => value,
            Output::Columns(columns) => tuple(columns),
        };
        // The outer query names the row any number of times, so its value is made once, here
        let output = tuple(vec![(ROW.to_string(), output)]);
        let plan = one_for_each_row(self.from, self.row, self.filters, output, false);
        let is_kept = ValueExpr::IsTypeExpr(IsTypeExpr {
            not: true,
            expr: Box::new(local(name)),
            is_type: Type::NullType,
        });
        let row = PathComponent::Key(BindingsName::CaseSensitive(ROW.into()));
        Level {
            from: ValueExpr::SubQueryExpr(SubQueryExpr { plan }),
            row: name.to_string(),
            filters: vec![is_kept],
            output: Output::Value(ValueExpr::Path(Box::new(local(name)), vec![row])),
        }
    }
}

/// Puts `row` in the place of the variable `name` in `expr`. `None` if the value of `expr` could
/// depend on anything but the row and the day.
fn read_row(mut expr: &mut ValueExpr, name: &str, row: &ValueExpr) -> Option<()> {
    let read = |expr: &mut ValueExpr| read_row(expr, name, row);
    // A long chain nests to the left
    while let ValueExpr::BinaryExpr(_, left, right) = expr {
        read(right)?;
        expr = left;
    }
    let all = |exprs: &mut Vec<ValueExpr>| exprs.iter_mut().try_for_each(read);
    let cases = |cases: &mut Vec<(Box<ValueExpr>, Box<ValueExpr>)>,
                 default: &mut Option<Box<ValueExpr>>| {
        for (when, then) in cases {
            read(when)?;
            read(then)?;
        }
        default.as_deref_mut().map_or(Some(()), read)
    };
    match expr {
        ValueExpr::VarRef(BindingsName::CaseInsensitive(variable), VarRefType::Local)
            if **variable == *name =>
        {
            *expr = row.clone();
        }
        ValueExpr::Lit(_) => {}
        ValueExpr::UnExpr(_, of) => read(of)?,
        ValueExpr::Path(of, steps) => {
            read(of)?;
            for step in steps {
                match step {
                    PathComponent::Key(_) | PathComponent::Index(_) => {}
                    PathComponent::KeyExpr(of) | PathComponent::IndexExpr(of) => read(of)?,
                    _ => return None,
                }
            }
        }
        ValueExpr::TupleExpr(tuple) => {
            all(&mut tuple.attrs)?;
            all(&mut tuple.values)?;
        }
        ValueExpr::ListExpr(list) => all(&mut list.elements)?,
        ValueExpr::BagExpr(bag) => all(&mut bag.elements)?,
        ValueExpr::BetweenExpr(between) => {
            read(&mut between.value)?;
            read(&mut between.from)?;
            read(&mut between.to)?;
        }
        ValueExpr::OverlapsExpr(overlaps) => {
            read(&mut overlaps.lhs)?;
            read(&mut overlaps.rhs)?;
        }
        ValueExpr::PatternMatchExpr(like) => {
            read(&mut like.value)?;
            match &mut like.pattern {
                Pattern::Like(_) => {}
                Pattern::LikeNonStringNonLiteral(like) => {
                    read(&mut like.pattern)?;
                    read(&mut like.escape)?;
                }
                _ => return None,
            }
        }
        ValueExpr::SimpleCase(case) => {
            read(&mut case.expr)?;
            cases(&mut case.cases, &mut case.default)?;
        }
        ValueExpr::SearchedCase(case) => cases(&mut case.cases, &mut case.default)?,
        ValueExpr::IsTypeExpr(is) => read(&mut is.expr)?,
        ValueExpr::CastExpr(cast) => read(&mut cast.expr)?,
        ValueExpr::NullIfExpr(null_if) => {
            read(&mut null_if.lhs)?;
            read(&mut null_if.rhs)?;
        }
        ValueExpr::CoalesceExpr(coalesce) => all(&mut coalesce.elements)?,
        ValueExpr::Call(call) if reads_only_arguments(&call.name) => all(&mut call.arguments)?,
        ValueExpr::Json(json) => {
            let api = match json {
                JsonExpr::Parse(parse) => return read(&mut parse.input),
                JsonExpr::Value(value) => &mut value.api,
                JsonExpr::Query(query) => &mut query.api,
                JsonExpr::Exists(exists) => &mut exists.api,
                _ => return None,
            };
            read(&mut api.input)?;
            for passing in &mut api.passing {
                read(&mut passing.value)?;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Whether nothing but its arguments decides what the function `name` gives.
fn reads_only_arguments(name: &CallName) -> bool {
    match name {
        CallName::Lower
        | CallName::Upper
        | CallName::CharLength
        | CallName::OctetLength
        | CallName::BitLength
        | CallName::LTrim
        | CallName::BTrim
        | CallName::RTrim
        | CallName::Substring
        | CallName::Position
        | CallName::Overlay
        | CallName::Exists
        | CallName::Abs
        | CallName::Mod
        | CallName::Cardinality
        | CallName::ExtractYear
        | CallName::ExtractMonth
        | CallName::ExtractDay
        | CallName::ExtractHour
        | CallName::ExtractMinute
        | CallName::ExtractSecond
        | CallName::ExtractTimezoneHour
        | CallName::ExtractTimezoneMinute
        | CallName::CollAvg(_)
        | CallName::CollCount(_)
        | CallName::CollMax(_)
        | CallName::CollMin(_)
        | CallName::CollSum(_)
        | CallName::CollAny(_)
        | CallName::CollEvery(_) => true,
        // One that a program adds can read anything. The others take a query
        _ => false,
    }
}
