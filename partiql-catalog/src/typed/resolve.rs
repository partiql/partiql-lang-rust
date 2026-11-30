//! Resolving a table identifier against a session's catalogs.

use super::catalog::{CatalogNameAmbiguous, Table, TypedCatalog};
use super::identifier::{IdentPart, Identifier, Name};
use super::session::Session;
use std::sync::Arc;

/// The errors of [`resolve_table`].
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResolveError {
    /// The session's current catalog is not one of its catalogs: the condition that
    /// [`super::SessionError::UnknownCurrentCatalog`], of the same name, reports at build time. A session built with
    /// [`super::SessionBuilder::build`] always has its current catalog, so this does not occur
    /// for one.
    #[error(
        "Current catalog does not exist: {}",
        super::catalog::quote_name(.0)
    )]
    UnknownCurrentCatalog(String),
    /// A catalog-qualified identifier's first part matches several catalogs ignoring case.
    #[error(transparent)]
    CatalogNameAmbiguous(#[from] CatalogNameAmbiguous),
}

/// A resolved table: the catalog it is in, the table, and the identifier's parts after the
/// table's name, which are a path into the table.
///
/// It deliberately has no equality: a derived one would not be a "same table, same path" test.
/// The path's [`IdentPart`]s compare by text only, so `orders.X` and `orders."X"` would be equal
/// although one step ignores case and the other does not; and through
/// [`super::LegacyCatalogAdapter`] over a catalog that does not report registered names, whose
/// names are then as written, `orders` and `ORDERS` resolve to the same entry but would be
/// unequal. Compare the fields a use needs instead.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone)]
pub struct ResolvedTable {
    catalog: String,
    table: Table,
    path: Vec<IdentPart>,
}

impl ResolvedTable {
    /// The name of the catalog the table is in.
    #[must_use]
    pub fn catalog(&self) -> &str {
        &self.catalog
    }

    /// The table.
    #[must_use]
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The parts of the identifier after the table's name.
    #[must_use]
    pub fn path(&self) -> &[IdentPart] {
        &self.path
    }
}

/// The table that `identifier` names in `session`, or `None`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
///
/// The lookups are, in order:
///
/// 1. in the current catalog, with the session namespace prepended to `identifier` (as
///    delimited parts; a table whose name is no longer than the namespace is not a match), or,
///    if the current catalog has no namespaces
///    ([`TypedCatalog::has_namespaces`]), as written, so the namespace is never matched against
///    a table name;
/// 2. if `identifier` is qualified, in the current catalog as written (schema-qualified);
/// 3. if `identifier` is qualified, in the catalog its first part names, matched as that part
///    is written (regular: ignoring case, an error if that matches several; delimited:
///    exactly), with the remaining parts (catalog-qualified).
///
/// The first lookup whose catalog resolves a name that it also has a table for wins (except a
/// step-1 match no longer than the namespace, which is skipped), so a table in the current
/// catalog named like a catalog shadows that catalog's qualifier. The path is the parts of the
/// looked-up identifier after as many parts as the table's name has (none if the
/// name has as many or more).
pub fn resolve_table(
    session: &Session,
    identifier: &Identifier,
) -> Result<Option<ResolvedTable>, ResolveError> {
    let current = session
        .catalogs()
        .get_catalog(session.catalog(), false)?
        .ok_or_else(|| ResolveError::UnknownCurrentCatalog(session.catalog().to_string()))?;

    // 1. The current catalog and namespace; a catalog without namespaces gets the identifier
    // as written. A match that is only the prepended namespace names no table the query wrote.
    let (path, prefix) = match session.namespace().as_identifier() {
        Some(namespace) if current.has_namespaces() => {
            (namespace.append(identifier), session.namespace().len())
        }
        _ => (identifier.clone(), 0),
    };
    if let Some(found) = lookup(session, &current, &path) {
        if found.table.name().len() > prefix {
            return Ok(Some(found));
        }
    }
    if !identifier.has_qualifier() {
        return Ok(None);
    }

    // 2. A schema-qualified identifier; without a prepended namespace, the same lookup as 1.
    if !session.namespace().is_empty() && current.has_namespaces() {
        if let Some(found) = lookup(session, &current, identifier) {
            return Ok(Some(found));
        }
    }

    // 3. A catalog-qualified identifier.
    let Some((head, rest)) = identifier.qualifier().split_first() else {
        return Ok(None);
    };
    let Some(catalog) = session
        .catalogs()
        .get_catalog(head.text(), head.is_regular())?
    else {
        return Ok(None);
    };
    let tail = Identifier::new(rest.to_vec(), identifier.identifier().clone());
    Ok(lookup(session, &catalog, &tail))
}

fn lookup(
    session: &Session,
    catalog: &Arc<dyn TypedCatalog>,
    path: &Identifier,
) -> Option<ResolvedTable> {
    let name = catalog.resolve_table(session, path)?;
    let table = catalog.get_table(session, &name)?;
    let path = unmatched(path, table.name());
    Some(ResolvedTable {
        catalog: catalog.name().to_string(),
        table,
        path,
    })
}

/// The parts of `path` after as many parts as `name` (the table's name) has.
fn unmatched(path: &Identifier, name: &Name) -> Vec<IdentPart> {
    path.parts().skip(name.len()).cloned().collect()
}
