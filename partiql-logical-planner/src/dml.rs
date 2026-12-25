//! The targets of `DELETE` and `UPDATE` (SQL:2023 §14.9, §14.14).

use partiql_ast::ast::{self, Expr, PathStep};
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_logical::{UpdateStep, UpdateTarget};
use partiql_value::BindingsName;

use crate::lower::{symprim_to_binding, Result};

/// The table `dml` changes, and the item that names it with its alias. `statement` names the
/// statement in an error.
pub(crate) fn dml_target<'a>(
    statement: &str,
    dml: &'a ast::Dml,
) -> std::result::Result<(BindingsName<'static>, &'a ast::FromLet), AstTransformationError> {
    let target = match &dml.from_clause {
        _ if dml.returning.is_some() => Err(not_yet(format!("{statement} with RETURNING"))),
        Some(ast::FromClause {
            source: ast::FromSource::FromLet(target),
        }) => match &*target.node.expr {
            Expr::VarRef(name) => {
                symprim_to_binding(&name.node.name).map(|name| (name, &target.node))
            }
            _ => Err(not_yet(format!(
                "{statement} target other than a bare table name"
            ))),
        },
        _ => Err(not_yet(format!("{statement} of more than one table"))),
    };
    target.map_err(|e| AstTransformationError { errors: vec![e] })
}

/// The targets of an UPDATE's assignments. No two of them may change the same value
/// (§14.15 SR 8), nor may one change a value inside another's.
pub(crate) fn lower_targets(assignments: &[ast::Assignment]) -> Result<Vec<UpdateTarget>> {
    let mut targets: Vec<UpdateTarget> = Vec::with_capacity(assignments.len());
    for assignment in assignments {
        let target = lower_target(&assignment.target)?;
        if let Some(other) = targets.iter().find(|other| overlap(other, &target)) {
            return Err(AstTransformError::InvalidDml(format!(
                "the SET targets {other} and {target} overlap"
            )));
        }
        targets.push(target);
    }
    Ok(targets)
}

fn lower_target(target: &Expr) -> Result<UpdateTarget> {
    let (root, steps) = match target {
        Expr::Path(path) => (&*path.node.root, path.node.steps.as_slice()),
        root => (root, [].as_slice()),
    };
    let Expr::VarRef(root) = root else {
        return Err(not_yet("a SET target that is not an attribute".to_string()));
    };
    Ok(UpdateTarget {
        attribute: symprim_to_binding(&root.node.name)?,
        steps: steps.iter().map(lower_step).collect::<Result<_>>()?,
    })
}

fn lower_step(step: &PathStep) -> Result<UpdateStep> {
    match step {
        PathStep::PathProject(step) => {
            if let Expr::VarRef(name) = &*step.index {
                return Ok(UpdateStep::Key(symprim_to_binding(&name.node.name)?));
            }
        }
        PathStep::PathIndex(step) => {
            if let Expr::Lit(lit) = &*step.index {
                match &lit.node {
                    ast::Lit::Int64Lit(n) if *n >= 0 => return Ok(UpdateStep::Index(*n as u64)),
                    ast::Lit::CharStringLit(name) => {
                        let name = BindingsName::CaseSensitive(name.clone().into());
                        return Ok(UpdateStep::Key(name));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Err(AstTransformError::InvalidDml(
        "a step of a SET target is a name, a string or a whole number that is not negative"
            .to_string(),
    ))
}

/// Whether one of the targets is, or is inside, the other for some row. Names that differ only in
/// case may be the same attribute when one of them is not quoted.
fn overlap(a: &UpdateTarget, b: &UpdateTarget) -> bool {
    let same = |a: &UpdateStep, b: &UpdateStep| match (a, b) {
        (UpdateStep::Key(a), UpdateStep::Key(b)) => same_name(a, b),
        (UpdateStep::Index(a), UpdateStep::Index(b)) => a == b,
        // One of the two fails, whatever the value is
        _ => false,
    };
    same_name(&a.attribute, &b.attribute) && a.steps.iter().zip(&b.steps).all(|(a, b)| same(a, b))
}

fn same_name(a: &BindingsName<'_>, b: &BindingsName<'_>) -> bool {
    match (a, b) {
        (BindingsName::CaseSensitive(a), BindingsName::CaseSensitive(b)) => a == b,
        _ => name_text(a).to_lowercase() == name_text(b).to_lowercase(),
    }
}

fn name_text<'a>(name: &'a BindingsName<'_>) -> &'a str {
    match name {
        BindingsName::CaseSensitive(s) | BindingsName::CaseInsensitive(s) => s,
        _ => "",
    }
}

fn not_yet(what: String) -> AstTransformError {
    AstTransformError::NotYetImplemented(what)
}
