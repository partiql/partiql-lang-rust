//! The graph element functions and predicates, over a graph store: `ELEMENT_ID` (SQL/PGQ
//! §6.6), `IS DIRECTED` (§8.2), `IS LABELED` (§8.3), `IS SOURCE OF` and `IS DESTINATION OF`
//! (§8.4), `ALL_DIFFERENT` (§8.5), `SAME` (§8.6) and `PROPERTY_EXISTS` (§8.8). Each engine
//! gathers the arguments' elements and turns the result into its own value, so both compute
//! the same thing.

use crate::plan::{label_filter_matches, LabelFilter};
use crate::string_graph::StringGraphTypes;
use partiql_graph_store::{
    EdgeDirection, Elem, ElemKey, ElemKind, GraphStore, StoreElem, StoreError,
};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::Cell;

/// Which element function or predicate a call computes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ElementFn {
    /// The id the caller gave the element.
    ///
    /// SQL/PGQ leaves the type of `ELEMENT_ID` to the implementation (IV120), as long as it
    /// can be compared for equality and grouped (§6.6 SR 2). PartiQL uses STRING: the id
    /// from the graph's builder or its Ion literal. Ids are unique within one graph, so they
    /// identify an element only among the elements of the same graph.
    ElementId,
    /// Whether every argument is the same element (§8.6).
    Same,
    /// Whether no two arguments are the same element (§8.5).
    AllDifferent,
    /// Whether the element's payload has the property; the caller reads the payload.
    PropertyExists,
    /// Whether the element satisfies the label expression (§8.3).
    IsLabeled(LabelFilter<StringGraphTypes>),
    /// Whether the edge is directed (§8.2).
    IsDirected,
    /// Whether the node is the edge's source (§8.4).
    IsSourceOf,
    /// Whether the node is the edge's destination (§8.4).
    IsDestinationOf,
}

/// What an element function gives.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ElementValue<'t> {
    /// The null value, for an unbound argument.
    Null,
    /// A truth value, for a predicate.
    Bool(bool),
    /// An element's id.
    Id(Cow<'t, str>),
}

/// Why an element function could not be computed: the store failed, or the graph analysis pass
/// never builds such a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ElementError {
    /// The call has no argument at this position, from 0.
    NoArgument(usize),
    /// The argument at this position, from 0, has no element where it needs one.
    Unbound(usize),
    /// The store could not answer.
    Store(StoreError),
}

impl From<StoreError> for ElementError {
    fn from(e: StoreError) -> Self {
        ElementError::Store(e)
    }
}

/// The number of arguments kept inline, without allocating. Up to this many, comparing every
/// pair is cheaper than sorting.
const INLINE_ARGS: usize = 8;

/// Whether no two of `elems` are the same element.
fn all_different(elems: &mut [ElemKey]) -> bool {
    if elems.len() <= INLINE_ARGS {
        elems
            .iter()
            .enumerate()
            .all(|(i, a)| elems[i + 1..].iter().all(|b| a != b))
    } else {
        elems.sort_unstable();
        elems.windows(2).all(|w| w[0] != w[1])
    }
}

/// `func` of the elements `args` of `store`, each `None` for a variable that is declared but not
/// bound where the call is evaluated. `has_property` tells whether an element has the property
/// `PROPERTY_EXISTS` names.
pub fn call<'t, S: GraphStore>(
    func: &ElementFn,
    store: &'t S,
    args: &[Option<ElemKey>],
    has_property: impl FnOnce(ElemKey) -> bool,
) -> Result<ElementValue<'t>, ElementError> {
    let arg = |i: usize| -> Result<Option<StoreElem<S>>, ElementError> {
        match args.get(i).ok_or(ElementError::NoArgument(i))? {
            // A key that does not read back names no element.
            Some(key) => Ok(Some(Elem::from_key(*key).ok_or(ElementError::Unbound(i))?)),
            None => Ok(None),
        }
    };
    let first = arg(0)?;
    Ok(match func {
        // An unbound variable gives the null value (§6.6 GR 2)a), §8.3 GR 2)a),
        // §8.8 GR 2)a)).
        ElementFn::ElementId => match first {
            Some(elem) => ElementValue::Id(store.element_id(elem)?),
            None => ElementValue::Null,
        },
        ElementFn::IsLabeled(label) => match first {
            Some(elem) => ElementValue::Bool(is_labeled(store, elem, label)?),
            None => ElementValue::Null,
        },
        // An unbound argument gives the null value (§8.2 GR 2)a), §8.4 GR 2)a)).
        ElementFn::IsDirected => match first {
            Some(Elem::Edge(edge)) => {
                ElementValue::Bool(store.ends(edge)?.direction == EdgeDirection::Directed)
            }
            _ => ElementValue::Null,
        },
        ElementFn::IsSourceOf | ElementFn::IsDestinationOf => {
            let source = matches!(func, ElementFn::IsSourceOf);
            match (first, arg(1)?) {
                (Some(Elem::Node(node)), Some(Elem::Edge(edge))) => {
                    let ends = store.ends(edge)?;
                    ElementValue::Bool(
                        // An undirected edge has no source or destination (§8.4 GR 2)b)i)).
                        ends.direction == EdgeDirection::Directed
                            && node == if source { ends.from } else { ends.to },
                    )
                }
                _ => ElementValue::Null,
            }
        }
        // The element has the property, whatever its value (§8.8 GR 2)b)): an attribute whose
        // value is MISSING is present.
        ElementFn::PropertyExists => match args.first() {
            Some(Some(elem)) => ElementValue::Bool(has_property(*elem)),
            _ => ElementValue::Null,
        },
        // The arguments are unconditional singletons (§8.5, §8.6 SR 1), so each is bound.
        // Planning rejects `?` and path unions, the only sources of conditional singletons;
        // when they are planned, the graph pass must reject SAME and ALL_DIFFERENT on them.
        ElementFn::Same | ElementFn::AllDifferent => {
            let mut elems: SmallVec<[ElemKey; INLINE_ARGS]> = SmallVec::new();
            for (i, elem) in args.iter().enumerate() {
                elems.push(elem.ok_or(ElementError::Unbound(i))?);
            }
            ElementValue::Bool(match func {
                ElementFn::Same => elems.iter().all(|e| *e == elems[0]),
                _ => all_different(&mut elems),
            })
        }
    })
}

/// Whether `elem` satisfies the label expression.
fn is_labeled<S: GraphStore>(
    store: &S,
    elem: StoreElem<S>,
    label: &LabelFilter<StringGraphTypes>,
) -> Result<bool, StoreError> {
    let kind = match elem {
        Elem::Node(_) => ElemKind::Node,
        Elem::Edge(_) => ElemKind::Edge,
    };
    // The filter takes a test that cannot fail, so a failure is kept here and given after.
    let failed = Cell::new(None);
    let answer = |read: Result<bool, StoreError>| {
        read.unwrap_or_else(|e| {
            failed.set(Some(e));
            false
        })
    };
    let has = |name: &String| {
        answer(match store.label(name, kind) {
            Ok(Some(label)) => store.has_label(elem, label),
            Ok(None) => Ok(false),
            Err(e) => Err(e),
        })
    };
    let holds = label_filter_matches(label, answer(store.has_any_label(elem)), &has);
    match failed.get() {
        Some(e) => Err(e),
        None => Ok(holds),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::GraphBuilder;

    #[test]
    fn element_functions_read_the_topology() {
        let g = GraphBuilder::new()
            .node("a", ["A"], None)
            .node("b", Vec::<String>::new(), None)
            .edge(
                "e",
                "a",
                "b",
                Vec::<String>::new(),
                None,
                EdgeDirection::Directed,
            )
            .edge(
                "u",
                "a",
                "b",
                Vec::<String>::new(),
                None,
                EdgeDirection::Undirected,
            )
            .build()
            .expect("graph");
        let t = g.topology();
        let (a, b) = (ElemKey::Node(0), ElemKey::Node(1));
        let (e, u) = (ElemKey::Edge(0), ElemKey::Edge(1));
        let run = |f: &ElementFn, args: &[Option<ElemKey>]| call(f, &**t, args, |_| true);
        assert_eq!(
            run(&ElementFn::ElementId, &[Some(e)]),
            Ok(ElementValue::Id("e".into()))
        );
        assert_eq!(run(&ElementFn::ElementId, &[None]), Ok(ElementValue::Null));
        let labeled = ElementFn::IsLabeled(LabelFilter::Named("A".to_string()));
        assert_eq!(run(&labeled, &[Some(a)]), Ok(ElementValue::Bool(true)));
        assert_eq!(run(&labeled, &[Some(b)]), Ok(ElementValue::Bool(false)));
        assert_eq!(
            run(&ElementFn::IsDirected, &[Some(u)]),
            Ok(ElementValue::Bool(false))
        );
        assert_eq!(
            run(&ElementFn::IsDirected, &[Some(a)]),
            Ok(ElementValue::Null)
        );
        assert_eq!(
            run(&ElementFn::IsSourceOf, &[Some(a), Some(e)]),
            Ok(ElementValue::Bool(true))
        );
        assert_eq!(
            run(&ElementFn::IsDestinationOf, &[Some(a), Some(e)]),
            Ok(ElementValue::Bool(false))
        );
        assert_eq!(
            run(&ElementFn::IsSourceOf, &[Some(a), Some(u)]),
            Ok(ElementValue::Bool(false))
        );
        assert_eq!(
            run(&ElementFn::IsSourceOf, &[Some(a)]),
            Err(ElementError::NoArgument(1))
        );
        assert_eq!(
            run(&ElementFn::PropertyExists, &[None]),
            Ok(ElementValue::Null)
        );
        // The caller's test reads the element it is given
        let only_a = |elem| elem == a;
        assert_eq!(
            call(&ElementFn::PropertyExists, &**t, &[Some(a)], only_a),
            Ok(ElementValue::Bool(true))
        );
        assert_eq!(
            call(&ElementFn::PropertyExists, &**t, &[Some(b)], only_a),
            Ok(ElementValue::Bool(false))
        );
        assert_eq!(run(&labeled, &[None]), Ok(ElementValue::Null));
        assert_eq!(
            run(&ElementFn::IsDirected, &[Some(e)]),
            Ok(ElementValue::Bool(true))
        );
        assert_eq!(
            run(&ElementFn::Same, &[Some(a), Some(a)]),
            Ok(ElementValue::Bool(true))
        );
        assert_eq!(
            run(&ElementFn::AllDifferent, &[Some(a), Some(b), Some(a)]),
            Ok(ElementValue::Bool(false))
        );
        assert_eq!(
            run(&ElementFn::Same, &[Some(a), None]),
            Err(ElementError::Unbound(1))
        );
        assert_eq!(run(&ElementFn::Same, &[]), Err(ElementError::NoArgument(0)));
    }

    #[test]
    fn all_different_small_and_large() {
        let nodes = |ids: &[u32]| {
            ids.iter()
                .map(|i| ElemKey::Node(u64::from(*i)))
                .collect::<Vec<_>>()
        };
        assert!(all_different(&mut nodes(&[0, 1])));
        assert!(!all_different(&mut nodes(&[0, 0])));
        assert!(all_different(&mut nodes(&[0, 1, 2, 3, 4, 5, 6, 7])));
        assert!(!all_different(&mut nodes(&[0, 1, 2, 3, 4, 5, 6, 0])));
        assert!(all_different(&mut nodes(&[0, 1, 2, 3, 4, 5, 6, 7, 8])));
        assert!(!all_different(&mut nodes(&[8, 1, 2, 3, 4, 5, 6, 7, 8])));
        let mut mixed = nodes(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        mixed.push(ElemKey::Edge(0));
        assert!(all_different(&mut mixed));
        mixed.push(ElemKey::Node(5));
        assert!(!all_different(&mut mixed));
    }
}
