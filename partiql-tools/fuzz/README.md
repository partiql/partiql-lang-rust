# partiql-tools fuzz targets

`fuzz_graph_codec` decodes arbitrary bytes as a graph stored by pqlite. Decoding must never
panic, and a graph that decodes must encode and decode back to an equal graph. The node, edge
and byte limits and the work budget must hold at their boundaries: the graph decodes at its
exact counts, bytes and work, and one less of any refuses it.

`inputs/seed` holds encoded graphs without their tag byte, written by the ignored test
`write_fuzz_seeds` in `src/graph_codec.rs`; copy them into `corpus/fuzz_graph_codec` to start
from them.

```sh
cargo +nightly fuzz run -O fuzz_graph_codec -- -max_total_time=300
```
