//! Database catalog support for PartiQL
//!
//! This module provides a two-phase catalog architecture that separates compilation-time
//! metadata from execution-time data access, enabling query plan reuse across different datasets.
//!
//! # Two-Phase Catalog Design
//!
//! ## CompilationCatalog
//! Used during query compilation to provide table metadata (schema, capabilities) and assign
//! EntryIds. The same CompilationCatalog can be used for multiple datasets with the same schema.
//!
//! ## ExecutionCatalog  
//! Used during query execution to create actual DataSource instances from EntryIds.
//! Different ExecutionCatalogs can provide different data for the same EntryIds, enabling
//! compiled plan reuse across datasets.
//!
//! # Example
//!
//! ```ignore
//! // Compile once with metadata
//! let compilation_catalog = MyCompilationCatalog::new();
//! let compiled = compiler.compile(&logical, &compilation_catalog)?;
//!
//! // Execute with dataset A
//! let exec_catalog_a = MyExecutionCatalog::new(dataset_a);
//! let mut vm = PartiQLVM::new(compiled.clone(), Arc::new(exec_catalog_a))?;
//! vm.execute()?;
//!
//! // Execute with dataset B (reuse compiled plan!)
//! let exec_catalog_b = MyExecutionCatalog::new(dataset_b);
//! let mut vm = PartiQLVM::new(compiled.clone(), Arc::new(exec_catalog_b))?;
//! vm.execute()?;
//! ```

use crate::error::Result;
use crate::plan::ScanId;
use crate::source::{DataSource, DataSourceHandle, ScanLayout, TableFunction, TableFunctionHandle};
use partiql_common::catalog::{CatalogId, EntryId};
use partiql_value::BindingsName;
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Global thread-safe CatalogId allocator with ID reuse.
///
/// Uses a free-list to recycle released IDs before allocating new ones.
/// This keeps CatalogId values small and bounded by the maximum number
/// of concurrently live CompilationContexts, rather than growing unboundedly.
struct CatalogIdAllocator {
    /// High-water mark — next fresh ID if free list is empty
    next_id: AtomicU64,
    /// Recycled IDs available for reuse
    free_ids: Mutex<Vec<u64>>,
}

impl CatalogIdAllocator {
    const fn new() -> Self {
        CatalogIdAllocator {
            next_id: AtomicU64::new(0),
            free_ids: Mutex::new(Vec::new()),
        }
    }

    /// Allocate a CatalogId. Reuses a previously released ID if available,
    /// otherwise allocates a fresh one.
    fn allocate(&self) -> CatalogId {
        // Try free list first
        if let Ok(mut free) = self.free_ids.lock() {
            if let Some(id) = free.pop() {
                return CatalogId::from(id);
            }
        }
        // No recycled IDs — mint a new one
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        CatalogId::from(id)
    }

    /// Release a CatalogId back to the allocator for reuse.
    fn release(&self, id: CatalogId) {
        if let Ok(mut free) = self.free_ids.lock() {
            free.push(u64::from(id));
        }
    }
}

static CATALOG_ID_ALLOCATOR: CatalogIdAllocator = CatalogIdAllocator::new();

/// Information about scans belonging to a specific catalog.
///
/// This is passed to `ExecutionCatalog::prepare()` and contains only the scans
/// that belong to that catalog, pre-filtered by CatalogId.
#[derive(Debug, Clone, Default)]
pub struct CatalogScans {
    /// Mapping from ScanId to (EntryId, ScanLayout) for scans in this catalog
    scans: Vec<(ScanId, EntryId, ScanLayout)>,
}

impl CatalogScans {
    /// Create a new empty CatalogScans
    pub fn new() -> Self {
        CatalogScans { scans: Vec::new() }
    }

    /// Add a scan to this catalog's scans
    pub fn add(&mut self, scan_id: ScanId, entry_id: EntryId, layout: ScanLayout) {
        self.scans.push((scan_id, entry_id, layout));
    }

    /// Iterate over all scans
    pub fn iter(&self) -> impl Iterator<Item = (ScanId, EntryId, &ScanLayout)> {
        self.scans
            .iter()
            .map(|(scan_id, entry_id, layout)| (*scan_id, *entry_id, layout))
    }

    /// Check if this catalog has any scans
    pub fn is_empty(&self) -> bool {
        self.scans.is_empty()
    }

    /// Get the number of scans
    pub fn len(&self) -> usize {
        self.scans.len()
    }
}

/// Compilation-time catalog that provides table metadata and EntryIds.
///
/// Used during query compilation to:
/// - Validate table existence
/// - Provide schema information (via DataSourceHandle)
/// - Assign EntryIds for execution-time resolution
/// - Enable optimization decisions (projection pushdown, etc.)
///
/// The CompilationCatalog is data-independent - it only provides metadata.
/// Multiple datasets with the same schema can share the same CompilationCatalog.
pub trait CompilationCatalog: Send + Sync {
    /// Get table metadata by path.
    ///
    /// Returns a `DataSourceHandle` containing:
    /// - EntryId for execution-time resolution
    /// - DataSourceConfig for compile-time metadata (caps, field resolution)
    ///
    /// # Path Examples
    ///
    /// - Single table: `[BindingsName("users")]`
    /// - Schema.table: `[BindingsName("public"), BindingsName("users")]`
    /// - Multi-level: `[BindingsName("db"), BindingsName("public"), BindingsName("users")]`
    ///
    /// # Returns
    ///
    /// - `Some(DataSourceHandle)` if the table exists
    /// - `None` if the table is not found
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle>;

    /// Get table function metadata by name.
    ///
    /// Returns a `TableFunctionHandle` containing compile-time metadata about
    /// the function's output schema, enabling field resolution and layout
    /// construction during compilation.
    ///
    /// Default implementation returns `None` (no table functions available).
    fn get_table_function(&self, name: &str) -> Option<TableFunctionHandle> {
        let _ = name;
        None
    }
}

/// Execution-time catalog that creates DataSource instances from ScanIds.
///
/// Used during query execution to:
/// - Resolve ScanIds to actual data sources
/// - Provide access to the underlying data
/// - Enable data swapping without recompilation
///
/// # Pre-Processing Pattern
///
/// Customers are expected to inspect the `CompiledPlan` **before** execution and build
/// their internal mappings from ScanId to data source implementations. Use
/// `CompiledPlan::scans()` to iterate over all scans and `CompiledPlan::get_scan(scan_id)`
/// to retrieve the `ScanMetadata` (layout, object_id) for each scan.
///
/// # Example
/// ```ignore
/// // Setup phase: inspect plan and prepare catalog
/// let compiled = compiler.compile(&logical)?;
/// let mut my_catalog = MyExecutionCatalog::new();
///
/// for (scan_id, scan_meta) in compiled.scans() {
///     // Customer builds their own mapping based on scan metadata
///     let layout = &scan_meta.layout;
///     let object_id = &scan_meta.object_id;
///     my_catalog.prepare_scan(scan_id, object_id.entry_id(), layout.clone());
/// }
///
/// // Execution phase: VM calls create() with just the ScanId
/// let exec_context = ExecutionContext::new();
/// exec_context.add_catalog(catalog_id, Arc::new(my_catalog));
/// let mut vm = PartiQLVM::new(compiled, &exec_context)?;
/// ```
pub trait ExecutionCatalog: Send + Sync {
    /// Prepare the catalog with its assigned scans.
    ///
    /// Called to build internal mappings from ScanId to data source implementations.
    /// Must be called after compilation but before execution.
    ///
    /// Use `CompiledPlan::scans_for_catalog(catalog_id)` to extract the scans
    /// that belong to this catalog.
    ///
    /// # Arguments
    ///
    /// * `scans` - The scans assigned to this catalog (pre-filtered by CatalogId)
    fn prepare(&mut self, scans: &CatalogScans);

    /// Create a DataSource for the given scan ID.
    ///
    /// The catalog is expected to have already been prepared via `prepare()`.
    /// This method is called during VM instantiation for each scan in the plan.
    ///
    /// # Arguments
    ///
    /// * `scan_id` - Unique identifier for this scan operation
    ///
    /// # Returns
    ///
    /// A boxed DataSource instance ready to read data.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The scan_id is not found in this catalog's mappings
    /// - The data source cannot be created (e.g., file not found, connection failed)
    fn create(&self, scan_id: ScanId) -> Result<Box<dyn DataSource>>;
}

/// Registry that maps catalog names to CompilationCatalog instances.
///
/// Used during compilation to resolve catalog names in queries (e.g., `FROM catalog.table`)
/// to actual CompilationCatalog instances. Returns CatalogIds that can be used to set up
/// ExecutionContext for execution-time catalog resolution.
///
/// # Example
/// ```ignore
/// let mut context = CompilationContext::new();
/// let catalog_id = context.add_catalog("main", Arc::new(main_catalog));
///
/// // Save catalog_id for execution time
/// // Query: SELECT * FROM main.users
/// // Compiler uses context to find "main" catalog
/// ```
pub struct CompilationContext {
    catalogs: HashMap<CatalogId, Arc<dyn CompilationCatalog>>,
    name_to_id: HashMap<String, CatalogId>,
    /// CatalogIds owned by this context, released back to the allocator on drop.
    allocated_ids: Vec<CatalogId>,
}

impl CompilationContext {
    /// Create a new empty CompilationContext.
    pub fn new() -> Self {
        CompilationContext {
            catalogs: HashMap::new(),
            name_to_id: HashMap::new(),
            allocated_ids: Vec::new(),
        }
    }

    /// Add a catalog with the given name and return its CatalogId.
    ///
    /// The returned CatalogId should be used when setting up ExecutionContext
    /// to map the same catalog ID to an ExecutionCatalog instance.
    ///
    /// CatalogIds are globally unique and recycled when this CompilationContext
    /// is dropped, keeping ID values small and bounded.
    ///
    /// If a catalog with this name already exists, it will be replaced and
    /// a new CatalogId will be generated. The old CatalogId is released immediately.
    pub fn add_catalog(
        &mut self,
        name: impl Into<String>,
        catalog: Arc<dyn CompilationCatalog>,
    ) -> CatalogId {
        let name = name.into();

        // If replacing an existing catalog, release the old ID
        if let Some(old_id) = self.name_to_id.remove(&name) {
            self.catalogs.remove(&old_id);
            self.allocated_ids.retain(|id| *id != old_id);
            CATALOG_ID_ALLOCATOR.release(old_id);
        }

        let id = CATALOG_ID_ALLOCATOR.allocate();
        self.catalogs.insert(id, catalog);
        self.name_to_id.insert(name, id);
        self.allocated_ids.push(id);
        id
    }

    /// Get a catalog by name, returning both its ID and reference.
    ///
    /// Returns `None` if no catalog with this name exists.
    pub fn get_catalog(&self, name: &str) -> Option<(CatalogId, &dyn CompilationCatalog)> {
        let id = self.name_to_id.get(name)?;
        let catalog = self.catalogs.get(id)?;
        Some((*id, catalog.as_ref()))
    }

    /// Get all CatalogIds allocated by this context.
    /// Useful for cleanup of associated global state (e.g., JNI catalog registrations).
    pub fn catalog_ids(&self) -> &[CatalogId] {
        &self.allocated_ids
    }
}

impl Drop for CompilationContext {
    fn drop(&mut self) {
        // Release all allocated CatalogIds back to the global allocator
        for id in &self.allocated_ids {
            CATALOG_ID_ALLOCATOR.release(*id);
        }
    }
}

impl Default for CompilationContext {
    fn default() -> Self {
        Self::new()
    }
}

/// The default of [`ExecutionContext::max_join_memory`]: 1 GiB (EXPERIMENTAL).
pub const DEFAULT_MAX_JOIN_MEMORY: usize = 1 << 30;

/// The attribute that [`ExecutionContext::with_match_elements`] adds to a match's row
/// (EXPERIMENTAL). It starts with a NUL to stay clear of the names that queries use.
pub const MATCH_ELEMENTS: &str = "\0elements";

/// Registry that maps CatalogIds to ExecutionCatalog instances.
///
/// Used during query execution to resolve CatalogIds (from ObjectIds in the compiled plan)
/// to ExecutionCatalog instances that provide access to actual data.
///
/// # Single-Threaded Design
///
/// ExecutionContext is designed for single-threaded use. Each execution should have
/// its own ExecutionContext instance with its own catalog instances.
///
/// # Example
/// ```ignore
/// let mut exec_context = ExecutionContext::new();
/// exec_context.add_catalog(catalog_id, Box::new(MyExecutionCatalog::new(dataset)));
/// vm.execute(&exec_context)?;
/// ```
pub struct ExecutionContext {
    catalogs: FxHashMap<CatalogId, Box<dyn ExecutionCatalog>>,
    table_functions: HashMap<String, Arc<dyn TableFunction>>,
    max_graph_bindings: usize,
    /// [`ExecutionContext::max_join_memory`].
    max_join_memory: usize,
    match_elements: bool,
    /// The query clock, or `None` for the system clock when the query starts.
    now: Option<partiql_value::DateTime>,
    /// [`ExecutionContext::max_json_steps`].
    max_json_steps: u64,
}

impl ExecutionContext {
    /// Create a new empty ExecutionContext.
    pub fn new() -> Self {
        ExecutionContext {
            catalogs: FxHashMap::default(),
            table_functions: HashMap::new(),
            max_graph_bindings: partiql_graph::DEFAULT_MAX_GRAPH_BINDINGS,
            max_join_memory: DEFAULT_MAX_JOIN_MEMORY,
            match_elements: false,
            now: None,
            max_json_steps: partiql_json::path::DEFAULT_MAX_JSON_STEPS,
        }
    }

    /// This context with its query clock set to `now` (EXPERIMENTAL). The clock must be a DATE, a TIMESTAMP or a
    /// TIMESTAMP WITH TIME ZONE: `PartiQLVM::new` and `PartiQLVM::set_context` refuse a TIME with
    /// [`EngineError::TypeError`](crate::EngineError::TypeError). For now the only reader is
    /// `JSON_VALUE ... RETURNING TIMESTAMP` of a TIME, which takes today's date in UTC from it. Without a clock, the
    /// VM reads the system clock once per execution, the first time a call needs it.
    #[must_use]
    pub fn with_now(mut self, now: partiql_value::DateTime) -> Self {
        self.now = Some(now);
        self
    }

    /// The query clock, if one is set.
    pub fn now(&self) -> Option<&partiql_value::DateTime> {
        self.now.as_ref()
    }

    /// This context with [`ExecutionContext::max_json_steps`] set to `steps` (EXPERIMENTAL).
    #[must_use]
    pub fn with_max_json_steps(mut self, steps: u64) -> Self {
        self.max_json_steps = steps;
        self
    }

    /// The most steps one SQL/JSON path call of `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` may take
    /// (EXPERIMENTAL). Each call on each row has its own budget, as in `partiql-eval`. Past it, the query stops
    /// with JSON_LIMIT_EXCEEDED in both modes. The default is
    /// [`DEFAULT_MAX_JSON_STEPS`](partiql_json::path::DEFAULT_MAX_JSON_STEPS).
    pub fn max_json_steps(&self) -> u64 {
        self.max_json_steps
    }

    /// The same context, with `limit` as the most work the graph matches of one run may do
    /// together, as `max_graph_bindings` is in `partiql-eval`. The default is
    /// [`partiql_graph::DEFAULT_MAX_GRAPH_BINDINGS`].
    pub fn with_max_graph_bindings(mut self, limit: usize) -> Self {
        self.max_graph_bindings = limit;
        self
    }

    /// The most work the graph matches of one run may do together.
    pub fn max_graph_bindings(&self) -> usize {
        self.max_graph_bindings
    }

    /// The same context, with `bytes` as the most memory that the hash joins of one query may use to keep rows and
    /// keys (EXPERIMENTAL). A query past it still gives the same result, but reads the inner side of a join once per
    /// batch of outer rows. It reads a batch, of 1,024 rows at first and then more, before it returns any of its rows.
    /// If the matches of a batch don't fit, a join of a FROM clause takes half as many rows. One row whose matches
    /// still don't fit is joined by a nested loop. Under any limit, such a join reads up to 4 rows of its outer side ahead.
    /// The limit is split evenly between the tables and batches of the query's joins. It counts an estimate of what
    /// each row and key takes, not what the allocator holds. The default is [`DEFAULT_MAX_JOIN_MEMORY`].
    pub fn with_max_join_memory(mut self, bytes: usize) -> Self {
        self.max_join_memory = bytes;
        self
    }

    /// The most memory, in bytes, that the hash joins of one query may use to keep rows and keys (EXPERIMENTAL).
    pub fn max_join_memory(&self) -> usize {
        self.max_join_memory
    }

    /// The same context, where each row that a graph match gives has one more attribute,
    /// [`MATCH_ELEMENTS`] (EXPERIMENTAL): the elements its paths are made of. It is a list with
    /// one list for each path pattern, in the order the statement writes them, which is empty when
    /// the row has no path for that pattern. Each holds the path's elements in path order: a node,
    /// then an edge and a node for each step, with the ones that no variable names. A node is its
    /// number among the graph's nodes, and an edge its number among the edges.
    ///
    /// It is for a tool that shows what a query matched. The matches stay the same, but each row
    /// takes more memory. A query that reads only the two ends of its paths also charges the work
    /// of building them, so it can run out of a budget that is enough without this. A match that
    /// only counts has no paths: a row that stands for all the matches of one group has an empty
    /// list.
    #[must_use]
    pub fn with_match_elements(mut self) -> Self {
        self.match_elements = true;
        self
    }

    /// Whether [`ExecutionContext::with_match_elements`] is on.
    pub(crate) fn match_elements(&self) -> bool {
        self.match_elements
    }

    /// Register a table function by name.
    ///
    /// Table functions are invoked at runtime by `CreateTableFnCursor` instructions.
    /// The name should match what the query uses in the FROM clause
    /// (e.g., "scan_ion" for `FROM scan_ion('path')`).
    pub fn register_table_function(
        &mut self,
        name: impl Into<String>,
        func: Arc<dyn TableFunction>,
    ) {
        self.table_functions.insert(name.into(), func);
    }

    /// Get a registered table function by name.
    pub fn get_table_function(&self, name: &str) -> Option<&Arc<dyn TableFunction>> {
        self.table_functions.get(name)
    }

    /// Get all registered table functions.
    pub fn table_functions(&self) -> &HashMap<String, Arc<dyn TableFunction>> {
        &self.table_functions
    }

    /// Add an execution catalog with the given CatalogId.
    ///
    /// The CatalogId should match the one returned by CompilationContext::add_catalog()
    /// during compilation. This allows the execution context to resolve the same
    /// logical catalog to a different physical dataset.
    ///
    /// If a catalog with this ID already exists, it will be replaced.
    pub fn add_catalog(&mut self, catalog_id: CatalogId, catalog: Box<dyn ExecutionCatalog>) {
        self.catalogs.insert(catalog_id, catalog);
    }

    /// Get an execution catalog by its CatalogId.
    ///
    /// Returns `None` if no catalog with this ID exists in this context.
    pub fn get_catalog(&self, catalog_id: CatalogId) -> Option<&dyn ExecutionCatalog> {
        self.catalogs.get(&catalog_id).map(|b| b.as_ref())
    }

    /// Get mutable access to an execution catalog by its CatalogId.
    ///
    /// Returns `None` if no catalog with this ID exists in this context.
    /// Use this to call `prepare()` on catalogs before execution.
    pub fn get_catalog_mut(
        &mut self,
        catalog_id: CatalogId,
    ) -> Option<&mut (dyn ExecutionCatalog + '_)> {
        if let Some(b) = self.catalogs.get_mut(&catalog_id) {
            Some(b.as_mut())
        } else {
            None
        }
    }
}

impl Default for ExecutionContext {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{BufferStability, DataSourceMetadata, PhysicalType, ScanSource};
    use partiql_common::catalog::EntryId;
    use std::sync::Arc;

    // Mock DataSourceMetadata for testing
    struct MockConfig {
        stability: BufferStability,
    }

    impl DataSourceMetadata for MockConfig {
        fn buffer_stability(&self) -> BufferStability {
            self.stability
        }

        fn resolve(&self, _field: &BindingsName<'_>) -> Option<ScanSource> {
            Some(ScanSource::column(0, PhysicalType::I64))
        }
    }

    // Mock CompilationCatalog for testing
    struct MockCompilationCatalog {
        entry_id: EntryId,
    }

    impl CompilationCatalog for MockCompilationCatalog {
        fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
            let table_name = match path.first()? {
                BindingsName::CaseSensitive(s) => s.as_ref(),
                BindingsName::CaseInsensitive(s) => s.as_ref(),
                _ => return None,
            };

            if table_name == "test_table" {
                let config = Arc::new(MockConfig {
                    stability: BufferStability::UntilNext,
                });
                Some(DataSourceHandle::new(self.entry_id, config))
            } else {
                None
            }
        }
    }

    #[test]
    fn test_compilation_catalog_basic() {
        let catalog = MockCompilationCatalog {
            entry_id: EntryId::from(1),
        };

        // Should find existing table
        let handle = catalog.get_table(&[BindingsName::CaseInsensitive("test_table".into())]);
        assert!(handle.is_some());

        // Should not find non-existent table
        let handle = catalog.get_table(&[BindingsName::CaseInsensitive("missing_table".into())]);
        assert!(handle.is_none());
    }

    #[test]
    fn test_data_source_handle() {
        let config = Arc::new(MockConfig {
            stability: BufferStability::UntilNext,
        });

        let entry_id = EntryId::from(42);
        let handle = DataSourceHandle::new(entry_id, config);

        // Test entry_id accessor
        let retrieved_id = handle.entry_id;
        assert_eq!(retrieved_id, EntryId::from(42));

        // Test buffer_stability delegation
        assert!(matches!(
            handle.buffer_stability(),
            BufferStability::UntilNext
        ));

        // Test resolve delegation
        let resolved = handle.resolve(&BindingsName::CaseInsensitive("any_field".into()));
        assert!(resolved.is_some());
        let scan_source = resolved.unwrap();
        assert_eq!(scan_source.physical_type, PhysicalType::I64);
    }
}
