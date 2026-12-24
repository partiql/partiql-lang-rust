// Module declarations
pub(crate) mod api;

// Re-export public API types from api.rs
pub(crate) use api::owned_name;
pub use api::{
    field_matches, BufferStability, DataSource, DataSourceMetadata, PhysicalType, ScanLayout,
    ScanProjection, ScanSource, ScanSourceType, TableFunction, TableFunctionHandle,
};

// Re-export ScanId and CatalogScans for catalog implementations
pub use crate::catalog::CatalogScans;
pub use crate::plan::ScanId;

// RegisterWriter module
mod value_writer;
pub use value_writer::{RegisterWriter, ValueWriter};

use crate::error::{EngineError, Result};
use crate::value::{ValueOwned, ValueRef};
use partiql_common::catalog::EntryId;
use partiql_json_item::JsonView;
use partiql_value::BindingsName;
use std::sync::Arc;

/// Internal wrapper for data source implementations.
///
/// Used by the VM to dispatch to catalog-provided data sources.
pub(crate) enum DataSourceImpl {
    Catalog(Box<dyn DataSource>),
    Inline(InlineDataSource),
    Borrowed(BorrowedSource),
}

impl DataSourceImpl {
    pub fn open(&mut self) -> Result<()> {
        match self {
            DataSourceImpl::Catalog(ds) => ds.open(),
            DataSourceImpl::Inline(ds) => ds.open(),
            DataSourceImpl::Borrowed(ds) => ds.open(),
        }
    }

    pub fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        match self {
            DataSourceImpl::Catalog(ds) => ds.next_row(writer),
            DataSourceImpl::Inline(ds) => ds.next_row(writer),
            DataSourceImpl::Borrowed(ds) => ds.next_row(writer),
        }
    }

    pub fn close(&mut self) -> Result<()> {
        match self {
            DataSourceImpl::Catalog(ds) => ds.close(),
            DataSourceImpl::Inline(ds) => ds.close(),
            DataSourceImpl::Borrowed(_) => Ok(()),
        }
    }
}

/// Data source over values a bank of the VM holds for as long as the cursor reads them, such
/// as a graph match's rows: each row is its value, with no copy.
pub(crate) struct BorrowedSource {
    values: &'static [ValueRef<'static>],
    position: usize,
}

impl BorrowedSource {
    pub(crate) fn new(values: &'static [ValueRef<'static>]) -> Self {
        BorrowedSource {
            values,
            position: 0,
        }
    }

    fn open(&mut self) -> Result<()> {
        self.position = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        let Some(value) = self.values.get(self.position) else {
            return Ok(false);
        };
        self.position += 1;
        writer.regs[0] = *value;
        Ok(true)
    }
}

/// Data source backed by an inline collection of owned values.
pub(crate) struct InlineDataSource {
    pub(crate) values: Vec<ValueOwned>,
    position: usize,
    /// `values` is one SQL/JSON array, and each row is one of its elements (EXPERIMENTAL). The array's bytes are
    /// copied once, and each row is a sub-slice of that copy, read in O(1) from the array's offsets.
    json_elements: bool,
}

impl InlineDataSource {
    pub fn new(values: Vec<ValueOwned>) -> Self {
        InlineDataSource {
            values,
            position: 0,
            json_elements: false,
        }
    }

    /// One row per element of the SQL/JSON array whose node is `array`, each a value of type JSON.
    pub fn json_array(array: Box<[u8]>) -> Self {
        InlineDataSource {
            values: vec![ValueOwned::Json(array)],
            position: 0,
            json_elements: true,
        }
    }

    fn open(&mut self) -> Result<()> {
        self.position = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        if self.json_elements {
            let position = self.position;
            self.position += 1;
            return Self::write_json_element(&self.values[0], position, writer);
        }
        if self.position >= self.values.len() {
            return Ok(false);
        }
        let value = &self.values[self.position];
        self.position += 1;
        Self::write_value_to_register(value, writer)
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Handle returned by `CompilationCatalog::get_table()` during query compilation.
///
/// Contains the `EntryId` for execution-time data source resolution and
/// compile-time metadata for query optimization. The compiler uses the metadata
/// to resolve field references and determine buffer handling strategies, while
/// the `EntryId` is stored in the compiled plan for later use by the
/// `ExecutionCatalog` to create actual `DataSource` instances.
///
/// # Example
/// ```ignore
/// impl CompilationCatalog for MyCompilationCatalog {
///     fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
///         let table_name = extract_table_name(path)?;
///         let meta = self.tables.get(&table_name)?;
///         
///         let metadata = Arc::new(MyTableMetadata::new(meta.columns.clone()));
///         Some(DataSourceHandle::new(meta.entry_id, metadata))
///     }
/// }
/// ```
#[derive(Clone)]
pub struct DataSourceHandle {
    /// Catalog-assigned identifier for execution-time resolution.
    ///
    /// Combined with `CatalogId` from the compilation context to form an
    /// `ObjectId` that uniquely identifies the data source.
    pub entry_id: EntryId,

    /// Compile-time metadata for query optimization.
    ///
    /// Provides buffer stability and field resolution without coupling
    /// to execution-time data access.
    pub metadata: Arc<dyn DataSourceMetadata>,
}

impl DataSourceHandle {
    /// Create a new DataSourceHandle with the given entry ID and metadata.
    ///
    /// # Arguments
    /// * `entry_id` - Catalog-assigned identifier for execution-time resolution
    /// * `metadata` - Compile-time metadata for query optimization
    pub fn new(entry_id: EntryId, metadata: Arc<dyn DataSourceMetadata>) -> Self {
        DataSourceHandle { entry_id, metadata }
    }

    /// Get buffer stability at compile time.
    ///
    /// Delegates to the underlying metadata. Returns information about how
    /// long data in buffers remains valid after read operations.
    pub fn buffer_stability(&self) -> BufferStability {
        self.metadata.buffer_stability()
    }

    /// Resolve a field name to a ScanSource at compile time.
    ///
    /// Delegates to the underlying metadata. Returns `Some(ScanSource)` if
    /// the data source can provide the field, `None` otherwise.
    pub fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        self.metadata.resolve(field)
    }

    /// Whether the object is a collection of rows; see [`DataSourceMetadata::is_collection`].
    pub fn is_collection(&self) -> bool {
        self.metadata.is_collection()
    }

    /// Whether the collection is ordered; see [`DataSourceMetadata::is_ordered`].
    pub fn is_ordered(&self) -> bool {
        self.metadata.is_ordered()
    }
}

/// Data source backed by an inline collection of owned values.
impl InlineDataSource {
    /// Write a value to the register using unsafe lifetime extension.
    ///
    /// Safety: InlineDataSource lives in PartiQLVM alongside the arena and registers.
    /// The values persist for the VM's lifetime, which outlives any single row iteration.
    fn write_value_to_register<'w, 'a>(
        value: &ValueOwned,
        writer: &mut RegisterWriter<'w, 'a>,
    ) -> Result<bool> {
        // Safety: value lives in InlineDataSource which lives in PartiQLVM.
        // The arena and registers also live in PartiQLVM. The value outlives
        // the per-row arena reset cycle.
        let value_static: &'a ValueOwned = unsafe { &*(value as *const ValueOwned) };
        let value_ref = ValueRef::from_owned(value_static, writer.arena);
        writer.regs[0] = value_ref;
        Ok(true)
    }

    /// Write element `i` of the SQL/JSON array `array` to the register, or `false` past the last one. The element is
    /// a sub-slice of `array`, with the lifetime extension of [`InlineDataSource::write_value_to_register`].
    fn write_json_element<'w, 'a>(
        array: &ValueOwned,
        i: usize,
        writer: &mut RegisterWriter<'w, 'a>,
    ) -> Result<bool> {
        if !Self::write_value_to_register(array, writer)? {
            return Ok(false);
        }
        let ValueRef::Json(node) = writer.regs[0] else {
            return Err(EngineError::IllegalState(
                "a JSON array source that holds no value of type JSON".to_string(),
            ));
        };
        match JsonView::from_trusted(node).get(i) {
            Some(element) => {
                writer.regs[0] = ValueRef::Json(element.as_bytes());
                Ok(true)
            }
            None => Ok(false),
        }
    }
}
