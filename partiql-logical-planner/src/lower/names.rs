//! The names `_1`, `_2`, ... that a statement writes itself, which lowering must not generate.

use partiql_ast::ast::{
    FromLet, GraphMatchEdge, GraphMatchNode, GraphPathPattern, GraphPathSubPattern, GroupByExpr,
    GroupKey, ProjectExpr, SymbolPrimitive, VarRef,
};
use partiql_ast::visit::{Traverse, Visitor};
use rustc_hash::FxHashSet;

use super::infer_alias;

/// The numbers `N` of the names `_N` in a statement. Leading zeros make no difference, so `_01` takes
/// a number that it does not need.
#[derive(Default)]
pub(super) struct NumberedNames {
    /// Names that the statement binds.
    pub bound: FxHashSet<u32>,
    /// Names that it reads, and the attributes in its paths: they only cost a number.
    pub read: FxHashSet<u32>,
}

fn number(name: &SymbolPrimitive) -> Option<u32> {
    let digits = name.value.strip_prefix('_')?;
    let is_number = digits.bytes().all(|b| b.is_ascii_digit());
    is_number.then(|| digits.parse().ok())?
}

impl NumberedNames {
    fn bind<'n>(&mut self, names: impl IntoIterator<Item = &'n SymbolPrimitive>) -> Traverse {
        self.bound.extend(names.into_iter().filter_map(number));
        Traverse::Continue
    }
}

impl<'ast> Visitor<'ast> for NumberedNames {
    fn enter_var_ref(&mut self, var: &'ast VarRef) -> Traverse {
        self.read.extend(number(&var.name));
        Traverse::Continue
    }

    fn enter_from_let(&mut self, from: &'ast FromLet) -> Traverse {
        self.bind(&infer_alias(&from.expr));
        self.bind(from.as_alias.iter().chain(&from.at_alias))
    }

    fn enter_group_key(&mut self, key: &'ast GroupKey) -> Traverse {
        self.bind(&infer_alias(&key.expr));
        self.bind(&key.as_alias)
    }

    fn enter_group_by_expr(&mut self, group_by: &'ast GroupByExpr) -> Traverse {
        self.bind(&group_by.group_as_alias)
    }

    /// ORDER BY reads an item by its name.
    fn enter_project_expr(&mut self, item: &'ast ProjectExpr) -> Traverse {
        self.bind(&item.as_alias)
    }

    fn enter_graph_match_node(&mut self, node: &'ast GraphMatchNode) -> Traverse {
        self.bind(&node.variable)
    }

    fn enter_graph_match_edge(&mut self, edge: &'ast GraphMatchEdge) -> Traverse {
        self.bind(&edge.variable)
    }

    fn enter_graph_path_pattern(&mut self, path: &'ast GraphPathPattern) -> Traverse {
        self.bind(&path.variable)
    }

    fn enter_graph_path_sub_pattern(&mut self, path: &'ast GraphPathSubPattern) -> Traverse {
        self.bind(&path.variable)
    }
}
