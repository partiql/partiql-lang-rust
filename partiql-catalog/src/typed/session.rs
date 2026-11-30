//! The planning session: the current catalog and namespace, the catalogs, and the routine path.

use super::catalog::{Catalogs, SystemCatalog, TypedCatalog};
use super::identifier::{Namespace, Path};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// The errors of [`SessionBuilder::build`]. Catalog names in their messages are quoted: in
/// double quotes, with `"` doubled, and `\` and the ASCII and C1 control characters escaped.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionError {
    /// The current catalog was not set (see [`SessionBuilder::catalog`]). Compare
    /// [`SessionError::UnknownCurrentCatalog`]: set, but not one of the catalogs.
    #[error("Current catalog must be set")]
    CurrentCatalogNotSet,
    /// Two added catalogs have this name.
    #[error("Catalog names must be unique: {}", super::catalog::quote_name(.0))]
    DuplicateCatalogName(String),
    /// An added catalog has the system catalog's name, which is reserved for it.
    #[error(
        "Catalog name {} is reserved for the system catalog",
        super::catalog::quote_name(.0)
    )]
    ReservedCatalogName(String),
    /// An added catalog's name matches the system catalog's (the second string) ignoring case,
    /// which would make a regular qualifier such as `$system.t` ambiguous.
    #[error(
        "Catalog name {} matches the system catalog's name {} ignoring case",
        super::catalog::quote_name(.0),
        super::catalog::quote_name(.1)
    )]
    SystemCatalogNameClash(String, String),
    /// The current catalog is not one of the catalogs (nor the system catalog).
    #[error("Current catalog does not exist: {}", super::catalog::quote_name(.0))]
    UnknownCurrentCatalog(String),
}

/// A planning session. Build one with [`Session::builder`].
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
///
/// Its `Debug` output omits the identity and the property values, which may be sensitive;
/// property keys are shown, so they should not hold secrets.
#[derive(Clone)]
pub struct Session {
    identity: String,
    catalog: String,
    catalogs: Catalogs,
    namespace: Namespace,
    system_namespace: Namespace,
    path: Option<Path>,
    properties: BTreeMap<String, String>,
}

impl Session {
    /// A builder; see [`SessionBuilder`].
    #[must_use]
    pub fn builder() -> SessionBuilder {
        SessionBuilder::default()
    }

    /// A session whose current catalog is the system catalog, and which has no other.
    #[must_use]
    pub fn empty() -> Session {
        Session::builder()
            .catalog(super::SYSTEM_CATALOG_NAME)
            .build()
            .expect("the system catalog is the current catalog")
    }

    #[must_use]
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The name of the current catalog.
    #[must_use]
    pub fn catalog(&self) -> &str {
        &self.catalog
    }

    /// The catalogs, which include the system catalog.
    #[must_use]
    pub fn catalogs(&self) -> &Catalogs {
        &self.catalogs
    }

    /// The current namespace in the current catalog.
    #[must_use]
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// The routine path. If none was set, it is the current catalog and namespace followed by
    /// the system catalog (only once, when the current catalog is the system catalog and the
    /// namespace is empty); a path that was set has the system catalog appended unless it
    /// already contains it.
    #[must_use]
    pub fn path(&self) -> Path {
        match &self.path {
            Some(path) => path.clone(),
            None => {
                let current = Namespace::of([self.catalog.as_str()])
                    .append(self.namespace.levels().iter().cloned());
                if current == self.system_namespace {
                    Path::of([current])
                } else {
                    Path::of([current, self.system_namespace.clone()])
                }
            }
        }
    }

    #[must_use]
    pub fn properties(&self) -> &BTreeMap<String, String> {
        &self.properties
    }
}

/// The builder of a [`Session`]. The current catalog must be set; the system catalog defaults to
/// [`SystemCatalog`]. Its `Debug` output omits the identity and the property values.
///
/// [`SessionBuilder::build`] checks that the current catalog is set and is one of the catalogs
/// (the system catalog counts), and that all the catalogs' names are unique. Added catalogs are
/// compared exactly, so `archive` and `ARCHIVE` may coexist; the system catalog's own name is
/// [`SessionError::ReservedCatalogName`], and a name that matches it only ignoring case (such as
/// `$SYSTEM`) is [`SessionError::SystemCatalogNameClash`], because a regular `$system.t` would
/// match both.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Clone)]
pub struct SessionBuilder {
    identity: String,
    catalog: Option<String>,
    system: Arc<dyn TypedCatalog>,
    catalogs: Vec<Arc<dyn TypedCatalog>>,
    namespace: Namespace,
    path: Option<Path>,
    properties: BTreeMap<String, String>,
}

impl Default for SessionBuilder {
    fn default() -> Self {
        SessionBuilder {
            identity: "unknown".to_string(),
            catalog: None,
            system: Arc::new(SystemCatalog::default()),
            catalogs: vec![],
            namespace: Namespace::empty(),
            path: None,
            properties: BTreeMap::new(),
        }
    }
}

impl SessionBuilder {
    #[must_use]
    pub fn identity(mut self, identity: impl Into<String>) -> Self {
        self.identity = identity.into();
        self
    }

    /// The name of the current catalog: an added catalog's name, or the system catalog's.
    #[must_use]
    pub fn catalog(mut self, catalog: impl Into<String>) -> Self {
        self.catalog = Some(catalog.into());
        self
    }

    /// The current namespace.
    #[must_use]
    pub fn namespace(mut self, namespace: Namespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// The routine path; see [`Session::path`].
    #[must_use]
    pub fn path(mut self, path: Path) -> Self {
        self.path = Some(path);
        self
    }

    #[must_use]
    pub fn property(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.properties.insert(name.into(), value.into());
        self
    }

    /// The system catalog, in place of [`SystemCatalog`].
    #[must_use]
    pub fn system(mut self, catalog: Arc<dyn TypedCatalog>) -> Self {
        self.system = catalog;
        self
    }

    /// Adds catalogs, whose names must be unique and must not match the system catalog's, even
    /// ignoring case.
    #[must_use]
    pub fn catalogs(mut self, catalogs: impl IntoIterator<Item = Arc<dyn TypedCatalog>>) -> Self {
        self.catalogs.extend(catalogs);
        self
    }

    /// The session. Errors, in the order they are checked:
    /// [`SessionError::DuplicateCatalogName`] for two added catalogs with one name,
    /// [`SessionError::CurrentCatalogNotSet`], [`SessionError::ReservedCatalogName`] for an
    /// added catalog with the system catalog's name, [`SessionError::SystemCatalogNameClash`], and
    /// [`SessionError::UnknownCurrentCatalog`].
    pub fn build(self) -> Result<Session, SessionError> {
        let mut catalogs = Catalogs::default();
        let mut names: Vec<&str> = vec![];
        for catalog in &self.catalogs {
            if names.contains(&catalog.name()) {
                return Err(SessionError::DuplicateCatalogName(
                    catalog.name().to_string(),
                ));
            }
            names.push(catalog.name());
            catalogs.add(catalog.clone());
        }
        let catalog = self.catalog.ok_or(SessionError::CurrentCatalogNotSet)?;
        // The system catalog's own name is reserved; checked first, so it wins over a
        // case-only clash.
        let system = self.system.name();
        if names.contains(&system) {
            return Err(SessionError::ReservedCatalogName(system.to_string()));
        }
        // A name matching the system catalog's only ignoring case would make a regular
        // qualifier such as `$system.t` ambiguous.
        if let Some(clash) = names
            .iter()
            .find(|name| super::equals_ignore_case(name, system))
        {
            return Err(SessionError::SystemCatalogNameClash(
                (*clash).to_string(),
                system.to_string(),
            ));
        }
        if catalog != self.system.name() && !names.contains(&catalog.as_str()) {
            return Err(SessionError::UnknownCurrentCatalog(catalog));
        }
        let system_namespace = Namespace::of([self.system.name()]);
        catalogs.add(self.system);
        let path = self.path.map(|path| {
            if path.contains(&system_namespace) {
                path
            } else {
                Path::of(
                    path.namespaces()
                        .iter()
                        .cloned()
                        .chain([system_namespace.clone()]),
                )
            }
        });
        Ok(Session {
            identity: self.identity,
            catalog,
            catalogs,
            namespace: self.namespace,
            system_namespace,
            path,
            properties: self.properties,
        })
    }
}

// The catalogs by name, the property keys only, and no identity.
impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("catalog", &self.catalog)
            .field("catalogs", &self.catalogs)
            .field("namespace", &self.namespace)
            .field("path", &self.path)
            .field("property_keys", &self.properties.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SessionBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionBuilder")
            .field("catalog", &self.catalog)
            .field(
                "catalogs",
                &self.catalogs.iter().map(|c| c.name()).collect::<Vec<_>>(),
            )
            .field("system", &self.system.name())
            .field("namespace", &self.namespace)
            .field("path", &self.path)
            .field("property_keys", &self.properties.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}
