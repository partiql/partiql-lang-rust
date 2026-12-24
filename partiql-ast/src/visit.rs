use crate::ast;
use partiql_common::node::NodeId;

/// Indicates if tree traversal of the entire tree should continue or not.
#[derive(PartialEq, Debug)]
#[non_exhaustive]
pub enum Traverse {
    /// Signals tree traversal of entire tree should continue.
    Continue,
    /// Signals tree traversal of entire tree should stop.
    Stop,
}

pub trait Visit {
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>;
}

impl<T> Visit for ast::AstNode<T>
where
    T: Visit,
{
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        if v.enter_ast_node(self.id) == Traverse::Stop {
            return Traverse::Stop;
        }
        if self.node.visit(v) == Traverse::Stop {
            return Traverse::Stop;
        }
        v.exit_ast_node(self.id)
    }
}

impl<T> Visit for &T
where
    T: Visit,
{
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        (*self).visit(v)
    }
}

impl<T> Visit for Box<T>
where
    T: Visit,
{
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        (**self).visit(v)
    }
}

impl<T> Visit for Option<T>
where
    T: Visit,
{
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        if let Some(inner) = self {
            if inner.visit(v) == Traverse::Stop {
                return Traverse::Stop;
            }
        }
        Traverse::Continue
    }
}

impl<T> Visit for Vec<T>
where
    T: Visit,
{
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        for i in self {
            if i.visit(v) == Traverse::Stop {
                return Traverse::Stop;
            }
        }
        Traverse::Continue
    }
}

/// Visits a chain such as `a + b + c`, which nests to the left, with a loop over its left
/// operands.
impl Visit for ast::BinOp {
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        if v.enter_bin_op(self) == Traverse::Stop {
            return Traverse::Stop;
        }
        let (mut first, mut chain) = (&*self.lhs, vec![]);
        while let ast::Expr::BinOp(link) = first {
            if v.enter_expr(first) == Traverse::Stop
                || v.enter_ast_node(link.id) == Traverse::Stop
                || v.enter_bin_op(&link.node) == Traverse::Stop
            {
                return Traverse::Stop;
            }
            chain.push((first, link));
            first = &link.node.lhs;
        }
        if first.visit(v) == Traverse::Stop {
            return Traverse::Stop;
        }
        for (expr, link) in chain.into_iter().rev() {
            if link.node.rhs.visit(v) == Traverse::Stop
                || v.exit_bin_op(&link.node) == Traverse::Stop
                || v.exit_ast_node(link.id) == Traverse::Stop
                || v.exit_expr(expr) == Traverse::Stop
            {
                return Traverse::Stop;
            }
        }
        if self.rhs.visit(v) == Traverse::Stop {
            return Traverse::Stop;
        }
        v.exit_bin_op(self)
    }
}

/// Visits the expressions of a `COLUMNS` clause. The rows and export clauses hold only names.
impl Visit for ast::GraphTableShape {
    fn visit<'ast, V>(&'ast self, v: &mut V) -> Traverse
    where
        V: Visitor<'ast>,
    {
        if let Some(cols) = &self.cols {
            for col in &cols.node.columns {
                if let ast::GraphTableColumnDef::Expr(expr, _) = col {
                    if expr.visit(v) == Traverse::Stop {
                        return Traverse::Stop;
                    }
                }
            }
        }
        Traverse::Continue
    }
}

pub trait Visitor<'ast> {
    fn enter_ast_node(&mut self, _id: NodeId) -> Traverse {
        Traverse::Continue
    }
    fn exit_ast_node(&mut self, _id: NodeId) -> Traverse {
        Traverse::Continue
    }
    fn enter_statement(&mut self, _statement: &'ast ast::Statement) -> Traverse {
        Traverse::Continue
    }
    fn exit_statement(&mut self, _statement: &'ast ast::Statement) -> Traverse {
        Traverse::Continue
    }
    fn enter_ddl_op(&mut self, _ddl_op: &'ast ast::DdlOp) -> Traverse {
        Traverse::Continue
    }
    fn exit_ddl_op(&mut self, _ddl_op: &'ast ast::DdlOp) -> Traverse {
        Traverse::Continue
    }
    fn enter_create_table(&mut self, _create_table: &'ast ast::CreateTable) -> Traverse {
        Traverse::Continue
    }
    fn exit_create_table(&mut self, _create_table: &'ast ast::CreateTable) -> Traverse {
        Traverse::Continue
    }
    fn enter_drop_table(&mut self, _drop_table: &'ast ast::DropTable) -> Traverse {
        Traverse::Continue
    }
    fn exit_drop_table(&mut self, _drop_table: &'ast ast::DropTable) -> Traverse {
        Traverse::Continue
    }
    fn enter_create_index(&mut self, _create_index: &'ast ast::CreateIndex) -> Traverse {
        Traverse::Continue
    }
    fn exit_create_index(&mut self, _create_index: &'ast ast::CreateIndex) -> Traverse {
        Traverse::Continue
    }
    fn enter_drop_index(&mut self, _drop_index: &'ast ast::DropIndex) -> Traverse {
        Traverse::Continue
    }
    fn exit_drop_index(&mut self, _drop_index: &'ast ast::DropIndex) -> Traverse {
        Traverse::Continue
    }
    fn enter_create_property_graph(
        &mut self,
        _create_property_graph: &'ast ast::CreatePropertyGraph,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_create_property_graph(
        &mut self,
        _create_property_graph: &'ast ast::CreatePropertyGraph,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_drop_property_graph(
        &mut self,
        _drop_property_graph: &'ast ast::DropPropertyGraph,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_drop_property_graph(
        &mut self,
        _drop_property_graph: &'ast ast::DropPropertyGraph,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_element_table(&mut self, _element_table: &'ast ast::ElementTable) -> Traverse {
        Traverse::Continue
    }
    fn exit_element_table(&mut self, _element_table: &'ast ast::ElementTable) -> Traverse {
        Traverse::Continue
    }
    fn enter_element_table_source(
        &mut self,
        _element_table_source: &'ast ast::ElementTableSource,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_element_table_source(
        &mut self,
        _element_table_source: &'ast ast::ElementTableSource,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_element_labels(&mut self, _element_labels: &'ast ast::ElementLabels) -> Traverse {
        Traverse::Continue
    }
    fn exit_element_labels(&mut self, _element_labels: &'ast ast::ElementLabels) -> Traverse {
        Traverse::Continue
    }
    fn enter_label_and_properties(
        &mut self,
        _label_and_properties: &'ast ast::LabelAndProperties,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_label_and_properties(
        &mut self,
        _label_and_properties: &'ast ast::LabelAndProperties,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_element_properties(
        &mut self,
        _element_properties: &'ast ast::ElementProperties,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_element_properties(
        &mut self,
        _element_properties: &'ast ast::ElementProperties,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_derived_property(
        &mut self,
        _derived_property: &'ast ast::DerivedProperty,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_derived_property(&mut self, _derived_property: &'ast ast::DerivedProperty) -> Traverse {
        Traverse::Continue
    }
    fn enter_dml(&mut self, _dml: &'ast ast::Dml) -> Traverse {
        Traverse::Continue
    }
    fn exit_dml(&mut self, _dml: &'ast ast::Dml) -> Traverse {
        Traverse::Continue
    }
    fn enter_dml_op(&mut self, _dml_op: &'ast ast::DmlOp) -> Traverse {
        Traverse::Continue
    }
    fn exit_dml_op(&mut self, _dml_op: &'ast ast::DmlOp) -> Traverse {
        Traverse::Continue
    }
    fn enter_returning_expr(&mut self, _returning_expr: &'ast ast::ReturningExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_returning_expr(&mut self, _returning_expr: &'ast ast::ReturningExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_returning_elem(&mut self, _returning_elem: &'ast ast::ReturningElem) -> Traverse {
        Traverse::Continue
    }
    fn exit_returning_elem(&mut self, _returning_elem: &'ast ast::ReturningElem) -> Traverse {
        Traverse::Continue
    }
    fn enter_insert(&mut self, _insert: &'ast ast::Insert) -> Traverse {
        Traverse::Continue
    }
    fn exit_insert(&mut self, _insert: &'ast ast::Insert) -> Traverse {
        Traverse::Continue
    }
    fn enter_insert_value(&mut self, _insert_value: &'ast ast::InsertValue) -> Traverse {
        Traverse::Continue
    }
    fn exit_insert_value(&mut self, _insert_value: &'ast ast::InsertValue) -> Traverse {
        Traverse::Continue
    }
    fn enter_set(&mut self, _set: &'ast ast::Set) -> Traverse {
        Traverse::Continue
    }
    fn exit_set(&mut self, _set: &'ast ast::Set) -> Traverse {
        Traverse::Continue
    }
    fn enter_assignment(&mut self, _assignment: &'ast ast::Assignment) -> Traverse {
        Traverse::Continue
    }
    fn exit_assignment(&mut self, _assignment: &'ast ast::Assignment) -> Traverse {
        Traverse::Continue
    }
    fn enter_remove(&mut self, _remove: &'ast ast::Remove) -> Traverse {
        Traverse::Continue
    }
    fn exit_remove(&mut self, _remove: &'ast ast::Remove) -> Traverse {
        Traverse::Continue
    }
    fn enter_delete(&mut self, _delete: &'ast ast::Delete) -> Traverse {
        Traverse::Continue
    }
    fn exit_delete(&mut self, _delete: &'ast ast::Delete) -> Traverse {
        Traverse::Continue
    }
    fn enter_on_conflict(&mut self, _on_conflict: &'ast ast::OnConflict) -> Traverse {
        Traverse::Continue
    }
    fn exit_on_conflict(&mut self, _on_conflict: &'ast ast::OnConflict) -> Traverse {
        Traverse::Continue
    }
    fn enter_top_level_query(&mut self, _query: &'ast ast::TopLevelQuery) -> Traverse {
        Traverse::Continue
    }
    fn exit_top_level_query(&mut self, _query: &'ast ast::TopLevelQuery) -> Traverse {
        Traverse::Continue
    }
    fn enter_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        Traverse::Continue
    }
    fn exit_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        Traverse::Continue
    }
    fn enter_with_clause(&mut self, _query: &'ast ast::WithClause) -> Traverse {
        Traverse::Continue
    }
    fn exit_with_clause(&mut self, _query: &'ast ast::WithClause) -> Traverse {
        Traverse::Continue
    }
    fn enter_with_element(&mut self, _query: &'ast ast::WithElement) -> Traverse {
        Traverse::Continue
    }
    fn exit_with_element(&mut self, _query: &'ast ast::WithElement) -> Traverse {
        Traverse::Continue
    }
    fn enter_query_set(&mut self, _query_set: &'ast ast::QuerySet) -> Traverse {
        Traverse::Continue
    }
    fn exit_query_set(&mut self, _query_set: &'ast ast::QuerySet) -> Traverse {
        Traverse::Continue
    }
    fn enter_bag_op_expr(&mut self, _set_expr: &'ast ast::BagOpExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_bag_op_expr(&mut self, _set_expr: &'ast ast::BagOpExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_select(&mut self, _select: &'ast ast::Select) -> Traverse {
        Traverse::Continue
    }
    fn exit_select(&mut self, _select: &'ast ast::Select) -> Traverse {
        Traverse::Continue
    }
    fn enter_query_table(&mut self, _table: &'ast ast::QueryTable) -> Traverse {
        Traverse::Continue
    }
    fn exit_query_table(&mut self, _table: &'ast ast::QueryTable) -> Traverse {
        Traverse::Continue
    }
    fn enter_projection(&mut self, _projection: &'ast ast::Projection) -> Traverse {
        Traverse::Continue
    }
    fn exit_projection(&mut self, _projection: &'ast ast::Projection) -> Traverse {
        Traverse::Continue
    }
    fn enter_projection_kind(&mut self, _projection_kind: &'ast ast::ProjectionKind) -> Traverse {
        Traverse::Continue
    }
    fn exit_projection_kind(&mut self, _projection_kind: &'ast ast::ProjectionKind) -> Traverse {
        Traverse::Continue
    }
    fn enter_project_item(&mut self, _project_item: &'ast ast::ProjectItem) -> Traverse {
        Traverse::Continue
    }
    fn exit_project_item(&mut self, _project_item: &'ast ast::ProjectItem) -> Traverse {
        Traverse::Continue
    }
    fn enter_project_pivot(&mut self, _project_pivot: &'ast ast::ProjectPivot) -> Traverse {
        Traverse::Continue
    }
    fn exit_project_pivot(&mut self, _project_pivot: &'ast ast::ProjectPivot) -> Traverse {
        Traverse::Continue
    }
    fn enter_project_all(&mut self, _project_all: &'ast ast::ProjectAll) -> Traverse {
        Traverse::Continue
    }
    fn exit_project_all(&mut self, _project_all: &'ast ast::ProjectAll) -> Traverse {
        Traverse::Continue
    }
    fn enter_project_expr(&mut self, _project_expr: &'ast ast::ProjectExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_project_expr(&mut self, _project_expr: &'ast ast::ProjectExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_exclusion(&mut self, _exclusion: &'ast ast::Exclusion) -> Traverse {
        Traverse::Continue
    }
    fn exit_exclusion(&mut self, _exclusion: &'ast ast::Exclusion) -> Traverse {
        Traverse::Continue
    }
    fn enter_exclude_path(&mut self, _path: &'ast ast::ExcludePath) -> Traverse {
        Traverse::Continue
    }
    fn exit_exclude_path(&mut self, _path: &'ast ast::ExcludePath) -> Traverse {
        Traverse::Continue
    }
    fn enter_exclude_path_step(&mut self, _step: &'ast ast::ExcludePathStep) -> Traverse {
        Traverse::Continue
    }
    fn exit_exclude_path_step(&mut self, _step: &'ast ast::ExcludePathStep) -> Traverse {
        Traverse::Continue
    }
    fn enter_expr(&mut self, _expr: &'ast ast::Expr) -> Traverse {
        Traverse::Continue
    }
    fn exit_expr(&mut self, _expr: &'ast ast::Expr) -> Traverse {
        Traverse::Continue
    }
    fn enter_lit(&mut self, _lit: &'ast ast::Lit) -> Traverse {
        Traverse::Continue
    }
    fn exit_lit(&mut self, _lit: &'ast ast::Lit) -> Traverse {
        Traverse::Continue
    }
    fn enter_var_ref(&mut self, _var_ref: &'ast ast::VarRef) -> Traverse {
        Traverse::Continue
    }
    fn exit_var_ref(&mut self, _var_ref: &'ast ast::VarRef) -> Traverse {
        Traverse::Continue
    }
    fn enter_bin_op(&mut self, _bin_op: &'ast ast::BinOp) -> Traverse {
        Traverse::Continue
    }
    fn exit_bin_op(&mut self, _bin_op: &'ast ast::BinOp) -> Traverse {
        Traverse::Continue
    }
    fn enter_uni_op(&mut self, _uni_op: &'ast ast::UniOp) -> Traverse {
        Traverse::Continue
    }
    fn exit_uni_op(&mut self, _uni_op: &'ast ast::UniOp) -> Traverse {
        Traverse::Continue
    }
    fn enter_like(&mut self, _like: &'ast ast::Like) -> Traverse {
        Traverse::Continue
    }
    fn exit_like(&mut self, _like: &'ast ast::Like) -> Traverse {
        Traverse::Continue
    }
    fn enter_between(&mut self, _between: &'ast ast::Between) -> Traverse {
        Traverse::Continue
    }
    fn exit_between(&mut self, _between: &'ast ast::Between) -> Traverse {
        Traverse::Continue
    }
    fn enter_overlaps(&mut self, _overlaps: &'ast ast::Overlaps) -> Traverse {
        Traverse::Continue
    }
    fn exit_overlaps(&mut self, _overlaps: &'ast ast::Overlaps) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_expr(&mut self, _json_expr: &'ast ast::JsonExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_expr(&mut self, _json_expr: &'ast ast::JsonExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_parse(&mut self, _json_parse: &'ast ast::JsonParse) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_parse(&mut self, _json_parse: &'ast ast::JsonParse) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_api_common(&mut self, _json_api_common: &'ast ast::JsonApiCommon) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_api_common(&mut self, _json_api_common: &'ast ast::JsonApiCommon) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_passing(&mut self, _json_passing: &'ast ast::JsonPassing) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_passing(&mut self, _json_passing: &'ast ast::JsonPassing) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_value_behavior(
        &mut self,
        _json_value_behavior: &'ast ast::JsonValueBehavior,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_value_behavior(
        &mut self,
        _json_value_behavior: &'ast ast::JsonValueBehavior,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_value(&mut self, _json_value: &'ast ast::JsonValue) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_value(&mut self, _json_value: &'ast ast::JsonValue) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_query(&mut self, _json_query: &'ast ast::JsonQuery) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_query(&mut self, _json_query: &'ast ast::JsonQuery) -> Traverse {
        Traverse::Continue
    }
    fn enter_json_exists(&mut self, _json_exists: &'ast ast::JsonExists) -> Traverse {
        Traverse::Continue
    }
    fn exit_json_exists(&mut self, _json_exists: &'ast ast::JsonExists) -> Traverse {
        Traverse::Continue
    }
    fn enter_in(&mut self, _in: &'ast ast::In) -> Traverse {
        Traverse::Continue
    }
    fn exit_in(&mut self, _in: &'ast ast::In) -> Traverse {
        Traverse::Continue
    }
    fn enter_window_call(&mut self, _window_call: &'ast ast::WindowCall) -> Traverse {
        Traverse::Continue
    }
    fn exit_window_call(&mut self, _window_call: &'ast ast::WindowCall) -> Traverse {
        Traverse::Continue
    }
    fn enter_window_function(&mut self, _function: &'ast ast::WindowFunction) -> Traverse {
        Traverse::Continue
    }
    fn exit_window_function(&mut self, _function: &'ast ast::WindowFunction) -> Traverse {
        Traverse::Continue
    }
    fn enter_window_name_or_spec(&mut self, _window: &'ast ast::WindowNameOrSpec) -> Traverse {
        Traverse::Continue
    }
    fn exit_window_name_or_spec(&mut self, _window: &'ast ast::WindowNameOrSpec) -> Traverse {
        Traverse::Continue
    }
    fn enter_window_spec(&mut self, _window_spec: &'ast ast::WindowSpec) -> Traverse {
        Traverse::Continue
    }
    fn exit_window_spec(&mut self, _window_spec: &'ast ast::WindowSpec) -> Traverse {
        Traverse::Continue
    }
    fn enter_is_type(&mut self, _is_type: &'ast ast::IsType) -> Traverse {
        Traverse::Continue
    }
    fn exit_is_type(&mut self, _is_type: &'ast ast::IsType) -> Traverse {
        Traverse::Continue
    }
    fn enter_case(&mut self, _case: &'ast ast::Case) -> Traverse {
        Traverse::Continue
    }
    fn exit_case(&mut self, _case: &'ast ast::Case) -> Traverse {
        Traverse::Continue
    }
    fn enter_simple_case(&mut self, _simple_case: &'ast ast::SimpleCase) -> Traverse {
        Traverse::Continue
    }
    fn exit_simple_case(&mut self, _simple_case: &'ast ast::SimpleCase) -> Traverse {
        Traverse::Continue
    }
    fn enter_searched_case(&mut self, _searched_case: &'ast ast::SearchedCase) -> Traverse {
        Traverse::Continue
    }
    fn exit_searched_case(&mut self, _searched_case: &'ast ast::SearchedCase) -> Traverse {
        Traverse::Continue
    }
    fn enter_expr_pair(&mut self, _expr_pair: &'ast ast::ExprPair) -> Traverse {
        Traverse::Continue
    }
    fn exit_expr_pair(&mut self, _expr_pair: &'ast ast::ExprPair) -> Traverse {
        Traverse::Continue
    }
    fn enter_struct(&mut self, _struct: &'ast ast::Struct) -> Traverse {
        Traverse::Continue
    }
    fn exit_struct(&mut self, _struct: &'ast ast::Struct) -> Traverse {
        Traverse::Continue
    }
    fn enter_map(&mut self, _map: &'ast ast::Map) -> Traverse {
        Traverse::Continue
    }
    fn exit_map(&mut self, _map: &'ast ast::Map) -> Traverse {
        Traverse::Continue
    }
    fn enter_bag(&mut self, _bag: &'ast ast::Bag) -> Traverse {
        Traverse::Continue
    }
    fn exit_bag(&mut self, _bag: &'ast ast::Bag) -> Traverse {
        Traverse::Continue
    }
    fn enter_list(&mut self, _list: &'ast ast::List) -> Traverse {
        Traverse::Continue
    }
    fn exit_list(&mut self, _list: &'ast ast::List) -> Traverse {
        Traverse::Continue
    }
    fn enter_call(&mut self, _call: &'ast ast::Call) -> Traverse {
        Traverse::Continue
    }
    fn exit_call(&mut self, _call: &'ast ast::Call) -> Traverse {
        Traverse::Continue
    }
    fn enter_call_arg(&mut self, _call_arg: &'ast ast::CallArg) -> Traverse {
        Traverse::Continue
    }
    fn exit_call_arg(&mut self, _call_arg: &'ast ast::CallArg) -> Traverse {
        Traverse::Continue
    }
    fn enter_call_arg_named(&mut self, _call_arg_named: &'ast ast::CallArgNamed) -> Traverse {
        Traverse::Continue
    }
    fn exit_call_arg_named(&mut self, _call_arg_named: &'ast ast::CallArgNamed) -> Traverse {
        Traverse::Continue
    }
    fn enter_call_arg_named_type(
        &mut self,
        _call_arg_named_type: &'ast ast::CallArgNamedType,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_call_arg_named_type(
        &mut self,
        _call_arg_named_type: &'ast ast::CallArgNamedType,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        Traverse::Continue
    }
    fn exit_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        Traverse::Continue
    }
    fn enter_path(&mut self, _path: &'ast ast::Path) -> Traverse {
        Traverse::Continue
    }
    fn exit_path(&mut self, _path: &'ast ast::Path) -> Traverse {
        Traverse::Continue
    }
    fn enter_path_step(&mut self, _path_step: &'ast ast::PathStep) -> Traverse {
        Traverse::Continue
    }
    fn exit_path_step(&mut self, _path_step: &'ast ast::PathStep) -> Traverse {
        Traverse::Continue
    }
    fn enter_path_expr(&mut self, _path_expr: &'ast ast::PathExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_path_expr(&mut self, _path_expr: &'ast ast::PathExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_let(&mut self, _let: &'ast ast::Let) -> Traverse {
        Traverse::Continue
    }
    fn exit_let(&mut self, _let: &'ast ast::Let) -> Traverse {
        Traverse::Continue
    }
    fn enter_let_binding(&mut self, _let_binding: &'ast ast::LetBinding) -> Traverse {
        Traverse::Continue
    }
    fn exit_let_binding(&mut self, _let_binding: &'ast ast::LetBinding) -> Traverse {
        Traverse::Continue
    }
    fn enter_from_clause(&mut self, _from_clause: &'ast ast::FromClause) -> Traverse {
        Traverse::Continue
    }
    fn exit_from_clause(&mut self, _from_clause: &'ast ast::FromClause) -> Traverse {
        Traverse::Continue
    }
    fn enter_from_source(&mut self, _from_clause: &'ast ast::FromSource) -> Traverse {
        Traverse::Continue
    }
    fn exit_from_source(&mut self, _from_clause: &'ast ast::FromSource) -> Traverse {
        Traverse::Continue
    }
    fn enter_where_clause(&mut self, _where_clause: &'ast ast::WhereClause) -> Traverse {
        Traverse::Continue
    }
    fn exit_where_clause(&mut self, _where_clause: &'ast ast::WhereClause) -> Traverse {
        Traverse::Continue
    }
    fn enter_having_clause(&mut self, _having_clause: &'ast ast::HavingClause) -> Traverse {
        Traverse::Continue
    }
    fn exit_having_clause(&mut self, _having_clause: &'ast ast::HavingClause) -> Traverse {
        Traverse::Continue
    }
    fn enter_from_let(&mut self, _from_let: &'ast ast::FromLet) -> Traverse {
        Traverse::Continue
    }
    fn exit_from_let(&mut self, _from_let: &'ast ast::FromLet) -> Traverse {
        Traverse::Continue
    }
    fn enter_join(&mut self, _join: &'ast ast::Join) -> Traverse {
        Traverse::Continue
    }
    fn exit_join(&mut self, _join: &'ast ast::Join) -> Traverse {
        Traverse::Continue
    }
    fn enter_join_spec(&mut self, _join_spec: &'ast ast::JoinSpec) -> Traverse {
        Traverse::Continue
    }
    fn exit_join_spec(&mut self, _join_spec: &'ast ast::JoinSpec) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_table(&mut self, _gtable: &'ast ast::GraphTable) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_table(&mut self, _gtable: &'ast ast::GraphTable) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_match(&mut self, _gmatch: &'ast ast::GraphMatch) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_match(&mut self, _gmatch: &'ast ast::GraphMatch) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_pattern(&mut self, _graph_pattern: &'ast ast::GraphPattern) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_pattern(&mut self, _graph_pattern: &'ast ast::GraphPattern) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_path_pattern(
        &mut self,
        _graph_pattern: &'ast ast::GraphPathPattern,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_path_pattern(&mut self, _graph_pattern: &'ast ast::GraphPathPattern) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_path_sub_pattern(
        &mut self,
        _graph_pattern: &'ast ast::GraphPathSubPattern,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_path_sub_pattern(
        &mut self,
        _graph_pattern: &'ast ast::GraphPathSubPattern,
    ) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_match_path_pattern(
        &mut self,
        _graph_pattern: &'ast ast::GraphMatchPathPattern,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_match_path_pattern(
        &mut self,
        _graph_pattern: &'ast ast::GraphMatchPathPattern,
    ) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_match_path_pattern_quantified(
        &mut self,
        _graph_pattern: &'ast ast::GraphMatchPathPatternQuantified,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_match_path_pattern_quantified(
        &mut self,
        _graph_pattern: &'ast ast::GraphMatchPathPatternQuantified,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_graph_match_node(&mut self, _graph_pattern: &'ast ast::GraphMatchNode) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_match_node(&mut self, _graph_pattern: &'ast ast::GraphMatchNode) -> Traverse {
        Traverse::Continue
    }
    fn enter_graph_match_edge(&mut self, _graph_pattern: &'ast ast::GraphMatchEdge) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_match_edge(&mut self, _graph_pattern: &'ast ast::GraphMatchEdge) -> Traverse {
        Traverse::Continue
    }

    fn enter_graph_element_call(&mut self, _call: &'ast ast::GraphElementCall) -> Traverse {
        Traverse::Continue
    }
    fn exit_graph_element_call(&mut self, _call: &'ast ast::GraphElementCall) -> Traverse {
        Traverse::Continue
    }

    fn enter_group_by_expr(&mut self, _group_by_expr: &'ast ast::GroupByExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_group_by_expr(&mut self, _group_by_expr: &'ast ast::GroupByExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_group_key(&mut self, _group_key: &'ast ast::GroupKey) -> Traverse {
        Traverse::Continue
    }
    fn exit_group_key(&mut self, _group_key: &'ast ast::GroupKey) -> Traverse {
        Traverse::Continue
    }
    fn enter_order_by_expr(&mut self, _order_by_expr: &'ast ast::OrderByExpr) -> Traverse {
        Traverse::Continue
    }
    fn exit_order_by_expr(&mut self, _order_by_expr: &'ast ast::OrderByExpr) -> Traverse {
        Traverse::Continue
    }
    fn enter_limit_offset_clause(
        &mut self,
        _limit_offset: &'ast ast::LimitOffsetClause,
    ) -> Traverse {
        Traverse::Continue
    }
    fn exit_limit_offset_clause(
        &mut self,
        _limit_offset: &'ast ast::LimitOffsetClause,
    ) -> Traverse {
        Traverse::Continue
    }
    fn enter_sort_spec(&mut self, _sort_spec: &'ast ast::SortSpec) -> Traverse {
        Traverse::Continue
    }
    fn exit_sort_spec(&mut self, _sort_spec: &'ast ast::SortSpec) -> Traverse {
        Traverse::Continue
    }
    fn enter_custom_type(&mut self, _custom_type: &'ast ast::CustomType) -> Traverse {
        Traverse::Continue
    }
    fn exit_custom_type(&mut self, _custom_type: &'ast ast::CustomType) -> Traverse {
        Traverse::Continue
    }
}

#[cfg(test)]
mod tests {
    use crate::ast;
    use crate::visit::{Traverse, Visit, Visitor};
    use ast::{AstNode, BinOp, BinOpKind, Expr, Lit};
    use partiql_common::node::NodeId;
    use std::ops::AddAssign;

    /// A chain is visited with a loop, in the same order as any other tree.
    #[test]
    fn visit_chain() {
        #[derive(Default)]
        struct Order(Vec<String>);

        impl<'ast> Visitor<'ast> for Order {
            fn enter_ast_node(&mut self, id: NodeId) -> Traverse {
                self.0.push(format!("+{}", id.0));
                Traverse::Continue
            }
            fn exit_ast_node(&mut self, id: NodeId) -> Traverse {
                self.0.push(format!("-{}", id.0));
                Traverse::Continue
            }
            fn enter_expr(&mut self, _: &'ast Expr) -> Traverse {
                self.0.push("(".into());
                Traverse::Continue
            }
            fn exit_expr(&mut self, _: &'ast Expr) -> Traverse {
                self.0.push(")".into());
                Traverse::Continue
            }
            fn enter_bin_op(&mut self, op: &'ast BinOp) -> Traverse {
                self.0.push(format!("{:?}", op.kind));
                Traverse::Continue
            }
            fn exit_bin_op(&mut self, op: &'ast BinOp) -> Traverse {
                self.0.push(format!("/{:?}", op.kind));
                Traverse::Continue
            }
        }

        let lit = |id| {
            Box::new(Expr::Lit(AstNode {
                id: NodeId(id),
                node: Lit::Null,
            }))
        };
        let op = |id, kind, lhs, rhs| {
            Box::new(Expr::BinOp(AstNode {
                id: NodeId(id),
                node: BinOp { kind, lhs, rhs },
            }))
        };
        // ((1 + 2) - 3) * 4
        let chain = op(5, BinOpKind::Add, lit(1), lit(2));
        let chain = op(6, BinOpKind::Sub, chain, lit(3));
        let chain = op(7, BinOpKind::Mul, chain, lit(4));
        let mut order = Order::default();
        assert_eq!(chain.visit(&mut order), Traverse::Continue);
        assert_eq!(
            order.0.join(" "),
            "( +7 Mul ( +6 Sub ( +5 Add ( +1 -1 ) ( +2 -2 ) /Add -5 ) ( +3 -3 ) /Sub -6 ) \
             ( +4 -4 ) /Mul -7 )"
        );
    }

    #[test]
    fn visit_accum() {
        #[derive(Default)]
        struct Accum {
            val: Option<i64>,
        }

        impl<'ast> Visitor<'ast> for Accum {
            fn enter_lit(&mut self, literal: &'ast Lit) -> Traverse {
                match literal {
                    Lit::Int8Lit(l) => self.val.get_or_insert(0i64).add_assign(i64::from(*l)),
                    Lit::Int16Lit(l) => self.val.get_or_insert(0i64).add_assign(i64::from(*l)),
                    Lit::Int32Lit(l) => self.val.get_or_insert(0i64).add_assign(i64::from(*l)),
                    Lit::Int64Lit(l) => self.val.get_or_insert(0i64).add_assign(l),
                    _ => {}
                }
                Traverse::Continue
            }
        }

        fn create_bin_op(op: BinOpKind, lhs: Expr, rhs: Expr) -> Expr {
            Expr::BinOp(AstNode {
                id: NodeId(1),
                node: BinOp {
                    kind: op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
            })
        }

        fn create_bin_op_lit(op: BinOpKind, lhs: Lit, rhs: Lit) -> Expr {
            let lhs = Expr::Lit(AstNode {
                id: NodeId(1),
                node: lhs,
            });
            let rhs = Expr::Lit(AstNode {
                id: NodeId(1),
                node: rhs,
            });
            create_bin_op(op, lhs, rhs)
        }

        let lhs = create_bin_op_lit(BinOpKind::Add, Lit::Int32Lit(5), Lit::Int16Lit(4));
        let rhs = create_bin_op_lit(BinOpKind::Mul, Lit::Int8Lit(-20), Lit::Int64Lit(3000));
        let ast = create_bin_op(BinOpKind::Div, lhs, rhs);

        let mut acc = Accum::default();

        use super::Visit;
        assert_eq!(Traverse::Continue, ast.visit(&mut acc));

        let val = acc.val;
        assert!(matches!(val, Some(2989)));
    }
}
