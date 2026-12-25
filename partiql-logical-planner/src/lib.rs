#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

use crate::dml::{dml_target, lower_drop_table, lower_targets};
use crate::lower::{symprim_to_binding, Lowerer};

use partiql_ast::ast;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_logical as logical;
use partiql_parser::Parsed;

use partiql_catalog::catalog::SharedCatalog;

mod builtins;
mod dml;
mod functions;
mod graph;
mod graph_ddl;
mod lower;
mod typer;

pub use crate::lower::VarRefResolution;

/// Plans parsed queries over the tables and functions of a catalog.
///
/// A GROUP BY key can name a SELECT alias, as in `SELECT t.a + 1 AS x ... GROUP BY x`. As in SQL, a
/// column comes first: the alias is the key only when the query is not valid SQL without it. So
/// `SELECT 1 AS b ... GROUP BY b` groups by the column `b`, where the PartiQL spec (11.2.4) groups by
/// the value `1`. If the catalog has a closed row type without `b` for the only table, `b` is the
/// alias, so a schema can change what the key is.
pub struct LogicalPlanner<'c> {
    catalog: &'c dyn SharedCatalog,
    var_resolution: VarRefResolution,
}

/// The query in `query`, if `query` is only a query in parentheses: an INSERT stores the same rows
/// for both. In an expression, a query in parentheses is one value instead.
fn without_parentheses(mut query: &ast::AstNode<ast::Query>) -> &ast::AstNode<ast::Query> {
    while let (ast::QuerySet::Expr(expr), None, None) = (
        &query.node.set.node,
        &query.node.order_by,
        &query.node.limit_offset,
    ) {
        let ast::Expr::Query(inner) = &**expr else {
            break;
        };
        query = inner;
    }
    query
}

/// The uniform "DDL not yet lowerable" error, shared by every DDL-rejection site.
#[inline]
fn ddl_not_yet_implemented() -> AstTransformationError {
    AstTransformationError {
        errors: vec![AstTransformError::NotYetImplemented(
            "DDL statement lowering".to_string(),
        )],
    }
}

impl<'c> LogicalPlanner<'c> {
    pub fn new(catalog: &'c dyn SharedCatalog) -> Self {
        Self::with_var_resolution(catalog, VarRefResolution::default())
    }

    pub fn with_var_resolution(
        catalog: &'c dyn SharedCatalog,
        var_resolution: VarRefResolution,
    ) -> Self {
        LogicalPlanner {
            catalog,
            var_resolution,
        }
    }

    /// Lower a single parsed statement into a top-level [`logical::LogicalStatement`].
    ///
    /// This is the full-fidelity entry point: it preserves the statement
    /// category (query vs. DDL). Iterating a multi-statement parse is the caller's concern. [`Self::lower`]
    /// is a back-compat shim over this.
    #[inline]
    pub fn lower_statement(
        &self,
        stmt: &ast::AstNode<ast::Statement>,
    ) -> Result<logical::LogicalStatement, AstTransformationError> {
        match &stmt.node {
            ast::Statement::Query(q) => {
                let plan = self.lower_query(q)?;
                Ok(logical::LogicalStatement::Query(plan))
            }
            ast::Statement::Ddl(ast::DdlOp::CreateTable(ct)) => {
                let table_name = symprim_to_binding(&ct.table_name)
                    .map_err(|e| AstTransformationError { errors: vec![e] })?;
                match &ct.as_query {
                    None => Ok(logical::LogicalStatement::CreateTable { table_name }),
                    Some(inner) => {
                        // `as_query` is a `TopLevelQuery` (it may carry a `WITH` clause),
                        // so it feeds the existing pipeline directly — no wrapping needed.
                        let plan = self.lower_query(&inner.node)?;
                        Ok(logical::LogicalStatement::CreateTableAs {
                            table_name,
                            query: plan,
                        })
                    }
                }
            }
            ast::Statement::Ddl(ast::DdlOp::CreatePropertyGraph(create)) => {
                let def = graph_ddl::lower_create_property_graph(self.catalog, create)?;
                Ok(logical::LogicalStatement::CreatePropertyGraph(Box::new(
                    def,
                )))
            }
            ast::Statement::Ddl(ast::DdlOp::DropPropertyGraph(drop)) => {
                let name = graph_ddl::lower_drop_property_graph(drop)?;
                Ok(logical::LogicalStatement::DropPropertyGraph { name })
            }
            ast::Statement::Ddl(ast::DdlOp::DropTable(drop)) => {
                let table_name = lower_drop_table(drop)?;
                Ok(logical::LogicalStatement::DropTable {
                    table_name,
                    if_exists: drop.if_exists,
                })
            }
            ast::Statement::Ddl(_) => Err(ddl_not_yet_implemented()),
            ast::Statement::Dml(dml) => match &dml.op {
                ast::DmlOp::Insert(insert) => {
                    // The spec-general Expr target is narrowed to a bare table-name
                    // VarRef here; qualified/path targets are spec-legal but not yet
                    // lowered.
                    let table_name = match &*insert.target {
                        ast::Expr::VarRef(v) => symprim_to_binding(&v.node.name)
                            .map_err(|e| AstTransformationError { errors: vec![e] })?,
                        _ => {
                            return Err(AstTransformationError {
                                errors: vec![AstTransformError::NotYetImplemented(
                                    "INSERT target other than a bare table name".to_string(),
                                )],
                            })
                        }
                    };
                    // `Expr::Query` holds a bare `Query`, but `lower_query` needs a
                    // `TopLevelQuery`; `with: None` is inert (a bare Query carries no CTE).
                    let query = match &*insert.values {
                        ast::Expr::Query(q) => {
                            let wrapped = ast::TopLevelQuery {
                                with: None,
                                query: without_parentheses(q).clone(),
                            };
                            self.lower_query(&wrapped)?
                        }
                        _ => {
                            return Err(AstTransformationError {
                                errors: vec![AstTransformError::NotYetImplemented(
                                    "INSERT source must be a query".to_string(),
                                )],
                            })
                        }
                    };
                    Ok(logical::LogicalStatement::InsertInto { table_name, query })
                }
                ast::DmlOp::Delete(_) => self.lower_delete(dml),
                ast::DmlOp::Set(set) => self.lower_update(dml, set),
                _ => Err(AstTransformationError {
                    errors: vec![AstTransformError::NotYetImplemented(
                        "this DML statement".to_string(),
                    )],
                }),
            },
            _ => Err(AstTransformationError {
                errors: vec![AstTransformError::NotYetImplemented(
                    "statement kind".to_string(),
                )],
            }),
        }
    }

    /// Lower a parsed statement into a relational plan.
    ///
    /// Back-compat shim over [`Self::lower_statement`]: returns the inner
    /// [`logical::LogicalPlan`] for a query, and rejects DDL/DML so existing
    /// callers (which only handle queries) keep their current contract.
    #[inline]
    pub fn lower(
        &self,
        parsed: &Parsed<'_>,
    ) -> Result<logical::LogicalPlan<logical::BindingsOp>, AstTransformationError> {
        // This shim only handles a single statement; multi-statement iteration is
        // not its job (the relational-plan return type can carry just one query).
        let [stmt] = parsed.statements.as_slice() else {
            return Err(AstTransformationError {
                errors: vec![AstTransformError::NotYetImplemented(
                    "multi-statement input".to_string(),
                )],
            });
        };
        // Reject DDL/DML at the front door so this shim returns a uniform category
        // error rather than leaking an inner-query error. These are surfaced as
        // plans via `lower_statement`.
        match stmt.node {
            ast::Statement::Ddl(_) => return Err(ddl_not_yet_implemented()),
            ast::Statement::Dml(_) => {
                return Err(AstTransformationError {
                    errors: vec![AstTransformError::NotYetImplemented(
                        "DML statement lowering".to_string(),
                    )],
                })
            }
            ast::Statement::Query(_) => {}
            _ => {
                return Err(AstTransformationError {
                    errors: vec![AstTransformError::NotYetImplemented(
                        "statement kind".to_string(),
                    )],
                })
            }
        }
        match self.lower_statement(stmt)? {
            logical::LogicalStatement::Query(plan) => Ok(plan),
            // Non-query statements are rejected at the front door above; this arm
            // is a defensive fallback.
            _ => Err(ddl_not_yet_implemented()),
        }
    }

    fn lower_delete(
        &self,
        dml: &ast::Dml,
    ) -> Result<logical::LogicalStatement, AstTransformationError> {
        let (table_name, target) = dml_target("DELETE", dml)?;
        let query = Lowerer::new(self.catalog, self.var_resolution).lower_row_changes(
            target,
            None,
            dml.where_clause.as_deref(),
        )?;
        Ok(logical::LogicalStatement::Delete { table_name, query })
    }

    fn lower_update(
        &self,
        dml: &ast::Dml,
        set: &ast::Set,
    ) -> Result<logical::LogicalStatement, AstTransformationError> {
        let (table_name, target) = dml_target("UPDATE", dml)?;
        let targets = lower_targets(&set.assignments)
            .map_err(|e| AstTransformationError { errors: vec![e] })?;
        let query = Lowerer::new(self.catalog, self.var_resolution).lower_row_changes(
            target,
            Some(&set.assignments),
            dml.where_clause.as_deref(),
        )?;
        Ok(logical::LogicalStatement::Update {
            table_name,
            targets,
            query,
        })
    }

    /// Shared lowering of a `TopLevelQuery`.
    #[inline]
    fn lower_query(
        &self,
        query: &ast::TopLevelQuery,
    ) -> Result<logical::LogicalPlan<logical::BindingsOp>, AstTransformationError> {
        Lowerer::new(self.catalog, self.var_resolution).lower(query)
    }
}
