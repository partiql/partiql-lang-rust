//! The fixture catalogs: Ion schema files loaded into [`partiql_catalog::typed`] catalogs with
//! the rules the reference typing cases are planned with.
//!
//! Layout (under `data/catalogs`):
//! - `default/<catalog>/<namespace..>/<table>.ion`: table `<namespace..>.<table>` of catalog
//!   `<catalog>` (for example `default/pql/main/T.ion` is `main.T` in `pql`);
//! - `tpc_ds/<table>.ion`: table `<table>` of catalog `tpc_ds`.
//!
//! A schema file holds one Ion value, a type:
//! - a string names an atomic type: `any` (DYNAMIC), `bool`, `int16`, `int32`, `int64`, `int`
//!   (NUMERIC(38,0)), `decimal` (DECIMAL(38,0)), `float32` and `float64` (both DOUBLE), `string`,
//!   `blob` and `clob` (length 2147483647), `date`, `time` and `timestamp` (precision 6);
//! - a list is a union: one distinct member is that member, more are DYNAMIC;
//! - a struct `{type: ..}` is `bag` or `list` (`items`), `decimal` (`precision`, `scale`),
//!   `string` (any length constraint is dropped: STRING), or `struct` (`fields`, a list of
//!   `{name, type}`, and `constraints`, symbols among `closed`, `ordered`, `unique`). A closed
//!   struct is a ROW of its fields in declaration order, ordered or not; an open struct is
//!   STRUCT, its fields dropped.
//!
//! Anything else (`int8`, `symbol`, `sexp`, `interval`, ..) is an error, as in the reference.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use ion_rs::{Element, IonType};
use partiql_catalog::typed::{
    Identifier, Name, Namespace, Session, SessionError, Table, TypedCatalog,
};
use partiql_types::{
    ArrayType, BagType, PartiqlNoIdShapeBuilder, PartiqlShape, Static, StructField, StructType,
};

use crate::golden::{err, walk, Error, Record};

/// Length the reference gives an unconstrained BLOB or CLOB.
pub const LOB_LENGTH: usize = 2_147_483_647;

/// Precision the reference gives a TIME or TIMESTAMP without one.
pub const DEFAULT_TIME_PRECISION: usize = 6;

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

fn text_of<'a>(e: &'a Element, what: &str) -> Result<&'a str, Error> {
    e.as_text()
        .ok_or_else(|| err(format!("{what}: not a string or symbol")))
}

fn count_of(e: Option<&Element>, what: &str) -> Result<usize, Error> {
    e.and_then(Element::as_usize)
        .ok_or_else(|| err(format!("{what}: not a non-negative integer")))
}

/// The shape of one schema type (see the module documentation).
pub fn shape_of(e: &Element, what: &str) -> Result<PartiqlShape, Error> {
    shape(&mut PartiqlNoIdShapeBuilder::default(), e, what)
}

fn shape(b: &mut PartiqlNoIdShapeBuilder, e: &Element, what: &str) -> Result<PartiqlShape, Error> {
    match e.ion_type() {
        IonType::String | IonType::Symbol => atomic(text_of(e, what)?, what),
        IonType::List => {
            let mut members: Vec<PartiqlShape> = Vec::new();
            for (i, m) in e
                .as_sequence()
                .into_iter()
                .flat_map(|s| s.elements())
                .enumerate()
            {
                let s = shape(b, m, &format!("{what}[{i}]"))?;
                if !members.contains(&s) {
                    members.push(s);
                }
            }
            match members.len() {
                0 => Ok(PartiqlShape::Dynamic),
                1 => Ok(members.remove(0)),
                _ => Ok(PartiqlShape::Dynamic),
            }
        }
        IonType::Struct => complex(b, e, what),
        t => Err(err(format!(
            "{what}: a type is a string, list or struct, not {t:?}"
        ))),
    }
}

fn atomic(name: &str, what: &str) -> Result<PartiqlShape, Error> {
    Ok(match name {
        "any" => PartiqlShape::Dynamic,
        "bool" => PartiqlShape::of(Static::Bool),
        "int16" => PartiqlShape::of(Static::Int16),
        "int32" => PartiqlShape::of(Static::Int32),
        "int64" => PartiqlShape::of(Static::Int64),
        "int" => PartiqlShape::of(Static::NumericP(38, 0)),
        "decimal" => PartiqlShape::of(Static::DecimalP(38, 0)),
        "float32" | "float64" => PartiqlShape::of(Static::Float64),
        "string" => PartiqlShape::of(Static::String),
        "blob" => PartiqlShape::of(Static::Blob(LOB_LENGTH)),
        "clob" => PartiqlShape::of(Static::Clob(LOB_LENGTH)),
        "date" => PartiqlShape::of(Static::Date),
        "time" => PartiqlShape::of(Static::Time(DEFAULT_TIME_PRECISION)),
        "timestamp" => PartiqlShape::of(Static::Timestamp(DEFAULT_TIME_PRECISION)),
        other => return Err(err(format!("{what}: unsupported type `{other}`"))),
    })
}

fn complex(
    b: &mut PartiqlNoIdShapeBuilder,
    e: &Element,
    what: &str,
) -> Result<PartiqlShape, Error> {
    let s = e
        .as_struct()
        .ok_or_else(|| err(format!("{what}: not a struct")))?;
    let get = |k: &str| s.get(k);
    let ty = text_of(
        get("type").ok_or_else(|| err(format!("{what}: missing `type`")))?,
        what,
    )?;
    let items = |b: &mut PartiqlNoIdShapeBuilder| -> Result<PartiqlShape, Error> {
        let i = get("items").ok_or_else(|| err(format!("{what}: missing `items`")))?;
        shape(b, i, &format!("{what}.items"))
    };
    Ok(match ty {
        "bag" => {
            let i = items(b)?;
            PartiqlShape::of(Static::Bag(BagType::new(Box::new(i))))
        }
        "list" => {
            let i = items(b)?;
            PartiqlShape::of(Static::Array(ArrayType::new(Box::new(i))))
        }
        "decimal" => {
            let p = count_of(get("precision"), &format!("{what}.precision"))?;
            let sc = count_of(get("scale"), &format!("{what}.scale"))?;
            PartiqlShape::of(Static::DecimalP(p, sc))
        }
        "string" => PartiqlShape::of(Static::String),
        "struct" => {
            let mut closed = false;
            if let Some(c) = get("constraints") {
                let c = c
                    .as_sequence()
                    .ok_or_else(|| err(format!("{what}.constraints: not a list")))?;
                for k in c.elements() {
                    match text_of(k, what)? {
                        "closed" => closed = true,
                        "ordered" | "unique" => {}
                        o => return Err(err(format!("{what}: unknown struct constraint `{o}`"))),
                    }
                }
            }
            let fields = get("fields")
                .and_then(Element::as_sequence)
                .ok_or_else(|| err(format!("{what}: `fields` is not a list")))?;
            let mut out = Vec::new();
            for (i, f) in fields.elements().enumerate() {
                let at = format!("{what}.fields[{i}]");
                let f = f
                    .as_struct()
                    .ok_or_else(|| err(format!("{at}: not a struct")))?;
                let name = text_of(
                    f.get("name")
                        .ok_or_else(|| err(format!("{at}: missing `name`")))?,
                    &at,
                )?;
                let t = f
                    .get("type")
                    .ok_or_else(|| err(format!("{at}: missing `type`")))?;
                out.push(StructField::new(
                    name,
                    shape(b, t, &format!("{at}.{name}"))?,
                ));
            }
            if closed {
                PartiqlShape::of(Static::Struct(StructType::new_row(out)))
            } else {
                PartiqlShape::of(Static::Struct(StructType::new_any()))
            }
        }
        other => return Err(err(format!("{what}: unknown complex type `{other}`"))),
    })
}

/// Reads one schema file's type.
pub fn read_schema(path: &Path) -> Result<PartiqlShape, Error> {
    let bytes = fs::read(path).map_err(|e| err(format!("read {}: {e}", path.display())))?;
    let e = Element::read_one(bytes).map_err(|e| err(format!("{}: {e}", path.display())))?;
    shape_of(&e, &path.display().to_string())
}

/// Loads every catalog under `root` (`data/catalogs`), sorted by name, each catalog's tables
/// in path order.
pub fn load_from(root: &Path) -> Result<Vec<FixtureCatalog>, Error> {
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    let mut catalogs: Vec<FixtureCatalog> = Vec::new();
    for f in files {
        let stem = f
            .strip_suffix(".ion")
            .ok_or_else(|| err(format!("catalogs/{f}: not an .ion file")))?;
        let parts: Vec<&str> = stem.split('/').collect();
        let (catalog, table) = match parts.as_slice() {
            ["default", "tpc_ds", ..] => {
                return Err(err(format!(
                    "catalogs/{f}: `tpc_ds` is its own catalog root"
                )))
            }
            ["default", catalog, table @ ..] if !table.is_empty() => (*catalog, table.to_vec()),
            ["tpc_ds", table] => ("tpc_ds", vec![*table]),
            _ => return Err(err(format!("catalogs/{f}: not a known catalog layout"))),
        };
        let name = Name::of(table).ok_or_else(|| err(format!("catalogs/{f}: empty name")))?;
        let schema = read_schema(&root.join(&f))?;
        let t = Table::new(name, schema);
        match catalogs.iter_mut().find(|c| c.name == catalog) {
            Some(c) => c.tables.push(t),
            None => catalogs.push(FixtureCatalog::new(catalog, vec![t])),
        }
    }
    catalogs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(catalogs)
}

/// [`load_from`] of this crate's `data/catalogs`, after checking every schema file against
/// `MANIFEST.json` (the exact set and each SHA-256).
pub fn load() -> Result<Vec<FixtureCatalog>, Error> {
    let root = crate::golden::data_root();
    crate::golden::check_catalogs(&root)?;
    load_from(&root.join("catalogs"))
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
    use super::shape_of;
    use crate::ir::canonical_shape;
    use ion_rs::Element;
    use serde_json::json;

    fn canon(ion: &str) -> serde_json::Value {
        let e = Element::read_one(ion).expect("ion");
        canonical_shape(&shape_of(&e, "test").expect("maps"))
    }

    #[test]
    fn atomic_types_follow_the_reference_rules() {
        assert_eq!(
            canon(r#""int""#),
            json!({"code": "NUMERIC", "precision": 38, "scale": 0})
        );
        assert_eq!(
            canon(r#""decimal""#),
            json!({"code": "DECIMAL", "precision": 38, "scale": 0})
        );
        assert_eq!(canon(r#""float32""#), json!({"code": "DOUBLE"}));
        assert_eq!(
            canon(r#""clob""#),
            json!({"code": "CLOB", "length": 2147483647})
        );
        assert_eq!(canon(r#""time""#), json!({"code": "TIME", "precision": 6}));
        assert_eq!(canon(r#""any""#), json!({"code": "DYNAMIC"}));
        assert_eq!(
            canon(r#"{type: "string", max_length: 10}"#),
            json!({"code": "STRING"})
        );
        assert_eq!(
            canon(r#"{type: "decimal", precision: 10, scale: 5}"#),
            json!({"code": "DECIMAL", "precision": 10, "scale": 5})
        );
    }

    #[test]
    fn unions_and_structs_follow_the_reference_rules() {
        assert_eq!(canon(r#"["int32"]"#), json!({"code": "INTEGER"}));
        assert_eq!(
            canon(r#"["float32", "float64"]"#),
            json!({"code": "DOUBLE"})
        );
        assert_eq!(canon(r#"["int32", "string"]"#), json!({"code": "DYNAMIC"}));
        let closed = r#"{type: "struct", constraints: [closed], fields: [
            {name: "b", type: "bool"}, {name: "a", type: "int64"}]}"#;
        assert_eq!(
            canon(closed),
            json!({"code": "ROW", "fields": [["b", {"code": "BOOL"}], ["a", {"code": "BIGINT"}]]})
        );
        let open =
            r#"{type: "struct", constraints: [ordered], fields: [{name: "a", type: "bool"}]}"#;
        assert_eq!(canon(open), json!({"code": "STRUCT"}));
        assert_eq!(
            canon(r#"{type: "bag", items: {type: "list", items: "int16"}}"#),
            json!({"code": "BAG", "element": {"code": "ARRAY", "element": {"code": "SMALLINT"}}})
        );
    }

    #[test]
    fn unsupported_types_are_errors() {
        for ion in [
            r#""int8""#,
            r#""symbol""#,
            r#""interval""#,
            r#"{type: "sexp", items: "bool"}"#,
            r#"{type: "struct", constraints: [placeholder], fields: []}"#,
            "1",
        ] {
            let e = Element::read_one(ion).expect("ion");
            assert!(shape_of(&e, "test").is_err(), "{ion} maps");
        }
    }
}
