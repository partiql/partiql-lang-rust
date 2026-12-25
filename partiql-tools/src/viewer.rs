//! A page in the browser that shows a property graph beside the shell (EXPERIMENTAL).
//!
//! After each entry the shell hands over the graph and the last statement ([`Viewer::after`]) and
//! goes on. A second thread finds what the statement matched ([`crate::session::QueryAgain`]),
//! picks what to draw ([`picture`]) and gives the page one line of JSON, which the server
//! ([`server`]) sends. The shell never waits for the page: it leaves its report in a place that
//! holds one, so a slow page skips to the newest.
//!
//! The second thread and the page only ever see the graph in memory. They have no way to the
//! database: LMDB does not let two threads open its tables at once.

mod browser;
mod picture;
mod server;

use std::collections::HashSet;
use std::fmt::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::Builder;
use std::time::{Duration, Instant};

use partiql_ast::ast::{AstNode, Statement};
use partiql_common::quote::quoted_name;
use partiql_vm::value::VmGraph;

use self::browser::Opener;
use self::picture::{graph_json, text, Drawn, Picture};
use self::server::{Elements, Publisher, Server};
use crate::session::value::cut;
use crate::session::{
    GraphNow, HeldGraph, Matches, NoMatches, PqliteSession, QueryAgain, StatementTiming,
};

/// The rows that the tables of the graph may have together for the shell to build it again after a
/// write, which the prompt waits for. Building one of that many small rows took about 0.07 s on a
/// busy laptop, and about 0.5 s when a property is an expression.
const REBUILD_ROWS: u64 = if cfg!(test) { 10_000 } else { 250_000 };
/// A query that ran for longer is not run again to find its matches, and the second run ends at
/// the first row after this long.
const MAX_AGAIN: Duration = Duration::from_secs(5);
/// The stack of the thread that runs a query again, as large as a main thread's.
const VIEW_STACK: usize = 8 << 20;
/// The most of a statement's or an error's text that the page gets, in bytes.
const MAX_SHOWN_TEXT: usize = 4096;

const BEHIND_TABLES: &str = "Enter .graph to draw the graph as its tables are now.";
const MISSED: &str = "A pattern in this query is not shown.";
const TOO_MUCH: &str = "This query does too much to run again for its matches.";

/// How a statement ended.
pub struct Ran<'a> {
    pub statement: &'a AstNode<Statement>,
    /// Its text.
    pub text: &'a str,
    /// Its rows and timing, or its error.
    pub result: Result<(Option<u64>, StatementTiming), String>,
    /// How many graphs it found in the session's cache and how many it built.
    pub graphs: (u64, u64),
}

/// What the page says about a statement.
struct Said {
    text: String,
    result: Result<(Option<u64>, StatementTiming), String>,
    /// Whether it built the graph, if it read it.
    built: Option<bool>,
}

/// What the shell leaves for the view thread.
struct Report {
    name: Option<String>,
    graph: Seen,
    said: Option<Said>,
    again: Result<QueryAgain, Option<&'static str>>,
}

enum Seen {
    Graph(Arc<VmGraph>),
    /// The page keeps the graph it has, or the older one here that it did not get yet, and says
    /// why.
    Kept(String, Option<Arc<VmGraph>>),
    /// There is none.
    Nothing,
}

#[derive(Default)]
struct Slot {
    report: Option<Report>,
    stop: bool,
}

/// The one report that the view thread has not taken yet.
#[derive(Default)]
struct Mailbox {
    slot: Mutex<Slot>,
    filled: Condvar,
}

impl Mailbox {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn put(&self, mut report: Report) {
        let mut slot = self.slot();
        if let (Seen::Kept(_, newer), Some(old)) = (&mut report.graph, slot.report.take()) {
            // The graph in the report that this one replaces is newer than the one on the page
            if old.name == report.name {
                *newer = match old.graph {
                    Seen::Graph(graph) => Some(graph),
                    Seen::Kept(_, graph) => graph,
                    Seen::Nothing => None,
                };
            }
        }
        slot.report = Some(report);
        self.filled.notify_one();
    }

    fn take(&self) -> Option<Report> {
        let waiting = |slot: &mut Slot| slot.report.is_none() && !slot.stop;
        let slot = self.filled.wait_while(self.slot(), waiting);
        let mut slot = slot.unwrap_or_else(PoisonError::into_inner);
        match slot.stop {
            true => None,
            false => slot.report.take(),
        }
    }

    /// Whether the report being worked on is out of date.
    fn has_news(&self) -> bool {
        let slot = self.slot();
        slot.stop || slot.report.is_some()
    }
}

/// A running page. It stops when it is dropped.
pub struct Viewer {
    name: Option<String>,
    /// The last graph that the page got. The session's cache may not keep it.
    held: Option<HeldGraph>,
    mailbox: Arc<Mailbox>,
    server: Server,
    opener: Option<Opener>,
}

impl Viewer {
    /// Starts the page for the property graph `name`, or for the first one that there is. With no
    /// property graph yet, it waits for the first.
    pub fn start(session: &PqliteSession, name: Option<String>) -> Result<Viewer, String> {
        let name = pick(session, name)?;
        let server = Server::start(waiting_json())?;
        let mailbox = Arc::new(Mailbox::default());
        let (inbox, publisher) = (Arc::clone(&mailbox), server.publisher());
        Builder::new()
            .name("graph-view".to_string())
            .stack_size(VIEW_STACK)
            .spawn(move || view(&inbox, &publisher))
            .map_err(|e| format!("the page could not start: {e}"))?;
        let mut viewer = Viewer {
            name: None,
            held: None,
            mailbox,
            server,
            opener: None,
        };
        viewer.show(session, name)?;
        Ok(viewer)
    }

    /// The page's address, which has the token that opens it.
    pub fn url(&self) -> String {
        self.server.url()
    }

    /// The property graph that it shows.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Whether a browser has the page open.
    pub fn is_open(&self) -> bool {
        self.server.is_open()
    }

    /// Opens the page in the browser.
    pub fn open(&mut self) -> Result<(), String> {
        self.opener = None;
        self.opener = Some(Opener::open(&self.url())?);
        Ok(())
    }

    /// Shows the property graph `name` from now on, or draws the same one again. The graph is
    /// built here if the session does not keep it, however large it is. That holds for the graph
    /// that the page has too, so it always draws what the tables hold.
    pub fn switch(&mut self, session: &PqliteSession, name: Option<String>) -> Result<(), String> {
        let name = match name {
            None => self.name.clone(),
            name => name,
        };
        self.show(session, pick(session, name)?)
    }

    fn show(&mut self, session: &PqliteSession, name: Option<String>) -> Result<(), String> {
        let graph = match &name {
            None => Seen::Nothing,
            Some(name) => match session.property_graph(name, u64::MAX, None) {
                Ok(GraphNow::Ready(held)) => self.hold(held),
                Ok(_) => Seen::Nothing,
                Err(e) => return Err(e.to_string()),
            },
        };
        self.name.clone_from(&name);
        self.mailbox.put(Report {
            name,
            graph,
            said: None,
            again: Err(None),
        });
        Ok(())
    }

    fn hold(&mut self, held: HeldGraph) -> Seen {
        let graph = Arc::clone(&held.graph);
        self.held = Some(held);
        Seen::Graph(graph)
    }

    /// Tells the page about the last statement of an entry.
    pub fn after(&mut self, session: &PqliteSession, ran: Ran<'_>) {
        if self.is_open() {
            // The browser has the page, so the file that led it there can go
            self.opener = None;
        }
        if self.name.is_none() {
            let names = session.property_graph_names();
            self.name = names.ok().and_then(|names| names.into_iter().next());
        }
        let graph = match &self.name {
            None => Seen::Nothing,
            Some(name) => match session.property_graph(name, REBUILD_ROWS, self.held.as_ref()) {
                Ok(GraphNow::Ready(held)) => self.hold(held),
                Ok(GraphNow::Changed) => Seen::Kept(BEHIND_TABLES.to_string(), None),
                Ok(GraphNow::Gone) => Seen::Nothing,
                Err(e) => Seen::Kept(cut(&e.to_string(), MAX_SHOWN_TEXT), None),
            },
        };
        let is_query = matches!(ran.statement.node, Statement::Query(_));
        let mut reads_graph = false;
        let again = match (&ran.result, &self.name, &graph) {
            (Ok((_, timing)), Some(name), Seen::Graph(_)) => {
                // Before the time, so that a slow query on other data gets the right note
                let again = session.query_again(ran.statement, name);
                reads_graph = !matches!(again, Err(NoMatches::NoGraphPattern));
                match again {
                    Ok(_) if timing.exec > MAX_AGAIN => Err(Some(TOO_MUCH)),
                    Ok(again) => Ok(again),
                    Err(why) => Err(is_query.then(|| note_of(why))),
                }
            }
            _ => Err(None),
        };
        let built = match ran.graphs {
            (0, 1..) => Some(true),
            (1.., 0) => Some(false),
            // With some of each, this cannot tell which graph was built
            _ => None,
        };
        self.mailbox.put(Report {
            name: self.name.clone(),
            graph,
            said: Some(Said {
                text: cut(ran.text, MAX_SHOWN_TEXT),
                result: ran.result.map_err(|e| cut(&e, MAX_SHOWN_TEXT)),
                built: built.filter(|_| reads_graph),
            }),
            again,
        });
    }
}

impl Drop for Viewer {
    /// The view thread ends at the next row of its query, and nothing waits for it.
    fn drop(&mut self) {
        self.mailbox.slot().stop = true;
        self.mailbox.filled.notify_one();
    }
}

/// `name` if there is such a property graph, or the only one there is.
fn pick(session: &PqliteSession, name: Option<String>) -> Result<Option<String>, String> {
    let names = session.property_graph_names().map_err(|e| e.to_string())?;
    let list = || {
        let names: Vec<String> = names.iter().map(|name| quoted_name(name)).collect();
        names.join(", ")
    };
    match name {
        Some(name) if names.contains(&name) => Ok(Some(name)),
        Some(name) if names.is_empty() => {
            Err(format!("there is no property graph {}", quoted_name(&name)))
        }
        Some(name) => Err(format!(
            "there is no property graph {}. There is {}",
            quoted_name(&name),
            list()
        )),
        None if names.len() > 1 => Err(format!("name one of the property graphs: {}", list())),
        None => Ok(names.into_iter().next()),
    }
}

/// What the page says when the matches of a query are not known.
fn note_of(why: NoMatches) -> &'static str {
    match why {
        NoMatches::NoGraphPattern => "No pattern on this graph in its FROM.",
        NoMatches::ReadsMore => {
            "This query also reads something else, so its matches are not shown."
        }
        NoMatches::NotFollowed => "This query uses its pattern in a way that is not shown here.",
        NoMatches::TooMuch => TOO_MUCH,
        NoMatches::Failed => "The matches could not be shown.",
    }
}

/// What the view thread remembers between reports.
#[derive(Default)]
struct Board {
    name: Option<String>,
    drawn: Option<Arc<Drawn>>,
    version: u64,
    picture: Picture,
    /// The ids of the picture's nodes. They stay the same when the graph is built again.
    ids: HashSet<String>,
    /// Counts the pictures, so that the page keeps its drawing when only the statement is new.
    pictures: u64,
}

fn view(mailbox: &Mailbox, publisher: &Publisher) {
    let mut board = Board::default();
    while let Some(report) = mailbox.take() {
        let event = board.event(report, &|| mailbox.has_news());
        let elements = board.drawn.clone().map(|drawn| drawn as Arc<dyn Elements>);
        publisher.publish(event, elements);
    }
}

fn waiting_json() -> String {
    "{\"graph\":null}".to_string()
}

impl Board {
    /// Takes in `report` and gives the page's next state. `stale` says when a newer one waits.
    fn event(&mut self, report: Report, stale: &dyn Fn() -> bool) -> String {
        if self.name != report.name {
            *self = Board {
                name: report.name,
                version: self.version,
                pictures: self.pictures,
                ..Board::default()
            };
        }
        let mut note = None;
        let mut new_graph = false;
        let graph = match report.graph {
            Seen::Graph(graph) => Some(graph),
            Seen::Kept(why, graph) => {
                note = Some(why);
                graph
            }
            Seen::Nothing => {
                self.drawn = None;
                None
            }
        };
        if let Some(graph) = graph {
            let same = |drawn: &Arc<Drawn>| Arc::ptr_eq(&drawn.graph, &graph);
            if !self.drawn.as_ref().is_some_and(same) {
                new_graph = true;
                self.version += 1;
                let version = self.version;
                self.drawn = Some(Arc::new(Drawn { graph, version }));
            }
        }

        let rows = report
            .said
            .as_ref()
            .and_then(|said| said.result.as_ref().ok()?.0);
        let mut out = "{\"graph\":".to_string();
        let mut matches = None;
        match (&self.drawn, &self.name) {
            (Some(drawn), Some(name)) => {
                match report.again {
                    Ok(again) => match run_again(&again, &drawn.graph, stale) {
                        // Not the rows that the user got
                        Ok(found) if !found.behind && rows != Some(found.rows as u64) => {
                            note.get_or_insert(note_of(NoMatches::Failed).to_string());
                        }
                        Ok(found) => {
                            if found.missed {
                                note.get_or_insert(MISSED.to_string());
                            }
                            matches = Some(found);
                        }
                        Err(why) => {
                            note.get_or_insert(note_of(why).to_string());
                        }
                    },
                    Err(why) => {
                        if let Some(why) = why {
                            note.get_or_insert(why.to_string());
                        }
                    }
                }
                let topology = drawn.graph.topology();
                let lights = matches.as_ref().is_some_and(|m| !m.nodes.is_empty());
                if new_graph || lights || self.picture.is_empty() {
                    self.picture = Picture::new(topology, matches.as_ref(), &self.ids);
                    self.ids = self.picture.ids(topology);
                    self.pictures += 1;
                }
                out.push('{');
                graph_json(&mut out, name, topology);
                let _ = write!(
                    out,
                    ",\"version\":{},\"picture\":{}}},",
                    drawn.version, self.pictures
                );
                self.picture.json(&mut out, &drawn.graph, matches.as_ref());
            }
            _ => out.push_str("null"),
        }
        if let Some(said) = &report.said {
            out.push_str(",\"statement\":");
            statement_json(&mut out, said);
        }
        if let Some(matches) = &matches {
            let (nodes, edges) = self.picture.matched(matches);
            let _ = write!(
                out,
                ",\"matched\":{{\"nodes\":{},\"edges\":{},\"nodesDrawn\":{nodes},\
                 \"edgesDrawn\":{edges},\"behind\":{}}}",
                matches.nodes.len(),
                matches.edges.len(),
                matches.behind
            );
        }
        if let Some(note) = &note {
            out.push_str(",\"note\":");
            text(&mut out, note);
        }
        out.push('}');
        out
    }
}

/// Runs a query again. A panic in the engine costs the page this query's matches, not the page.
fn run_again(
    again: &QueryAgain,
    graph: &Arc<VmGraph>,
    stale: &dyn Fn() -> bool,
) -> Result<Matches, NoMatches> {
    let started = Instant::now();
    let stop = || started.elapsed() > MAX_AGAIN || stale();
    catch_unwind(AssertUnwindSafe(|| again.run(graph, &stop))).unwrap_or(Err(NoMatches::Failed))
}

fn statement_json(out: &mut String, said: &Said) {
    out.push_str("{\"text\":");
    text(out, &said.text);
    match &said.result {
        Ok((rows, timing)) => {
            if let Some(rows) = rows {
                let _ = write!(out, ",\"rows\":{rows}");
            }
            let ms = |time: Duration| time.as_secs_f64() * 1000.0;
            let _ = write!(
                out,
                ",\"ms\":{{\"total\":{:.3},\"parse\":{:.3},\"lower\":{:.3},\"compile\":{:.3},\
                 \"exec\":{:.3}}}",
                ms(timing.total()),
                ms(timing.parse),
                ms(timing.lower),
                ms(timing.compile),
                ms(timing.exec)
            );
        }
        Err(error) => {
            out.push_str(",\"error\":");
            text(out, error);
        }
    }
    if let Some(built) = said.built {
        let _ = write!(out, ",\"built\":{built}");
    }
    out.push('}');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{parse_script, DebugFlags, GraphSettings, RunOutcome};
    use ion_rs::element::Element;
    use ion_rs::types::IntAccess;
    use std::path::Path;

    const HOSTILE: &str = "<img src=x onerror=alert(1)></script>\\ \u{7} \"é\u{2028}";

    fn open(dir: &Path) -> PqliteSession {
        PqliteSession::open(&dir.join("v.pqlite"), DebugFlags::default()).unwrap()
    }

    /// Runs `script` as the shell does and gives the board's next event, as Ion reads it.
    fn after(
        session: &PqliteSession,
        viewer: &mut Viewer,
        board: &mut Board,
        script: &str,
    ) -> Element {
        let script = parse_script(script, &DebugFlags::default()).unwrap();
        let count = script.statements().len();
        for (i, statement) in script.statements().iter().enumerate() {
            let counts = || session.graph_settings().graph_cache().hits_and_misses();
            let before = counts();
            let result = session
                .run_statement(statement)
                .0
                .and_then(|ran| match ran {
                    RunOutcome::Query(query) => {
                        let ((), footer) = query.drain(|_, _| Ok(()))?;
                        Ok((Some(footer.row_count), footer.timing))
                    }
                    RunOutcome::Statement(outcome) => Ok((outcome.rows(), *outcome.timing())),
                });
            if i + 1 == count {
                let now = counts();
                viewer.after(
                    session,
                    Ran {
                        statement,
                        text: script.text(i),
                        result: result.map_err(|e| e.to_string()),
                        graphs: (now.0 - before.0, now.1 - before.1),
                    },
                );
            }
        }
        event(viewer, board)
    }

    fn event(viewer: &Viewer, board: &mut Board) -> Element {
        let report = viewer.mailbox.slot().report.take().expect("a report");
        let event = board.event(report, &|| viewer.mailbox.has_news());
        assert!(!event.contains(char::is_control), "one line: {event}");
        Element::read_one(event.as_bytes()).unwrap_or_else(|e| panic!("{e}: {event}"))
    }

    /// A page whose reports stay in the mailbox for the test to take.
    fn quiet(session: &PqliteSession, name: Option<&str>) -> Result<Viewer, String> {
        let mut viewer = Viewer {
            name: None,
            held: None,
            mailbox: Arc::default(),
            server: Server::start(waiting_json())?,
            opener: None,
        };
        viewer.switch(session, name.map(ToString::to_string))?;
        Ok(viewer)
    }

    fn at<'e>(event: &'e Element, path: &[&str]) -> &'e Element {
        path.iter().fold(event, |e, name| {
            let found = e.as_struct().and_then(|s| s.get(*name));
            found.unwrap_or_else(|| panic!("no {name} in {e}"))
        })
    }

    fn has(event: &Element, name: &str) -> bool {
        event.as_struct().is_some_and(|s| s.get(name).is_some())
    }

    fn list<'e>(event: &'e Element, name: &str) -> Vec<&'e Element> {
        at(event, &[name])
            .as_sequence()
            .unwrap()
            .elements()
            .collect()
    }

    fn int(event: &Element, path: &[&str]) -> i64 {
        at(event, path).as_i64().unwrap()
    }

    fn string(event: &Element, path: &[&str]) -> String {
        at(event, path).as_string().unwrap().to_string()
    }

    const PATH: &str = "CREATE TABLE n; CREATE TABLE e;
        INSERT INTO n SELECT * FROM << {'id': 1, 'name': 'Ann'}, {'id': 2, 'name': 'Bo'},
                                       {'id': 3} >> AS x;
        INSERT INTO e SELECT * FROM << {'s': 1, 't': 2} >> AS x;
        CREATE PROPERTY GRAPH g
          VERTEX TABLES (n KEY (id) LABEL P PROPERTIES (id, name))
          EDGE TABLES (e KEY (s, t) SOURCE KEY (s) REFERENCES n (id)
                         DESTINATION KEY (t) REFERENCES n (id) LABEL likes NO PROPERTIES)";

    /// The page follows the shell: it waits, draws the first graph, lights a query's matches, and
    /// draws the same picture when only the statement is new.
    #[test]
    fn the_page_follows_the_shell() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        assert!(at(&event(&viewer, &mut board), &["graph"]).is_null());

        let made = after(&session, &mut viewer, &mut board, PATH);
        assert_eq!(viewer.name(), Some("g"));
        assert_eq!(string(&made, &["graph", "name"]), "g");
        assert_eq!(int(&made, &["graph", "nodeCount"]), 3);
        assert_eq!(list(&made, "edges").len(), 1);
        assert!(!has(&made, "matched"));
        let captions: Vec<_> = list(&made, "nodes")
            .iter()
            .map(|n| string(n, &["caption"]))
            .collect();
        assert_eq!(captions, ["Ann", "Bo", "3"]);

        let query = "SELECT r.b.id FROM (g MATCH (a)-[]->(b)) AS r";
        let lit = after(&session, &mut viewer, &mut board, query);
        assert_eq!(string(&lit, &["statement", "text"]), query);
        assert_eq!(int(&lit, &["statement", "rows"]), 1);
        assert_eq!(at(&lit, &["statement", "built"]).as_bool(), Some(false));
        assert_eq!(int(&lit, &["matched", "nodes"]), 2);
        let steps: Vec<_> = list(&lit, "nodes")
            .iter()
            .map(|n| has(n, "step").then(|| int(n, &["step"])))
            .collect();
        assert_eq!(steps, [Some(0), Some(1), None]);
        assert_eq!(int(list(&lit, "edges")[0], &["step"]), 1);

        let picture = int(&lit, &["graph", "picture"]);
        let none = after(
            &session,
            &mut viewer,
            &mut board,
            "SELECT 1 AS x FROM n AS n",
        );
        assert_eq!(int(&none, &["graph", "picture"]), picture);
        assert_eq!(
            string(&none, &["note"]),
            "No pattern on this graph in its FROM."
        );
        assert!(!has(at(&none, &["statement"]), "built"));

        let beside = "SELECT r.a.id, t.n FROM (g MATCH (a)) AS r, \
                      (SELECT COUNT(*) AS n FROM (g MATCH (b)) AS s) AS t";
        let part = after(&session, &mut viewer, &mut board, beside);
        assert_eq!(int(&part, &["matched", "nodes"]), 3);
        assert_eq!(string(&part, &["note"]), MISSED);
        // The text ends before a character that does not fit
        let long = format!("SELECT '{}' AS x FROM n AS n", "é".repeat(MAX_SHOWN_TEXT));
        let long = string(
            &after(&session, &mut viewer, &mut board, &long),
            &["statement", "text"],
        );
        assert!(long.ends_with("é…") && long.len() <= MAX_SHOWN_TEXT + "…".len());

        let failed = after(&session, &mut viewer, &mut board, "SELECT * FROM ghost");
        assert!(string(&failed, &["statement", "error"]).contains("ghost"));
        assert_eq!(list(&failed, "nodes").len(), 3, "the graph stays");

        let grown = "INSERT INTO n SELECT * FROM << {'id': 4} >> AS x";
        let grown = after(&session, &mut viewer, &mut board, grown);
        assert_eq!(list(&grown, "nodes").len(), 4);
        let fewer = "DELETE FROM n AS x WHERE x.id > 2";
        let fewer = after(&session, &mut viewer, &mut board, fewer);
        assert_eq!(list(&fewer, "nodes").len(), 2);
        assert_eq!(list(&fewer, "edges").len(), 1);
        let changed = "UPDATE n AS x SET name = 'Cy' WHERE x.id = 2";
        let changed = after(&session, &mut viewer, &mut board, changed);
        assert_eq!(int(&changed, &["statement", "rows"]), 1, "{changed}");
        assert_eq!(string(list(&changed, "nodes")[1], &["caption"]), "Cy");
        let dropped = "DROP PROPERTY GRAPH g RESTRICT";
        let dropped = after(&session, &mut viewer, &mut board, dropped);
        assert!(at(&dropped, &["graph"]).is_null());
    }

    /// Names, labels and values reach the page as JSON text, whatever is in them.
    #[test]
    fn hostile_text_stays_text() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let (string_in, name_in) = (HOSTILE.replace('\'', "''"), HOSTILE.replace('"', "\"\""));
        let script = format!(
            "CREATE TABLE n; INSERT INTO n SELECT * FROM << {{'id': 1, 'name': '{string_in}'}} >> AS x; \
             CREATE PROPERTY GRAPH \"{name_in}\" VERTEX TABLES (n KEY (id) LABEL \"{name_in}\" \
             PROPERTIES (id, name AS \"{name_in}\"))"
        );
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        let made = after(&session, &mut viewer, &mut board, &script);
        assert_eq!(string(&made, &["graph", "name"]), HOSTILE);
        let node = list(&made, "nodes")[0];
        assert_eq!(string(node, &["caption"]), "1");
        assert_eq!(list(node, "labels")[0].as_string(), Some(HOSTILE));
        assert!(string(&made, &["statement", "text"]).contains("onerror"));
        let answer = board.drawn.as_ref().unwrap().answer("v=1&n=0").unwrap();
        let answer = Element::read_one(answer.as_bytes()).unwrap();
        let property = list(&answer, "properties")[1].as_sequence().unwrap();
        let property: Vec<_> = property
            .elements()
            .map(|e| e.as_string().unwrap())
            .collect();
        assert_eq!(property, [HOSTILE, HOSTILE]);
    }

    /// `count` nodes in a ring, each with an edge to the next, and one hub that leads to all.
    fn ring(count: usize) -> String {
        format!(
            "CREATE TABLE n AS (SELECT t.a AS id, 'node' AS name FROM mem({count}, 1) AS t);
             CREATE TABLE e AS (SELECT t.a AS s, t.a + 1 AS t FROM mem({}, 1) AS t);
             CREATE TABLE h AS (SELECT 0 AS s, t.a AS t FROM mem({count}, 1) AS t);
             CREATE PROPERTY GRAPH g VERTEX TABLES (n KEY (id) LABEL P)
               EDGE TABLES (e KEY (s) SOURCE KEY (s) REFERENCES n (id)
                              DESTINATION KEY (t) REFERENCES n (id) LABEL next,
                            h KEY (t) SOURCE KEY (s) REFERENCES n (id)
                              DESTINATION KEY (t) REFERENCES n (id) LABEL hub)",
            count - 1
        )
    }

    /// A picture is bounded, has what matched first, and stays when nothing matches.
    #[test]
    fn a_large_graph_gives_a_bounded_picture() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        let sample = after(&session, &mut viewer, &mut board, &ring(3000));
        assert_eq!(int(&sample, &["graph", "nodeCount"]), 3000);
        assert_eq!(list(&sample, "nodes").len(), 120);
        assert!(list(&sample, "edges").len() <= picture::MAX_EDGES);

        let all = after(
            &session,
            &mut viewer,
            &mut board,
            "SELECT 1 AS x FROM (g MATCH (a)-[]->(b)) AS r",
        );
        assert_eq!(int(&all, &["matched", "nodes"]), 3000);
        assert_eq!(
            int(&all, &["matched", "nodesDrawn"]),
            picture::MAX_NODES as i64
        );
        assert_eq!(list(&all, "nodes").len(), picture::MAX_NODES);
        assert!(list(&all, "edges").len() <= picture::MAX_EDGES);

        let few = "SELECT 1 AS x FROM (g MATCH (a WHERE a.id = 2000)-[:next]->(b)) AS r";
        let few = after(&session, &mut viewer, &mut board, few);
        let nodes = list(&few, "nodes");
        assert_eq!(string(nodes[0], &["id"]), "[\"n\",2000]");
        assert_eq!(string(nodes[1], &["id"]), "[\"n\",2001]");
        assert_eq!(nodes.len(), 48);
        let picture = int(&few, &["graph", "picture"]);
        let zero = "SELECT 1 AS x FROM (g MATCH (a WHERE a.id = 9000)) AS r";
        let zero = after(&session, &mut viewer, &mut board, zero);
        assert_eq!(int(&zero, &["matched", "nodes"]), 0);
        assert_eq!(int(&zero, &["graph", "picture"]), picture);

        // A click on the hub gives a bounded part of its neighbors
        let drawn = board.drawn.clone().unwrap();
        let hub = drawn.answer(&format!("v={}&n=0", drawn.version)).unwrap();
        let hub = Element::read_one(hub.as_bytes()).unwrap();
        assert_eq!(int(&hub, &["degree"]), 3002);
        assert_eq!(list(&hub, "nodes").len(), 101);
    }

    #[test]
    fn a_click_asks_for_one_element_of_the_drawn_graph() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        after(&session, &mut viewer, &mut board, PATH);
        let drawn = board.drawn.clone().unwrap();
        let edge = drawn.answer("v=1&e=0").unwrap();
        assert!(
            edge.contains("\"labels\":[\"likes\"]") && !edge.contains("degree"),
            "{edge}"
        );
        assert_eq!(drawn.answer("v=2&n=0").as_deref(), Some("{\"old\":true}"));
        for query in [
            "",
            "v=1",
            "n=0",
            "v=1&n=3",
            "v=1&e=1",
            "v=1&n=0&e=0",
            "v=1&n=-1",
            "v=1&n=x",
            "v=1&n=0&q=1",
            "v=1&n=4294967296",
            "v=1&n=99999999999999999999999",
        ] {
            assert_eq!(drawn.answer(query), None, "{query}");
        }
    }

    /// A session whose cache keeps no graph.
    fn open_uncached(dir: &Path) -> PqliteSession {
        open(dir).with_graph_settings(GraphSettings::default().with_graph_cache_bytes(0))
    }

    /// A small graph that the cache does not keep is built again only after a write.
    #[test]
    fn an_entry_that_writes_nothing_builds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let session = open_uncached(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        after(&session, &mut viewer, &mut board, PATH);
        let version = |event: &Element| int(event, &["graph", "version"]);
        let query = "SELECT 1 AS x FROM (g MATCH (a)) AS r";
        let lit = after(&session, &mut viewer, &mut board, query);
        assert_eq!((version(&lit), int(&lit, &["matched", "nodes"])), (1, 3));
        let write = "INSERT INTO n SELECT * FROM << {'id': 4} >> AS x";
        let grown = after(&session, &mut viewer, &mut board, write);
        assert_eq!(version(&grown), 2);
    }

    /// A second run that gives other rows than the user got lights nothing.
    #[test]
    fn other_rows_than_the_user_got_light_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        after(&session, &mut viewer, &mut board, PATH);
        let query = "SELECT 1 AS x FROM (g MATCH (a WHERE a.id < 2)) AS r";
        let script = parse_script(query, &DebugFlags::default()).unwrap();
        let mut say = |rows| {
            let ran = Ran {
                statement: &script.statements()[0],
                text: query,
                result: Ok((Some(rows), StatementTiming::default())),
                graphs: (1, 0),
            };
            viewer.after(&session, ran);
            event(&viewer, &mut board)
        };
        let right = say(1);
        assert!(has(&right, "matched") && !has(&right, "note"), "{right}");
        let wrong = say(2);
        assert!(!has(&wrong, "matched"), "{wrong}");
        assert_eq!(string(&wrong, &["note"]), note_of(NoMatches::Failed));
    }

    /// Only `.graph` builds a large graph that the cache does not keep. Until the next write, a
    /// query on it lights up.
    #[test]
    fn a_large_graph_stays_as_it_was_after_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let session = open_uncached(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        let mut board = Board::default();
        // The three tables have one and a half times REBUILD_ROWS together
        let rows = REBUILD_ROWS as usize / 2;
        let none = after(&session, &mut viewer, &mut board, &ring(rows));
        assert!(at(&none, &["graph"]).is_null());
        assert_eq!(string(&none, &["note"]), BEHIND_TABLES);
        viewer.switch(&session, None).unwrap();
        let query = "SELECT 1 AS x FROM (g MATCH (a WHERE a.id < 2)) AS r";
        let lit = after(&session, &mut viewer, &mut board, query);
        assert_eq!(int(&lit, &["matched", "nodes"]), 2);
        assert!(!has(&lit, "note"), "{lit}");

        viewer.switch(&session, None).unwrap();
        let write = format!("INSERT INTO n SELECT * FROM << {{'id': {rows}}} >> AS x");
        let kept = after(&session, &mut viewer, &mut board, &write);
        assert_eq!(string(&kept, &["note"]), BEHIND_TABLES);
        // It came with the report that the write's one replaced
        assert_eq!(int(&kept, &["graph", "version"]), 2);
        assert_eq!(int(&kept, &["graph", "nodeCount"]), rows as i64);
    }

    #[test]
    fn a_name_picks_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut board = Board::default();
        let error = |name| quiet(&session, name).err().unwrap();
        assert_eq!(error(Some("g")), "there is no property graph \"g\"");
        let mut viewer = quiet(&session, None).unwrap();
        after(&session, &mut viewer, &mut board, PATH);
        let two = "CREATE PROPERTY GRAPH h VERTEX TABLES (n KEY (id))";
        after(&session, &mut viewer, &mut board, two);
        let other = "SELECT 1 AS x FROM (h MATCH (a)) AS r";
        let other = after(&session, &mut viewer, &mut board, other);
        assert!(
            !has(at(&other, &["statement"]), "built"),
            "it built h, not g"
        );
        let within =
            "SELECT 1 AS x FROM << 1 >> AS o WHERE EXISTS (SELECT 1 AS y FROM (g MATCH (a)) AS r)";
        let within = after(&session, &mut viewer, &mut board, within);
        assert!(has(at(&within, &["statement"]), "built"), "it read g");
        // The page built `g` again after the write, so only `h` is left to build
        after(&session, &mut viewer, &mut board, "INSERT INTO n {'id': 9}");
        let both = "SELECT 1 AS x FROM (g MATCH (a)) AS r, (h MATCH (b)) AS s";
        let both = after(&session, &mut viewer, &mut board, both);
        assert!(!has(at(&both, &["statement"]), "built"), "{both}");
        assert_eq!(viewer.name(), Some("g"), "it stays on its graph");
        assert_eq!(error(None), "name one of the property graphs: \"g\", \"h\"");
        assert_eq!(
            error(Some("x")),
            "there is no property graph \"x\". There is \"g\", \"h\""
        );
        viewer.switch(&session, Some("h".to_string())).unwrap();
        assert_eq!(string(&event(&viewer, &mut board), &["graph", "name"]), "h");
        assert!(viewer.switch(&session, Some("x".to_string())).is_err());
        assert_eq!(viewer.name(), Some("h"));
    }

    /// The real thread: a report goes in and the server has the event.
    #[test]
    fn the_view_thread_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let mut viewer = quiet(&session, None).unwrap();
        after(&session, &mut viewer, &mut Board::default(), PATH);
        let viewer = Viewer::start(&session, None).unwrap();
        assert!(!viewer.is_open());
        let begin = std::time::Instant::now();
        while !viewer.server.publisher().shown().contains("\"name\":\"g\"") {
            assert!(begin.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
