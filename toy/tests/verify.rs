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
    let out = Command::new(toy_bin())
        .args(["verify", "--format=json"])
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
