use rune::{AppSpec, Cx, El, col, text};
#[derive(Default)]
struct S;
fn view(_: &S, _: &mut Cx<S>) -> El { col().child(text("burrow")) }
fn main() { rune::run(AppSpec::new("Burrow", (800.0, 600.0), S::default, view)); }
