// The order in which a visitor sees the parts of a window function call: the call is inside
// `enter_window_call`/`exit_window_call` and `enter_window_function`/`exit_window_function`, and
// is seen there as a call (`enter_call`) or as an aggregation call (`enter_call_agg`).
use partiql_ast::ast;
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_parser::Parser;

#[derive(Default)]
struct Events(Vec<String>);

impl<'ast> Visitor<'ast> for Events {
    fn enter_window_call(&mut self, _: &'ast ast::WindowCall) -> Traverse {
        self.0.push("enter_window_call".into());
        Traverse::Continue
    }
    fn exit_window_call(&mut self, _: &'ast ast::WindowCall) -> Traverse {
        self.0.push("exit_window_call".into());
        Traverse::Continue
    }
    fn enter_window_function(&mut self, f: &'ast ast::WindowFunction) -> Traverse {
        self.0
            .push(format!("enter_window_function {}", f.func_name().value));
        Traverse::Continue
    }
    fn exit_window_function(&mut self, _: &'ast ast::WindowFunction) -> Traverse {
        self.0.push("exit_window_function".into());
        Traverse::Continue
    }
    fn enter_call(&mut self, c: &'ast ast::Call) -> Traverse {
        self.0.push(format!("enter_call {}", c.func_name.value));
        Traverse::Continue
    }
    fn exit_call(&mut self, _: &'ast ast::Call) -> Traverse {
        self.0.push("exit_call".into());
        Traverse::Continue
    }
    fn enter_call_agg(&mut self, c: &'ast ast::CallAgg) -> Traverse {
        self.0.push(format!("enter_call_agg {}", c.func_name.value));
        Traverse::Continue
    }
    fn exit_call_agg(&mut self, _: &'ast ast::CallAgg) -> Traverse {
        self.0.push("exit_call_agg".into());
        Traverse::Continue
    }
    fn enter_var_ref(&mut self, v: &'ast ast::VarRef) -> Traverse {
        self.0.push(format!("var {}", v.name.value));
        Traverse::Continue
    }
}

fn events(sql: &str) -> Vec<String> {
    let parsed = Parser::default().parse(sql).expect(sql);
    let mut events = Events::default();
    for statement in &parsed.statements {
        statement.visit(&mut events);
    }
    events.0
}

#[test]
fn an_aggregation_call_before_over_is_visited_inside_the_window_call() {
    assert_eq!(
        events("SUM(a) OVER (ORDER BY b)"),
        [
            "enter_window_call",
            "enter_window_function SUM",
            "enter_call_agg SUM",
            "var a",
            "exit_call_agg",
            "exit_window_function",
            "var b",
            "exit_window_call",
        ]
    );
}

#[test]
fn a_call_before_over_is_visited_inside_the_window_call() {
    assert_eq!(
        events("RANK() OVER ()"),
        [
            "enter_window_call",
            "enter_window_function RANK",
            "enter_call RANK",
            "exit_call",
            "exit_window_function",
            "exit_window_call",
        ]
    );
}
