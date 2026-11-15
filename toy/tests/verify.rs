//! `toy verify` (SMT §10.3): inputs that make a function trap.
//!
//! Every test but the last needs an SMT solver; without one it says so
//! and passes, since the solver is an optional external tool
//! (`design-docs/SMT.md` §3).

use std::path::PathBuf;
use std::process::Command;

fn toy_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_toy"))
}

fn stdlib() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../core"))
}

struct Pkg(PathBuf);

impl Drop for Pkg {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn package(stem: &str, main: &str) -> Pkg {
    let mut p = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    p.push(format!("toy_verify_{stem}_{}_{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("create package");
    std::fs::write(p.join("main.t"), main).expect("write main.t");
    Pkg(p)
}

fn have_solver() -> bool {
    if std::env::var_os("TOY_SMT_SOLVER").is_some() {
        return true;
    }
    let found = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("z3").is_file()))
        .unwrap_or(false);
    if !found {
        eprintln!("skipped: no SMT solver (z3) on PATH");
    }
    found
}

/// The JSON report and the exit code.
fn verify(pkg: &Pkg) -> (serde_json::Value, i32) {
    verify_with(pkg, &[])
}

fn verify_with(pkg: &Pkg, extra: &[&str]) -> (serde_json::Value, i32) {
    let out = Command::new(toy_bin())
        .args(["verify", "--format=json"])
        .args(extra)
        .arg(&pkg.0)
        .env("TOYLANG_CORE_MODULES", stdlib())
        .output()
        .expect("spawn toy");
    let doc = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "toy verify printed no JSON ({e})\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (doc, out.status.code().unwrap_or(-1))
}

fn findings_of<'a>(doc: &'a serde_json::Value, function: &str) -> Vec<&'a serde_json::Value> {
    doc["findings"].as_array().unwrap().iter().filter(|f| f["function"] == function).collect()
}

fn status_of<'a>(doc: &'a serde_json::Value, function: &str) -> &'a serde_json::Value {
    doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["function"] == function)
        .unwrap_or_else(|| panic!("`{function}` not in the report: {doc}"))
}

fn inputs(finding: &serde_json::Value) -> Vec<String> {
    finding["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| format!("{}={}", i["name"].as_str().unwrap(), i["value"].as_str().unwrap()))
        .collect()
}

const MAIN: &str = "\nfn main() -> u64 { 0u64 }\n";

#[test]
fn each_trap_kind_is_found_with_inputs_that_reproduce_it() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn gap(a: u64, b: u64) -> u64 { a - b }
fn average(total: u64, count: u64) -> u64 { total / count }
fn pick(i: u64) -> i64 {
    val t: [i64; 4] = [1i64, 2i64, 3i64, 4i64]
    t[i]
}
fn sdiv(a: i32, b: i32) -> i32 {
    if b == 0i32 { 0i32 } else { a / b }
}
"#
    );
    let pkg = package("kinds", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(code, 1, "a trap was found, so the exit code says so: {doc}");

    let gap = findings_of(&doc, "gap");
    assert_eq!(gap.len(), 1, "{doc}");
    assert_eq!(gap[0]["kind"], "underflow");
    assert_eq!(gap[0]["code"], "E0051");
    assert_eq!(gap[0]["at"]["line"], 2);
    assert!(gap[0]["message"].as_str().unwrap().contains("subtraction underflowed"), "{doc}");

    let avg = findings_of(&doc, "average");
    assert_eq!(avg[0]["kind"], "div_by_zero");
    assert!(inputs(avg[0]).contains(&"count=0u64".to_string()), "{doc}");

    let pick = findings_of(&doc, "pick");
    assert_eq!(pick[0]["kind"], "index_out_of_bounds");

    // The zero divisor is ruled out by the branch; MIN / -1 is not.
    let sdiv = findings_of(&doc, "sdiv");
    assert_eq!(sdiv.len(), 1, "{doc}");
    assert_eq!(sdiv[0]["kind"], "div_overflow");
    assert_eq!(inputs(sdiv[0]), vec!["a=-2147483648i32", "b=-1i32"]);
}

#[test]
fn guarded_code_is_proved_safe_and_exits_zero() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn safe_gap(a: u64, b: u64) -> u64 {
    if a < b { 0u64 } else { a - b }
}
fn checked_avg(total: u64, count: u64) -> u64
    requires count > 0u64
{
    total / count
}
fn masked(i: u64) -> i64 {
    val t: [i64; 4] = [1i64, 2i64, 3i64, 4i64]
    t[i & 3u64]
}
fn short_circuit(a: u64, b: u64) -> bool {
    b != 0u64 && a / b > 1u64
}
fn by_match(n: u8) -> u8 {
    match n {
        0u8 => 0u8,
        _ => n - 1u8,
    }
}
"#
    );
    let pkg = package("safe", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(doc["findings"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(code, 0);
    for f in ["safe_gap", "checked_avg", "masked", "short_circuit"] {
        let s = status_of(&doc, f);
        assert_eq!(s["status"], "analyzed", "{f}: {s}");
        assert_eq!(s["proved"], s["sites"], "{f}: every site proved: {s}");
    }
}

#[test]
fn narrow_widths_and_negative_indices_follow_the_runtime() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn small_gap(a: u8, b: u8) -> u8 { a - b }
fn signed_gap(a: i64, b: i64) -> i64 { a - b }
fn from_end(i: i64) -> i64 {
    val t: [i64; 4] = [1i64, 2i64, 3i64, 4i64]
    t[i]
}
"#
    );
    let pkg = package("narrow", &src);
    let (doc, _) = verify(&pkg);
    assert_eq!(findings_of(&doc, "small_gap")[0]["kind"], "underflow", "{doc}");
    // Signed subtraction wraps; it never traps.
    assert!(findings_of(&doc, "signed_gap").is_empty(), "{doc}");
    assert_eq!(status_of(&doc, "signed_gap")["sites"], 0);
    // `t[-1]` is the last element; only outside -4..4 traps.
    let f = findings_of(&doc, "from_end");
    assert_eq!(f.len(), 1, "{doc}");
    let i: i64 = f[0]["inputs"][0]["value"].as_str().unwrap().trim_end_matches("i64").parse().unwrap();
    assert!(!(-4..4).contains(&i), "index {i} is in bounds");
}

#[test]
fn only_replayed_traps_are_reported() {
    if !have_solver() {
        return;
    }
    // After the loop the encoder forgets `acc`, so the solver proposes
    // an underflow; running it shows `acc` is always large enough. A
    // user `panic` is reachable but is not a RUNTIME-TRAP.
    let src = format!(
        "{}{MAIN}",
        r#"
fn after_loop(n: u64) -> u64
    requires n < 100u64
{
    var acc: u64 = 10u64
    for i in 0u64 to n {
        acc = acc + 1u64
    }
    acc - n
}
fn deliberate(a: u64) -> u64 {
    if a == 3u64 { panic("three") }
    a
}
"#
    );
    let pkg = package("replay", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(doc["findings"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(code, 0);
    let s = status_of(&doc, "after_loop");
    assert!(s["unconfirmed"].as_u64().unwrap() > 0, "the solver's candidate was rejected: {s}");
}

#[test]
fn non_scalar_parameters_are_skipped_with_a_reason() {
    if !have_solver() {
        return;
    }
    let src = format!("{}{MAIN}", "\nfn first(v: f64) -> f64 { v }\nfn twice<T>(x: T) -> T { x }\n");
    let pkg = package("skip", &src);
    let (doc, _) = verify(&pkg);
    let s = status_of(&doc, "first");
    assert_eq!(s["status"], "skipped");
    assert!(s["reason"].as_str().unwrap().contains("Float64"), "{s}");
    assert_eq!(status_of(&doc, "twice")["reason"], "generic");
    assert_eq!(status_of(&doc, "main")["status"], "skipped");
}

fn goal<'a>(doc: &'a serde_json::Value, function: &str, kind: &str) -> Vec<&'a serde_json::Value> {
    status_of(doc, function)["goals"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["kind"] == kind)
        .collect()
}

/// SMT §12: `ensures`, `assert`, loop `invariant` and `forall` are goals
/// the solver proves.
#[test]
fn contracts_invariants_and_quantifiers_are_proved() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn sum_to(n: u64) -> u64
    requires n < 1000u64
    ensures result == n * (n + 1u64) / 2u64
{
    var s = 0u64
    var i = 0u64
    while i <= n invariant 2u64 * s + i == i * i invariant i <= n + 1u64 invariant s <= i * i {
        s = s + i
        i = i + 1u64
    }
    s
}
fn clamp(x: i64, lo: i64, hi: i64) -> i64
    requires lo <= hi
    ensures lo <= result && result <= hi
{
    if x < lo { lo } elif x > hi { hi } else { x }
}
fn mid(a: u64, b: u64) -> u64
    requires a <= b
{
    val m = a + (b - a) / 2u64
    assert(a <= m && m <= b, "mid out of range")
    m
}
fn all_below(x: u64) -> bool
    ensures result == (x > 3u64)
{
    forall i in 0u64..4u64 { i < x }
}
fn early(x: u64) -> u64
    ensures result <= 10u64
{
    if x > 10u64 { return 10u64 }
    x
}
"#
    );
    let pkg = package("proofs", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(doc["findings"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(code, 0);
    for (f, kind, n) in [
        ("sum_to", "ensures", 1),
        ("sum_to", "invariant_entry", 3),
        ("sum_to", "invariant_kept", 3),
        ("clamp", "ensures", 1),
        ("mid", "assert", 1),
        ("all_below", "ensures", 1),
        ("early", "ensures", 1),
    ] {
        let goals = goal(&doc, f, kind);
        assert_eq!(goals.len(), n, "{f} {kind}: {doc}");
        for g in goals {
            assert_eq!(g["status"], "proved", "{f} {kind}: {g}");
        }
    }
}

/// A broken `ensures`, `assert` or `invariant` is reported with inputs
/// that were run and seen to fail.
#[test]
fn broken_contracts_are_refuted_with_inputs_that_fail() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn bad_clamp(x: i64, lo: i64, hi: i64) -> i64
    requires lo <= hi
    ensures lo <= result && result <= hi
{
    if x < lo { lo } elif x > hi { hi - 1i64 } else { x }
}
fn bad_mid(a: u64, b: u64) -> u64 {
    val m = (a + b) / 2u64
    assert(m >= a, "mid below a")
    m
}
fn starts_wrong(n: u64) -> u64 {
    var i = 0u64
    while i < n invariant i >= 1u64 {
        i = i + 1u64
    }
    i
}
"#
    );
    let pkg = package("refuted", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(code, 1);
    let f = findings_of(&doc, "bad_clamp");
    assert_eq!(f[0]["kind"], "ensures", "{doc}");
    assert!(f[0]["message"].as_str().unwrap().contains("`ensures` clause #1"), "{doc}");
    assert_eq!(findings_of(&doc, "bad_mid")[0]["kind"], "assert", "{doc}");
    assert_eq!(findings_of(&doc, "bad_mid")[0]["message"], "mid below a");
    let f = findings_of(&doc, "starts_wrong");
    assert_eq!(f[0]["kind"], "invariant_entry", "{doc}");
    assert!(f[0]["message"].as_str().unwrap().contains("loop `invariant`"), "{doc}");
}

/// A true but non-inductive invariant, and an `ensures` the invariants
/// are too weak for, are neither proved nor reported as failures.
#[test]
fn what_cannot_be_proved_says_why() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn powers(n: u64) -> u64
    requires n < 10u64
{
    var a = 0u64
    var b = 1u64
    while a < n invariant b != 0u64 {
        b = b * 2u64
        a = a + 1u64
    }
    b
}
fn weak(n: u64) -> u64
    requires n < 1000u64
    ensures result == n * (n + 1u64) / 2u64
{
    var s = 0u64
    var i = 0u64
    while i <= n invariant i <= n + 1u64 {
        s = s + i
        i = i + 1u64
    }
    s
}
"#
    );
    let pkg = package("unproved", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(doc["findings"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(code, 0);
    let kept = goal(&doc, "powers", "invariant_kept");
    assert_eq!(kept[0]["status"], "unproved", "{doc}");
    assert!(kept[0]["reason"].as_str().unwrap().contains("not inductive"), "{doc}");
    let ens = goal(&doc, "weak", "ensures");
    assert_eq!(ens[0]["status"], "unproved", "{doc}");
    assert!(ens[0]["reason"].as_str().unwrap().contains("fact is missing"), "{doc}");
}

/// An `assert` that opens the body and reads only the parameters is the
/// function refusing a bad call (`clamp`'s bounds the wrong way round):
/// assumed like `requires`, not reported.
#[test]
fn argument_checks_are_not_findings() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn clamp_u8(x: u8, lo: u8, hi: u8) -> u8 {
    assert(lo <= hi, "clamp: the low bound is above the high one")
    if x < lo { lo } elif x > hi { hi } else { x }
}
fn span(lo: u64, hi: u64) -> u64 {
    assert(lo < hi, "empty")
    hi - lo
}
"#
    );
    let pkg = package("argcheck", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(doc["findings"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(code, 0);
    // The check is what makes `hi - lo` safe.
    assert_eq!(goal(&doc, "span", "underflow")[0]["status"], "proved", "{doc}");
}

const VERIFY_BLOCKS: &str = r#"
fn mid(a: u64, b: u64) -> u64 { a + (b - a) / 2u64 }
fn bad_mid(a: u64, b: u64) -> u64 { (a + b) / 2u64 }
fn abs8(x: i8) -> i8 { if x < 0i8 { -x } else { x } }

verify "mid stays between its bounds" {
    val a: u64 = any()
    val b: u64 = any()
    assume(a <= b)
    val m = mid(a, b)
    assert(a <= m && m <= b, "mid out of range")
}

verify "bad mid stays between its bounds" {
    val a: u64 = any()
    val b: u64 = any()
    assume(a <= b)
    assert(bad_mid(a, b) >= a, "bad mid below a")
}

verify "abs is not negative" {
    val x: i8 = any()
    assert(abs8(x) >= 0i8, "abs went negative")
}

fn main() -> u64 { 0u64 }
"#;

/// SMT §13.1: a `verify` block is proved for every `any()` value (the
/// callee inlined), or refuted with the values that fail, named after
/// the bindings.
#[test]
fn verify_blocks_are_proved_or_refuted_for_every_value() {
    if !have_solver() {
        return;
    }
    let pkg = package("blocks", VERIFY_BLOCKS);
    let (doc, code) = verify(&pkg);
    assert_eq!(code, 1);
    let ok = goal(&doc, "verify \"mid stays between its bounds\"", "assert");
    assert_eq!(ok[0]["status"], "proved", "{doc}");
    let bad = findings_of(&doc, "verify \"bad mid stays between its bounds\"");
    assert_eq!(bad.len(), 1, "{doc}");
    assert_eq!(bad[0]["message"], "bad mid below a");
    let names: Vec<String> = inputs(bad[0]).iter().map(|i| i.split('=').next().unwrap().to_string()).collect();
    assert_eq!(names, vec!["a", "b"], "{doc}");
    let abs = findings_of(&doc, "verify \"abs is not negative\"");
    assert_eq!(inputs(abs[0]), vec!["x=-128i8"], "{doc}");
}

/// A block in `tests/` calling a package module: the module's function
/// is inlined, its `requires` is a goal of the call.
#[test]
fn a_verify_block_in_tests_checks_the_callees_precondition() {
    if !have_solver() {
        return;
    }
    let pkg = package("ringpkg", MAIN);
    std::fs::create_dir_all(pkg.0.join("src")).unwrap();
    std::fs::create_dir_all(pkg.0.join("tests")).unwrap();
    std::fs::write(
        pkg.0.join("src/ring.t"),
        "pub fn wrap_add(i: u64, n: u64) -> u64\n    requires i < 8u64\n    requires n < 8u64\n{\n    (i + n) % 8u64\n}\n",
    )
    .unwrap();
    std::fs::write(
        pkg.0.join("tests/ring_props.t"),
        r#"
verify "stays inside the ring" {
    val i: u64 = any()
    val n: u64 = any()
    assume(i < 8u64)
    assume(n < 8u64)
    assert(ring::wrap_add(i, n) < 8u64, "outside the ring")
}

verify "forgets the precondition" {
    val i: u64 = any()
    assert(ring::wrap_add(i, 1u64) < 8u64, "outside the ring")
}

fn main() -> u64 { 0u64 }
"#,
    )
    .unwrap();
    let (doc, code) = verify(&pkg);
    assert_eq!(code, 1);
    let ok = goal(&doc, "verify \"stays inside the ring\"", "assert");
    assert_eq!(ok[0]["status"], "proved", "{doc}");
    let f = findings_of(&doc, "verify \"forgets the precondition\"");
    assert_eq!(f[0]["kind"], "call_requires", "{doc}");
    assert!(f[0]["message"].as_str().unwrap().contains("`requires` clause #1 of function `wrap_add`"), "{doc}");
    assert_eq!(f[0]["at"]["file"], "tests/ring_props.t", "{doc}");
}

/// Without a solver, `toy test` runs a `verify` block as a property
/// test: the body 100 times with drawn values (limits included), the
/// same verdict on both lanes.
#[test]
fn toy_test_runs_verify_blocks_as_property_tests() {
    let pkg = package("proptest", VERIFY_BLOCKS);
    let out = Command::new(toy_bin())
        .args(["test", "--backend", "vm", "--format=json"])
        .arg(&pkg.0)
        .env("TOYLANG_CORE_MODULES", stdlib())
        .output()
        .expect("spawn toy");
    let text = String::from_utf8_lossy(&out.stdout);
    let records: Vec<serde_json::Value> = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("toy test printed no JSON ({e}): {text}"));
    let failure = |name: &str| {
        records.iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("{name}: {text}"))["failure"].clone()
    };
    assert!(failure("mid stays between its bounds").is_null(), "{text}");
    assert!(failure("bad mid stays between its bounds").as_str().unwrap().contains("bad mid below a"));
    // -128 is one of the limits a draw lands on.
    assert!(failure("abs is not negative").as_str().unwrap().contains("abs went negative"));
}

#[test]
fn a_missing_solver_is_named() {
    let pkg = package("nosolver", MAIN);
    let out = Command::new(toy_bin())
        .args(["verify"])
        .arg(&pkg.0)
        .env("TOYLANG_CORE_MODULES", stdlib())
        .env("TOY_SMT_SOLVER", "/nonexistent/z3")
        .output()
        .expect("spawn toy");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cannot start SMT solver"), "{err}");
}

/// VERIFY_PROOF_CONTROL §2: the integer stage proves a goal only when
/// the same query shows no operation on the path wraps. Goals broken by
/// a wrap stay refuted; a goal over bits falls through to bit vectors.
#[test]
fn the_integer_stage_proves_only_what_does_not_wrap() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn wrap_ge(a: u64, b: u64) -> u64
    ensures result >= a
{
    a + b
}

fn wrap_branch(a: u64, b: u64) -> u64 {
    val s = a + b
    if s < a {
        assert(false, "wrapped")
    }
    s
}

fn req_wrap(a: u64, b: u64) -> u64
    requires a + b < 100u64
    ensures result < 100u64
{
    a
}

fn cast_neg(x: u64) -> i64
    ensures result >= 0i64
{
    x as i64
}

fn bits(x: u64) -> u64 {
    val y = x & 1u64
    assert(y <= 1u64, "low bit")
    x
}

fn widen(x: u32, y: u32) -> u64
    ensures result >= x as u64
{
    (x as u64) + (y as u64)
}
"#
    );
    let pkg = package("int_stage", &src);
    let (doc, code) = verify(&pkg);
    assert_eq!(code, 1, "{doc}");
    for (f, kind) in [("wrap_ge", "ensures"), ("wrap_branch", "assert"), ("req_wrap", "ensures"), ("cast_neg", "ensures")] {
        let g = goal(&doc, f, kind);
        assert!(g.iter().all(|g| g["status"] == "refuted"), "`{f}` must stay refuted: {g:?}");
    }
    let bits = goal(&doc, "bits", "assert");
    assert!(bits.iter().all(|g| g["status"] == "proved" && g["proved_by"] == "bit_vector"), "{bits:?}");
    let widen = goal(&doc, "widen", "ensures");
    assert!(widen.iter().all(|g| g["status"] == "proved" && g["proved_by"] == "int"), "{widen:?}");
}

/// VERIFY_PROOF_CONTROL §3: `by bit_vector` skips the integer stage,
/// `by nonlinear_arith` asks over the integers with real products. The
/// monotone square is beyond the bit-vector query's budget.
#[test]
fn a_proof_mode_chooses_how_a_goal_is_asked() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn masked(x: u64) -> u64 {
    val y = x & 7u64
    assert(y < 8u64, "masked") by bit_vector
    y
}

fn square_by(x: u64, y: u64) -> u64
    requires x <= y
    requires y < 4294967296u64
{
    val p = x * x
    val q = y * y
    assert(p <= q, "monotone") by nonlinear_arith
    q
}

fn square_plain(x: u64, y: u64) -> u64
    requires x <= y
    requires y < 4294967296u64
{
    val p = x * x
    val q = y * y
    assert(p <= q, "monotone")
    q
}
"#
    );
    let pkg = package("proof_modes", &src);
    let (doc, _) = verify(&pkg);
    let masked = goal(&doc, "masked", "assert");
    assert!(masked.iter().all(|g| g["proved_by"] == "bit_vector" && g["mode"] == "bit_vector"), "{masked:?}");
    let by = goal(&doc, "square_by", "assert");
    assert!(
        by.iter().all(|g| g["status"] == "proved" && g["proved_by"] == "nonlinear_arith" && g["mode"] == "nonlinear_arith"),
        "{by:?}"
    );
    // Without the mode the integer stage keeps the product opaque; what
    // the bit-vector query makes of it depends on z3's budget.
    let plain = goal(&doc, "square_plain", "assert");
    assert!(plain.iter().all(|g| g["proved_by"] != "nonlinear_arith" && g.get("mode").is_none()), "{plain:?}");
}

/// VERIFY_PROOF_CONTROL §4: what the proof block of `assert(c, m) by { P }`
/// establishes proves `c` and nothing after it; its own goals are goals.
#[test]
fn an_assert_by_keeps_only_its_condition() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn hidden(x: u64) -> u64 {
    assert(x >= 0u64, "trivial") by {
        if x < 5u64 { panic("small") }
    }
    10u64 / (x - 4u64)
}

fn open_facts(x: u64) -> u64 {
    if x < 5u64 { panic("small") }
    assert(x >= 0u64, "trivial")
    10u64 / (x - 4u64)
}

fn kept(x: u64) -> u64 {
    assert(x >= 5u64, "at least five") by {
        if x < 5u64 { panic("small") }
    }
    10u64 / (x - 4u64)
}

fn proof_goal(x: u64) -> u64 {
    assert(x >= 0u64, "trivial") by {
        val y = 10u64 - x
        assert(y < 11u64, "in range")
    }
    x
}
"#
    );
    let pkg = package("assert_by", &src);
    let (doc, _) = verify(&pkg);
    let hidden = goal(&doc, "hidden", "underflow");
    assert!(hidden.iter().all(|g| g["status"] == "unproved"), "P's facts must not reach past it: {hidden:?}");
    let open = goal(&doc, "open_facts", "underflow");
    assert!(open.iter().all(|g| g["status"] == "proved"), "{open:?}");
    let kept = goal(&doc, "kept", "underflow");
    assert!(kept.iter().all(|g| g["status"] == "proved"), "the condition is kept: {kept:?}");
    let inner = goal(&doc, "proof_goal", "underflow");
    assert!(inner.iter().all(|g| g["status"] == "refuted"), "a trap inside P is a goal: {inner:?}");
}

/// VERIFY_PROOF_CONTROL §5: a call of a function whose `ensures` this
/// run proved is read from that contract; a broken or unproved one is
/// followed into its body, so it never makes a caller proved. `--inline`
/// follows every body.
#[test]
fn calls_stand_on_proved_contracts() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn double(x: u32) -> u64
    ensures result == (x as u64) * 2u64
{
    (x as u64) + (x as u64)
}

fn weak(x: u32) -> u64
    ensures result >= 0u64
{
    (x as u64) * 2u64
}

fn broken(x: u32) -> u64
    ensures result >= 2u64 * (x as u64) + 1u64
{
    (x as u64) * 2u64
}

fn use_double(x: u32) -> u64 {
    val d = double(x)
    d - (x as u64)
}

fn use_weak(x: u32) -> u64 {
    val d = weak(x)
    d - (x as u64)
}

fn use_broken(x: u32) -> u64 {
    val d = broken(x)
    d - (2u64 * (x as u64) + 1u64)
}
"#
    );
    let pkg = package("contracts_cut", &src);
    let (doc, _) = verify(&pkg);
    let proved = |doc: &serde_json::Value, f: &str| goal(doc, f, "underflow").iter().all(|g| g["status"] == "proved");
    assert!(goal(&doc, "broken", "ensures").iter().all(|g| g["status"] == "refuted"), "{doc}");
    assert!(proved(&doc, "use_double"), "a proved contract stands for the call: {doc}");
    let weak = goal(&doc, "use_weak", "underflow");
    assert!(
        weak.iter().all(|g| g["status"] == "unproved" && g["reason"].as_str().unwrap().contains("--inline")),
        "a weak contract says too little: {weak:?}"
    );
    // `broken`'s `ensures` would prove this; its body (2x) does not.
    // (Not refuted either: on replay `broken`'s own `ensures` stops the
    // run before the subtraction.)
    let broken = goal(&doc, "use_broken", "underflow");
    assert!(broken.iter().all(|g| g["status"] != "proved"), "a broken contract must not be used: {broken:?}");

    let (inlined, _) = verify_with(&pkg, &["--inline"]);
    assert!(proved(&inlined, "use_weak"), "--inline follows the body: {inlined}");
    assert!(proved(&inlined, "use_double"), "{inlined}");
}

/// VERIFY_PROOF_CONTROL §5: a recursive call reads the function's own
/// contract (induction) only when that contract is proved in the end.
#[test]
fn recursion_stands_on_its_own_contract_only_when_proved() {
    if !have_solver() {
        return;
    }
    let src = format!(
        "{}{MAIN}",
        r#"
fn f(n: u64) -> u64
    ensures result >= 5u64
{
    if n == 0u64 {
        0u64
    } else {
        val r = f(n - 1u64)
        r - 5u64
    }
}

fn down(n: u64) -> u64
    ensures result <= n
{
    if n == 0u64 { 0u64 } else { down(n - 1u64) }
}
"#
    );
    let pkg = package("recursion_contract", &src);
    let (doc, _) = verify(&pkg);
    assert!(goal(&doc, "f", "ensures").iter().all(|g| g["status"] == "refuted"), "{doc}");
    let under: Vec<_> = goal(&doc, "f", "underflow").into_iter().filter(|g| g["at"]["line"] == 9).collect();
    assert!(!under.is_empty() && under.iter().all(|g| g["status"] != "proved"), "an unproved contract must not prove its own body: {under:?}");
    assert!(goal(&doc, "down", "ensures").iter().all(|g| g["status"] == "proved"), "induction: {doc}");
}
