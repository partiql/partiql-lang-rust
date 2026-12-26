//! Which joins of a FROM clause run as hash joins, and which conditions each of them evaluates.
//!
//! A hash join leaves out the pairs of rows for which its equality is not true. That gives the rows and errors of a
//! nested loop if no condition in front of the equality raises an error for such a pair. So each of them is
//! evaluated once, for its errors alone, where its rows are read:
//! - by the join, for a row of the side it keeps or of its other side;
//! - by an earlier join, whose result the join takes over: see [`JoinKeys::after`];
//! - in a pass over a source that joins the FROM clause later: see [`JoinKeys::later`].
//!
//! A comparison of two sources fails only if one of its sides does, or cannot be compared at all. Its sides are
//! then evaluated apart, each as `side = side`.
//!
//! The sources are numbered in the order of the loops. The join `level` adds source `level` to those before it,
//! which are the side it keeps.

use crate::expr::{Comparison, Expr};
use std::mem::replace;
use std::ops::RangeInclusive;

/// A condition of an `AND`, which reads no value of a query.
pub(crate) struct Condition {
    pub(crate) expr: Expr,
    /// The sources that it reads, `None` for none. If it is a comparison of two sources whose sides are evaluated
    /// apart, those that each side reads.
    pub(crate) reads: Vec<Option<RangeInclusive<usize>>>,
}

/// Where a part of a condition is evaluated for the join of a level.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Kept,
    Other,
    /// In a pass over this source, which joins later.
    Later(usize),
}

/// How a join finds its pairs.
pub(crate) struct JoinKeys {
    pub(crate) kept: Side,
    pub(crate) other: Side,
    /// The equality has conditions after it.
    pub(crate) nulls_go_on: bool,
    /// The join before this one whose conditions, and those of the joins it comes after, raised no error for a
    /// row that this join may look up.
    pub(crate) after: Option<usize>,
    /// The sources whose [`JoinPlan::sources`] conditions must raise no error for any row.
    pub(crate) later: Vec<usize>,
}

/// One side of [`JoinKeys`].
pub(crate) struct Side {
    /// The conditions, evaluated for their errors.
    pub(crate) checks: Vec<Expr>,
    /// Its side of the equality.
    pub(crate) key: Expr,
}

/// By source: the join that adds it, if that is a hash join, and the conditions to evaluate in a pass over it.
#[derive(Default)]
pub(crate) struct JoinPlan {
    pub(crate) joins: Vec<Option<JoinKeys>>,
    pub(crate) sources: Vec<Vec<Expr>>,
}

impl Condition {
    /// Where part `part` is evaluated for the join `level`. `None` if it reads both sides of the join, or more than
    /// one source that comes later.
    fn place(&self, part: usize, level: usize) -> Option<Place> {
        Some(match &self.reads[part] {
            None => Place::Kept,
            Some(reads) if *reads.end() < level => Place::Kept,
            Some(reads) if reads.start() < reads.end() => return None,
            Some(reads) if *reads.end() == level => Place::Other,
            Some(reads) => Place::Later(*reads.end()),
        })
    }

    fn is_apart(&self, level: usize) -> bool {
        (0..self.reads.len()).all(|part| self.place(part, level).is_some())
    }

    /// The two sides of an equality that joins source `level` to those before it.
    fn keys(&self, level: usize) -> Option<(&Expr, &Expr)> {
        let Expr::Compare(Comparison::Eq, a, b) = &self.expr else {
            return None;
        };
        let [Some(reads_a), Some(reads_b)] = &self.reads[..] else {
            return None;
        };
        let only = level..=level;
        match (*reads_a.end() < level, *reads_b.end() < level) {
            (true, false) if *reads_b == only => Some((a, b)),
            (false, true) if *reads_a == only => Some((b, a)),
            _ => None,
        }
    }

    /// An expression that raises an error if part `part` makes the condition raise one.
    fn check(&self, part: usize) -> Expr {
        match &self.expr {
            Expr::Compare(_, a, b) if self.reads.len() == 2 => {
                let side = if part == 0 { a } else { b };
                Expr::Compare(Comparison::Eq, side.clone(), side.clone())
            }
            whole => whole.clone(),
        }
    }
}

/// Plan the joins of the sources in `may_join`, by `conditions`: the first of the `count` conditions of an `AND`.
pub(crate) fn plan_joins(conditions: &[Condition], count: usize, may_join: &[bool]) -> JoinPlan {
    let mut plan = JoinPlan::default();
    plan.joins.resize_with(may_join.len(), || None);
    plan.sources.resize_with(may_join.len(), Vec::new);
    // The parts that some join so far evaluates or takes over, and those that a pass over a source does
    let mut joined = vec![[false; 2]; conditions.len()];
    let mut passed = vec![[false; 2]; conditions.len()];
    let mut last = None;
    for level in (1..may_join.len()).filter(|&level| may_join[level]) {
        let usable = conditions.iter().take_while(|c| c.is_apart(level));
        let mut keys = usable.map(|c| c.keys(level)).enumerate();
        let key = keys.find_map(|(at, keys)| Some((at, keys?)));
        let Some((at, (kept_key, other_key))) = key else {
            continue;
        };
        let (mut kept, mut other, mut later) = (vec![], vec![], vec![]);
        let (mut adds, mut takes_over) = (false, false);
        for (i, condition) in conditions[..at].iter().enumerate() {
            let parts = 0..condition.reads.len();
            takes_over |= parts.clone().any(|part| joined[i][part]);
            let place = |part| condition.place(part, level).expect("a part of one side");
            let mut todo: Vec<(usize, Place)> = parts
                .filter(|&part| !joined[i][part])
                .map(|part| (part, place(part)))
                .collect();
            for &(part, place) in &todo {
                if let Place::Later(source) = place {
                    if !later.contains(&source) {
                        later.push(source);
                    }
                } else {
                    joined[i][part] = true;
                    adds = true;
                }
            }
            todo.retain(|&(part, place)| {
                !matches!(place, Place::Later(_)) || !replace(&mut passed[i][part], true)
            });
            // One evaluation of the condition does for two parts with the same rows
            let is_whole = todo.len() == 2 && todo[0].1 == todo[1].1;
            todo.truncate(if is_whole { 1 } else { todo.len() });
            for (part, place) in todo {
                let check = match is_whole {
                    true => condition.expr.clone(),
                    false => condition.check(part),
                };
                match place {
                    Place::Kept => kept.push(check),
                    Place::Other => other.push(check),
                    Place::Later(source) => plan.sources[source].push(check),
                }
            }
        }
        let after = last.filter(|_| adds || takes_over);
        if adds {
            last = Some(level);
        }
        plan.joins[level] = Some(JoinKeys {
            kept: Side {
                checks: kept,
                key: kept_key.clone(),
            },
            other: Side {
                checks: other,
                key: other_key.clone(),
            },
            nulls_go_on: at + 1 < count,
            after,
            later,
        });
    }
    plan
}
