//! Negative controls: the comparator rejects a plan that differs from the reference in any
//! one compared respect. Each control edits the golden record, builds the edited plan, and
//! compares it with the unedited record; it is applied to every record it fits, and every
//! application must be caught.

mod common;

use std::collections::BTreeSet;

use partiql_conformance_typing::compare::{self, Output};
use partiql_conformance_typing::golden::{self, Golden, Location, Problem, Record};
use partiql_conformance_typing::ir;
use serde_json::{json, Value as J};

fn golden() -> Golden {
    golden::load().expect("data loads")
}

fn planned(g: &Golden) -> impl Iterator<Item = &Record> {
    g.typer
        .iter()
        .chain(&g.fixtures)
        .filter(|r| r.status.has_plan() && ir::build_plan(r).is_ok())
}

/// Applies `edit` to a copy of each planned record (`false`: it does not fit) and checks that
/// the edited plan is told apart from the original. Returns how many records it was applied to.
fn control(name: &str, edit: impl Fn(&mut J) -> bool) -> usize {
    let g = golden();
    let mut applied = 0;
    for r in planned(&g) {
        let mut raw = r.raw.clone();
        if !edit(&mut raw) {
            continue;
        }
        let edited = Record { raw, ..r.clone() };
        let plan = match ir::build_plan(&edited) {
            Ok(p) => p,
            Err(e) => panic!("{name} on {}: edited record does not build: {e}", r.id),
        };
        applied += 1;
        if compare::plan_tree(r, &partiql_ir::tree(&plan)).is_ok() {
            panic!("{name} on {}: not caught", r.id);
        }
    }
    assert!(applied > 0, "{name}: fits no record");
    applied
}

/// Visits every plan node, depth first; `f` returns `true` to stop.
fn first_node(n: &mut J, f: &mut dyn FnMut(&mut J) -> bool) -> bool {
    if f(n) {
        return true;
    }
    if let Some(c) = n.get_mut("c").and_then(J::as_array_mut) {
        for child in c {
            if first_node(&mut child[1], f) {
                return true;
            }
        }
    }
    false
}

fn edit_node(raw: &mut J, f: &mut dyn FnMut(&mut J) -> bool) -> bool {
    first_node(&mut raw["plan"], f)
}

/// The `types` entries the plan uses, directly or nested in another used entry: node types,
/// relation field types and type attributes. Not a literal value's own type (`value.t`), which
/// only says how to read the value: partiql-ir keeps the value and the node's type. (A
/// record's table may hold entries only those use; editing one changes no plan.)
fn used_types(raw: &J) -> BTreeSet<usize> {
    fn walk(n: &J, rel_types: &[J], out: &mut BTreeSet<usize>) {
        let kind = n["k"].as_str().unwrap_or_default();
        if let Some(t) = n.get("t").and_then(J::as_u64) {
            if kind.starts_with("Rel") && !kind.contains('.') {
                for f in rel_types[t as usize]["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    out.insert(f[1].as_u64().expect("field type") as usize);
                }
            } else {
                out.insert(t as usize);
            }
        }
        if let Some(a) = n.get("a").and_then(J::as_object) {
            for (k, v) in a {
                match k.as_str() {
                    "target" | "returns" | "key_type" | "value_type" => {
                        out.insert(v.as_u64().expect("type") as usize);
                    }
                    "params" => out.extend(
                        v.as_array()
                            .into_iter()
                            .flatten()
                            .map(|p| p.as_u64().expect("type") as usize),
                    ),
                    _ => {}
                }
            }
        }
        for c in n["c"].as_array().into_iter().flatten() {
            walk(&c[1], rel_types, out);
        }
    }
    let rel_types = raw["rel_types"].as_array().expect("rel_types");
    let types = raw["types"].as_array().expect("types");
    let mut out = BTreeSet::new();
    walk(&raw["plan"], rel_types, &mut out);
    // Entries refer only to earlier ones, so one pass from the top down closes the set.
    for i in (0..types.len()).rev() {
        if !out.contains(&i) {
            continue;
        }
        let t = &types[i];
        for k in ["element", "key", "value"] {
            if let Some(j) = t.get(k).and_then(J::as_u64) {
                out.insert(j as usize);
            }
        }
        for f in t.get("fields").and_then(J::as_array).into_iter().flatten() {
            out.insert(f[1].as_u64().expect("field type") as usize);
        }
    }
    out
}

/// Edits the first used type entry (see [`used_types`]) that `f` accepts.
fn edit_type(raw: &mut J, f: impl Fn(&mut J) -> bool) -> bool {
    let used = used_types(raw);
    raw["types"].as_array_mut().is_some_and(|ts| {
        ts.iter_mut()
            .enumerate()
            .any(|(i, t)| used.contains(&i) && f(t))
    })
}

#[test]
fn rejects_a_dropped_unspecified_precision_flag() {
    common::with_big_stack(rejects_a_dropped_unspecified_precision_flag_body);
}

fn rejects_a_dropped_unspecified_precision_flag_body() {
    control("drop UNSPECIFIED_PRECISION", |raw| {
        edit_type(raw, |t| {
            t.get_mut("metas")
                .and_then(J::as_object_mut)
                .is_some_and(|m| m.remove("UNSPECIFIED_PRECISION").is_some())
        })
    });
}

#[test]
fn rejects_another_querys_plan() {
    common::with_big_stack(rejects_another_querys_plan_body);
}

fn rejects_another_querys_plan_body() {
    let g = golden();
    let rs: Vec<&Record> = planned(&g).collect();
    let mut applied = 0;
    for w in rs.windows(2) {
        let (a, b) = (w[0], w[1]);
        // Some neighbours have the same plan (`x = 1 AND 1` and `1 AND x = 1` both plan to
        // an error); they are not a control.
        if a.raw["plan"] == b.raw["plan"] {
            continue;
        }
        let plan = ir::build_plan(b).expect("builds");
        applied += 1;
        assert!(
            compare::plan_tree(a, &partiql_ir::tree(&plan)).is_err(),
            "{}'s plan accepted for {}",
            b.id,
            a.id
        );
    }
    assert!(applied > 600, "{applied}");
}

#[test]
fn rejects_swapped_join_sides() {
    common::with_big_stack(rejects_swapped_join_sides_body);
}

fn rejects_swapped_join_sides_body() {
    control("swap join sides", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RelJoin" {
                return false;
            }
            let c = n["c"].as_array_mut().expect("children");
            let l = c.iter().position(|x| x[0] == "left").expect("left");
            let r = c.iter().position(|x| x[0] == "right").expect("right");
            if c[l][1] == c[r][1] {
                return false;
            }
            let left = c[l][1].take();
            c[l][1] = c[r][1].take();
            c[r][1] = left;
            true
        })
    });
}

#[test]
fn rejects_a_wrong_variable_offset() {
    common::with_big_stack(rejects_a_wrong_variable_offset_body);
}

fn rejects_a_wrong_variable_offset_body() {
    control("var offset + 1", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RexVar" {
                return false;
            }
            let o = n["a"]["offset"].as_u64().expect("offset");
            n["a"]["offset"] = json!(o + 1);
            true
        })
    });
}

#[test]
fn rejects_a_different_overload() {
    common::with_big_stack(rejects_a_different_overload_body);
}

fn rejects_a_different_overload_body() {
    control("other parameter type", |raw| {
        let types = raw["types"].as_array().expect("types").clone();
        edit_node(raw, &mut |n| {
            if n["k"] != "RoutineRef" {
                return false;
            }
            let Some(p0) = n["a"]["params"].get(0).and_then(J::as_u64) else {
                return false;
            };
            let want = ir::canonical_record_type(&types, p0 as usize).expect("type");
            // Another entry of the table with a different canonical type.
            let other = (0..types.len())
                .find(|&i| ir::canonical_record_type(&types, i).is_ok_and(|t| t != want));
            match other {
                Some(i) => {
                    n["a"]["params"][0] = json!(i);
                    true
                }
                None => false,
            }
        })
    });
}

#[test]
fn rejects_a_struct_for_a_row() {
    common::with_big_stack(rejects_a_struct_for_a_row_body);
}

fn rejects_a_struct_for_a_row_body() {
    control("ROW as STRUCT", |raw| {
        edit_type(raw, |t| {
            if t["code"] != "ROW" {
                return false;
            }
            t["code"] = json!("STRUCT");
            t.as_object_mut().expect("entry").remove("fields");
            true
        })
    });
}

#[test]
fn rejects_reordered_row_fields() {
    common::with_big_stack(rejects_reordered_row_fields_body);
}

fn rejects_reordered_row_fields_body() {
    control("reverse ROW fields", |raw| {
        edit_type(raw, |t| {
            let Some(f) = t.get_mut("fields").and_then(J::as_array_mut) else {
                return false;
            };
            let before = f.clone();
            f.reverse();
            *f != before
        })
    });
}

#[test]
fn rejects_a_missing_child() {
    common::with_big_stack(rejects_a_missing_child_body);
}

fn rejects_a_missing_child_body() {
    control("drop the last argument", |raw| {
        edit_node(raw, &mut |n| {
            let Some(c) = n.get_mut("c").and_then(J::as_array_mut) else {
                return false;
            };
            match c.last() {
                Some(last) if last[0].as_str().is_some_and(|r| r.starts_with("args[")) => {
                    c.pop();
                    true
                }
                _ => false,
            }
        })
    });
}

#[test]
fn rejects_a_decimal_off_by_one() {
    common::with_big_stack(rejects_a_decimal_off_by_one_body);
}

fn rejects_a_decimal_off_by_one_body() {
    control("DECIMAL precision + 1", |raw| {
        edit_type(raw, |t| {
            if t["code"] != "DECIMAL" {
                return false;
            }
            let p = t["precision"].as_u64().expect("precision");
            if p >= 38 {
                return false;
            }
            t["precision"] = json!(p + 1);
            true
        })
    });
    control("DECIMAL scale + 1", |raw| {
        edit_type(raw, |t| {
            if t["code"] != "DECIMAL" {
                return false;
            }
            let (p, s) = (t["precision"].as_u64(), t["scale"].as_u64());
            match (p, s) {
                (Some(p), Some(s)) if s < p => {
                    t["scale"] = json!(s + 1);
                    true
                }
                _ => false,
            }
        })
    });
}

#[test]
fn rejects_a_changed_literal_or_name() {
    common::with_big_stack(rejects_a_changed_literal_or_name_body);
}

fn rejects_a_changed_literal_or_name_body() {
    control("integer literal + 1", |raw| {
        let types = raw["types"].as_array().expect("types").clone();
        edit_node(raw, &mut |n| {
            if n["k"] != "RexLit" {
                return false;
            }
            let v = &mut n["a"]["value"];
            let code = v["t"]
                .as_u64()
                .and_then(|t| types[t as usize]["code"].as_str());
            if code != Some("INTEGER") || !v["v"].is_string() {
                return false;
            }
            let i: i64 = v["v"].as_str().expect("v").parse().expect("int");
            v["v"] = json!((i + 1).to_string());
            true
        })
    });
    control("path symbol", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RexPathSymbol" {
                return false;
            }
            n["a"]["symbol"] = json!("placeholder_symbol");
            true
        })
    });
    control("table name", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RexTable" {
                return false;
            }
            n["a"]["table"] = json!(["placeholder_table"]);
            true
        })
    });
}

fn problem(sev: &str, line: u64, offset: u64) -> Problem {
    Problem {
        code: "VAR_REF_NOT_FOUND".into(),
        severity: sev.into(),
        kind: "SEMANTIC".into(),
        location: Some(Location {
            line,
            offset,
            length: 1,
        }),
    }
}

#[test]
fn problems_compare_on_code_severity_and_location() {
    common::with_big_stack(problems_compare_on_code_severity_and_location_body);
}

fn problems_compare_on_code_severity_and_location_body() {
    let want = vec![problem("ERROR", 1, 8)];
    assert!(compare::problems(&want, &want).is_ok());
    // Kind is not compared, and order does not matter.
    let mut other_kind = want.clone();
    other_kind[0].kind = "SYNTAX".into();
    assert!(compare::problems(&want, &other_kind).is_ok());
    let two = vec![problem("ERROR", 1, 8), problem("WARNING", 2, 3)];
    let swapped = vec![two[1].clone(), two[0].clone()];
    assert!(compare::problems(&two, &swapped).is_ok());
    // Each of these differs.
    assert!(compare::problems(&want, &[problem("WARNING", 1, 8)]).is_err());
    assert!(compare::problems(&want, &[problem("ERROR", 2, 8)]).is_err());
    assert!(compare::problems(&want, &[problem("ERROR", 1, 9)]).is_err());
    let mut code = want.clone();
    code[0].code = "UNDEFINED_CAST".into();
    assert!(compare::problems(&want, &code).is_err());
    let mut no_loc = want.clone();
    no_loc[0].location = None;
    assert!(compare::problems(&want, &no_loc).is_err());
    assert!(compare::problems(&want, &[]).is_err());
    assert!(compare::problems(&[], &want).is_err());
    assert!(compare::problems(&want, &[want[0].clone(), want[0].clone()]).is_err());
}

/// On real records: the reference output passes; one problem dropped, or the plan dropped or
/// added, fails.
#[test]
fn outputs_are_rejected_for_a_missing_problem_or_plan() {
    common::with_big_stack(outputs_are_rejected_for_a_missing_problem_or_plan_body);
}

fn outputs_are_rejected_for_a_missing_problem_or_plan_body() {
    let g = golden();
    let mut applied = 0;
    for r in g.typer.iter().chain(&g.fixtures) {
        let plan = match r.status.has_plan() {
            true => match ir::build_plan(r) {
                Ok(p) => Some(p),
                Err(_) => continue,
            },
            false => None,
        };
        let good = Output {
            plan: plan.clone(),
            problems: r.problems.clone(),
        };
        assert!(compare::output(r, &good).is_ok(), "{}", r.id);
        if !r.problems.is_empty() {
            let mut fewer = good.clone();
            fewer.problems.pop();
            assert!(compare::output(r, &fewer).is_err(), "{}", r.id);
            applied += 1;
        }
        let flipped = Output {
            plan: match plan {
                Some(_) => None,
                None => Some(ir::build_plan(&g.typer[1]).expect("builds")),
            },
            problems: r.problems.clone(),
        };
        assert!(compare::output(r, &flipped).is_err(), "{}", r.id);
    }
    assert!(applied > 50, "{applied}");
}

#[test]
fn rejects_a_dropped_routine_parameter() {
    common::with_big_stack(rejects_a_dropped_routine_parameter_body);
}

fn rejects_a_dropped_routine_parameter_body() {
    control("drop the last routine parameter", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RoutineRef" {
                return false;
            }
            n["a"]["params"]
                .as_array_mut()
                .is_some_and(|p| p.pop().is_some())
        })
    });
}

#[test]
fn rejects_an_optional_row_field() {
    common::with_big_stack(rejects_an_optional_row_field_body);
}

fn rejects_an_optional_row_field_body() {
    use partiql_types::{PartiqlNoIdShapeBuilder, Static, StructField, StructType, TypeParams};
    let mut b = PartiqlNoIdShapeBuilder::default();
    let int = b.new_static_with_params(Static::Int32, TypeParams::default());
    let row = |f: StructField, b: &mut PartiqlNoIdShapeBuilder| {
        b.new_static_with_params(
            Static::Struct(StructType::new_row([f])),
            TypeParams::default(),
        )
    };
    let required = row(StructField::new("a", int.clone()), &mut b);
    let optional = row(StructField::new_optional("a", int), &mut b);
    assert_ne!(
        ir::canonical_shape(&required),
        ir::canonical_shape(&optional)
    );
}

/// A NULL in place of a literal partiql-value cannot hold passes only the round trip's
/// comparison, never a producer's.
#[test]
fn a_substituted_literal_passes_only_the_round_trip() {
    common::with_big_stack(a_substituted_literal_passes_only_the_round_trip_body);
}

fn a_substituted_literal_passes_only_the_round_trip_body() {
    let g = golden();
    let mut applied = 0;
    for r in g
        .typer
        .iter()
        .chain(&g.fixtures)
        .filter(|r| r.status.has_plan())
    {
        let Ok((plan, subs)) = ir::build_plan_substituting(r) else {
            continue;
        };
        if subs.is_empty() {
            continue;
        }
        applied += 1;
        let tree = partiql_ir::tree(&plan);
        assert!(
            compare::plan_tree_with_substitutes(r, &tree).is_ok(),
            "{}",
            r.id
        );
        assert!(compare::plan_tree(r, &tree).is_err(), "{}", r.id);
        let out = Output {
            plan: Some(plan.clone()),
            problems: r.problems.clone(),
        };
        assert!(compare::output(r, &out).is_err(), "{}", r.id);
    }
    assert!(applied > 0);
}

#[test]
fn rejects_a_flipped_relation_order() {
    common::with_big_stack(rejects_a_flipped_relation_order_body);
}

fn rejects_a_flipped_relation_order_body() {
    control("flip a relation's ordered flag", |raw| {
        let mut used = BTreeSet::new();
        first_node(&mut raw["plan"].clone(), &mut |n| {
            let kind = n["k"].as_str().unwrap_or_default();
            if kind.starts_with("Rel") && !kind.contains('.') {
                if let Some(t) = n.get("t").and_then(J::as_u64) {
                    used.insert(t as usize);
                }
            }
            false
        });
        let Some(&i) = used.iter().next() else {
            return false;
        };
        let o = raw["rel_types"][i]["ordered"].as_bool().expect("ordered");
        raw["rel_types"][i]["ordered"] = json!(!o);
        true
    });
}

/// What a dispatch candidate's record leaves out (catalog, path, return type) is not
/// compared: a typer that fills them in still matches. Its name and parameters still are.
#[test]
fn dispatch_candidates_compare_on_what_the_record_holds() {
    common::with_big_stack(dispatch_candidates_compare_on_what_the_record_holds_body);
}

fn dispatch_candidates_compare_on_what_the_record_holds_body() {
    let g = golden();
    let mut applied = 0;
    for r in planned(&g) {
        let mut raw = r.raw.clone();
        let mut changed = false;
        first_node(&mut raw["plan"], &mut |n| {
            if n["k"] == "RexDispatch" {
                for c in n["c"].as_array_mut().into_iter().flatten() {
                    if !c[0].as_str().is_some_and(|r| r.starts_with("functions[")) {
                        continue;
                    }
                    let f = &mut c[1];
                    let a = f.get_mut("a").and_then(J::as_object_mut);
                    if let Some(a) = a.filter(|a| !a.contains_key("catalog")) {
                        let name = a["name"].clone();
                        a.insert("catalog".into(), json!("placeholder_catalog"));
                        a.insert("path".into(), json!(["placeholder_ns", name]));
                        // Return type: the record's first type, whatever it is.
                        a.insert("returns".into(), json!(0));
                        changed = true;
                    }
                }
            }
            false
        });
        if !changed || raw["types"].as_array().is_none_or(Vec::is_empty) {
            continue;
        }
        let filled = Record { raw, ..r.clone() };
        let plan = ir::build_plan(&filled).expect("builds");
        applied += 1;
        let tree = partiql_ir::tree(&plan);
        assert!(
            compare::plan_tree(r, &tree).is_ok(),
            "{}: {:?}",
            r.id,
            compare::plan_tree(r, &tree)
        );
        // The candidate's name is still compared.
        let mut renamed = filled.raw.clone();
        first_node(&mut renamed["plan"], &mut |n| {
            if n["k"] != "RexDispatch" {
                return false;
            }
            let c = n["c"]
                .as_array_mut()
                .expect("children")
                .iter_mut()
                .find(|c| c[0] == "functions[0]")
                .expect("a candidate");
            let c = &mut c[1];
            c["a"]["name"] = json!("placeholder_routine");
            c["a"]["path"] = json!(["placeholder_ns", "placeholder_routine"]);
            true
        });
        let renamed = Record {
            raw: renamed,
            ..r.clone()
        };
        let plan = ir::build_plan(&renamed).expect("builds");
        assert!(
            compare::plan_tree(r, &partiql_ir::tree(&plan)).is_err(),
            "{}",
            r.id
        );
    }
    assert!(applied > 50, "{applied}");
}

/// The planner details that a shared full-plan check would leave out are still checked here,
/// wherever the record holds them.
#[test]
fn rejects_an_operator_without_its_internal_prefix() {
    common::with_big_stack(rejects_an_operator_without_its_internal_prefix_body);
}

fn rejects_an_operator_without_its_internal_prefix_body() {
    control("strip the operator name prefix", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RoutineRef" {
                return false;
            }
            let Some(name) = n["a"]["name"].as_str() else {
                return false;
            };
            let Some(bare) = name.strip_prefix('\u{fdef}') else {
                return false;
            };
            let bare = bare.to_string();
            n["a"]["name"] = json!(bare);
            if let Some(p) = n["a"].get_mut("path").and_then(J::as_array_mut) {
                if let Some(last) = p.last_mut() {
                    *last = json!(bare);
                }
            }
            true
        })
    });
}

#[test]
fn rejects_a_star_projection_without_its_struct_check() {
    common::with_big_stack(rejects_a_star_projection_without_its_struct_check_body);
}

fn rejects_a_star_projection_without_its_struct_check_body() {
    // `SELECT *` plans each spread argument as CASE WHEN is_struct(v) THEN v ELSE {'_1': v}
    // END; a plan that spreads `v` directly differs.
    control("replace the CASE of a spread by its value", |raw| {
        edit_node(raw, &mut |n| {
            if n["k"] != "RexSpread" {
                return false;
            }
            let Some(c) = n["c"].as_array_mut() else {
                return false;
            };
            let Some(arg) = c.iter_mut().find(|c| c[1]["k"] == "RexCase") else {
                return false;
            };
            let branch = arg[1]["c"]
                .as_array()
                .and_then(|b| b.iter().find(|x| x[0] == "branches[0]"))
                .map(|b| b[1].clone());
            let Some(result) = branch.and_then(|b| {
                b["c"]
                    .as_array()
                    .and_then(|r| r.iter().find(|x| x[0] == "result"))
                    .map(|x| x[1].clone())
            }) else {
                return false;
            };
            arg[1] = result;
            true
        })
    });
}

/// A produced table in another catalog than the one that holds it is rejected by the
/// runner's catalog check (the reference records no catalog, so the plan comparison cannot).
#[test]
fn rejects_a_table_in_the_wrong_catalog() {
    common::with_big_stack(rejects_a_table_in_the_wrong_catalog_body);
}

fn rejects_a_table_in_the_wrong_catalog_body() {
    use partiql_conformance_typing::{catalog, runner};
    let g = golden();
    let cats = runner::shared_catalogs(catalog::load().expect("catalogs"));
    let mut applied = 0;
    for r in planned(&g) {
        let plan = ir::build_plan_in(r, &cats).expect("builds");
        if let Err(e) = compare::table_catalogs(r, &plan, &cats) {
            panic!(
                "{}: the reference plan's tables fail the catalog check: {e}",
                r.id
            );
        }
        let mut wrong = r.clone();
        wrong.catalog = "placeholder_catalog".to_string();
        let mut moved = false;
        let plan = match ir::build_plan(&wrong) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let tree = partiql_ir::tree(&plan);
        fn has_table(n: &partiql_ir::TreeNode<'_>) -> bool {
            n.kind == "RexTable" || n.children.iter().any(|(_, c)| has_table(c))
        }
        if has_table(&tree) {
            moved = true;
        }
        if !moved {
            continue;
        }
        applied += 1;
        assert!(
            compare::table_catalogs(r, &plan, &cats).is_err(),
            "{}: a table in a catalog that does not hold it was accepted",
            r.id
        );
    }
    assert!(applied > 100, "{applied}");
}

/// Sets `outer` on the first set operation of a record's plan; `false` when it has none.
fn set_outer(raw: &mut J, outer: bool) -> bool {
    first_node(&mut raw["plan"], &mut |n| {
        let set_op = matches!(
            n["k"].as_str(),
            Some("RelUnion" | "RelIntersect" | "RelExcept")
        );
        if set_op {
            n["a"]["outer"] = json!(outer);
        }
        set_op
    })
}

/// A set operation's `OUTER` flag: a plan without it equals the record, also one that says
/// `outer: false`; a plan with it differs from the record without it, and equals a record with it.
#[test]
fn compares_a_set_operations_outer_flag() {
    common::with_big_stack(compares_a_set_operations_outer_flag_body);
}

fn compares_a_set_operations_outer_flag_body() {
    let g = golden();
    let mut applied = 0;
    for r in planned(&g) {
        let mut unset = r.raw.clone();
        if !set_outer(&mut unset, false) {
            continue;
        }
        applied += 1;
        let plan = ir::build_plan(r).expect("builds");
        let tree = partiql_ir::tree(&plan);
        assert!(compare::plan_tree(r, &tree).is_ok(), "{}", r.id);
        // An explicit `outer: false` is the same plan, and compares equal both ways.
        let unset = Record {
            raw: unset,
            ..r.clone()
        };
        assert_eq!(ir::build_plan(&unset).expect("builds"), plan, "{}", r.id);
        assert!(compare::plan_tree(&unset, &tree).is_ok(), "{}", r.id);
        // `outer: true` builds the OUTER form; it differs from the record without it.
        let mut set = r.raw.clone();
        set_outer(&mut set, true);
        let set = Record {
            raw: set,
            ..r.clone()
        };
        let outer_plan = ir::build_plan(&set).expect("builds");
        let outer_tree = partiql_ir::tree(&outer_plan);
        let diff = compare::plan_tree(r, &outer_tree).expect_err("outer differs");
        assert!(diff.contains("attribute outer"), "{}: {diff}", r.id);
        let diff = compare::plan_tree(&set, &tree).expect_err("outer differs");
        assert!(diff.contains("attribute outer"), "{}: {diff}", r.id);
        assert!(compare::plan_tree(&set, &outer_tree).is_ok(), "{}", r.id);
    }
    assert!(applied > 0, "no record has a set operation");
}

/// A record's `outer` that is not a boolean is malformed, not read as `false`.
#[test]
fn rejects_a_non_boolean_outer() {
    common::with_big_stack(rejects_a_non_boolean_outer_body);
}

fn rejects_a_non_boolean_outer_body() {
    let g = golden();
    let r = planned(&g)
        .find(|r| set_outer(&mut r.raw.clone(), false))
        .expect("a record with a set operation");
    let mut raw = r.raw.clone();
    first_node(&mut raw["plan"], &mut |n| {
        let set_op = matches!(
            n["k"].as_str(),
            Some("RelUnion" | "RelIntersect" | "RelExcept")
        );
        if set_op {
            n["a"]["outer"] = json!("yes");
        }
        set_op
    });
    let bad = Record { raw, ..r.clone() };
    let err = ir::build_plan(&bad)
        .expect_err("a non-boolean outer")
        .to_string();
    assert!(err.contains("outer: not a boolean"), "{}: {err}", r.id);
}

/// `outer` is compared on every node kind: a record's stray `outer: false` on a relation that is
/// not a set operation is reported, not taken as absent.
#[test]
fn rejects_outer_on_another_node_kind() {
    common::with_big_stack(rejects_outer_on_another_node_kind_body);
}

fn rejects_outer_on_another_node_kind_body() {
    let g = golden();
    let mut applied = 0;
    for r in planned(&g) {
        let mut raw = r.raw.clone();
        let edited = first_node(&mut raw["plan"], &mut |n| {
            let other = n["k"].as_str().is_some_and(|k| {
                k.starts_with("Rel") && !matches!(k, "RelUnion" | "RelIntersect" | "RelExcept")
            });
            if other {
                n["a"]["outer"] = json!(false);
            }
            other
        });
        if !edited {
            continue;
        }
        applied += 1;
        let plan = ir::build_plan(r).expect("builds");
        let stray = Record { raw, ..r.clone() };
        let diff = compare::plan_tree(&stray, &partiql_ir::tree(&plan)).expect_err("caught");
        assert!(diff.contains("attribute outer"), "{}: {diff}", r.id);
    }
    assert!(applied > 0);
}
