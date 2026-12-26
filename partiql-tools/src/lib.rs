// The parser's `error.rs`, compiled here too, names them in its messages.
use partiql_parser::{MAX_CHAIN, MAX_NESTING};

mod catalog;
mod change_log;
mod common;
pub mod graph_cache;
mod graph_codec;
// The parser's lexer sources, compiled here for REPL highlighting; see `lexer`.
#[allow(dead_code, unexpected_cfgs)]
#[path = "../../partiql-parser/src/error.rs"]
mod error;
pub mod highlight;
mod ingest;
pub mod interrupt;
// `LexResult` keeps the raw lex error here, so the parser's `Into` is a no-op.
#[allow(dead_code, clippy::useless_conversion)]
mod lexer;
pub mod row_codec;
mod row_edit;
pub mod session;
mod snapshot;
pub mod storage;
pub mod viewer;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use crate::storage::HeedDB;

    /// Inject a raw row bypassing the encoder so tests can construct malformed
    /// wire bytes without leaking heed types into the public API.
    pub fn inject_row(db: &HeedDB, table: &str, row_id: u64, payload: &[u8]) {
        HeedDB::inject_row_for_tests(db, table, row_id, payload);
    }

    /// Read the raw bytes the encoder wrote at `row_id`.
    pub fn read_row(db: &HeedDB, table: &str, row_id: u64) -> Vec<u8> {
        db.read_row_for_tests(table, row_id)
    }

    /// Decode `bytes` as a stored graph (`TAG_GRAPH` first) within the default budget, for the
    /// fuzz target.
    pub fn decode_graph(
        bytes: &[u8],
    ) -> Result<std::sync::Arc<partiql_vm::value::VmGraph>, String> {
        decode_graph_with(bytes, &crate::row_codec::GraphRead::default()).map_err(|e| e.to_string())
    }

    /// Decode `bytes` as a stored graph (`TAG_GRAPH` first), charging `graphs`' budget.
    pub fn decode_graph_with(
        bytes: &[u8],
        graphs: &crate::row_codec::GraphRead,
    ) -> Result<std::sync::Arc<partiql_vm::value::VmGraph>, crate::row_codec::DeserializeError>
    {
        use crate::row_codec::DeserializeError;
        let Some((&crate::row_codec::TAG_GRAPH, rest)) = bytes.split_first() else {
            return Err(DeserializeError::Unsupported("not a graph".to_string()));
        };
        let mut cursor = 0;
        let graph = crate::graph_codec::read_graph(rest, &mut cursor, 0, graphs, None)?;
        match cursor == rest.len() {
            true => Ok(graph),
            false => Err(DeserializeError::Unsupported("trailing bytes".to_string())),
        }
    }

    /// Encode `graph` as a stored graph within the default caps and budget, for the fuzz target.
    pub fn encode_graph(graph: &partiql_vm::value::VmGraph) -> Result<Vec<u8>, String> {
        encode_graph_with(graph, &crate::row_codec::GraphWrite::default())
            .map_err(|e| e.to_string())
    }

    /// Encode `graph` as a stored graph within `graphs`' caps and budget.
    pub fn encode_graph_with(
        graph: &partiql_vm::value::VmGraph,
        graphs: &crate::row_codec::GraphWrite,
    ) -> Result<Vec<u8>, crate::row_codec::SerializeError> {
        let mut buf = vec![];
        crate::graph_codec::write_graph(graph, None, 0, graphs, &mut buf)?;
        Ok(buf)
    }
}
