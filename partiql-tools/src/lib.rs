mod catalog;
mod common;
mod graph_codec;
// The parser's lexer sources, compiled here for REPL highlighting; see `lexer`.
#[allow(dead_code, unexpected_cfgs)]
#[path = "../../partiql-parser/src/error.rs"]
mod error;
pub mod highlight;
mod ingest;
// `LexResult` keeps the raw lex error here, so the parser's `Into` is a no-op.
#[allow(dead_code, clippy::useless_conversion)]
mod lexer;
pub mod row_codec;
pub mod session;
pub mod storage;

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

    /// Decode `bytes` as a stored graph (`TAG_GRAPH` first), for the fuzz target.
    pub fn decode_graph(
        bytes: &[u8],
    ) -> Result<std::sync::Arc<partiql_vm::value::VmGraph>, String> {
        let Some((&crate::row_codec::TAG_GRAPH, rest)) = bytes.split_first() else {
            return Err("not a graph".to_string());
        };
        let mut cursor = 0;
        let graph =
            crate::graph_codec::read_graph(rest, &mut cursor, 0).map_err(|e| e.to_string())?;
        match cursor == rest.len() {
            true => Ok(graph),
            false => Err("trailing bytes".to_string()),
        }
    }

    /// Encode `graph` as a stored graph, for the fuzz target.
    pub fn encode_graph(graph: &partiql_vm::value::VmGraph) -> Result<Vec<u8>, String> {
        let mut buf = vec![];
        crate::graph_codec::write_graph(graph, None, 0, &mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }
}
