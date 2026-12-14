//! Variable scopes and name resolution.
//!
//! A scope is the schema (the ordered bindings) of the relation an expression ranges over; the
//! scopes of the enclosing query blocks are its outer scopes. A resolved variable is
//! `(depth, offset)`: `depth` scopes out from the innermost, binding `offset` there.
//!
//! An identifier resolves, under the [`Strategy`]:
//! - `Local` (expressions): to a binding by name, else to a table, else to a field of a
//!   binding;
//! - `Global` (FROM sources and the statement itself): to a table, else to a binding by name,
//!   else to a field of a binding.
//!
//! The identifier's remaining parts become path steps on what the first ones resolved to.

use std::rc::Rc;

use partiql_catalog::typed::IdentPart;
use partiql_types::{PartiqlShape, ShapeKind};

use super::missing::Missing;
use super::shapes;

/// The order in which a variable is looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// Local bindings first.
    Local,
    /// Tables first.
    Global,
}

/// One binding of a scope.
#[derive(Debug, Clone)]
pub(crate) struct Binding {
    pub name: String,
    pub ty: PartiqlShape,
    /// Which parts of the bound value always evaluate to `MISSING` (see [`super::missing`]).
    pub missing: Missing,
    /// The binding's qualifier, by which a qualified name names it (see
    /// [`Scopes::match_qualified`]).
    pub qualifier: Option<Rc<Vec<String>>>,
    /// Whether no name finds the binding (a window function call's value, which conversion
    /// references by its position): it is skipped by every lookup by name or field.
    pub hidden: bool,
    /// Whether the binding is a WITH element (see [`super::with`]): found by its name only,
    /// never by a field of it, nor listed among the names in scope, as an inlined element is not.
    pub with_element: bool,
}

/// What a binding name resolves to among the scopes ([`Scopes::find_root`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Root {
    /// The binding at `(depth, offset)`.
    Found(u32, u32),
    /// Several bindings of the innermost scope that has one.
    Ambiguous,
    /// No binding.
    Absent,
}

/// The bindings of one scope.
pub(crate) type Schema = Rc<Vec<Binding>>;

/// The scopes visible to an expression, innermost last; with each, for one over an
/// aggregation, the scope of the FROM sources the aggregation hides from it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Scopes(Vec<(Schema, Option<Schema>)>);

impl Scopes {
    /// These scopes with `inner` as the new innermost one.
    pub(crate) fn push(&self, inner: Schema) -> Scopes {
        self.push_hiding(inner, None)
    }

    /// These scopes with `inner` as the new innermost one, over an aggregation that hides the
    /// FROM sources `hides` from it.
    pub(crate) fn push_hiding(&self, inner: Schema, hides: Option<Schema>) -> Scopes {
        let mut v = self.0.clone();
        v.push((inner, hides));
        Scopes(v)
    }

    /// The scopes' bindings, outermost first.
    fn schemas(&self) -> impl DoubleEndedIterator<Item = &Schema> {
        self.0.iter().map(|(s, _)| s)
    }

    /// The number of scopes.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The `n` outermost scopes, and the others.
    pub(crate) fn split(&self, n: usize) -> (Scopes, Scopes) {
        let n = n.min(self.0.len());
        (Scopes(self.0[..n].to_vec()), Scopes(self.0[n..].to_vec()))
    }

    /// The scopes of the FROM sources aggregations hide from these scopes.
    pub(crate) fn hidden_by_aggregations(&self) -> Scopes {
        Scopes(
            self.0
                .iter()
                .filter_map(|(_, h)| h.clone().map(|h| (h, None)))
                .collect(),
        )
    }

    /// Whether a binding may have a field `name`: one known to have it, or whose value may be a
    /// struct of unknown fields (a WITH element never is one), as [`Scopes::match_struct`]
    /// considers.
    pub(crate) fn may_have_field(&self, name: &IdentPart) -> bool {
        self.schemas().filter(|s| !is_with_scope(s)).any(|s| {
            s.iter()
                .any(|b| !b.hidden && contains_key(&b.ty, name) != Some(false))
        })
    }

    /// Whether a binding is qualified by `name` (the first part of its qualifier), so that a
    /// qualified name starting with `name` may name it ([`Scopes::match_qualified`]).
    pub(crate) fn qualifies(&self, name: &IdentPart) -> bool {
        self.schemas().any(|s| {
            s.iter().any(|b| {
                !b.hidden
                    && b.qualifier
                        .as_ref()
                        .and_then(|q| q.first())
                        .is_some_and(|q| name.matches(q))
            })
        })
    }

    /// The binding at `(depth, offset)`.
    pub(crate) fn get(&self, depth: u32, offset: u32) -> Option<&Binding> {
        let i = self.0.len().checked_sub(1 + depth as usize)?;
        self.0.get(i)?.0.get(offset as usize)
    }

    /// Scopes from the innermost out, with their depth.
    fn innermost_first(&self) -> impl Iterator<Item = (u32, &Schema)> {
        self.schemas().rev().enumerate().map(|(d, s)| (d as u32, s))
    }

    /// The binding named `name`, in the innermost scope that binds it; [`Root::Ambiguous`] when
    /// that scope binds it several times (it is not looked up further out), [`Root::Absent`]
    /// when no scope binds it.
    pub(crate) fn find_root(&self, name: &IdentPart) -> Root {
        for (depth, schema) in self.innermost_first() {
            let mut found = None;
            for (i, b) in schema.iter().enumerate() {
                if !b.hidden && name.matches(&b.name) {
                    if found.is_some() {
                        return Root::Ambiguous;
                    }
                    found = Some((depth, i as u32));
                }
            }
            if let Some((depth, offset)) = found {
                return Root::Found(depth, offset);
            }
        }
        Root::Absent
    }

    /// The binding whose value has a field `name` (a WITH element is never one): in the
    /// innermost scope with a candidate, a binding known to have the field (a `ROW` that has
    /// it), else the only binding that may have it (`STRUCT`, `DYNAMIC`, `VARIANT`); `None` when
    /// that is ambiguous.
    pub(crate) fn match_struct(&self, name: &IdentPart) -> Option<(u32, u32)> {
        for (depth, schema) in self.innermost_first() {
            if is_with_scope(schema) {
                continue;
            }
            let mut found: Option<(u32, u32)> = None;
            let mut known = false;
            for (i, b) in schema.iter().enumerate().filter(|(_, b)| !b.hidden) {
                match contains_key(&b.ty, name) {
                    Some(true) => {
                        if found.is_some() && known {
                            return None;
                        }
                        found = Some((depth, i as u32));
                        known = true;
                    }
                    None => {
                        if found.is_some() {
                            if known {
                                continue;
                            }
                            return None;
                        }
                        found = Some((depth, i as u32));
                        known = false;
                    }
                    Some(false) => {}
                }
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// The binding a qualified name `q1. .. qn.name` names: in the innermost scope that has one,
    /// the first binding named `name` whose qualifier has the parts `q1 .. qn` (each part of the
    /// name matched by its case rule).
    pub(crate) fn match_qualified(&self, parts: &[&IdentPart]) -> Option<(u32, u32)> {
        let (name, qualifier) = parts.split_last()?;
        for (depth, schema) in self.innermost_first() {
            // A WITH element has no qualifier, so the loop below would skip each one; skipping
            // the scope at once keeps a lookup from walking every element.
            if is_with_scope(schema) {
                continue;
            }
            for (i, b) in schema.iter().enumerate().filter(|(_, b)| !b.hidden) {
                let Some(q) = &b.qualifier else {
                    continue;
                };
                if name.matches(&b.name)
                    && q.len() == qualifier.len()
                    && qualifier.iter().zip(q.iter()).all(|(p, l)| p.matches(l))
                {
                    return Some((depth, i as u32));
                }
            }
        }
        None
    }

    /// The number of bindings in scope other than WITH elements: what a name lookup scans
    /// before it reaches the elements (see [`Scopes::with_element_count`]).
    pub(crate) fn binding_count(&self) -> usize {
        self.schemas()
            .filter(|s| !is_with_scope(s))
            .map(|s| s.len())
            .fold(0, usize::saturating_add)
    }

    /// The number of WITH element bindings in scope: what a name lookup that reaches them scans.
    pub(crate) fn with_element_count(&self) -> usize {
        self.schemas()
            .filter(|s| is_with_scope(s))
            .map(|s| s.len())
            .fold(0, usize::saturating_add)
    }

    /// The number of row fields of every binding in scope other than WITH elements (at least 1
    /// per binding): what a field lookup scans.
    pub(crate) fn field_count(&self) -> usize {
        self.schemas()
            .filter(|s| !is_with_scope(s))
            .flat_map(|s| s.iter())
            .map(|b| shapes::row_fields(&b.ty).map_or(1, |f| f.len().max(1)))
            .fold(0, usize::saturating_add)
    }

    /// The names of the bindings of the innermost scope that has any other than WITH elements,
    /// comma-separated and cut to about 200 characters (for messages; built without copying more
    /// than that).
    pub(crate) fn local_names_text(&self) -> String {
        let Some(schema) = self
            .schemas()
            .rev()
            .find(|s| !s.is_empty() && !is_with_scope(s))
        else {
            return String::new();
        };
        let mut out = String::new();
        for (i, b) in schema.iter().filter(|b| !b.hidden).enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&super::clip(&b.name));
            if out.len() > 200 {
                return super::clip(&out);
            }
        }
        out
    }
}

/// Whether `schema` is the scope of a `RelWith`'s elements: its bindings are all WITH elements,
/// and no other scope has one (see [`super::with`]).
fn is_with_scope(schema: &Schema) -> bool {
    schema.first().is_some_and(|b| b.with_element)
}

/// Whether a value of `ty` has a field `name`: known yes, known no, or unknown (`None`).
fn contains_key(ty: &PartiqlShape, name: &IdentPart) -> Option<bool> {
    match ty.kind() {
        Some(ShapeKind::Row) => Some(
            shapes::row_fields(ty)
                .unwrap_or_default()
                .iter()
                .any(|(n, _)| name.matches(n)),
        ),
        Some(ShapeKind::Struct | ShapeKind::Dynamic | ShapeKind::Variant) => None,
        _ => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_types::{Static, StructField};

    fn schema(bindings: &[(&str, PartiqlShape)]) -> Schema {
        Rc::new(
            bindings
                .iter()
                .map(|(n, t)| Binding {
                    qualifier: None,
                    name: n.to_string(),
                    ty: t.clone(),
                    missing: Missing::No,
                    hidden: false,
                    with_element: false,
                })
                .collect(),
        )
    }

    fn int() -> PartiqlShape {
        PartiqlShape::of(Static::Int32)
    }

    #[test]
    fn roots_resolve_innermost_first_and_by_case_rule() {
        let s = Scopes::default()
            .push(schema(&[("T", int())]))
            .push(schema(&[("a", int()), ("b", int())]));
        assert_eq!(s.find_root(&IdentPart::regular("B")), Root::Found(0, 1));
        assert_eq!(s.find_root(&IdentPart::delimited("B")), Root::Absent);
        assert_eq!(s.find_root(&IdentPart::regular("t")), Root::Found(1, 0));
        assert_eq!(s.get(1, 0).map(|b| b.name.as_str()), Some("T"));
        assert!(s.get(2, 0).is_none());
    }

    #[test]
    fn an_ambiguous_root_does_not_resolve_outward() {
        let s = Scopes::default()
            .push(schema(&[("a", int())]))
            .push(schema(&[("a", int()), ("A", int())]));
        assert_eq!(s.find_root(&IdentPart::regular("a")), Root::Ambiguous);
        assert_eq!(s.find_root(&IdentPart::delimited("A")), Root::Found(0, 1));
    }

    #[test]
    fn fields_prefer_a_known_row() {
        let r = shapes::builder().new_row([("x", int())].map(StructField::from));
        let s = Scopes::default().push(schema(&[
            ("s", shapes::builder().new_struct_of_dyn()),
            ("r", r.clone()),
            ("i", int()),
        ]));
        assert_eq!(s.match_struct(&IdentPart::regular("X")), Some((0, 1)));
        assert_eq!(s.match_struct(&IdentPart::regular("y")), Some((0, 0)));
        let two_open = Scopes::default().push(schema(&[
            ("s", shapes::builder().new_struct_of_dyn()),
            ("d", PartiqlShape::Dynamic),
        ]));
        assert_eq!(two_open.match_struct(&IdentPart::regular("y")), None);
        let two_known = Scopes::default().push(schema(&[("r", r.clone()), ("q", r)]));
        assert_eq!(two_known.match_struct(&IdentPart::regular("x")), None);
    }
}
