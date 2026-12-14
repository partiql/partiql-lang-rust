//! The catalogs the golden records are planned against, as [`partiql_catalog::typed`]
//! catalogs.
//!
//! The tables come from the shared catalogs of `partiql-tests` (its
//! `partiql-tests-typing/catalogs`, read by [`crate::typing::load_catalogs`]), which hold the
//! types the reference test fixtures resolve to. Two things differ from what the records were
//! planned against, and [`load`] undoes both: the shared catalogs add an `examples` catalog of
//! their own, and they name some columns after their resolved type
//! ([`SOURCE_COLUMN_NAMES`]). A third difference is not undone: the shared catalogs leave out
//! `pql` `main.closed_ordered_duplicates_struct`, which no record scans.

use std::fmt;
use std::sync::Arc;

use partiql_catalog::typed::{
    Identifier, Name, Namespace, Session, SessionError, Table, TypedCatalog,
};
use partiql_types::{ArrayType, BagType, PartiqlShape, Static, StructField, StructType};

use crate::golden::{err, Error, Record};

/// One fixture catalog: its tables, each with the exact name it was loaded under.
pub struct FixtureCatalog {
    name: String,
    tables: Vec<Table>,
}

impl fmt::Debug for FixtureCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixtureCatalog")
            .field("name", &self.name)
            .field("tables", &self.tables.len())
            .finish()
    }
}

impl FixtureCatalog {
    /// A catalog with `tables`.
    pub fn new(name: impl Into<String>, tables: Vec<Table>) -> Self {
        FixtureCatalog {
            name: name.into(),
            tables,
        }
    }

    /// The tables, in load order.
    pub fn tables(&self) -> &[Table] {
        &self.tables
    }
}

impl TypedCatalog for FixtureCatalog {
    fn name(&self) -> &str {
        &self.name
    }

    fn get_table(&self, _session: &Session, name: &Name) -> Option<Table> {
        self.tables.iter().find(|t| t.name() == name).cloned()
    }

    /// The longest prefix of `identifier` that names a table, a regular part matching ignoring
    /// case and a delimited part exactly; two tables matching the same prefix are ambiguous.
    fn resolve_table(&self, _session: &Session, identifier: &Identifier) -> Option<Name> {
        let parts: Vec<_> = identifier.parts().collect();
        for len in (1..=parts.len()).rev() {
            let mut found = self.tables.iter().filter(|t| {
                let names: Vec<&str> = t.name().parts().collect();
                names.len() == len && parts.iter().zip(&names).all(|(p, n)| p.matches(n))
            });
            match (found.next(), found.next()) {
                (Some(t), None) => return Some(t.name().clone()),
                (Some(_), Some(_)) => return None,
                _ => {}
            }
        }
        None
    }
}

/// The columns the shared catalogs name after their resolved type rather than their source
/// declaration, as `(catalog, table path, name in the shared catalog, source name)`. The golden
/// records were planned against the source names, so [`load`] gives these columns their source
/// names back.
pub const SOURCE_COLUMN_NAMES: &[(&str, &[&str], &str, &str)] = &[
    ("pql", &["numbers"], "doubles_from_float32", "float32s"),
    (
        "pql",
        &["numbers"],
        "nullable_doubles_from_float32",
        "nullable_float32s",
    ),
    ("pql", &["t_item"], "t_numeric_38_0", "t_int"),
    ("pql", &["t_item"], "t_decimal_38_0", "t_decimal"),
    ("pql", &["t_item"], "t_decimal_10_5_b", "t_decimal_5_3"),
    ("pql", &["t_item"], "t_double_from_float32", "t_float32"),
    ("pql", &["t_item"], "t_double", "t_float64"),
    (
        "pql",
        &["t_item"],
        "t_string_from_varchar_10",
        "t_varchar_10",
    ),
    ("pql", &["t_item"], "t_string_from_varchar_5", "t_varchar_5"),
    ("pql", &["t_item"], "t_string_from_char_10", "t_char_10"),
    ("pql", &["t_item"], "t_string_from_char_5", "t_char_5"),
    ("pql", &["t_item"], "t_dynamic_num_exact", "t_num_exact"),
    ("pql", &["t_item"], "t_dynamic_str", "t_str"),
];

/// The catalog the shared catalogs add for their own examples; the golden records were not
/// planned against it.
pub const EXAMPLES_CATALOG: &str = "examples";

/// `shape` with the row field `from` renamed `to`, in the row the shape is or, through bags and
/// arrays, holds. Returns how many fields were renamed.
fn rename_field(shape: &PartiqlShape, from: &str, to: &str) -> (PartiqlShape, usize) {
    let PartiqlShape::Static(st) = shape else {
        return (shape.clone(), 0);
    };
    match st.ty() {
        Static::Bag(b) => {
            let (el, n) = rename_field(b.element_type(), from, to);
            (PartiqlShape::of(Static::Bag(BagType::new(Box::new(el)))), n)
        }
        Static::Array(a) => {
            let (el, n) = rename_field(a.element_type(), from, to);
            (
                PartiqlShape::of(Static::Array(ArrayType::new(Box::new(el)))),
                n,
            )
        }
        Static::Struct(s) if *s == StructType::new_row(s.fields().cloned()) => {
            let mut n = 0;
            let fields: Vec<StructField> = s
                .fields()
                .map(|f| {
                    if f.name() == from {
                        n += 1;
                        StructField::new(to, f.ty().clone())
                    } else {
                        f.clone()
                    }
                })
                .collect();
            (
                PartiqlShape::of(Static::Struct(StructType::new_row(fields))),
                n,
            )
        }
        _ => (shape.clone(), 0),
    }
}

/// Gives the columns of [`SOURCE_COLUMN_NAMES`] their source names. Each must name exactly one
/// column of an existing table, so that a regeneration that renames them again fails here.
pub fn restore_source_names(catalogs: &mut [FixtureCatalog]) -> Result<(), Error> {
    for (catalog, path, recorded, source) in SOURCE_COLUMN_NAMES {
        let name = Name::of(path.iter().copied()).expect("a table path");
        let table = catalogs
            .iter_mut()
            .find(|c| c.name == *catalog)
            .and_then(|c| c.tables.iter_mut().find(|t| *t.name() == name))
            .ok_or_else(|| err(format!("{catalog} {path:?}: no such table")))?;
        let (shape, n) = rename_field(table.schema(), recorded, source);
        if n != 1 {
            return Err(err(format!(
                "{catalog} {path:?}: {n} columns named {recorded}, want 1"
            )));
        }
        *table = Table::new(name, shape);
    }
    Ok(())
}

/// The catalogs the golden records are planned against: the shared catalogs
/// ([`crate::typing::load_catalogs`]) other than [`EXAMPLES_CATALOG`], with the
/// [`SOURCE_COLUMN_NAMES`] restored.
pub fn load() -> Result<Vec<FixtureCatalog>, Error> {
    let root = crate::typing::typing_root();
    crate::typing::check_version(&root)?;
    let mut catalogs: Vec<FixtureCatalog> = crate::typing::load_catalogs(&root)?
        .into_iter()
        .filter(|c| c.name != EXAMPLES_CATALOG)
        .collect();
    restore_source_names(&mut catalogs)?;
    Ok(catalogs)
}

/// The session a record was planned in: its current catalog and namespace, over `catalogs`.
pub fn session(
    record: &Record,
    catalogs: &[Arc<dyn TypedCatalog>],
) -> Result<Session, SessionError> {
    Session::builder()
        .catalog(record.catalog.clone())
        .namespace(Namespace::of(record.namespace.iter().cloned()))
        .catalogs(catalogs.iter().cloned())
        .build()
}

#[cfg(test)]
mod tests {
    use super::{rename_field, restore_source_names, FixtureCatalog, SOURCE_COLUMN_NAMES};
    use crate::ir::canonical_shape;
    use partiql_catalog::typed::{Name, Table};
    use partiql_types::{BagType, PartiqlShape, Static, StructField, StructType};
    use serde_json::json;

    fn int() -> PartiqlShape {
        PartiqlShape::of(Static::Int32)
    }

    fn bag_of_row(names: &[&str]) -> PartiqlShape {
        let fields = names.iter().map(|n| StructField::new(n, int()));
        let row = PartiqlShape::of(Static::Struct(StructType::new_row(fields)));
        PartiqlShape::of(Static::Bag(BagType::new(Box::new(row))))
    }

    #[test]
    fn a_renamed_column_gets_its_source_name_through_bags() {
        let (s, n) = rename_field(
            &bag_of_row(&["a", "t_double", "b"]),
            "t_double",
            "t_float64",
        );
        assert_eq!(n, 1);
        assert_eq!(
            canonical_shape(&s),
            json!({"code": "BAG", "element": {"code": "ROW", "fields": [
                ["a", {"code": "INTEGER"}], ["t_float64", {"code": "INTEGER"}],
                ["b", {"code": "INTEGER"}]]}})
        );
        // Not a row: nothing to rename.
        assert_eq!(rename_field(&PartiqlShape::Dynamic, "a", "b").1, 0);
    }

    fn catalog(columns: &[&str]) -> Vec<FixtureCatalog> {
        let t = |p: &str, ty| Table::new(Name::of([p]).expect("name"), ty);
        vec![FixtureCatalog::new(
            "pql",
            vec![
                t("numbers", bag_of_row(columns)),
                t("t_item", bag_of_row(columns)),
            ],
        )]
    }

    #[test]
    fn restoring_needs_each_recorded_name_exactly_once() {
        let recorded: Vec<&str> = SOURCE_COLUMN_NAMES.iter().map(|e| e.2).collect();
        let mut ok = catalog(&recorded);
        restore_source_names(&mut ok).expect("restores");
        // A recorded name missing (a regeneration renamed it again) is an error, and so is a
        // recorded name given twice.
        assert!(restore_source_names(&mut catalog(&recorded[1..])).is_err());
        let mut twice = recorded.clone();
        twice.push(recorded[0]);
        assert!(restore_source_names(&mut catalog(&twice)).is_err());
        assert!(restore_source_names(&mut []).is_err());
    }
}
