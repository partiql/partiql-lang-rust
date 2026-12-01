// `WindowCall` and `WindowSpec` are `#[non_exhaustive]`: outside this crate they are built with
// `new`, and their fields stay readable.
use partiql_ast::ast::{
    Call, CallArg, CaseSensitivity, Expr, NullTreatment, ScopeQualifier, SymbolPrimitive, VarRef,
    WindowCall, WindowNameOrSpec, WindowSpec,
};
use partiql_ast::builder::AstNodeBuilderWithNullId;
use partiql_common::pretty::ToPretty;

fn name(s: &str) -> SymbolPrimitive {
    SymbolPrimitive {
        value: s.to_string(),
        case: CaseSensitivity::CaseInsensitive,
    }
}

fn var(b: &mut AstNodeBuilderWithNullId, s: &str) -> Box<Expr> {
    Box::new(Expr::VarRef(b.node(VarRef {
        name: name(s),
        qualifier: ScopeQualifier::Unqualified,
    })))
}

#[test]
fn window_structs_build_with_new() {
    let mut b = AstNodeBuilderWithNullId::default();
    let arg = var(&mut b, "a");
    let arg = b.node(CallArg::Positional(arg));
    let call = b.node(Call {
        func_name: name("lag"),
        args: vec![arg],
    });
    let k = var(&mut b, "k");
    let spec = WindowSpec::new(Some(name("w")), vec![k], None);
    assert_eq!(spec.partition_by.len(), 1);
    let window = WindowNameOrSpec::Spec(b.node(spec));
    let w = WindowCall::new(call, Some(NullTreatment::IgnoreNulls), window);
    assert_eq!(w.null_treatment, Some(NullTreatment::IgnoreNulls));
    let printed = Expr::WindowCall(b.node(w)).to_pretty_string(80).unwrap();
    assert_eq!(printed, "lag(a) IGNORE NULLS OVER (w PARTITION BY k)");
}
