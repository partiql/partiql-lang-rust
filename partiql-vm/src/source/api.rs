use crate::arena::SlotId;
use crate::error::Result;
use crate::expr::bindings_name_to_string;
use crate::value::RegisterReader;
use partiql_value::BindingsName;
use std::sync::Arc;
use unicase::UniCase;

/// Indicates how long data in a buffer remains valid after a read operation.
///
/// Used by the compiler to make optimization decisions about data handling.
/// For example, if data is only valid until the next read (`UntilNext`), the
/// compiler may need to copy values before advancing.
#[derive(Clone, Copy, Debug)]
pub enum BufferStability {
    /// Buffer is valid only until the next read operation
    UntilNext,
    /// Buffer remains valid until the data source is closed
    UntilClose,
}

/// Physical type information for compile-time optimization.
///
/// Maps to `ValueRef` variants and enables type-specific code generation.
/// Used by `DataSourceMetadata::resolve()` to inform the compiler about
/// expected physical types for each field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalType {
    /// Missing value
    Missing,
    /// Null value
    Null,
    /// Boolean value
    Bool,
    /// 64-bit signed integer
    I64,
    /// 64-bit floating point
    F64,
    /// String reference
    Str,
    /// Byte slice reference
    Bytes,
    /// Dynamic type - must be examined at runtime (maps to ValueRef::Owned)
    Dynamic,
}

/// Whether a query's name for a field, `name`, is the field `field` of a row. A quoted name (`t."Id"`) matches only its
/// own case, and an unquoted one any case, which for a name that is not ASCII is Unicode's case folding. Any other kind
/// of name matches nothing.
pub fn field_matches(name: &BindingsName<'_>, field: &str) -> bool {
    match name {
        BindingsName::CaseSensitive(name) => name == field,
        BindingsName::CaseInsensitive(name) => matches_any_case(name, name.is_ascii(), field),
        _ => false,
    }
}

/// Whether `name` and `field` differ at most in case. Names that are not ASCII fold as Unicode
/// does, as in `partiql-eval`. Two ASCII names, the usual case, need only the first test.
/// `is_ascii` is `name.is_ascii()`, which a caller with many fields works out once.
#[inline]
pub(crate) fn matches_any_case(name: &str, is_ascii: bool, field: &str) -> bool {
    name.eq_ignore_ascii_case(field)
        || !(is_ascii && field.is_ascii()) && UniCase::new(name) == UniCase::new(field)
}

/// `name`, borrowing nothing.
pub(crate) fn owned_name(name: &BindingsName<'_>) -> BindingsName<'static> {
    let exact = matches!(name, BindingsName::CaseSensitive(_));
    let name = bindings_name_to_string(name).into();
    match exact {
        true => BindingsName::CaseSensitive(name),
        false => BindingsName::CaseInsensitive(name),
    }
}

/// Describes how to access a field from the data source.
///
/// Returned as part of `ScanSource` from `DataSourceMetadata::resolve()` to
/// tell the compiler how to extract a particular field from the data source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanSourceType {
    /// Access by column index (zero-based)
    ColumnIndex(usize),
    /// Access by field name, matched as [`field_matches`] does. The first field of a row that matches is the one
    /// read. The VM pushes a key step on a scanned row, such as `t.a` in `SELECT t.a FROM tbl AS t`, into the
    /// reader, so the reader takes the step. A row without the field, or that is no tuple, gives MISSING, as the
    /// VM's own key step does. For a row that is NULL, the source calls `RegisterWriter::mark_null_row`, and the VM
    /// then gives NULL for every field of the row, whatever the source wrote. On a
    /// row of type JSON it must refuse the step, with
    /// `EngineError::Json(JsonError::not_supported(partiql_json::feature::PATH_STEP))`, fatal in both modes, as
    /// the VM's key step and partiql-lang-kotlin 1.9.0 do (EXPERIMENTAL). The VM doesn't check the row itself,
    /// so that a pushed-down field read costs nothing extra.
    FieldPath(BindingsName<'static>),
    /// Return the entire row/value as-is
    WholeValue,
}

/// Resolved field access information combining source type and physical type.
///
/// Returned by `DataSourceMetadata::resolve()` to provide compile-time
/// information about how to access a field and what type to expect.
#[derive(Clone, Debug)]
pub struct ScanSource {
    /// How to access the field (by index, path, or whole value)
    pub source_type: ScanSourceType,
    /// Expected physical type for optimization
    pub physical_type: PhysicalType,
}

impl ScanSource {
    /// Create a new ScanSource with the given source type and physical type.
    pub fn new(source_type: ScanSourceType, physical_type: PhysicalType) -> Self {
        ScanSource {
            source_type,
            physical_type,
        }
    }

    /// Create a column index source with the given type.
    pub fn column(index: usize, physical_type: PhysicalType) -> Self {
        ScanSource {
            source_type: ScanSourceType::ColumnIndex(index),
            physical_type,
        }
    }

    /// Create a source that reads the field `name` by its name, with the given type.
    pub fn field(name: &BindingsName<'_>, physical_type: PhysicalType) -> Self {
        ScanSource {
            source_type: ScanSourceType::FieldPath(owned_name(name)),
            physical_type,
        }
    }

    /// Create a whole value source with dynamic type.
    pub fn whole_value() -> Self {
        ScanSource {
            source_type: ScanSourceType::WholeValue,
            physical_type: PhysicalType::Dynamic,
        }
    }
}

/// Describes how to project fields from a data source during a scan.
///
/// Built by the compiler during query compilation based on the fields
/// required by the query and the capabilities of the data source.
#[derive(Clone, Debug, Default)]
pub struct ScanLayout {
    /// The list of projections to apply during scanning
    pub projections: Vec<ScanProjection>,
}

impl ScanLayout {
    /// Create a layout that returns the entire row as a single value.
    pub fn base_row() -> Self {
        ScanLayout {
            projections: vec![ScanProjection {
                source: ScanSource::whole_value(),
                target_slot: 0,
            }],
        }
    }

    /// Check if this layout only requests the base row without projections.
    pub fn is_base_row_only(&self) -> bool {
        self.projections.len() == 1
            && matches!(
                self.projections[0].source.source_type,
                ScanSourceType::WholeValue
            )
            && self.projections[0].target_slot == 0
    }
}

/// A single projection mapping a source field to a target slot.
///
/// Used within `ScanLayout` to describe how to extract a field from
/// the source data and where to store it in the execution registers.
#[derive(Clone, Debug)]
pub struct ScanProjection {
    /// Source field access (includes physical type)
    pub source: ScanSource,
    /// Target register slot to write the value
    pub target_slot: SlotId,
}

/// Runtime row iterator for reading data during query execution.
///
/// Implemented by customers to provide row-by-row data iteration. The VM
/// calls `open()` once, then `next_row()` repeatedly until it returns `false`,
/// then `close()` when done.
///
/// # Example
/// ```ignore
/// struct MyDataSource {
///     rows: Vec<MyRow>,
///     current: usize,
/// }
///
/// impl DataSource for MyDataSource {
///     fn open(&mut self) -> Result<()> {
///         self.current = 0;
///         Ok(())
///     }
///
///     fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
///         if self.current >= self.rows.len() {
///             return Ok(false);
///         }
///         let row = &self.rows[self.current];
///         writer.put_i64(0, row.id)?;
///         writer.put_str(1, &row.name)?;
///         self.current += 1;
///         Ok(true)
///     }
///
///     fn close(&mut self) -> Result<()> {
///         Ok(())
///     }
/// }
/// ```
pub trait DataSource {
    /// Initialize the data source for reading.
    ///
    /// Called once before the first `next_row()` call.
    fn open(&mut self) -> Result<()>;

    /// Read the next row and write values to the register writer.
    ///
    /// Returns `Ok(true)` if a row was read, `Ok(false)` if no more rows.
    /// The writer is used to populate the target slots specified in the
    /// `ScanLayout` that was passed when creating this data source. The VM sets each of them to
    /// MISSING before every call, also after the source is opened again, so a source may leave out a
    /// field its row doesn't have. The writer refuses any other slot.
    fn next_row(&mut self, writer: &mut super::RegisterWriter<'_, '_>) -> Result<bool>;

    /// Close the data source and release any resources.
    ///
    /// Called once after all rows have been read or on error.
    fn close(&mut self) -> Result<()>;
}

/// Compile-time metadata for a data source.
///
/// Implemented by customers to provide compile-time information about a data
/// source without coupling to execution-time data access. This enables the
/// compiler to:
/// - Optimize buffer handling based on stability guarantees
/// - Resolve field names to physical access patterns
/// - Validate queries against the schema
///
/// # Example
/// ```ignore
/// struct MyTableMetadata {
///     columns: Vec<String>,
/// }
///
/// impl DataSourceMetadata for MyTableMetadata {
///     fn buffer_stability(&self) -> BufferStability {
///         BufferStability::UntilNext
///     }
///
///     fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
///         self.columns
///             .iter()
///             .position(|name| field_matches(field, name))
///             .map(|index| ScanSource::column(index, PhysicalType::Dynamic))
///     }
/// }
/// ```
pub trait DataSourceMetadata: Send + Sync {
    /// Get the buffer stability for this data source.
    ///
    /// Indicates how long data in buffers remains valid after read operations.
    /// This allows the compiler to make informed decisions about data handling.
    fn buffer_stability(&self) -> BufferStability;

    /// Resolve a field name to ScanSource at compile time.
    ///
    /// Returns `Some(ScanSource)` if the field can be provided, `None` otherwise.
    /// Used by the compiler to determine how to access each required field.
    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource>;

    /// Whether the catalog object is a collection of rows (a table), as most are. One that
    /// is not is a single value, read as its one row: its name means that value, not a
    /// collection of it, and strict mode rejects it as a FROM source.
    fn is_collection(&self) -> bool {
        true
    }

    /// Whether the collection's rows are in an order (a list rather than a bag), so that
    /// naming it is a list.
    fn is_ordered(&self) -> bool {
        false
    }
}

/// Factory for creating a streaming DataSource from evaluated arguments.
///
/// Table functions are registered by name and invoked at runtime when the
/// VM encounters a `CreateTableFnCursor` instruction. The function receives
/// the full register bank (as a `RegisterReader`) plus a slice of slot indices
/// indicating where each argument lives. This allows reading arguments of any
/// type, including complex values (tuples, lists) via `reader.get_value_view()`.
///
/// # Contract
///
/// String/bytes data read from the `RegisterReader` is only guaranteed valid
/// for the duration of `create()`. Implementations must `.to_string()` or copy
/// any data they need to retain.
///
/// # Example
/// ```ignore
/// struct ScanIonFn;
///
/// impl TableFunction for ScanIonFn {
///     fn create(
///         &self,
///         reader: &RegisterReader<'_>,
///         arg_slots: &[SlotId],
///         layout: &ScanLayout,
///     ) -> Result<Box<dyn DataSource>> {
///         let path = reader.get_str(arg_slots[0] as usize)
///             .ok_or(EngineError::ReaderError("scan_ion requires a path".into()))?
///             .to_string();
///         Ok(Box::new(IonDataSource::new(path, layout.clone())))
///     }
/// }
/// ```
pub trait TableFunction: Send + Sync {
    fn create(
        &self,
        reader: &RegisterReader<'_>,
        arg_slots: &[SlotId],
        layout: &ScanLayout,
    ) -> Result<Box<dyn DataSource>>;
}

/// Compile-time handle returned by `CompilationCatalog::get_table_function()`.
///
/// Provides metadata about the function's output schema so the compiler can
/// build a `ScanLayout` (resolve field names to column indices/types).
pub struct TableFunctionHandle {
    pub metadata: Arc<dyn DataSourceMetadata>,
}

impl TableFunctionHandle {
    pub fn new(metadata: Arc<dyn DataSourceMetadata>) -> Self {
        TableFunctionHandle { metadata }
    }

    pub fn buffer_stability(&self) -> BufferStability {
        self.metadata.buffer_stability()
    }

    pub fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        self.metadata.resolve(field)
    }
}
