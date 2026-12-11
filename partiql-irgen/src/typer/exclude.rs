//! `EXCLUDE`: paths removed from the types of a query block's bindings.
//!
//! As in the reference typing results:
//! - each path starts at a binding of the rows the projection reads; the paths of one binding
//!   form one exclusion, merged into a tree (equal steps share their node), and a path that ends
//!   where another continues removes the longer one (`t.a, t.a.b` is `t.a`);
//! - on a `ROW`, a symbol step (`.a`) matches the fields of that name ignoring case, a key step
//!   (`."a"`, `['a']`) the fields of exactly that name, a struct wildcard (`.*`) every field; a
//!   last step removes what it matches, an inner step applies the rest of the path to it;
//! - on an `ARRAY` or `BAG`, a collection wildcard (`[*]`) applies the rest of the path to the
//!   element type, and removes nothing when it is the last step; an index (`[n]`) changes no
//!   type;
//! - a path that matches nothing (a missing field; a struct step on a value that is neither a
//!   `ROW` nor `DYNAMIC` or `VARIANT`, an open `STRUCT` included; a collection step on one that
//!   is neither a collection nor `DYNAMIC` or `VARIANT`) reports
//!   [`ProblemCode::InvalidExcludePath`] and changes no type; a path that reaches a `DYNAMIC` or
//!   `VARIANT` value matches, following the reference typer's rule (no reference result
//!   exercises it), and changes no type either; a path whose variable is no binding, or names several, also
//!   reports [`ProblemCode::VarRefNotFound`], and is left out;
//! - each exclusion's variable is typed as the result of the enclosing `SELECT` (see
//!   [`Typer::retype_exclusions`]); in a set operation's side, which is no `SELECT` of its own,
//!   as the result of the `SELECT` over the set operation, following the reference typer's rule
//!   (no reference result has EXCLUDE there).

use partiql_catalog::typed::equals_ignore_case;
use partiql_ir::{Exclusion, ExclusionItem, Rel as IrRel, RelField, RelOp as IrRelOp, RelType};
use partiql_types::{PartiqlShape, ShapeKind, StructField};

use super::{clip, shapes, var_not_found_message, TypedRel, Typer};
use crate::internal::{ExcludePath, ExcludeStep, Rel};
use crate::problems::ProblemCode;

/// A node of an exclusion's tree: a step, and the steps below it (none when the step is the
/// last of a path, which removes what it matches).
struct Node {
    step: ExcludeStep,
    last: bool,
    children: Vec<Node>,
}

impl Typer<'_> {
    /// `EXCLUDE paths` over `input`.
    pub(super) fn exclude(
        &mut self,
        input: &Rel,
        paths: &[ExcludePath],
        outer: &super::scope::Scopes,
    ) -> TypedRel {
        let input = self.rel(input, outer);
        let (fields, ordered) = input.rel.ty().clone().into_parts();
        // The paths of each binding, in the order of the bindings' first paths.
        let mut trees: Vec<(usize, Vec<Node>)> = Vec::new();
        for path in paths {
            // The lookup scans the bindings, each comparison up to the name's length.
            let units = lookup_units(fields.len(), path.root.text().len(), path.steps.len());
            if !self.charge(units) {
                break;
            }
            let found: Vec<usize> = fields
                .iter()
                .enumerate()
                .filter(|(_, f)| path.root.matches(f.name()))
                .map(|(i, _)| i)
                .collect();
            let [offset] = found.as_slice() else {
                self.report(
                    ProblemCode::InvalidExcludePath,
                    format!(
                        "EXCLUDE {}: no such variable, or ambiguous",
                        path_text(path)
                    ),
                );
                // A variable that names several bindings reports this code too, as any variable
                // does (see `ProblemCode::VarRefNotFound`). The path is dropped: the plan has no
                // exclusion for it.
                self.report(
                    ProblemCode::VarRefNotFound,
                    var_not_found_message(
                        &path.root.to_string(),
                        &clip(
                            &fields
                                .iter()
                                .map(|f| f.name())
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                    ),
                );
                continue;
            };
            if path.steps.is_empty() {
                self.report(
                    ProblemCode::NotImplemented,
                    "not implemented yet: an EXCLUDE path without steps",
                );
                continue;
            }
            if !self.valid(fields[*offset].ty(), &path.steps) {
                self.report(
                    ProblemCode::InvalidExcludePath,
                    format!("EXCLUDE {} matches nothing", path_text(path)),
                );
            }
            let tree = match trees.iter_mut().find(|(o, _)| o == offset) {
                Some((_, tree)) => tree,
                None => {
                    trees.push((*offset, Vec::new()));
                    &mut trees.last_mut().expect("just pushed").1
                }
            };
            // Finding each step among its siblings compares it with each of them.
            if !self.charge(insert(tree, &path.steps)) {
                break;
            }
        }
        let mut fields = fields;
        let mut exclusions = Vec::with_capacity(trees.len());
        for (offset, tree) in &trees {
            let (name, ty) = fields[*offset].clone().into_parts();
            let ty = self.apply(&ty, tree).unwrap_or(ty);
            fields[*offset] = RelField::new(name, ty.clone());
            let items = tree.iter().map(item).collect();
            match Exclusion::new(ty, 0, *offset as u32, items) {
                Ok(e) => exclusions.push(e),
                // Not reachable: every tree has a node.
                Err(e) => self.report(ProblemCode::InternalError, e.to_string()),
            }
        }
        let ty = RelType::new(fields, ordered);
        TypedRel {
            rel: IrRel::exclude(ty, input.rel, exclusions),
            missing: input.missing,
            qualifiers: input.qualifiers,
        }
    }

    /// Whether `steps` match something in a value of type `ty`.
    fn valid(&mut self, ty: &PartiqlShape, steps: &[ExcludeStep]) -> bool {
        let Some((step, rest)) = steps.split_first() else {
            return true;
        };
        match ty.kind() {
            Some(ShapeKind::Row) => {
                if !matches!(
                    step,
                    ExcludeStep::Symbol(_) | ExcludeStep::Key(_) | ExcludeStep::StructWildcard
                ) {
                    return false;
                }
                let fields = shapes::row_fields(ty).unwrap_or_default();
                // The step scans the row's fields.
                if !self.charge(fields.len()) {
                    return true;
                }
                let matched: Vec<&PartiqlShape> = fields
                    .iter()
                    .filter(|(n, _)| matches_field(step, n))
                    .map(|(_, t)| *t)
                    .collect();
                if rest.is_empty() {
                    return !matched.is_empty() || *step == ExcludeStep::StructWildcard;
                }
                matched.into_iter().any(|t| self.valid(t, rest))
            }
            Some(ShapeKind::Array | ShapeKind::Bag) => match step {
                ExcludeStep::CollWildcard | ExcludeStep::Index(_) => {
                    let element = ty.element_type().cloned().unwrap_or(PartiqlShape::Dynamic);
                    self.valid(&element, rest)
                }
                _ => false,
            },
            // A value of any type may hold what the path names: as in the reference typer, a
            // path into a `DYNAMIC` or `VARIANT` value matches.
            Some(ShapeKind::Dynamic | ShapeKind::Variant) => true,
            _ => false,
        }
    }

    /// `ty` with the tree `nodes` removed, or `None` when nothing is removed (or the plan is
    /// past its size limit). A visit copies the type it rebuilds, so it is charged that type's
    /// size: siblings that match one field (`t.abc.x, t.ABC.x`) each pay for it.
    fn apply(&mut self, ty: &PartiqlShape, nodes: &[Node]) -> Option<PartiqlShape> {
        if self.exhausted() || !self.charge(shapes::size(ty)) {
            return None;
        }
        match ty.kind() {
            Some(ShapeKind::Row) => {
                let mut fields: Vec<(String, PartiqlShape)> = shapes::row_fields(ty)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(n, t)| (n.to_string(), t.clone()))
                    .collect();
                let mut changed = false;
                for node in nodes {
                    if !matches!(
                        node.step,
                        ExcludeStep::Symbol(_) | ExcludeStep::Key(_) | ExcludeStep::StructWildcard
                    ) {
                        continue;
                    }
                    // The step scans the row's fields.
                    if !self.charge(fields.len()) {
                        return None;
                    }
                    if node.last {
                        let before = fields.len();
                        fields.retain(|(n, _)| !matches_field(&node.step, n));
                        changed |= fields.len() != before;
                    } else {
                        for (n, t) in fields.iter_mut() {
                            if matches_field(&node.step, n) {
                                if let Some(new) = self.apply(t, &node.children) {
                                    *t = new;
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                changed.then(|| {
                    shapes::builder()
                        .new_row(fields.into_iter().map(|(n, t)| StructField::new(&n, t)))
                })
            }
            Some(kind @ (ShapeKind::Array | ShapeKind::Bag)) => {
                let mut element = ty.element_type().cloned().unwrap_or(PartiqlShape::Dynamic);
                let mut changed = false;
                for node in nodes {
                    if node.step == ExcludeStep::CollWildcard && !node.last {
                        if let Some(new) = self.apply(&element, &node.children) {
                            element = new;
                            changed = true;
                        }
                    }
                }
                changed.then(|| {
                    if kind == ShapeKind::Array {
                        shapes::builder().new_array_of(element)
                    } else {
                        shapes::builder().new_bag_of(element)
                    }
                })
            }
            _ => None,
        }
    }

    /// `rel`, the relation of a `SELECT` whose result is typed `ty`, with the variable of each
    /// exclusion of its query block typed `ty`, as in the reference typing results (e.g.
    /// `excludeCases/008`, whose exclusion of `bar` is typed as the whole result). Under a set
    /// operation, the query blocks of its sides (nested ones too) are the `SELECT`'s, so their
    /// exclusions are typed `ty` as well, as the reference typer types them. Each copy of `ty` is
    /// charged its size; past the plan size limit a variable keeps its type.
    pub(super) fn retype_exclusions(&mut self, rel: IrRel, ty: &PartiqlShape) -> IrRel {
        let (rel_ty, op) = rel.into_parts();
        match op {
            IrRelOp::Distinct { input, .. } => {
                let input = self.retype_exclusions(*input, ty);
                IrRel::distinct(rel_ty, input)
            }
            IrRelOp::Project {
                input, projections, ..
            } => {
                let (input_ty, input_op) = input.into_parts();
                let input = match input_op {
                    IrRelOp::Exclude {
                        input: inner,
                        exclusions,
                        ..
                    } => {
                        let size = shapes::size(ty);
                        let exclusions = exclusions
                            .into_iter()
                            .map(|e| {
                                if !self.charge(size) {
                                    return e;
                                }
                                let (var, items) = e.into_parts();
                                let (_, var_op) = var.into_parts();
                                let var = partiql_ir::Rex::from_parts(ty.clone(), var_op);
                                Exclusion::from_var(var, items).expect("an exclusion's parts")
                            })
                            .collect();
                        IrRel::exclude(input_ty, *inner, exclusions)
                    }
                    other => IrRel::from_parts(input_ty, other),
                };
                IrRel::project(rel_ty, input, projections)
            }
            IrRelOp::Union {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.retype_exclusions(*left, ty);
                let right = self.retype_exclusions(*right, ty);
                if outer {
                    IrRel::outer_union(rel_ty, left, right, all)
                } else {
                    IrRel::union(rel_ty, left, right, all)
                }
            }
            IrRelOp::Intersect {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.retype_exclusions(*left, ty);
                let right = self.retype_exclusions(*right, ty);
                if outer {
                    IrRel::outer_intersect(rel_ty, left, right, all)
                } else {
                    IrRel::intersect(rel_ty, left, right, all)
                }
            }
            IrRelOp::Except {
                left,
                right,
                all,
                outer,
                ..
            } => {
                let left = self.retype_exclusions(*left, ty);
                let right = self.retype_exclusions(*right, ty);
                if outer {
                    IrRel::outer_except(rel_ty, left, right, all)
                } else {
                    IrRel::except(rel_ty, left, right, all)
                }
            }
            other => IrRel::from_parts(rel_ty, other),
        }
    }
}

/// The cost of resolving an EXCLUDE path's variable among `bindings` bindings: a comparison
/// with each, up to the name's length, and a unit per step.
fn lookup_units(bindings: usize, name_len: usize, steps: usize) -> usize {
    bindings
        .saturating_mul(1 + shapes::text_units(name_len))
        .saturating_add(steps)
}

/// Whether a struct step matches the field `name`.
fn matches_field(step: &ExcludeStep, name: &str) -> bool {
    match step {
        ExcludeStep::Symbol(s) => equals_ignore_case(name, s),
        ExcludeStep::Key(k) => name == k,
        ExcludeStep::StructWildcard => true,
        ExcludeStep::Index(_) | ExcludeStep::CollWildcard => false,
    }
}

/// Adds `steps` to the tree `nodes`: an equal step shares its node; a path that ends at a node
/// removes the steps below it, and one that continues below a node where a path ended is
/// dropped. Returns the number of nodes compared.
fn insert(nodes: &mut Vec<Node>, steps: &[ExcludeStep]) -> usize {
    let Some((step, rest)) = steps.split_first() else {
        return 0;
    };
    let compared = nodes.len();
    let at = match nodes.iter().position(|n| &n.step == step) {
        Some(at) => at,
        None => {
            nodes.push(Node {
                step: step.clone(),
                last: false,
                children: Vec::new(),
            });
            nodes.len() - 1
        }
    };
    let node = &mut nodes[at];
    if node.last {
        return compared;
    }
    if rest.is_empty() {
        node.last = true;
        node.children.clear();
        compared
    } else {
        compared.saturating_add(insert(&mut node.children, rest))
    }
}

fn item(node: &Node) -> ExclusionItem {
    let items = node.children.iter().map(item).collect();
    match &node.step {
        ExcludeStep::Symbol(s) => ExclusionItem::struct_symbol(s.clone(), items),
        ExcludeStep::Key(k) => ExclusionItem::struct_key(k.clone(), items),
        ExcludeStep::Index(i) => ExclusionItem::coll_index(*i, items),
        ExcludeStep::CollWildcard => ExclusionItem::coll_wildcard(items),
        ExcludeStep::StructWildcard => ExclusionItem::struct_wildcard(items),
    }
}

/// A path as written, for messages: a quoted name has its `"` doubled, as in the query.
///
/// The root is printed by this rule, not by `IdentPart`'s `Display`, which does not double an
/// embedded `"`. So the VAR_REF_NOT_FOUND message for the same root prints it differently: here
/// `"a""b"`, there `"a"b"`. Whether printed names escape `"` is
/// [#811](https://github.com/partiql/partiql-lang-rust/issues/811), which should bring this
/// printer and `Display` into line.
fn path_text(path: &ExcludePath) -> String {
    let mut out = if path.root.is_regular() {
        path.root.text().to_string()
    } else {
        format!("\"{}\"", path.root.text().replace('"', "\"\""))
    };
    for step in &path.steps {
        match step {
            ExcludeStep::Symbol(s) => out.push_str(&format!(".{s}")),
            ExcludeStep::Key(k) => out.push_str(&format!(".\"{}\"", k.replace('"', "\"\""))),
            ExcludeStep::Index(i) => out.push_str(&format!("[{i}]")),
            ExcludeStep::CollWildcard => out.push_str("[*]"),
            ExcludeStep::StructWildcard => out.push_str(".*"),
        }
    }
    clip(&out)
}

#[cfg(test)]
mod tests {
    use super::{insert, lookup_units, shapes, ExcludeStep, Node};

    #[test]
    fn a_root_lookup_cost_saturates() {
        assert_eq!(lookup_units(usize::MAX, 64, 1), usize::MAX);
        assert_eq!(lookup_units(2, 64, usize::MAX), usize::MAX);
        assert_eq!(lookup_units(3, 64, 4), 3 * (1 + shapes::text_units(64)) + 4);
    }

    #[test]
    fn merging_paths_counts_the_nodes_compared_at_each_level() {
        let sym = |s: &str| ExcludeStep::Symbol(s.to_string());
        let mut tree: Vec<Node> = Vec::new();
        // An empty tree compares nothing.
        assert_eq!(insert(&mut tree, &[sym("a"), sym("b")]), 0);
        // One node at the root, then one below it.
        assert_eq!(insert(&mut tree, &[sym("a"), sym("c")]), 2);
        // One at the root, then two below `a`, then none below `b` (a leaf). The sum saturates,
        // but no tree here can be large enough to reach `usize::MAX`.
        assert_eq!(insert(&mut tree, &[sym("a"), sym("b"), sym("d")]), 3);
        assert_eq!(insert(&mut tree, &[sym("e")]), 1);
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].children.len(), 2);
    }
}
