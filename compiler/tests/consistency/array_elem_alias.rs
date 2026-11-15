//! ARRAY-ELEM-ALIAS: a `&mut self` method called on an array element
//! (`ps[i].bump()`) runs on the element itself, on every lane.

use super::harness::*;

const P: &str = "struct P { x: u64 }\nimpl P { fn bump(&mut self) { self.x = self.x + 10u64 } }\nstruct O { p: P }\n";

fn check(stem: &str, body: &str) {
    assert_consistent(&format!("{P}{body}"), stem);
}

#[test]
fn a_method_on_an_element_writes_the_element() {
    check("aea_bump", "fn main() -> u64 { var ps: [P; 2] = [P { x: 1u64 }, P { x: 2u64 }]\n ps[1].bump()\n ps[1].x }");
    check("aea_bump_var", "fn pick() -> u64 { 1u64 }\nfn main() -> u64 { var ps: [P; 2] = [P { x: 1u64 }, P { x: 2u64 }]\n val i = pick()\n ps[i].bump()\n ps[1].x + ps[0].x * 100u64 }");
    check("aea_bump_soa", "fn main() -> u64 { var ps: soa [P; 2] = [P { x: 1u64 }, P { x: 2u64 }]\n ps[1].bump()\n ps[1].x }");
    check("aea_bump_loop", "fn main() -> u64 { var ps: [P; 3] = [P { x: 1u64 }, P { x: 2u64 }, P { x: 3u64 }]\n for i in 0u64..3u64 { ps[i].bump() }\n ps[0].x + ps[1].x + ps[2].x }");
}
