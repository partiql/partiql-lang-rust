//! The engine over PartiQL's in-memory graphs.

/// The engine over a graph's topology.
pub mod engine {
    use crate::store_engine::StoreEngine;
    use partiql_value::GraphTopology;

    /// [`StoreEngine`] over an in-memory graph.
    pub type SimpleGraphEngine<'o, H> = StoreEngine<'o, GraphTopology, H>;
}

/// The types of the engine.
pub mod types {
    use crate::store_types::StoreTypes;
    use partiql_value::GraphTopology;

    /// The [`GraphTypes`](crate::types::GraphTypes) of an in-memory graph.
    pub type SimpleGraphTypes = StoreTypes<GraphTopology>;
}
