//! What the program keeps of each graph match it runs (`GRAPH_TABLE` and the `(g MATCH ...)`
//! form): the plan `partiql-graph` matches, and where the routines of its WHERE clauses and
//! COLUMNS start. The matcher is `partiql-graph`'s, the one `partiql-eval` runs, so both
//! engines find the same matches and charge the same work. The VM answers each WHERE by
//! running its routine, in a nested run of the dispatch loop (see `plan::graph_run`).

use crate::arena::SlotId;
use crate::expr::Inst;
use partiql_graph::element::ElementFn;
use partiql_graph::kernel::KernelHint;
use partiql_graph::lower::MatchGroup;
use partiql_graph::plan::{FilterId, PathPatternMatch};
use partiql_graph::seed::{SeedKey, SeedRead};
use partiql_graph::store_read::StoreReads;
use partiql_graph::string_graph::StringGraphTypes;
use partiql_value::BindingsName;

/// A routine of the program that a graph instruction runs in a nested run of the dispatch
/// loop: it starts at `entry` and ends at a `GraphYield`, with its value in `result`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Routine {
    pub(crate) entry: u32,
    pub(crate) result: SlotId,
}

/// One graph match of the program, which `Inst::GraphMatch` runs.
#[derive(Debug, Clone)]
pub(crate) struct GraphSiteCode {
    pub(crate) plan: PathPatternMatch<StringGraphTypes>,
    /// One routine per WHERE expression, by `FilterId`.
    pub(crate) filters: Vec<Routine>,
    /// For each `FilterId` of a node WHERE that reads only element variables and literals, the
    /// variables it reads: its result at a node can be kept, where it records no error.
    pub(crate) node_only: Vec<Option<Box<[BindingsName<'static>]>>>,
    /// The node WHERE expressions that run as a proven kernel where the graph allows it, as
    /// in `partiql-eval`.
    pub(crate) kernels: Vec<KernelHint>,
    /// The node WHERE clauses that can seed a path's head from an index.
    pub(crate) seeds: Vec<SeedHint>,
    pub(crate) output: SiteOutput,
    /// The variables the pattern declares, in order: the element variables, then the path
    /// variables, then the others it names. Element functions name them by position.
    pub(crate) declared: Vec<String>,
    /// For each declared variable that a WHERE or a column reads by name, the register its
    /// payload is written to before the routine runs.
    pub(crate) var_regs: Vec<Option<VarReg>>,
    /// Each path variable's position in `declared`, and its path pattern.
    pub(crate) paths: Vec<(usize, usize)>,
    /// What the expressions read of each variable, for a graph in a store.
    pub(crate) reads: StoreReads,
    /// Set when the match gives a row per element of one variable, not per match.
    pub(crate) group: Option<MatchGroup>,
    /// How many graph matches this one is inside: the frame it binds.
    pub(crate) depth: u16,
}

/// How the expressions of a graph match read a variable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum VarRead {
    #[default]
    None,
    /// By properties only, each with a [`GraphFunc::Property`].
    Properties,
    /// By its payload.
    Payload,
}

/// The register that holds the payload of a variable.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VarReg {
    pub(crate) reg: SlotId,
    /// Whether an expression reads the payload. If none does, it is written only for a graph in a
    /// store, whose properties are read from the payload.
    pub(crate) payload: bool,
}

impl VarReg {
    pub(crate) fn new(reg: SlotId, read: VarRead) -> Option<Self> {
        (read != VarRead::None).then_some(VarReg {
            reg,
            payload: read == VarRead::Payload,
        })
    }
}

/// A node WHERE that seeds a head: `filter` is `var`'s `read` equal to `key`.
#[derive(Debug, Clone)]
pub(crate) struct SeedHint {
    pub(crate) filter: FilterId,
    pub(crate) var: BindingsName<'static>,
    pub(crate) read: SeedRead,
    pub(crate) key: SeedKey,
}

/// How each match becomes a row.
#[derive(Debug, Clone)]
pub(crate) enum SiteOutput {
    /// `(g MATCH ...)`: a tuple from each named variable to its payload.
    Payloads,
    /// The number of rows, counted without building them.
    Count,
    /// `GRAPH_TABLE`: the routine evaluates the columns into their registers.
    Columns {
        routine: Routine,
        columns: Vec<(String, SlotId)>,
    },
}

/// An aggregate's argument over a group variable (`SUM(e.w)`), which `Inst::GraphGroup` runs:
/// the routine evaluates the argument for one element at a time.
#[derive(Debug, Clone)]
pub(crate) struct GroupSiteCode {
    pub(crate) depth: u16,
    pub(crate) var: usize,
    pub(crate) name: String,
    /// The register of the variable's payload, when the argument reads it by name.
    pub(crate) var_reg: Option<VarReg>,
    pub(crate) routine: Routine,
}

/// A graph function of the current match, which `Inst::GraphCall` computes.
#[derive(Debug, Clone)]
pub(crate) struct GraphCallCode {
    pub(crate) depth: u16,
    pub(crate) func: GraphFunc,
    /// Each argument's name, for errors, and its position among the declared variables.
    pub(crate) args: Vec<(String, usize)>,
}

#[derive(Debug, Clone)]
pub(crate) enum GraphFunc {
    /// An element function or predicate, with the property `PROPERTY_EXISTS` names.
    Element(ElementFn, Option<BindingsName<'static>>),
    /// `PATH_LENGTH(p)`.
    PathLength,
    /// `a.id`: a property of the one argument, read in place if the element has it. If not, `step`
    /// runs on the payload: it reads and writes register 0 of an array of one value. A graph in a
    /// store has the payload in `reg`.
    Property {
        name: BindingsName<'static>,
        reg: SlotId,
        step: Inst,
    },
}

/// Every graph match, group aggregate and graph function of a program, by the index its
/// instruction holds.
#[derive(Debug, Clone, Default)]
pub(crate) struct GraphCode {
    pub(crate) sites: Vec<GraphSiteCode>,
    pub(crate) groups: Vec<GroupSiteCode>,
    pub(crate) calls: Vec<GraphCallCode>,
}
