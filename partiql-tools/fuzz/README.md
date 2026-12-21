# partiql-tools fuzz targets

`fuzz_graph_codec` decodes arbitrary bytes as a graph stored by pqlite. Decoding must never
panic, and a graph that decodes must encode and decode back to an equal graph.

```sh
cargo +nightly fuzz run -O fuzz_graph_codec -- -max_total_time=300
```
