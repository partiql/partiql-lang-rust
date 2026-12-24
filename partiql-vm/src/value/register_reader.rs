use super::graph::to_value;
use super::internal::{value_ref_to_owned, ValueRef};
use super::shape::{FieldName, FieldShape, RowShape};
use super::value_view::ValueView;
use crate::error::{EngineError, Result};
use partiql_value::{Tuple, Value};

/// One row, or the registers a table function reads its arguments from. It lends its values,
/// so copy what must outlive it: a whole row with [`RegisterReader::to_value`].
pub struct RegisterReader<'a> {
    pub(crate) slots: &'a [ValueRef<'a>],
}

impl<'a> RegisterReader<'a> {
    pub(crate) fn new(slots: &'a [ValueRef<'a>]) -> Self {
        RegisterReader { slots }
    }

    pub fn get_i64(&self, col: usize) -> Option<i64> {
        self.slots.get(col).and_then(|v| v.as_i64().ok())
    }

    pub fn get_str(&self, col: usize) -> Option<&'a str> {
        self.slots.get(col).and_then(|v| match v {
            ValueRef::Str(s) => Some(*s),
            _ => None,
        })
    }

    /// Get a ValueView cursor for navigating the value at the specified column
    ///
    /// Returns None if the column index is out of bounds.
    ///
    /// # Example
    /// ```ignore
    /// let view = reader.get_value_view(0)?;
    /// if view.get_type() == ValueType::Tuple {
    ///     let mut cursor = view.step_in()?;
    ///     while let Some(next) = cursor.next()? {
    ///         let name = cursor.get_field_name()?;
    ///         let value = cursor.get_i64()?;
    ///         cursor = next;
    ///     }
    /// }
    /// ```
    pub fn get_value_view(&self, col: usize) -> Option<ValueView<'a>> {
        self.slots.get(col).map(|v| ValueView::from_ref(*v))
    }

    /// A copy of the row, which outlives it. `shape` is the
    /// [`row_shape`](super::Shape::row_shape) of the query's shape.
    ///
    /// # Errors
    /// [`EngineError::TypeError`] for a value that a [`Value`] made here cannot hold, at any
    /// depth: an Ion variant, a date or timestamp outside the years -9999 to 9999, a value of
    /// type JSON that is not an SQL/JSON item, or a graph with such a value.
    /// [`EngineError::IllegalState`] for a shape that names a register the row does not have.
    pub fn to_value(&self, shape: &RowShape) -> Result<Value> {
        match shape {
            RowShape::Struct(fields) => {
                let mut tuple = Tuple::new();
                for (name, shape) in self.attributes(fields) {
                    tuple.insert(name, self.to_value(shape)?);
                }
                Ok(Value::from(tuple))
            }
            RowShape::Register(reg, _) => {
                let value = self.slots.get(*reg).ok_or_else(|| {
                    EngineError::IllegalState(format!("the row has no register {reg}"))
                })?;
                to_value(&value_ref_to_owned(*value))
                    .map_err(|why| EngineError::TypeError(format!("the row {why}")))
            }
        }
    }

    /// The attributes of a tuple row shaped `fields`: each one's name, and the shape of its
    /// value in this row. As in a tuple constructor, an attribute whose value is MISSING, or
    /// whose name (read from a register) is no string, is left out: `SELECT x.a, x.b` of a
    /// row without `b` is `{'a': ...}`.
    pub fn attributes<'s>(
        &'s self,
        fields: &'s [FieldShape],
    ) -> impl Iterator<Item = (&'s str, &'s RowShape)> + 's {
        // No compiled query names a result attribute from a register today
        // (`FieldShape::dynamic_scalar` has no caller in the compiler), so no row loses one
        fields.iter().filter_map(move |field| {
            let name = match &field.name {
                FieldName::Static(name) => name.as_str(),
                FieldName::Register(reg) => self.get_str(*reg)?,
            };
            match field.value {
                RowShape::Register(reg, _)
                    if matches!(self.slots.get(reg), Some(ValueRef::Missing)) =>
                {
                    None
                }
                _ => Some((name, &field.value)),
            }
        })
    }
}
