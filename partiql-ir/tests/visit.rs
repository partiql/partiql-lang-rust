//! The test plan uses every node kind, and the visitor reaches every node of it.
mod common;

use common::*;
use partiql_ir::visit::{walk_rel, walk_rex};
use partiql_ir::{tree, Rel, Rex, TreeNode, Visitor};
use std::collections::BTreeSet;

fn kinds<'a>(n: &TreeNode<'a>, out: &mut BTreeSet<&'static str>) {
    out.insert(n.kind);
    n.children.iter().for_each(|(_, c)| kinds(c, out));
}

/// The plan's 18 relational operator and 26 expression kinds.
const PLAN_NODES: [&str; 44] = [
    "RelAggregate",
    "RelCorrelate",
    "RelDistinct",
    "RelExcept",
    "RelExclude",
    "RelFilter",
    "RelIntersect",
    "RelIterate",
    "RelJoin",
    "RelLimit",
    "RelOffset",
    "RelProject",
    "RelScan",
    "RelSort",
    "RelUnion",
    "RelUnpivot",
    "RelWindow",
    "RelWith",
    "RexArray",
    "RexBag",
    "RexCall",
    "RexCase",
    "RexCast",
    "RexCoalesce",
    "RexDispatch",
    "RexError",
    "RexLit",
    "RexMap",
    "RexMapDynamic",
    "RexNullIf",
    "RexPathIndex",
    "RexPathKey",
    "RexPathSymbol",
    "RexPivot",
    "RexSelect",
    "RexSpread",
    "RexStruct",
    "RexSubquery",
    "RexSubqueryComp",
    "RexSubqueryIn",
    "RexSubqueryTest",
    "RexTable",
    "RexTableRef",
    "RexVar",
];

#[test]
fn every_node_plan_covers_the_node_set() {
    let plan = every_node();
    let mut seen = BTreeSet::new();
    kinds(&tree(&plan), &mut seen);
    let missing: Vec<_> = PLAN_NODES.iter().filter(|k| !seen.contains(*k)).collect();
    assert!(missing.is_empty(), "missing {missing:?}");
    let extra: Vec<_> = seen
        .iter()
        .filter(|k| (k.starts_with("Rex") || k.starts_with("Rel")) && !k.contains('.'))
        .filter(|k| !PLAN_NODES.contains(k))
        .collect();
    assert!(extra.is_empty(), "not a plan node {extra:?}");
}

fn count_sources(n: &TreeNode<'_>) -> usize {
    usize::from(n.source.is_some())
        + n.children
            .iter()
            .map(|(_, c)| count_sources(c))
            .sum::<usize>()
}

#[derive(Default)]
struct Count(usize);
impl Visitor for Count {
    fn visit_rex(&mut self, rex: &Rex) {
        self.0 += 1;
        walk_rex(self, rex)
    }
    fn visit_rel(&mut self, rel: &Rel) {
        self.0 += 1;
        walk_rel(self, rel)
    }
}

#[test]
fn visitor_reaches_every_rex_and_rel() {
    let plan = every_node();
    let mut c = Count::default();
    c.visit_plan(&plan);
    assert_eq!(c.0, count_sources(&tree(&plan)));
}

/// The visitor reaches both sides of `OUTER` set operations: 3 set operations, 4 scans, their
/// 4 tables, the `SELECT VALUE` and its variable.
#[test]
fn visitor_reaches_both_sides_of_outer_set_operations() {
    let plan = outer_set_ops(true);
    let mut c = Count::default();
    c.visit_plan(&plan);
    assert_eq!(c.0, count_sources(&tree(&plan)));
    assert_eq!(c.0, 13);
}
