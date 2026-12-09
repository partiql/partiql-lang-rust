//! The rewriter's defaults rebuild a plan unchanged; a pass changes only what it overrides.
mod common;

use common::*;
use partiql_ir::rewrite::walk_rex as rewrite_rex;
use partiql_ir::visit::walk_rex;
use partiql_ir::{render_shape, Plan, Rewriter, Rex, RexOp, Visitor};
use partiql_types::PartiqlShape;
use partiql_value::Value;

struct Identity;
impl Rewriter for Identity {}

fn assert_identity(plan: Plan) {
    let out = Identity.rewrite_plan(plan.clone());
    assert_eq!(out, plan);
    // `PartialEq` on shapes ignores `TypeParams`; `Debug` and the dump do not.
    assert_eq!(format!("{out:?}"), format!("{plan:?}"));
    assert_eq!(out.dump(), plan.dump());
}

#[test]
fn identity_round_trip_select_from_t() {
    assert_identity(select_from_t());
}

#[test]
fn identity_round_trip_every_node() {
    assert_identity(every_node());
}

/// Collects every attached shape, in walk order.
#[derive(Default)]
struct VisitShapes(Vec<String>);
impl Visitor for VisitShapes {
    fn visit_shape(&mut self, shape: &PartiqlShape) {
        self.0.push(render_shape(shape));
    }
}

#[derive(Default)]
struct RewriteShapes(Vec<String>);
impl Rewriter for RewriteShapes {
    fn rewrite_shape(&mut self, shape: PartiqlShape) -> PartiqlShape {
        self.0.push(render_shape(&shape));
        shape
    }
}

/// The visitor and the rewriter reach the same shape slots in the same order.
#[test]
fn visitor_and_rewriter_see_the_same_shapes() {
    let plan = every_node();
    let mut v = VisitShapes::default();
    v.visit_plan(&plan);
    let mut r = RewriteShapes::default();
    r.rewrite_plan(plan);
    assert_eq!(v.0, r.0);
    assert!(v.0.len() > 100, "{} shapes", v.0.len());
}

/// A pass that overrides one node kind changes only those nodes.
struct BumpInts;
impl Rewriter for BumpInts {
    fn rewrite_rex(&mut self, rex: Rex) -> Rex {
        match rex.op() {
            RexOp::Lit {
                value: Value::Integer(i),
                ..
            } => Rex::lit(rex.ty().clone(), Value::from(i + 100)),
            _ => rewrite_rex(self, rex),
        }
    }
}

#[derive(Default)]
struct Ints(Vec<i64>);
impl Visitor for Ints {
    fn visit_rex(&mut self, rex: &Rex) {
        if let RexOp::Lit {
            value: Value::Integer(i),
            ..
        } = rex.op()
        {
            self.0.push(*i);
        }
        walk_rex(self, rex)
    }
}

#[test]
fn a_pass_changes_only_the_nodes_it_overrides() {
    let plan = every_node();
    let mut before = Ints::default();
    before.visit_plan(&plan);
    let out = BumpInts.rewrite_plan(plan.clone());
    let mut after = Ints::default();
    after.visit_plan(&out);
    assert!(!before.0.is_empty());
    assert_eq!(
        after.0,
        before.0.iter().map(|i| i + 100).collect::<Vec<_>>()
    );
    // Undoing the change gives back the input.
    struct Unbump;
    impl Rewriter for Unbump {
        fn rewrite_rex(&mut self, rex: Rex) -> Rex {
            match rex.op() {
                RexOp::Lit {
                    value: Value::Integer(i),
                    ..
                } => Rex::lit(rex.ty().clone(), Value::from(i - 100)),
                _ => rewrite_rex(self, rex),
            }
        }
    }
    assert_eq!(Unbump.rewrite_plan(out), plan);
}

/// A pass that replaces variables with non-variables leaves an EXCLUDE path's variable in
/// place, retyped only (see `walk_exclusion`): the path stays well-formed, though the binding it
/// names may be gone; such a pass overrides `rewrite_exclusion` to fix it.
#[test]
fn passes_replacing_variables_leave_exclusions_well_formed() {
    use partiql_ir::{Exclusion, Rel};
    struct InlineVars;
    impl Rewriter for InlineVars {
        fn rewrite_rex(&mut self, rex: Rex) -> Rex {
            match rex.op() {
                RexOp::Var { .. } => int_lit(1),
                _ => rewrite_rex(self, rex),
            }
        }
    }
    let ex = Exclusion::new(
        dynamic(),
        0,
        0,
        vec![partiql_ir::ExclusionItem::struct_symbol("a", vec![])],
    )
    .unwrap();
    let scan = Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let plan = Plan::query(Rex::select(
        bag(dynamic()),
        Rel::exclude(rel_type(&[("t", dynamic())]), scan, vec![ex.clone()]),
        Rex::var(dynamic(), 0, 0),
    ));
    let out = InlineVars.rewrite_plan(plan);
    let dump = out.dump();
    assert!(
        dump.contains("var: RexVar :: Dynamic {scope: 0, offset: 0}"),
        "{dump}"
    );
}

/// A pass that renumbers variables in `rewrite_rex` moves an `EXCLUDE` path's variable too.
#[test]
fn passes_renumbering_variables_move_exclusion_variables() {
    use partiql_ir::{Exclusion, Rel};
    struct Renumber;
    impl Rewriter for Renumber {
        fn rewrite_rex(&mut self, rex: Rex) -> Rex {
            match rex.op() {
                RexOp::Var { scope, offset, .. } => Rex::var(rex.ty().clone(), *scope, offset + 5),
                _ => rewrite_rex(self, rex),
            }
        }
    }
    let ex = Exclusion::new(
        dynamic(),
        0,
        0,
        vec![partiql_ir::ExclusionItem::struct_symbol("a", vec![])],
    )
    .unwrap();
    let scan = Rel::scan(
        rel_type(&[("t", dynamic())]),
        Rex::table(
            bag(dynamic()),
            partiql_ir::QualifiedName::new("d", Vec::<String>::new(), "T"),
        ),
    );
    let plan = Plan::query(Rex::select(
        bag(dynamic()),
        Rel::exclude(rel_type(&[("t", dynamic())]), scan, vec![ex]),
        Rex::var(dynamic(), 0, 0),
    ));
    let dump = Renumber.rewrite_plan(plan).dump();
    assert!(
        dump.contains("var: RexVar :: Dynamic {scope: 0, offset: 5}"),
        "{dump}"
    );
}

/// The default rewriter keeps each set operation's `OUTER` flag; equality sees the flag.
#[test]
fn identity_round_trip_outer_set_operations() {
    assert_identity(outer_set_ops(true));
    assert_identity(outer_set_ops(false));
    assert_ne!(outer_set_ops(true), outer_set_ops(false));
}

/// A pass that rewrites the sides of an `OUTER` set operation keeps its flags.
#[test]
fn rewriting_the_sides_keeps_outer() {
    struct Renamed;
    impl Rewriter for Renamed {
        fn rewrite_rex(&mut self, rex: Rex) -> Rex {
            match rex.op() {
                RexOp::Table { .. } => Rex::table(
                    rex.ty().clone(),
                    partiql_ir::QualifiedName::new("default", ["s"], "U"),
                ),
                _ => rewrite_rex(self, rex),
            }
        }
    }
    let out = Renamed.rewrite_plan(outer_set_ops(true));
    let dump = out.dump();
    assert_eq!(dump.matches("outer: true").count(), 3, "{dump}");
    assert_eq!(dump.matches("\"U\"").count(), 4, "{dump}");
    assert_eq!(
        out.dump(),
        outer_set_ops(true).dump().replace("\"T\"", "\"U\"")
    );
}

/// `Rel::union` and its siblings build the non-`OUTER` form, `Rel::outer_union` and its siblings
/// the `OUTER` form, each keeping `all`.
#[test]
fn constructors_set_outer_and_keep_all() {
    use partiql_ir::{Rel, RelOp};
    let t = t_row();
    let t_rel = || rel_type(&[("t", t.clone())]);
    let scan = || {
        Rel::scan(
            t_rel(),
            Rex::table(
                bag(t.clone()),
                partiql_ir::QualifiedName::new("default", ["s"], "T"),
            ),
        )
    };
    let flags = |r: &Rel| match r.op() {
        RelOp::Union { all, outer, .. }
        | RelOp::Intersect { all, outer, .. }
        | RelOp::Except { all, outer, .. } => (*all, *outer),
        _ => panic!("not a set operation"),
    };
    for all in [false, true] {
        assert_eq!(
            flags(&Rel::union(t_rel(), scan(), scan(), all)),
            (all, false)
        );
        assert_eq!(
            flags(&Rel::intersect(t_rel(), scan(), scan(), all)),
            (all, false)
        );
        assert_eq!(
            flags(&Rel::except(t_rel(), scan(), scan(), all)),
            (all, false)
        );
        assert_eq!(
            flags(&Rel::outer_union(t_rel(), scan(), scan(), all)),
            (all, true)
        );
        assert_eq!(
            flags(&Rel::outer_intersect(t_rel(), scan(), scan(), all)),
            (all, true)
        );
        assert_eq!(
            flags(&Rel::outer_except(t_rel(), scan(), scan(), all)),
            (all, true)
        );
    }
}
