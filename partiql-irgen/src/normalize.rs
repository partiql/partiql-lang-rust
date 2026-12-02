//! Normalization rules applied while converting the AST: the names of FROM bindings and
//! SELECT items that the query does not name, and the shape `x.*` items have in the AST.

use partiql_ast::ast;

/// The name ("binder") an expression gets when the query gives it none: a variable's name, a
/// path's last symbol or string key, a `CAST`'s operand's binder, else `_<n>` with `n` from
/// `index`, which is called only in that last case. Names keep the case they are written in.
pub(crate) fn binder(expr: &ast::Expr, index: &mut dyn FnMut() -> usize) -> String {
    match expr {
        // A session attribute is named by its name in upper case.
        ast::Expr::VarRef(v) if is_session_attribute(&v.node) => v.node.name.value.to_uppercase(),
        ast::Expr::VarRef(v) => v.node.name.value.clone(),
        ast::Expr::Path(p) => match p.node.steps.last() {
            None => binder(&p.node.root, index),
            Some(ast::PathStep::PathProject(step)) => match &*step.index {
                ast::Expr::VarRef(v) => v.node.name.value.clone(),
                _ => column(index),
            },
            Some(ast::PathStep::PathIndex(step)) => match &*step.index {
                ast::Expr::Lit(l) => match &l.node {
                    ast::Lit::CharStringLit(s) | ast::Lit::NationalCharStringLit(s) => s.clone(),
                    _ => column(index),
                },
                _ => column(index),
            },
            Some(_) => column(index),
        },
        ast::Expr::Call(c) if is_cast(&c.node) => match c.node.args.first().map(|a| &a.node) {
            Some(ast::CallArg::Positional(e)) => binder(e, index),
            _ => column(index),
        },
        _ => column(index),
    }
}

fn column(index: &mut dyn FnMut() -> usize) -> String {
    format!("_{}", index())
}

fn is_cast(call: &ast::Call) -> bool {
    matches!(call.func_name.case, ast::CaseSensitivity::CaseInsensitive)
        && call.func_name.value.eq_ignore_ascii_case("cast")
}

/// A counter for the generated names of one SELECT list: `_1`, `_2`, ..., advanced only when a
/// name is generated.
pub(crate) fn select_item_counter() -> impl FnMut() -> usize {
    let mut next = 0;
    move || {
        next += 1;
        next
    }
}

/// The operand of a select-list item written `x.*` (`ProjectAll`, or a path whose last step is
/// `.*`), or `None` for an ordinary item.
pub(crate) fn star_operand(item: &ast::ProjectItem) -> Option<StarOperand<'_>> {
    match item {
        ast::ProjectItem::ProjectAll(all) => Some(StarOperand::Expr(&all.expr)),
        ast::ProjectItem::ProjectExpr(e) => match &*e.expr {
            ast::Expr::Path(p)
                if matches!(p.node.steps.last(), Some(ast::PathStep::PathUnpivot)) =>
            {
                let steps = &p.node.steps[..p.node.steps.len() - 1];
                if steps.is_empty() {
                    Some(StarOperand::Expr(&p.node.root))
                } else {
                    Some(StarOperand::Path(&p.node.root, steps))
                }
            }
            _ => None,
        },
        _ => None,
    }
}

/// The operand of `x.*`: an expression of the AST, or a path that is a prefix of one.
pub(crate) enum StarOperand<'a> {
    Expr(&'a ast::Expr),
    Path(&'a ast::Expr, &'a [ast::PathStep]),
}

/// Whether a variable reference is a session attribute (`CURRENT_USER`, `CURRENT_DATE`), which
/// the reference typing types as a call.
pub(crate) fn is_session_attribute(v: &ast::VarRef) -> bool {
    matches!(v.qualifier, ast::ScopeQualifier::Unqualified)
        && matches!(v.name.case, ast::CaseSensitivity::CaseInsensitive)
        && ["CURRENT_USER", "CURRENT_DATE"]
            .iter()
            .any(|n| v.name.value.eq_ignore_ascii_case(n))
}
