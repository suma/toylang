//! `toy verify`: what an SMT solver can say about a function
//! (`design-docs/SMT.md` §11, §12).
//!
//! A free function whose parameters are all integers or `bool` is run
//! symbolically: each path through the body carries a path condition,
//! and every place where something must hold becomes a **goal**:
//!
//! - a RUNTIME-TRAP site (unsigned subtraction, integer `/` and `%`,
//!   signed `MIN / -1`, a fixed-size array index) must not trap;
//! - an `assert(c, ..)` must see `c` true;
//! - each `ensures` clause must hold on every way out;
//! - each loop `invariant` must hold on entry and be kept by every
//!   iteration (after which the loop is known to have left with the
//!   invariant true and the condition false, or by a `break`).
//!
//! For each goal the solver is asked whether some input breaks it.
//! `unsat` on every path proves it; a `sat` answer is a candidate
//! input, which is **replayed on the tree-walker** and reported only
//! when the run really fails there (SMT.md §5). So the encoder may
//! over-approximate -- anything it does not model becomes an unknown
//! value, which only costs precision -- and a reported failure is one
//! that was seen to happen.
//!
//! "Proved" is claimed only when the exploration was complete: a
//! function whose paths were cut by the budgets proves nothing.

pub mod solver;

use std::rc::Rc;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use frontend::ast::{
    BuiltinFunction, Expr, ExprRef, File, Function, Operator, Pattern, SliceType, Stmt, StmtRef,
    UnaryOp,
};
use frontend::type_checker::SourceLocation;
use frontend::type_decl::{ArraySize, TypeDecl};
use string_interner::{DefaultStringInterner, DefaultSymbol};

use crate::error::InterpreterError;
use crate::value::Value;
use solver::{SatResult, Solver};

/// Paths one expression may fan out into before the rest are dropped.
/// Dropping is safe for finding failures (some are not looked for) and
/// is recorded, so nothing is claimed proved afterwards.
const MAX_PATHS: usize = 64;
/// Queries per function.
const MAX_OBLIGATIONS: usize = 256;
/// Candidate inputs tried per goal before giving up on it.
const MODELS_PER_GOAL: usize = 3;
/// Loop iterations a replay may run (same budget as `--check`).
const REPLAY_STEP_BUDGET: u64 = 100_000;

/// What must hold at a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalKind {
    Underflow,
    DivByZero,
    DivOverflow,
    IndexOutOfBounds,
    Assert,
    /// The `ensures` clause with this (0-based) index.
    Ensures(usize),
    /// A loop `invariant` before the first iteration.
    InvariantEntry,
    /// A loop `invariant` after an iteration.
    InvariantKept,
    /// The `requires` of the function called here (inlined calls).
    CallRequires(DefaultSymbol),
}

impl GoalKind {
    pub fn name(self) -> String {
        match self {
            GoalKind::Underflow => "unsigned subtraction underflow".to_string(),
            GoalKind::DivByZero => "integer division by zero".to_string(),
            GoalKind::DivOverflow => "signed division overflow (MIN / -1)".to_string(),
            GoalKind::IndexOutOfBounds => "array index out of bounds".to_string(),
            GoalKind::Assert => "assert".to_string(),
            GoalKind::Ensures(i) => format!("ensures #{}", i + 1),
            GoalKind::InvariantEntry => "invariant holds on entry".to_string(),
            GoalKind::InvariantKept => "invariant is kept by an iteration".to_string(),
            GoalKind::CallRequires(_) => "the callee's requires".to_string(),
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            GoalKind::Underflow => "underflow",
            GoalKind::DivByZero => "div_by_zero",
            GoalKind::DivOverflow => "div_overflow",
            GoalKind::IndexOutOfBounds => "index_out_of_bounds",
            GoalKind::Assert => "assert",
            GoalKind::Ensures(_) => "ensures",
            GoalKind::InvariantEntry => "invariant_entry",
            GoalKind::InvariantKept => "invariant_kept",
            GoalKind::CallRequires(_) => "call_requires",
        }
    }

    /// Written by the user (as opposed to a trap the language adds).
    pub fn is_contract(self) -> bool {
        matches!(
            self,
            GoalKind::Assert | GoalKind::Ensures(_) | GoalKind::InvariantEntry | GoalKind::InvariantKept
        )
    }
}

/// The messages the engines stop with for a RUNTIME-TRAP.
fn is_trap_message(message: &str) -> bool {
    message.contains("subtraction underflowed")
        || message.starts_with("integer division by zero")
        || message.starts_with("integer division overflowed")
        || message.starts_with("array index out of bounds")
}

/// One failure seen on replay.
#[derive(Debug, Clone)]
pub struct Finding {
    pub function: String,
    pub kind: GoalKind,
    /// The place the solver aimed at.
    pub site: Option<SourceLocation>,
    /// Where the replay stopped.
    pub at: Option<SourceLocation>,
    /// `(parameter, value)` in declaration order.
    pub inputs: Vec<(String, String)>,
    /// The runtime message from the replay.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalStatus {
    Proved,
    Refuted,
    /// Neither: the reason says which way it fell short.
    Unproved(&'static str),
}

#[derive(Debug, Clone)]
pub struct Goal {
    pub kind: GoalKind,
    pub site: Option<SourceLocation>,
    pub status: GoalStatus,
    /// How the goal was asked (`assert .. by MODE`).
    pub mode: ProofMode,
    /// For a proved goal: `int`, `nonlinear_arith` or `bit_vector`.
    pub proved_by: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub enum FunctionStatus {
    Analyzed {
        /// Queries asked (a goal on several paths counts once per path).
        sites: usize,
        /// Of those, the ones the solver answered `unsat`.
        proved: usize,
        /// Queries the solver gave up on.
        unknown: usize,
        /// Candidates the replay did not confirm.
        unconfirmed: usize,
        /// Some paths or queries were dropped by the budgets.
        truncated: bool,
        goals: Vec<Goal>,
    },
    Skipped(String),
}

#[derive(Debug, Clone)]
pub struct FunctionResult {
    pub function: String,
    pub status: FunctionStatus,
}

#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub solver: String,
    pub functions: Vec<FunctionResult>,
    pub findings: Vec<Finding>,
}

/// How `toy verify` runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyOptions {
    /// Follow callee bodies even where a proved `ensures` could stand
    /// for them (VERIFY_PROOF_CONTROL §5).
    pub inline: bool,
}

/// Analyse every function `select` accepts (it gets the function and
/// the path of the file it is written in).
pub fn verify_program(
    program: &File,
    interner: &mut DefaultStringInterner,
    solver_path: &std::path::PathBuf,
    select: &dyn Fn(&Function, &str) -> bool,
    options: &VerifyOptions,
) -> Result<VerifyReport, String> {
    let solver_version =
        solver::version(solver_path).unwrap_or_else(|| solver_path.display().to_string());
    let shared = crate::SharedRunData::new(program, interner)?;
    let interner: &DefaultStringInterner = interner;
    let mut solver = Solver::spawn(solver_path, solver::DEFAULT_RLIMIT)?;

    let fn_returns: HashMap<DefaultSymbol, TypeDecl> = program
        .function
        .iter()
        .filter_map(|f| f.return_type.clone().map(|t| (f.name, t)))
        .collect();
    // Functions a call can be inlined into: a bare name only one
    // function has (BARE-NAME-COLLISION would make it a guess).
    let mut seen: HashMap<DefaultSymbol, usize> = HashMap::default();
    for f in &program.function {
        *seen.entry(f.name).or_insert(0) += 1;
    }
    let callees: HashMap<DefaultSymbol, Rc<Function>> = program
        .function
        .iter()
        .filter(|f| seen.get(&f.name) == Some(&1) && !f.is_extern && f.generic_params.is_empty())
        .map(|f| (f.name, f.clone()))
        .collect();
    // `ring::wrap_add(..)`: the module's last segment and the name.
    let mut qualified_seen: HashMap<(DefaultSymbol, DefaultSymbol), usize> = HashMap::default();
    let mut qualified: HashMap<(DefaultSymbol, DefaultSymbol), Rc<Function>> = HashMap::default();
    for (i, f) in program.function.iter().enumerate() {
        let Some(module) = program.function_module_paths.get(i).cloned().flatten() else { continue };
        let Some(last) = module.last().copied() else { continue };
        *qualified_seen.entry((last, f.name)).or_insert(0) += 1;
        if !f.is_extern && f.generic_params.is_empty() {
            qualified.insert((last, f.name), f.clone());
        }
    }
    qualified.retain(|k, _| qualified_seen.get(k) == Some(&1));

    // The functions to analyse, with their report names.
    let mut targets: Vec<(usize, String, bool)> = Vec::new();
    for (i, function) in program.function.iter().enumerate() {
        let name = interner.resolve(function.name).unwrap_or("?").to_string();
        let is_verify_block = name.starts_with(frontend::ast::VERIFY_FUNCTION_PREFIX);
        if (name.starts_with("__test_") && !is_verify_block) || function.is_extern {
            continue;
        }
        let name = if is_verify_block {
            match program.tests.iter().find(|t| t.function == function.name) {
                Some(t) => format!("verify \"{}\"", t.name),
                None => name,
            }
        } else {
            name
        };
        let file = program
            .location_pool
            .get_stmt_location(&function.code)
            .and_then(|l| program.source_map.path(l.file))
            .unwrap_or("");
        if !select(function, file) {
            continue;
        }
        targets.push((i, name, is_verify_block));
    }

    // VERIFY_PROOF_CONTROL §5: callees before callers, so a caller can
    // stand a call on the callee's `ensures` once they are proved.
    let index_of: HashMap<*const Function, usize> =
        program.function.iter().enumerate().map(|(i, f)| (Rc::as_ptr(f), i)).collect();
    let order = {
        let probe = Engine::new(program, interner, &fn_returns, &callees, &qualified);
        let wanted: HashSet<usize> = targets.iter().map(|t| t.0).collect();
        let mut done: HashSet<usize> = HashSet::default();
        let mut order: Vec<usize> = Vec::new();
        fn visit(
            i: usize,
            probe: &Engine<'_>,
            program: &File,
            index_of: &HashMap<*const Function, usize>,
            wanted: &HashSet<usize>,
            done: &mut HashSet<usize>,
            order: &mut Vec<usize>,
        ) {
            if !done.insert(i) {
                return;
            }
            for callee in probe.called_functions(&program.function[i]) {
                if let Some(&j) = index_of.get(&Rc::as_ptr(&callee)) {
                    if wanted.contains(&j) {
                        visit(j, probe, program, index_of, wanted, done, order);
                    }
                }
            }
            order.push(i);
        }
        for t in &targets {
            visit(t.0, &probe, program, &index_of, &wanted, &mut done, &mut order);
        }
        order
    };

    // The functions whose `ensures` this run proved, all of them.
    let mut contracts: HashSet<*const Function> = HashSet::default();
    let mut results: HashMap<usize, (FunctionResult, Vec<Finding>)> = HashMap::default();
    for i in order {
        let Some((_, name, is_verify_block)) = targets.iter().find(|t| t.0 == i) else { continue };
        let function = &program.function[i];
        let skip = if *is_verify_block { None } else { skip_reason(function) };
        let (status, found) = match skip {
            Some(reason) => (FunctionStatus::Skipped(reason), Vec::new()),
            None => {
                let mut engine = Engine::new(program, interner, &fn_returns, &callees, &qualified);
                if !options.inline {
                    engine.contracts = contracts.clone();
                    engine.current = Some(Rc::as_ptr(function));
                }
                engine.explore(function);
                let mut outcome = engine.query(&mut solver, &shared, function, name)?;
                // Induction holds only if the contract it assumed for the
                // recursive calls is proved in the end; otherwise the
                // result is thrown away and the calls are not read from
                // it.
                if engine.used_own_contract && !ensures_all_proved(&outcome.status) {
                    let mut again = Engine::new(program, interner, &fn_returns, &callees, &qualified);
                    again.contracts = contracts.clone();
                    again.explore(function);
                    outcome = again.query(&mut solver, &shared, function, name)?;
                }
                (outcome.status, outcome.findings)
            }
        };
        if ensures_all_proved(&status) && contract_callable(function) {
            contracts.insert(Rc::as_ptr(function));
        }
        results.insert(i, (FunctionResult { function: name.clone(), status }, found));
    }
    let mut functions = Vec::new();
    let mut findings = Vec::new();
    for (i, ..) in &targets {
        if let Some((result, found)) = results.remove(i) {
            functions.push(result);
            findings.extend(found);
        }
    }
    Ok(VerifyReport { solver: solver_version, functions, findings })
}

/// Whether the analysis proved every `ensures` goal, on every path.
fn ensures_all_proved(status: &FunctionStatus) -> bool {
    match status {
        FunctionStatus::Analyzed { goals, truncated: false, .. } => goals
            .iter()
            .filter(|g| matches!(g.kind, GoalKind::Ensures(_)))
            .all(|g| g.status == GoalStatus::Proved),
        _ => false,
    }
}

/// Whether a call of `f` can be read from its contract: it has an
/// `ensures`, takes integers and `bool` by value, returns one or
/// nothing, and does not read `old(..)` (VERIFY_PROOF_CONTROL §5.1).
fn contract_callable(f: &Function) -> bool {
    let scalar = |t: &TypeDecl| int_of(t).is_some() || matches!(t, TypeDecl::Bool);
    !f.ensures.is_empty()
        && f.old_exprs.is_empty()
        && f.parameter.iter().all(|(_, t)| scalar(t))
        && match &f.return_type {
            None | Some(TypeDecl::Unit) => true,
            Some(t) => scalar(t),
        }
}

fn skip_reason(function: &Function) -> Option<String> {
    if !function.generic_params.is_empty() {
        return Some("generic".to_string());
    }
    if function.parameter.is_empty() {
        return Some("no parameters: the inputs are fixed, so a failure shows on the first run".to_string());
    }
    for (_, ty) in &function.parameter {
        if int_of(ty).is_none() && !matches!(ty, TypeDecl::Bool) {
            return Some(format!("parameter of type `{ty:?}`: only integer and bool inputs are replayed"));
        }
    }
    None
}

/// Width and signedness of an integer type.
fn int_of(ty: &TypeDecl) -> Option<(u32, bool)> {
    Some(match ty {
        TypeDecl::UInt64 => (64, false),
        TypeDecl::Int64 => (64, true),
        TypeDecl::UInt32 => (32, false),
        TypeDecl::Int32 => (32, true),
        TypeDecl::UInt16 => (16, false),
        TypeDecl::Int16 => (16, true),
        TypeDecl::UInt8 => (8, false),
        TypeDecl::Int8 => (8, true),
        _ => return None,
    })
}

fn int_type(w: u32, signed: bool) -> TypeDecl {
    match (w, signed) {
        (64, false) => TypeDecl::UInt64,
        (64, true) => TypeDecl::Int64,
        (32, false) => TypeDecl::UInt32,
        (32, true) => TypeDecl::Int32,
        (16, false) => TypeDecl::UInt16,
        (16, true) => TypeDecl::Int16,
        (8, false) => TypeDecl::UInt8,
        _ => TypeDecl::Int8,
    }
}

/// A symbolic value: an SMT term with the toylang type it stands for.
///
/// `t` is the bit-vector term (the language's meaning). `n` is the same
/// value over the mathematical integers, when it can be written there
/// (VERIFY_PROOF_CONTROL §2); it equals `t` read as a signed or
/// unsigned integer whenever its `nowrap` conditions hold.
#[derive(Clone, Debug)]
enum Sym {
    Int { w: u32, signed: bool, t: Rc<str>, n: Option<IntTerm> },
    Bool(Rc<str>, Option<IntTerm>),
    /// A fixed-size array; the elements are not tracked.
    Array { len: u64, elem: Rc<TypeDecl> },
    Unknown,
}

/// A term over `Int` / `Bool` and what must hold for it to equal the
/// bit-vector term it shadows: no operation it is built from wraps.
/// Operands' conditions come before the operation's own, so each one
/// reads only terms the ones before it made faithful.
#[derive(Clone, Debug)]
struct IntTerm {
    term: Rc<str>,
    nowrap: Rc<[Rc<str>]>,
}

impl IntTerm {
    fn plain(term: impl Into<Rc<str>>) -> Self {
        IntTerm { term: term.into(), nowrap: Rc::from(Vec::new()) }
    }
}

/// `op` over the integer terms of `args`, with their conditions in
/// order and `extra` (a condition on the result) last. `None` when an
/// argument has no integer term.
fn int_app(op: &str, args: &[&Option<IntTerm>], extra: Option<&dyn Fn(&str) -> String>) -> Option<IntTerm> {
    let mut terms = Vec::new();
    let mut nowrap: Vec<Rc<str>> = Vec::new();
    for a in args {
        let a = a.as_ref()?;
        terms.push(a.term.to_string());
        for c in a.nowrap.iter() {
            if !nowrap.contains(c) {
                nowrap.push(c.clone());
            }
        }
    }
    let term = if terms.is_empty() { op.to_string() } else { format!("({op} {})", terms.join(" ")) };
    if let Some(f) = extra {
        let c: Rc<str> = Rc::from(f(&term).as_str());
        if !nowrap.contains(&c) {
            nowrap.push(c);
        }
    }
    Some(IntTerm { term: term.into(), nowrap: Rc::from(nowrap) })
}

fn int_not(a: &Option<IntTerm>) -> Option<IntTerm> {
    int_app("not", &[a], None)
}

/// An integer literal in SMT-LIB (`(- 3)` for a negative one).
fn int_lit(v: i128) -> String {
    if v < 0 { format!("(- {})", v.unsigned_abs()) } else { v.to_string() }
}

/// Whether an integer term is a numeral (`3`, `(- 3)`): a product with
/// one stays linear.
fn is_int_numeral(t: &str) -> bool {
    let t = t.strip_prefix("(- ").and_then(|r| r.strip_suffix(')')).unwrap_or(t);
    !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
}

/// The value of `bits` (a `w`-bit pattern) read with the given sign.
fn int_value(bits: i128, w: u32, signed: bool) -> i128 {
    let mask: u128 = if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    let u = (bits as u128) & mask;
    if signed && w < 128 && u >> (w - 1) & 1 == 1 { u as i128 - (1i128 << w) } else { u as i128 }
}

/// `x` lies in the range of a `w`-bit integer of the given sign.
fn in_range(w: u32, signed: bool, x: &str) -> String {
    let (lo, hi) = if signed {
        (-(1i128 << (w - 1)), (1i128 << (w - 1)) - 1)
    } else {
        (0, (1i128 << w) - 1)
    };
    format!("(and (<= {} {x}) (<= {x} {}))", int_lit(lo), int_lit(hi))
}

fn lit(value: i128, w: u32) -> String {
    let mask: u128 = if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    format!("(_ bv{} {w})", (value as u128) & mask)
}

/// A literal as both terms: the bit pattern and the integer it means.
fn lit_sym(value: i128, w: u32, signed: bool) -> Sym {
    Sym::Int {
        w,
        signed,
        t: lit(value, w).into(),
        n: Some(IntTerm::plain(int_lit(int_value(value, w, signed)))),
    }
}

fn signed_min(w: u32) -> String {
    format!("(_ bv{} {w})", 1u128 << (w - 1))
}

/// A boolean known only as a bit-vector term.
fn bv_bool(t: impl Into<Rc<str>>) -> Sym {
    Sym::Bool(t.into(), None)
}

/// A fact on a path: the bit-vector term, and its integer twin with
/// the conditions under which the two agree.
#[derive(Clone)]
struct Fact {
    bv: Rc<str>,
    int: Option<IntTerm>,
}

/// How a goal is asked (VERIFY_PROOF_CONTROL §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofMode {
    /// The integer stage first, then bit vectors.
    Default,
    /// Bit vectors only (`assert .. by bit_vector`).
    BitVector,
    /// The integer stage with real multiplication (`by nonlinear_arith`).
    NonlinearArith,
}

impl ProofMode {
    pub fn slug(self) -> Option<&'static str> {
        match self {
            ProofMode::Default => None,
            ProofMode::BitVector => Some("bit_vector"),
            ProofMode::NonlinearArith => Some("nonlinear_arith"),
        }
    }
}

#[derive(Clone)]
struct State {
    pc: Vec<Fact>,
    scopes: Vec<HashMap<DefaultSymbol, Sym>>,
    /// The `any()` values drawn on this path, in the order drawn.
    draws: Vec<Draw>,
}

/// One `any()` of a `verify` block (SMT §13.1).
#[derive(Clone)]
struct Draw {
    term: Rc<str>,
    ty: TypeDecl,
    /// The `val` it initialised.
    name: Option<DefaultSymbol>,
}

impl State {
    fn lookup(&self, name: DefaultSymbol) -> Option<&Sym> {
        self.scopes.iter().rev().find_map(|s| s.get(&name))
    }

    fn declare(&mut self, name: DefaultSymbol, value: Sym) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name, value);
        }
    }

    fn assign(&mut self, name: DefaultSymbol, value: Sym) {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(slot) = scope.get_mut(&name) {
                *slot = value;
                return;
            }
        }
    }

    /// A fact with its integer twin.
    fn assume2(&mut self, term: &str, int: Option<IntTerm>) {
        self.pc.push(Fact { bv: Rc::from(term), int });
    }

    /// `b` (or its negation) holds from here on.
    fn assume_bool(&mut self, b: &Sym, positive: bool) {
        if let Sym::Bool(t, n) = b {
            if positive {
                self.assume2(t, n.clone());
            } else {
                self.assume2(&format!("(not {t})"), int_not(n));
            }
        }
    }
}

struct Obligation {
    site: ExprRef,
    kind: GoalKind,
    pc: Vec<Fact>,
    /// `None` when the condition could not be encoded: the goal is then
    /// unproved whatever the other paths say.
    cond: Option<String>,
    /// The same failure condition over the integers, for the integer
    /// stage.
    cond_int: Option<IntTerm>,
    mode: ProofMode,
    draws: Vec<Draw>,
}

/// The `break` and `continue` states of a loop being explored.
struct LoopFrame {
    label: Option<DefaultSymbol>,
    breaks: Vec<State>,
    continues: Vec<State>,
}

struct Outcome {
    status: FunctionStatus,
    findings: Vec<Finding>,
}

struct Engine<'a> {
    program: &'a File,
    interner: &'a DefaultStringInterner,
    fn_returns: &'a HashMap<DefaultSymbol, TypeDecl>,
    /// Functions a call may be inlined into.
    callees: &'a HashMap<DefaultSymbol, Rc<Function>>,
    /// The same, by `module::name`.
    qualified: &'a HashMap<(DefaultSymbol, DefaultSymbol), Rc<Function>>,
    /// The calls being inlined, innermost last (recursion stops here).
    inline_stack: Vec<DefaultSymbol>,
    decls: Vec<String>,
    fresh: u32,
    obligations: Vec<Obligation>,
    truncated: bool,
    /// False while reading a condition for what it assumes (`requires`,
    /// an invariant at the head of the havocked loop, an `ensures`
    /// clause): no goals are collected, and `&&` does not split.
    collecting: bool,
    /// Which invariant goal a `LoopInvariant` stands for right now.
    invariant_kind: GoalKind,
    /// Parameter names in the solver (`p0`, `p1`, ...).
    params: Vec<String>,
    frames: Vec<LoopFrame>,
    /// Every `return`: the state and the value returned.
    returns: Vec<(State, Sym)>,
    /// Names a closure in the function writes; a call may run it.
    closure_writes: HashSet<DefaultSymbol>,
    /// `assert`s that check the arguments (see `argument_checks`):
    /// assumed, like `requires`, rather than goals.
    argument_checks: HashSet<ExprRef>,
    /// Uninterpreted functions declared for the integer stage.
    ufs: HashSet<String>,
    /// The integer stage's declarations, sent with its queries only: a
    /// bit-vector query that also sees integers loses z3's pure
    /// bit-vector solver.
    int_decls: HashMap<String, String>,
    /// How the `assert` being evaluated is to be asked.
    mode: ProofMode,
    /// Callees whose `ensures` this run proved: a call of one is read
    /// from its contract (VERIFY_PROOF_CONTROL §5).
    contracts: HashSet<*const Function>,
    /// The function analysed: a call of itself is read from its own
    /// contract (induction), when it can be.
    current: Option<*const Function>,
    /// A call on the way was read from a contract.
    used_contract: bool,
    /// A call of the function itself was read from its own contract:
    /// the result stands only if that contract is then proved.
    used_own_contract: bool,
}

impl<'a> Engine<'a> {
    fn new(
        program: &'a File,
        interner: &'a DefaultStringInterner,
        fn_returns: &'a HashMap<DefaultSymbol, TypeDecl>,
        callees: &'a HashMap<DefaultSymbol, Rc<Function>>,
        qualified: &'a HashMap<(DefaultSymbol, DefaultSymbol), Rc<Function>>,
    ) -> Self {
        Engine {
            program,
            interner,
            fn_returns,
            callees,
            qualified,
            inline_stack: Vec::new(),
            decls: Vec::new(),
            fresh: 0,
            obligations: Vec::new(),
            truncated: false,
            collecting: true,
            invariant_kind: GoalKind::InvariantEntry,
            params: Vec::new(),
            frames: Vec::new(),
            returns: Vec::new(),
            closure_writes: HashSet::default(),
            argument_checks: HashSet::default(),
            ufs: HashSet::default(),
            int_decls: HashMap::default(),
            mode: ProofMode::Default,
            contracts: HashSet::default(),
            current: None,
            used_contract: false,
            used_own_contract: false,
        }
    }

    // ---- fresh values -------------------------------------------------

    fn fresh_int(&mut self, w: u32, signed: bool) -> Sym {
        let n = format!("u{}", self.fresh);
        self.fresh += 1;
        self.declare_int(&n, w, signed)
    }

    /// A bit-vector constant `n` and its integer twin `n_i`, which is in
    /// the type's range (every real value is, so the axiom is true).
    fn declare_int(&mut self, n: &str, w: u32, signed: bool) -> Sym {
        let i = format!("{n}_i");
        self.decls.push(format!("(declare-const {n} (_ BitVec {w}))"));
        let decl = format!("(declare-const {i} Int)\n(assert {})", in_range(w, signed, &i));
        self.int_decls.insert(i.clone(), decl);
        Sym::Int { w, signed, t: Rc::from(n), n: Some(IntTerm::plain(i)) }
    }

    fn fresh_bool(&mut self) -> Sym {
        let n = format!("u{}", self.fresh);
        self.fresh += 1;
        self.decls.push(format!("(declare-const {n} Bool)"));
        Sym::Bool(Rc::from(n.as_str()), Some(IntTerm::plain(n)))
    }

    /// An uninterpreted function over the integers standing for an
    /// operation the integer stage does not model (`&`, `<<`, a signed
    /// `/`, ...). Read as the real operation it is always faithful.
    fn int_uf(&mut self, name: &str, arity: usize) -> String {
        if self.ufs.insert(name.to_string()) {
            let args = vec!["Int"; arity].join(" ");
            self.int_decls.insert(name.to_string(), format!("(declare-fun {name} ({args}) Int)"));
        }
        name.to_string()
    }

    fn fresh_for_type(&mut self, ty: &TypeDecl) -> Sym {
        if let Some((w, signed)) = int_of(ty) {
            return self.fresh_int(w, signed);
        }
        match ty {
            TypeDecl::Bool => self.fresh_bool(),
            TypeDecl::Array(elems, ArraySize::Literal(n), _) => Sym::Array {
                len: *n as u64,
                elem: Rc::new(elems.first().cloned().unwrap_or(TypeDecl::Unknown)),
            },
            TypeDecl::Ref { inner, .. } => {
                let inner = (**inner).clone();
                self.fresh_for_type(&inner)
            }
            _ => Sym::Unknown,
        }
    }

    fn fresh_like(&mut self, value: &Sym) -> Sym {
        match value {
            Sym::Int { w, signed, .. } => self.fresh_int(*w, *signed),
            Sym::Bool(..) => self.fresh_bool(),
            other => other.clone(),
        }
    }

    fn expr(&self, e: &ExprRef) -> Option<&'a Expr> {
        self.program.expression.get_ref(e)
    }

    fn stmt(&self, s: &StmtRef) -> Option<&'a Stmt> {
        self.program.statement.get_ref(s)
    }

    fn name_of(&self, sym: DefaultSymbol) -> &'a str {
        self.interner.resolve(sym).unwrap_or("")
    }

    fn push_obligation(
        &mut self,
        st: &State,
        site: ExprRef,
        kind: GoalKind,
        cond: Option<String>,
        cond_int: Option<IntTerm>,
    ) {
        if self.obligations.len() < MAX_OBLIGATIONS {
            let mode = if kind == GoalKind::Assert { self.mode } else { ProofMode::Default };
            self.obligations.push(Obligation {
                site,
                kind,
                pc: st.pc.clone(),
                cond,
                cond_int,
                mode,
                draws: st.draws.clone(),
            });
        } else {
            self.truncated = true;
        }
    }

    /// A goal `cond` (its integer twin `cond_int`) must not hold here;
    /// past this point it did not.
    fn obligate(&mut self, st: &mut State, site: ExprRef, kind: GoalKind, cond: String, cond_int: Option<IntTerm>) {
        if self.collecting {
            self.push_obligation(st, site, kind, Some(cond.clone()), cond_int.clone());
        }
        st.assume2(&format!("(not {cond})"), int_not(&cond_int));
    }

    /// The goal that `b` holds here (`b` false is the failure).
    fn obligate_bool(&mut self, st: &mut State, site: ExprRef, kind: GoalKind, b: &Sym) {
        match b {
            Sym::Bool(t, n) => self.obligate(st, site, kind, format!("(not {t})"), int_not(n)),
            _ if self.collecting => self.push_obligation(st, site, kind, None, None),
            _ => {}
        }
    }

    fn cap<T>(&mut self, mut v: Vec<T>) -> Vec<T> {
        if v.len() > MAX_PATHS {
            v.truncate(MAX_PATHS);
            self.truncated = true;
        }
        v
    }

    /// Evaluate a condition for what it assumes, not for its goals.
    fn eval_quiet(&mut self, st: State, e: &ExprRef) -> Vec<(State, Sym)> {
        let saved = self.collecting;
        self.collecting = false;
        let out = self.eval(st, e);
        self.collecting = saved;
        out
    }

    // ---- entry --------------------------------------------------------

    fn explore(&mut self, function: &Function) {
        let mut st = State { pc: Vec::new(), scopes: vec![HashMap::default()], draws: Vec::new() };
        for (i, (name, ty)) in function.parameter.iter().enumerate() {
            let p = format!("p{i}");
            let value = if let Some((w, signed)) = int_of(ty) {
                self.declare_int(&p, w, signed)
            } else {
                self.decls.push(format!("(declare-const {p} Bool)"));
                Sym::Bool(Rc::from(p.as_str()), Some(IntTerm::plain(p.as_str())))
            };
            self.params.push(p);
            st.declare(*name, value);
        }
        self.closure_writes = self.closure_written_names(function.code);
        self.argument_checks = self.argument_checks(function);
        // `requires` is what the caller promised: an input that breaks
        // it is not a counterexample (the replay would discard it too).
        for clause in &function.requires {
            let results = self.eval_quiet(st.clone(), clause);
            if let [(_, b @ Sym::Bool(..))] = results.as_slice() {
                st.assume_bool(b, true);
            }
        }
        // `old(e)` is `__old_N`, evaluated on entry.
        for (i, e) in function.old_exprs.iter().enumerate() {
            let value = match self.eval_quiet(st.clone(), e).as_slice() {
                [(_, v)] => v.clone(),
                _ => Sym::Unknown,
            };
            if let Some(sym) = self.interner.get(format!("__old_{i}")) {
                st.declare(sym, value);
            }
        }
        let body = function.code;
        let mut exits = self.exec_stmt(st, &body);
        exits.append(&mut self.returns);
        if function.ensures.is_empty() {
            return;
        }
        let result = self.interner.get("result");
        for (mut s, value) in exits {
            s.scopes.push(HashMap::default());
            if let Some(r) = result {
                s.declare(r, value);
            }
            for (k, clause) in function.ensures.iter().enumerate() {
                for (s2, v) in self.eval_quiet(s.clone(), clause) {
                    let (cond, cond_int) = match v {
                        Sym::Bool(t, n) => (Some(format!("(not {t})")), int_not(&n)),
                        _ => (None, None),
                    };
                    self.push_obligation(&s2, *clause, GoalKind::Ensures(k), cond, cond_int);
                }
            }
        }
    }

    /// The `assert`s that open the body and read nothing but the
    /// parameters: `assert(lo <= hi, "clamp: ...")`. They are how a
    /// function refuses a bad call in every build (a `requires` is gone
    /// under `--release`), so an input that fails one is the caller's
    /// mistake, stopped on purpose -- like a `panic` -- not a finding.
    fn argument_checks(&self, function: &Function) -> HashSet<ExprRef> {
        let params: HashSet<DefaultSymbol> = function.parameter.iter().map(|(n, _)| *n).collect();
        let mut out = HashSet::default();
        let Some(Stmt::Expression(body)) = self.stmt(&function.code) else { return out };
        let Some(Expr::Block(stmts)) = self.expr(body) else { return out };
        for s in stmts {
            let Some(Stmt::Expression(e)) = self.stmt(s) else { break };
            let Some(Expr::BuiltinCall(BuiltinFunction::Assert, args)) = self.expr(e) else { break };
            let Some(cond) = args.first() else { break };
            if !self.reads_only(*cond, &params) {
                break;
            }
            out.insert(*e);
        }
        out
    }

    /// Whether `e` is built from `names`, literals and operators alone.
    fn reads_only(&self, e: ExprRef, names: &HashSet<DefaultSymbol>) -> bool {
        match self.expr(&e) {
            Some(Expr::Identifier(n)) => names.contains(n),
            Some(Expr::Binary(_, l, r)) => self.reads_only(*l, names) && self.reads_only(*r, names),
            Some(Expr::Unary(_, inner)) | Some(Expr::Cast(inner, _)) => self.reads_only(*inner, names),
            Some(e) => self.int_literal_expr(e) || matches!(e, Expr::True | Expr::False),
            None => false,
        }
    }

    fn int_literal_expr(&self, e: &Expr) -> bool {
        matches!(
            e,
            Expr::UInt64(_) | Expr::Int64(_) | Expr::UInt32(_) | Expr::Int32(_) | Expr::UInt16(_)
                | Expr::Int16(_) | Expr::UInt8(_) | Expr::Int8(_) | Expr::CharLiteral(_)
        )
    }

    // ---- statements ---------------------------------------------------

    /// Run one statement; the states that carry on after it, each with
    /// the statement's value (an expression statement's, else unknown).
    fn exec_stmt(&mut self, st: State, s: &StmtRef) -> Vec<(State, Sym)> {
        let Some(stmt) = self.stmt(s) else { return vec![(st, Sym::Unknown)] };
        match stmt {
            Stmt::Expression(e) => self.eval(st, e),
            Stmt::Val(name, ann, e) | Stmt::Var(name, ann, Some(e)) => {
                let name = *name;
                let ann = ann.clone();
                let draws_any = self.is_any_call(e);
                let out = self.eval(st, e);
                out.into_iter()
                    .map(|(mut s, v)| {
                        let v = match (&v, &ann) {
                            (Sym::Unknown, Some(ty)) => self.fresh_for_type(ty),
                            _ => v,
                        };
                        if draws_any {
                            if let Some(d) = s.draws.last_mut() {
                                d.name = Some(name);
                            }
                        }
                        s.declare(name, v);
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Stmt::Var(name, ann, None) => {
                let v = match ann {
                    Some(ty) => self.fresh_for_type(ty),
                    None => Sym::Unknown,
                };
                let mut st = st;
                st.declare(*name, v);
                vec![(st, Sym::Unknown)]
            }
            Stmt::Return(e) => {
                match e {
                    Some(e) => {
                        let out = self.eval(st, e);
                        self.returns.extend(out);
                    }
                    None => self.returns.push((st, Sym::Unknown)),
                }
                Vec::new()
            }
            Stmt::Break(label) => {
                if let Some(frame) = self.frame_for(*label) {
                    frame.breaks.push(st);
                }
                Vec::new()
            }
            Stmt::Continue(label) => {
                if let Some(frame) = self.frame_for(*label) {
                    frame.continues.push(st);
                }
                Vec::new()
            }
            Stmt::For(label, var, start, end, block) => {
                let (label, var, start, end, block) = (*label, *var, *start, *end, *block);
                let mut out = Vec::new();
                for (s, vals) in self.eval_seq(st, &[start, end]) {
                    let written = self.written_names(&[block]);
                    // One pass over the body with every written name
                    // unknown stands for every iteration.
                    let mut body = s.clone();
                    self.havoc(&mut body, &written);
                    body.scopes.push(HashMap::default());
                    let induction = match (&vals[0], &vals[1]) {
                        (Sym::Int { w, signed, t: lo, n: lo_n }, Sym::Int { t: hi, n: hi_n, signed: hs, .. }) => {
                            let (w, signed) = (*w, *signed);
                            let same_sign = signed == *hs;
                            let i = self.fresh_int(w, signed);
                            if let Sym::Int { t, n, .. } = &i {
                                let (le, lt) = if signed { ("bvsle", "bvslt") } else { ("bvule", "bvult") };
                                let (lo_n, hi_n) = if same_sign { (lo_n.clone(), hi_n.clone()) } else { (None, None) };
                                body.assume2(&format!("({le} {lo} {t})"), int_app("<=", &[&lo_n, n], None));
                                body.assume2(&format!("({lt} {t} {hi})"), int_app("<", &[n, &hi_n], None));
                            }
                            i
                        }
                        (Sym::Int { w, signed, .. }, _) | (_, Sym::Int { w, signed, .. }) => {
                            let (w, signed) = (*w, *signed);
                            self.fresh_int(w, signed)
                        }
                        _ => Sym::Unknown,
                    };
                    body.declare(var, induction);
                    self.frames.push(LoopFrame { label, breaks: Vec::new(), continues: Vec::new() });
                    self.eval(body, &block);
                    self.frames.pop();
                    let mut after = s;
                    self.havoc(&mut after, &written);
                    out.push((after, Sym::Unknown));
                }
                out
            }
            Stmt::While(label, head, block) => self.exec_while(st, *label, *head, *block),
            _ => vec![(st, Sym::Unknown)],
        }
    }

    fn frame_for(&mut self, label: Option<DefaultSymbol>) -> Option<&mut LoopFrame> {
        match label {
            None => self.frames.last_mut(),
            Some(l) => self.frames.iter_mut().rev().find(|f| f.label == Some(l)),
        }
    }

    /// Whether a loop head is `__invariant(I) && ...` (SMT §12).
    fn has_invariant(&self, head: ExprRef) -> bool {
        match self.expr(&head) {
            Some(Expr::Binary(Operator::LogicalAnd, l, _)) => {
                matches!(self.expr(l), Some(Expr::BuiltinCall(BuiltinFunction::LoopInvariant, _)))
            }
            _ => false,
        }
    }

    fn exec_while(
        &mut self,
        st: State,
        label: Option<DefaultSymbol>,
        head: ExprRef,
        block: ExprRef,
    ) -> Vec<(State, Sym)> {
        let written = self.written_names(&[head, block]);
        if !self.has_invariant(head) {
            // Without an invariant: one pass over the body with every
            // written name unknown, and nothing known afterwards.
            let mut body = st.clone();
            self.havoc(&mut body, &written);
            self.frames.push(LoopFrame { label, breaks: Vec::new(), continues: Vec::new() });
            for (mut s, c) in self.eval(body, &head) {
                s.assume_bool(&c, true);
                self.eval(s, &block);
            }
            self.frames.pop();
            let mut after = st;
            self.havoc(&mut after, &written);
            return vec![(after, Sym::Unknown)];
        }
        // With an invariant, induction. The head is evaluated (goals
        // and all) where the program evaluates it: once on entry ...
        let saved_kind = self.invariant_kind;
        self.invariant_kind = GoalKind::InvariantEntry;
        self.eval(st.clone(), &head);
        // ... and an arbitrary iteration starts from a state where only
        // the invariant and the condition are known.
        let mut h = st;
        self.havoc(&mut h, &written);
        self.frames.push(LoopFrame { label, breaks: Vec::new(), continues: Vec::new() });
        for (mut s, v) in self.eval_quiet(h.clone(), &head) {
            s.assume_bool(&v, true);
            let ends: Vec<State> = self.eval(s, &block).into_iter().map(|(s, _)| s).collect();
            let continues = std::mem::take(&mut self.frames.last_mut().expect("pushed").continues);
            // ... then again after the iteration: this is where the
            // invariant has to have been kept.
            for end in ends.into_iter().chain(continues) {
                self.invariant_kind = GoalKind::InvariantKept;
                self.eval(end, &head);
            }
        }
        let frame = self.frames.pop().expect("pushed above");
        self.invariant_kind = saved_kind;
        // Afterwards: left with the invariant true and the condition
        // false, or by a `break`.
        let mut out = Vec::new();
        for (mut s, v) in self.eval_quiet(h, &head) {
            s.assume_bool(&v, false);
            out.push((s, Sym::Unknown));
        }
        out.extend(frame.breaks.into_iter().map(|s| (s, Sym::Unknown)));
        out
    }

    fn havoc(&mut self, st: &mut State, names: &HashSet<DefaultSymbol>) {
        for name in names {
            if let Some(old) = st.lookup(*name).cloned() {
                let new = self.fresh_like(&old);
                st.assign(*name, new);
            }
        }
    }

    /// Names a piece of code may write: assigned, borrowed `&mut`, or
    /// used as a method receiver, plus whatever a closure writes when
    /// the code makes a call. Deliberately blunt (GUARD_ELISION's
    /// rule): a name counted by mistake only costs precision.
    fn written_names(&self, roots: &[ExprRef]) -> HashSet<DefaultSymbol> {
        let mut out = HashSet::default();
        let mut stack: Vec<ExprRef> = roots.to_vec();
        let mut seen: HashSet<ExprRef> = HashSet::default();
        let mut calls = false;
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            let Some(expr) = self.expr(&e) else { continue };
            match expr {
                Expr::Assign(lhs, _) | Expr::SliceAssign(lhs, ..) => {
                    if let Some(Expr::Identifier(n)) = self.expr(lhs) {
                        out.insert(*n);
                    }
                }
                Expr::Unary(UnaryOp::BorrowMut, inner) => {
                    if let Some(Expr::Identifier(n)) = self.expr(inner) {
                        out.insert(*n);
                    }
                }
                Expr::MethodCall(recv, ..) | Expr::BuiltinMethodCall(recv, ..) => {
                    calls = true;
                    if let Some(Expr::Identifier(n)) = self.expr(recv) {
                        out.insert(*n);
                    }
                }
                Expr::Call(..) | Expr::AssociatedFunctionCall(..) => calls = true,
                _ => {}
            }
            self.children(expr, &mut stack);
        }
        if calls {
            out.extend(self.closure_writes.iter().copied());
        }
        out
    }

    /// Names written inside any closure of the body. A closure that
    /// shares its captures (CLOSURE-CAPTURE) writes them when called,
    /// and the encoder cannot tell which call runs it.
    fn closure_written_names(&self, body: StmtRef) -> HashSet<DefaultSymbol> {
        let mut out = HashSet::default();
        let mut stack = Vec::new();
        if let Some(stmt) = self.stmt(&body) {
            stmt_children(stmt, &mut stack);
        }
        let mut seen: HashSet<ExprRef> = HashSet::default();
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            let Some(expr) = self.expr(&e) else { continue };
            if let Expr::Closure { body, .. } = expr {
                out.extend(self.written_names(&[*body]));
            }
            self.children(expr, &mut stack);
        }
        out
    }

    /// Sub-expressions of `expr`, statements included.
    fn children(&self, expr: &Expr, out: &mut Vec<ExprRef>) {
        match expr {
            Expr::Assign(a, b) | Expr::Binary(_, a, b) | Expr::Range(a, b) | Expr::With(a, b) => out.extend([*a, *b]),
            Expr::IfElifElse(c, t, elifs, e) => {
                out.extend([*c, *t, *e]);
                for (x, y) in elifs {
                    out.extend([*x, *y]);
                }
            }
            Expr::Unary(_, a) | Expr::FieldAccess(a, _) | Expr::TupleAccess(a, _) | Expr::Cast(a, _) => out.push(*a),
            Expr::Block(stmts) => {
                for s in stmts {
                    if let Some(stmt) = self.stmt(s) {
                        stmt_children(stmt, out);
                    }
                }
            }
            Expr::ExprList(v) | Expr::ArrayLiteral(v) | Expr::TupleLiteral(v) | Expr::BuiltinCall(_, v)
            | Expr::AssociatedFunctionCall(_, _, v) => out.extend(v.iter().copied()),
            Expr::Call(_, args) => out.push(*args),
            Expr::MethodCall(r, _, v) | Expr::BuiltinMethodCall(r, _, v) => {
                out.push(*r);
                out.extend(v.iter().copied());
            }
            Expr::StructLiteral(_, fields) => out.extend(fields.iter().map(|(_, e)| *e)),
            Expr::SliceAccess(b, info) => {
                out.push(*b);
                out.extend(info.start.iter().copied());
                out.extend(info.end.iter().copied());
            }
            Expr::SliceAssign(b, s, e, v) => {
                out.push(*b);
                out.extend(s.iter().copied());
                out.extend(e.iter().copied());
                out.push(*v);
            }
            Expr::Match(s, arms) => {
                out.push(*s);
                for arm in arms {
                    out.extend(arm.guard.iter().copied());
                    out.push(arm.body);
                }
            }
            Expr::Closure { body, .. } => out.push(*body),
            _ => {}
        }
    }

    // ---- expressions --------------------------------------------------

    fn eval_seq(&mut self, st: State, exprs: &[ExprRef]) -> Vec<(State, Vec<Sym>)> {
        let mut acc: Vec<(State, Vec<Sym>)> = vec![(st, Vec::new())];
        for e in exprs {
            let mut next = Vec::new();
            for (s, vals) in acc {
                for (s2, v) in self.eval(s, e) {
                    let mut vals = vals.clone();
                    vals.push(v);
                    next.push((s2, vals));
                }
            }
            acc = self.cap(next);
        }
        acc
    }

    fn eval(&mut self, st: State, e: &ExprRef) -> Vec<(State, Sym)> {
        let out = self.eval_inner(st, e);
        self.cap(out)
    }

    fn eval_inner(&mut self, st: State, e: &ExprRef) -> Vec<(State, Sym)> {
        let e = *e;
        let Some(expr) = self.expr(&e) else { return vec![(st, Sym::Unknown)] };
        let one = |st: State, v: Sym| vec![(st, v)];
        match expr {
            Expr::True => one(st, Sym::Bool(Rc::from("true"), Some(IntTerm::plain("true")))),
            Expr::False => one(st, Sym::Bool(Rc::from("false"), Some(IntTerm::plain("false")))),
            Expr::UInt64(v) => one(st, lit_sym(*v as i128, 64, false)),
            Expr::Int64(v) => one(st, lit_sym(*v as i128, 64, true)),
            Expr::UInt32(v) => one(st, lit_sym(*v as i128, 32, false)),
            Expr::Int32(v) => one(st, lit_sym(*v as i128, 32, true)),
            Expr::UInt16(v) => one(st, lit_sym(*v as i128, 16, false)),
            Expr::Int16(v) => one(st, lit_sym(*v as i128, 16, true)),
            Expr::UInt8(v) => one(st, lit_sym(*v as i128, 8, false)),
            Expr::Int8(v) => one(st, lit_sym(*v as i128, 8, true)),
            Expr::CharLiteral(v) => one(st, lit_sym(*v as i128, 32, false)),
            Expr::Identifier(name) => {
                let v = st.lookup(*name).cloned().unwrap_or(Sym::Unknown);
                one(st, v)
            }
            Expr::Block(stmts) => {
                if let Some((proof, check, cond)) = self.assert_by(stmts) {
                    return self.eval_assert_by(st, proof, check, cond);
                }
                match self.quantifier(stmts) {
                    Some(q) => self.eval_quantifier(st, stmts, q),
                    None => self.eval_block(st, stmts),
                }
            }
            Expr::With(_, body) => self.eval(st, body),
            Expr::Binary(op, l, r) => self.eval_binary(st, e, op, *l, *r),
            Expr::Unary(op, inner) => {
                let op = op.clone();
                self.eval(st, inner)
                    .into_iter()
                    .map(|(s, v)| {
                        let v = match (&op, v) {
                            (UnaryOp::LogicalNot, Sym::Bool(t, n)) => Sym::Bool(format!("(not {t})").into(), int_not(&n)),
                            (UnaryOp::BitwiseNot, Sym::Int { w, signed, t, n }) => {
                                let f = self.int_uf(&format!("toy_not_{w}_{}", signed as u8), 1);
                                Sym::Int { w, signed, t: format!("(bvnot {t})").into(), n: int_app(&f, &[&n], None) }
                            }
                            // `wrapping_neg`: `-MIN` is `MIN`, as bvneg;
                            // over the integers only when it stays in range.
                            (UnaryOp::Negate, Sym::Int { w, signed, t, n }) => Sym::Int {
                                w,
                                signed,
                                t: format!("(bvneg {t})").into(),
                                n: int_app("-", &[&n], Some(&|x: &str| in_range(w, signed, x))),
                            },
                            (UnaryOp::Borrow | UnaryOp::BorrowMut, v) => v,
                            (UnaryOp::LogicalNot, _) => self.fresh_bool(),
                            _ => Sym::Unknown,
                        };
                        (s, v)
                    })
                    .collect()
            }
            Expr::IfElifElse(c, then, elifs, els) => {
                let mut branches = vec![(*c, *then)];
                branches.extend(elifs.iter().copied());
                self.eval_if(st, &branches, *els)
            }
            Expr::Assign(lhs, rhs) => {
                let target = match self.expr(lhs) {
                    Some(Expr::Identifier(n)) => Some(*n),
                    _ => None,
                };
                self.eval(st, rhs)
                    .into_iter()
                    .map(|(mut s, v)| {
                        if let Some(n) = target {
                            s.assign(n, v);
                        }
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Expr::Cast(inner, ty) => {
                let ty = ty.clone();
                self.eval(st, inner)
                    .into_iter()
                    .map(|(s, v)| {
                        let v = self.cast(v, &ty);
                        (s, v)
                    })
                    .collect()
            }
            Expr::Call(callee, args) => {
                let callee = *callee;
                let arg_list: Vec<ExprRef> = match self.expr(args) {
                    Some(Expr::ExprList(v)) => v.clone(),
                    _ => vec![*args],
                };
                // VERIFY_PROOF_CONTROL §3: `__proof_bit_vector(c)` and its
                // kin are `c`; they only say how an `assert` is asked.
                if self.name_of(callee).starts_with(frontend::ast::PROOF_MODE_PREFIX) {
                    if let [arg] = arg_list.as_slice() {
                        return self.eval(st, arg);
                    }
                }
                if self.name_of(callee).starts_with(frontend::ast::VERIFY_ANY_PREFIX) {
                    let ty = self.fn_returns.get(&callee).cloned().unwrap_or(TypeDecl::Unknown);
                    let v = self.fresh_for_type(&ty);
                    let mut st = st;
                    if let Sym::Int { t, .. } | Sym::Bool(t, _) = &v {
                        st.draws.push(Draw { term: t.clone(), ty, name: None });
                    }
                    return vec![(st, v)];
                }
                if let Some(f) = self.by_contract(self.callees.get(&callee).cloned()) {
                    let written = self.mut_borrowed(&arg_list);
                    let mut out = Vec::new();
                    for (s, vals) in self.eval_seq(st, &arg_list) {
                        for (mut r, v) in self.contract_call(s, e, &f, vals) {
                            self.havoc(&mut r, &written);
                            out.push((r, v));
                        }
                    }
                    return out;
                }
                if let Some(f) = self.inlinable(callee) {
                    let written = self.mut_borrowed(&arg_list);
                    let mut out = Vec::new();
                    for (s, vals) in self.eval_seq(st, &arg_list) {
                        for (mut r, v) in self.inline_call(s, e, &f, vals) {
                            self.havoc(&mut r, &written);
                            out.push((r, v));
                        }
                    }
                    return out;
                }
                let mut written = self.mut_borrowed(&arg_list);
                written.extend(self.closure_writes.iter().copied());
                let ret = self.fn_returns.get(&callee).cloned();
                self.eval_seq(st, &arg_list)
                    .into_iter()
                    .map(|(mut s, _)| {
                        self.havoc(&mut s, &written);
                        let v = match &ret {
                            Some(ty) => self.fresh_for_type(ty),
                            None => Sym::Unknown,
                        };
                        (s, v)
                    })
                    .collect()
            }
            Expr::BuiltinCall(func, args) => self.eval_builtin(st, e, func.clone(), args.clone()),
            Expr::MethodCall(recv, _, args) | Expr::BuiltinMethodCall(recv, _, args) => {
                let mut all = vec![*recv];
                all.extend(args.iter().copied());
                let mut written = self.mut_borrowed(&all);
                if let Some(Expr::Identifier(n)) = self.expr(recv) {
                    written.insert(*n);
                }
                written.extend(self.closure_writes.iter().copied());
                self.eval_seq(st, &all)
                    .into_iter()
                    .map(|(mut s, _)| {
                        self.havoc(&mut s, &written);
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Expr::AssociatedFunctionCall(module, name, args) => {
                let args = args.clone();
                if let Some(f) = self.by_contract(self.qualified.get(&(*module, *name)).cloned()) {
                    let written = self.mut_borrowed(&args);
                    let mut out = Vec::new();
                    for (s, vals) in self.eval_seq(st, &args) {
                        for (mut r, v) in self.contract_call(s, e, &f, vals) {
                            self.havoc(&mut r, &written);
                            out.push((r, v));
                        }
                    }
                    return out;
                }
                if let Some(f) = self.inlinable_qualified(*module, *name) {
                    let written = self.mut_borrowed(&args);
                    let mut out = Vec::new();
                    for (s, vals) in self.eval_seq(st, &args) {
                        for (mut r, v) in self.inline_call(s, e, &f, vals) {
                            self.havoc(&mut r, &written);
                            out.push((r, v));
                        }
                    }
                    return out;
                }
                let mut written = self.mut_borrowed(&args);
                written.extend(self.closure_writes.iter().copied());
                self.eval_seq(st, &args)
                    .into_iter()
                    .map(|(mut s, _)| {
                        self.havoc(&mut s, &written);
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Expr::ExprList(args) | Expr::TupleLiteral(args) => {
                let args = args.clone();
                self.eval_seq(st, &args).into_iter().map(|(s, _)| (s, Sym::Unknown)).collect()
            }
            Expr::ArrayLiteral(items) => {
                let items = items.clone();
                let len = items.len() as u64;
                self.eval_seq(st, &items)
                    .into_iter()
                    .map(|(s, vals)| {
                        let elem = match vals.first() {
                            Some(Sym::Int { w, signed, .. }) => int_type(*w, *signed),
                            Some(Sym::Bool(..)) => TypeDecl::Bool,
                            _ => TypeDecl::Unknown,
                        };
                        (s, Sym::Array { len, elem: Rc::new(elem) })
                    })
                    .collect()
            }
            Expr::StructLiteral(_, fields) => {
                let fields: Vec<ExprRef> = fields.iter().map(|(_, e)| *e).collect();
                self.eval_seq(st, &fields).into_iter().map(|(s, _)| (s, Sym::Unknown)).collect()
            }
            Expr::FieldAccess(base, _) | Expr::TupleAccess(base, _) => {
                self.eval(st, base).into_iter().map(|(s, _)| (s, Sym::Unknown)).collect()
            }
            Expr::SliceAccess(base, info) => {
                let single = matches!(info.slice_type, SliceType::SingleElement);
                let mut parts = vec![*base];
                parts.extend(info.start.iter().copied());
                parts.extend(info.end.iter().copied());
                let mut out = Vec::new();
                for (mut s, vals) in self.eval_seq(st, &parts) {
                    let array = match (vals.first(), vals.get(1)) {
                        (Some(Sym::Array { len, elem }), Some(index)) if single => {
                            Some((*len, elem.clone(), index.clone()))
                        }
                        _ => None,
                    };
                    if let Some((len, elem, index)) = array {
                        self.index_guard(&mut s, e, &index, len);
                        let v = self.fresh_for_type(&elem);
                        out.push((s, v));
                    } else {
                        out.push((s, Sym::Unknown));
                    }
                }
                out
            }
            Expr::SliceAssign(base, start, end, value) => {
                let single = start.is_some() && end.is_none();
                let mut parts = vec![*base];
                parts.extend(start.iter().copied());
                parts.extend(end.iter().copied());
                parts.push(*value);
                let mut out = Vec::new();
                for (mut s, vals) in self.eval_seq(st, &parts) {
                    let array = match (vals.first(), vals.get(1)) {
                        (Some(Sym::Array { len, .. }), Some(index)) if single => Some((*len, index.clone())),
                        _ => None,
                    };
                    if let Some((len, index)) = array {
                        self.index_guard(&mut s, e, &index, len);
                    }
                    out.push((s, Sym::Unknown));
                }
                out
            }
            Expr::Match(scrutinee, arms) => {
                let arms = arms.clone();
                let mut out = Vec::new();
                for (s, value) in self.eval(st, scrutinee) {
                    for arm in &arms {
                        let mut a = s.clone();
                        a.scopes.push(HashMap::default());
                        self.bind_pattern(&mut a, &arm.pattern, &value);
                        let mut guarded = vec![a];
                        if let Some(g) = arm.guard {
                            let base = guarded.pop().expect("one state");
                            guarded = self
                                .eval(base, &g)
                                .into_iter()
                                .map(|(mut s, v)| {
                                    s.assume_bool(&v, true);
                                    s
                                })
                                .collect();
                        }
                        for g in guarded {
                            for (mut r, v) in self.eval(g, &arm.body) {
                                r.scopes.pop();
                                out.push((r, v));
                            }
                        }
                    }
                }
                out
            }
            Expr::Range(a, b) => {
                let (a, b) = (*a, *b);
                self.eval_seq(st, &[a, b]).into_iter().map(|(s, _)| (s, Sym::Unknown)).collect()
            }
            // Closures run elsewhere; floats, strings and the rest are
            // values the encoder does not follow.
            _ => one(st, Sym::Unknown),
        }
    }

    /// How the `assert` with condition `cond` is to be asked: from the
    /// `__proof_*` call `assert .. by MODE` wraps it in.
    fn proof_mode(&self, cond: ExprRef) -> ProofMode {
        match self.expr(&cond) {
            Some(Expr::Call(f, _)) => match self.name_of(*f) {
                frontend::ast::PROOF_BIT_VECTOR => ProofMode::BitVector,
                frontend::ast::PROOF_NONLINEAR_ARITH => ProofMode::NonlinearArith,
                _ => ProofMode::Default,
            },
            _ => ProofMode::Default,
        }
    }

    fn is_any_call(&self, e: &ExprRef) -> bool {
        matches!(self.expr(e), Some(Expr::Call(f, _))
            if self.name_of(*f).starts_with(frontend::ast::VERIFY_ANY_PREFIX))
    }

    /// The function a call to `callee` runs, when its body can be
    /// followed in place: known, not already being inlined (recursion),
    /// not too deep, and without closures (whose writes the encoder
    /// could not see).
    fn inlinable(&self, callee: DefaultSymbol) -> Option<Rc<Function>> {
        let f = self.callees.get(&callee)?;
        self.inlinable_function(f)
    }

    fn inlinable_qualified(&self, module: DefaultSymbol, name: DefaultSymbol) -> Option<Rc<Function>> {
        let f = self.qualified.get(&(module, name))?;
        self.inlinable_function(f)
    }

    fn inlinable_function(&self, f: &Rc<Function>) -> Option<Rc<Function>> {
        const MAX_INLINE_DEPTH: usize = 4;
        if self.inline_stack.len() >= MAX_INLINE_DEPTH || self.inline_stack.contains(&f.name) {
            return None;
        }
        if !self.closure_written_names(f.code).is_empty() || self.has_closure(f.code) {
            return None;
        }
        Some(f.clone())
    }

    fn has_closure(&self, body: StmtRef) -> bool {
        let mut stack = Vec::new();
        if let Some(stmt) = self.stmt(&body) {
            stmt_children(stmt, &mut stack);
        }
        let mut seen: HashSet<ExprRef> = HashSet::default();
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            let Some(expr) = self.expr(&e) else { continue };
            if matches!(expr, Expr::Closure { .. }) {
                return true;
            }
            self.children(expr, &mut stack);
        }
        false
    }

    /// `f`, when a call of it is to be read from its contract: its
    /// `ensures` were proved in this run, or it is the function being
    /// analysed (a recursive call, by induction).
    fn by_contract(&self, f: Option<Rc<Function>>) -> Option<Rc<Function>> {
        let f = f?;
        let ptr = Rc::as_ptr(&f);
        let mine = self.current == Some(ptr) && contract_callable(&f);
        (self.contracts.contains(&ptr) || mine).then_some(f)
    }

    /// Record which contract a call was read from.
    fn note_contract(&mut self, f: &Rc<Function>) {
        self.used_contract = true;
        if self.current == Some(Rc::as_ptr(f)) && !self.contracts.contains(&Rc::as_ptr(f)) {
            self.used_own_contract = true;
        }
    }

    /// A call of `f` read from its contract (VERIFY_PROOF_CONTROL §5):
    /// its `requires` is a goal here, the result is a new value, and
    /// its `ensures` -- over the arguments and that value -- is assumed.
    fn contract_call(&mut self, st: State, site: ExprRef, f: &Rc<Function>, args: Vec<Sym>) -> Vec<(State, Sym)> {
        self.note_contract(f);
        let mut cs = st;
        let caller_scopes = std::mem::replace(&mut cs.scopes, vec![HashMap::default()]);
        for ((name, ty), value) in f.parameter.iter().zip(args) {
            let value = match value {
                Sym::Unknown => self.fresh_for_type(ty),
                v => v,
            };
            cs.declare(*name, value);
        }
        for clause in &f.requires {
            let results = self.eval_quiet(cs.clone(), clause);
            let v = match results.as_slice() {
                [(_, v @ Sym::Bool(..))] => v.clone(),
                _ => Sym::Unknown,
            };
            self.obligate_bool(&mut cs, site, GoalKind::CallRequires(f.name), &v);
        }
        let result = match &f.return_type {
            Some(ty) => self.fresh_for_type(ty),
            None => Sym::Unknown,
        };
        if let Some(r) = self.interner.get("result") {
            cs.declare(r, result.clone());
        }
        let mut states = vec![cs];
        for clause in &f.ensures {
            let mut next = Vec::new();
            for s in states {
                for (mut s2, v) in self.eval_quiet(s, clause) {
                    s2.assume_bool(&v, true);
                    next.push(s2);
                }
            }
            states = self.cap(next);
        }
        states
            .into_iter()
            .map(|mut s| {
                s.scopes = caller_scopes.clone();
                (s, result.clone())
            })
            .collect()
    }

    /// The functions `function`'s body calls by name (for the order the
    /// functions are analysed in).
    fn called_functions(&self, function: &Function) -> Vec<Rc<Function>> {
        let mut out = Vec::new();
        let mut stack = Vec::new();
        if let Some(stmt) = self.stmt(&function.code) {
            stmt_children(stmt, &mut stack);
        }
        let mut seen: HashSet<ExprRef> = HashSet::default();
        while let Some(e) = stack.pop() {
            if !seen.insert(e) {
                continue;
            }
            let Some(expr) = self.expr(&e) else { continue };
            let callee = match expr {
                Expr::Call(name, _) => self.callees.get(name),
                Expr::AssociatedFunctionCall(m, name, _) => self.qualified.get(&(*m, *name)),
                _ => None,
            };
            if let Some(f) = callee {
                out.push(f.clone());
            }
            self.children(expr, &mut stack);
        }
        out
    }

    /// Run `f`'s body in place of the call at `site`, with the
    /// arguments' values: its own scope (the caller's names are not
    /// visible), its `requires` as a goal of this call, every way out
    /// (`return` too) a result.
    fn inline_call(&mut self, st: State, site: ExprRef, f: &Rc<Function>, args: Vec<Sym>) -> Vec<(State, Sym)> {
        let mut cs = st;
        let caller_scopes = std::mem::replace(&mut cs.scopes, vec![HashMap::default()]);
        for ((name, ty), value) in f.parameter.iter().zip(args) {
            let value = match value {
                Sym::Unknown => self.fresh_for_type(ty),
                v => v,
            };
            cs.declare(*name, value);
        }
        for clause in &f.requires {
            let results = self.eval_quiet(cs.clone(), clause);
            let v = match results.as_slice() {
                [(_, v @ Sym::Bool(..))] => v.clone(),
                _ => Sym::Unknown,
            };
            self.obligate_bool(&mut cs, site, GoalKind::CallRequires(f.name), &v);
        }
        let saved_returns = std::mem::take(&mut self.returns);
        let saved_frames = std::mem::take(&mut self.frames);
        self.inline_stack.push(f.name);
        let mut ends = self.exec_stmt(cs, &f.code);
        ends.append(&mut self.returns);
        self.inline_stack.pop();
        self.frames = saved_frames;
        self.returns = saved_returns;
        let ret = f.return_type.clone();
        let ends = self.cap(ends);
        ends.into_iter()
            .map(|(mut s, v)| {
                s.scopes = caller_scopes.clone();
                let v = match (v, &ret) {
                    (Sym::Unknown, Some(ty)) => self.fresh_for_type(ty),
                    (v, _) => v,
                };
                (s, v)
            })
            .collect()
    }

    fn eval_builtin(
        &mut self,
        st: State,
        site: ExprRef,
        func: BuiltinFunction,
        args: Vec<ExprRef>,
    ) -> Vec<(State, Sym)> {
        match func {
            // Diverges: nothing after it on this path runs.
            BuiltinFunction::Panic => {
                self.eval_seq(st, &args);
                Vec::new()
            }
            BuiltinFunction::Assert => {
                let Some(cond) = args.first().copied() else { return vec![(st, Sym::Unknown)] };
                let argument_check = self.argument_checks.contains(&site);
                let saved_mode = self.mode;
                self.mode = self.proof_mode(cond);
                let out = self
                    .eval(st, &cond)
                    .into_iter()
                    .map(|(mut s, v)| {
                        match &v {
                            Sym::Bool(..) if argument_check => s.assume_bool(&v, true),
                            _ => self.obligate_bool(&mut s, site, GoalKind::Assert, &v),
                        }
                        (s, Sym::Unknown)
                    })
                    .collect();
                self.mode = saved_mode;
                out
            }
            BuiltinFunction::LoopInvariant => {
                let Some(cond) = args.first().copied() else { return vec![(st, Sym::Unknown)] };
                let kind = self.invariant_kind;
                self.eval(st, &cond)
                    .into_iter()
                    .map(|(mut s, v)| {
                        self.obligate_bool(&mut s, site, kind, &v);
                        (s, Sym::Bool(Rc::from("true"), Some(IntTerm::plain("true"))))
                    })
                    .collect()
            }
            _ => self.eval_seq(st, &args).into_iter().map(|(s, _)| (s, Sym::Unknown)).collect(),
        }
    }

    fn eval_block(&mut self, st: State, stmts: &[StmtRef]) -> Vec<(State, Sym)> {
        let mut st = st;
        st.scopes.push(HashMap::default());
        let mut acc = vec![(st, Sym::Unknown)];
        for s in stmts {
            let mut next = Vec::new();
            for (state, _) in acc {
                next.extend(self.exec_stmt(state, s));
            }
            acc = self.cap(next);
        }
        for (s, _) in &mut acc {
            s.scopes.pop();
        }
        acc
    }

    /// The block the parser makes of `assert(c, m) by { P }`
    /// (VERIFY_PROOF_CONTROL §4): `{ { P }  assert(__proof_assert_by(c), m) }`.
    /// `(P, the assert, c)`.
    fn assert_by(&self, stmts: &[StmtRef]) -> Option<(ExprRef, ExprRef, ExprRef)> {
        let [p, a] = stmts else { return None };
        let Some(Stmt::Expression(proof)) = self.stmt(p) else { return None };
        let Some(Stmt::Expression(check)) = self.stmt(a) else { return None };
        let Some(Expr::BuiltinCall(BuiltinFunction::Assert, args)) = self.expr(check) else { return None };
        let Some(Expr::Call(f, inner)) = args.first().and_then(|c| self.expr(c)) else { return None };
        if self.name_of(*f) != frontend::ast::PROOF_ASSERT_BY {
            return None;
        }
        let cond = match self.expr(inner) {
            Some(Expr::ExprList(v)) if v.len() == 1 => v[0],
            _ => *inner,
        };
        Some((*proof, *check, cond))
    }

    /// `assert(c, m) by { P }`: P runs from here (its goals are goals),
    /// `c` is the goal after every way through P, and the rest of the
    /// function goes on from the state before P -- with what P writes
    /// unknown -- knowing `c` and nothing else of P.
    fn eval_assert_by(&mut self, st: State, proof: ExprRef, check: ExprRef, cond: ExprRef) -> Vec<(State, Sym)> {
        for (end, _) in self.eval(st.clone(), &proof) {
            self.eval(end, &check);
        }
        let mut after = st;
        let written = self.written_names(&[proof]);
        self.havoc(&mut after, &written);
        self.eval_quiet(after, &cond)
            .into_iter()
            .map(|(mut s, v)| {
                s.assume_bool(&v, true);
                (s, Sym::Unknown)
            })
            .collect()
    }

    /// The block the parser makes of `forall i in lo..hi { body }`
    /// (SMT §12): `(universal, var, lo, hi, body)`.
    fn quantifier(&self, stmts: &[StmtRef]) -> Option<(bool, DefaultSymbol, ExprRef, ExprRef, ExprRef)> {
        let [decl, lp, _] = stmts else { return None };
        let Some(Stmt::Var(flag, _, _)) = self.stmt(decl) else { return None };
        let name = self.name_of(*flag);
        let universal = if name.starts_with("__forall_") {
            true
        } else if name.starts_with("__exists_") {
            false
        } else {
            return None;
        };
        let Some(Stmt::For(None, var, lo, hi, loop_body)) = self.stmt(lp) else { return None };
        let Some(Expr::Block(inner)) = self.expr(loop_body) else { return None };
        let [test] = inner.as_slice() else { return None };
        let Some(Stmt::Expression(test)) = self.stmt(test) else { return None };
        let Some(Expr::IfElifElse(body, ..)) = self.expr(test) else { return None };
        Some((universal, *var, *lo, *hi, *body))
    }

    /// A quantifier's value as an SMT quantifier. The loop the parser
    /// wrote is still run for its goals (a trap in the body is a trap),
    /// but its value would be unknown after the loop.
    fn eval_quantifier(
        &mut self,
        st: State,
        stmts: &[StmtRef],
        (universal, var, lo, hi, body): (bool, DefaultSymbol, ExprRef, ExprRef, ExprRef),
    ) -> Vec<(State, Sym)> {
        if self.collecting {
            self.eval_block(st.clone(), stmts);
        }
        let mut out = Vec::new();
        for (s, vals) in self.eval_seq(st, &[lo, hi]) {
            let (Sym::Int { w, signed, t: lo_t, .. }, Sym::Int { t: hi_t, .. }) = (&vals[0], &vals[1]) else {
                let v = self.fresh_bool();
                out.push((s, v));
                continue;
            };
            let (w, signed) = (*w, *signed);
            let bound = format!("q{}", self.fresh);
            self.fresh += 1;
            let mut inner = s.clone();
            inner.scopes.push(HashMap::default());
            inner.declare(var, Sym::Int { w, signed, t: Rc::from(bound.as_str()), n: None });
            let before = self.fresh;
            let results = self.eval_quiet(inner, &body);
            // A fresh value made inside the body would be one value for
            // every `i`; the quantifier cannot be read from it.
            let term = match results.as_slice() {
                [(_, Sym::Bool(t, _))] if self.fresh == before => {
                    let (le, lt) = if signed { ("bvsle", "bvslt") } else { ("bvule", "bvult") };
                    let range = format!("(and ({le} {lo_t} {bound}) ({lt} {bound} {hi_t}))");
                    Some(if universal {
                        format!("(forall (({bound} (_ BitVec {w}))) (=> {range} {t}))")
                    } else {
                        format!("(exists (({bound} (_ BitVec {w}))) (and {range} {t}))")
                    })
                }
                _ => None,
            };
            // No integer twin: the stage drops facts it cannot read.
            let v = match term {
                Some(t) => bv_bool(t),
                None => self.fresh_bool(),
            };
            out.push((s, v));
        }
        out
    }

    fn eval_if(&mut self, st: State, branches: &[(ExprRef, ExprRef)], els: ExprRef) -> Vec<(State, Sym)> {
        let Some(((cond, body), rest)) = branches.split_first() else {
            return self.eval(st, &els);
        };
        let mut out = Vec::new();
        for (s, c) in self.eval(st, cond) {
            let mut taken = s.clone();
            let mut not_taken = s;
            taken.assume_bool(&c, true);
            not_taken.assume_bool(&c, false);
            out.extend(self.eval(taken, body));
            out.extend(self.eval_if(not_taken, rest, els));
        }
        out
    }

    fn bind_pattern(&mut self, st: &mut State, pattern: &Pattern, value: &Sym) {
        match pattern {
            Pattern::Name(n) => st.declare(*n, value.clone()),
            Pattern::Binding(n, inner) => {
                st.declare(*n, value.clone());
                self.bind_pattern(st, inner, value);
            }
            Pattern::Literal(e) => {
                if let (Sym::Int { w, signed, t, n }, Some(v)) = (value, self.int_literal(e)) {
                    let k = Some(IntTerm::plain(int_lit(int_value(v, *w, *signed))));
                    st.assume2(&format!("(= {t} {})", lit(v, *w)), int_app("=", &[n, &k], None));
                } else if let (Sym::Bool(..), Some(b)) = (value, self.bool_literal(e)) {
                    st.assume_bool(value, b);
                }
            }
            Pattern::Range(lo, hi) => {
                if let (Sym::Int { w, signed, t, n }, Some(lo), Some(hi)) =
                    (value, self.int_literal(lo), self.int_literal(hi))
                {
                    let (le, lt) = if *signed { ("bvsle", "bvslt") } else { ("bvule", "bvult") };
                    let lo_n = Some(IntTerm::plain(int_lit(int_value(lo, *w, *signed))));
                    let hi_n = Some(IntTerm::plain(int_lit(int_value(hi, *w, *signed))));
                    st.assume2(&format!("({le} {} {t})", lit(lo, *w)), int_app("<=", &[&lo_n, n], None));
                    st.assume2(&format!("({lt} {t} {})", lit(hi, *w)), int_app("<", &[n, &hi_n], None));
                }
            }
            // Payload bindings are values the encoder does not track;
            // declaring them unknown keeps an outer name of the same
            // spelling from being read in their place.
            Pattern::EnumVariant(_, _, subs) | Pattern::Tuple(subs) => {
                for p in subs {
                    self.bind_pattern(st, p, &Sym::Unknown);
                }
            }
            Pattern::Struct(_, fields, _) => {
                for (_, p) in fields {
                    self.bind_pattern(st, p, &Sym::Unknown);
                }
            }
            Pattern::Wildcard => {}
        }
    }

    fn int_literal(&self, e: &ExprRef) -> Option<i128> {
        Some(match self.expr(e)? {
            Expr::UInt64(v) => *v as i128,
            Expr::Int64(v) => *v as i128,
            Expr::UInt32(v) => *v as i128,
            Expr::Int32(v) => *v as i128,
            Expr::UInt16(v) => *v as i128,
            Expr::Int16(v) => *v as i128,
            Expr::UInt8(v) => *v as i128,
            Expr::Int8(v) => *v as i128,
            Expr::CharLiteral(v) => *v as i128,
            _ => return None,
        })
    }

    fn bool_literal(&self, e: &ExprRef) -> Option<bool> {
        match self.expr(e)? {
            Expr::True => Some(true),
            Expr::False => Some(false),
            _ => None,
        }
    }

    fn mut_borrowed(&self, args: &[ExprRef]) -> HashSet<DefaultSymbol> {
        let mut out = HashSet::default();
        for a in args {
            if let Some(Expr::Unary(UnaryOp::BorrowMut, inner)) = self.expr(a) {
                if let Some(Expr::Identifier(n)) = self.expr(inner) {
                    out.insert(*n);
                }
            }
        }
        out
    }

    fn index_guard(&mut self, st: &mut State, site: ExprRef, index: &Sym, len: u64) {
        let Sym::Int { w, signed, t, n: ix } = index else { return };
        let (w, signed) = (*w, *signed);
        // A length the index type cannot even hold bounds nothing.
        if w < 64 && len >= (1u64 << (w - signed as u32)) {
            return;
        }
        let n = lit(len as i128, w);
        let len_n = Some(IntTerm::plain(len.to_string()));
        let (cond, cond_int) = if signed {
            // Negative indices count from the end: legal is -len..len.
            let neg = Some(IntTerm::plain(int_lit(-(len as i128))));
            (
                format!("(or (bvslt {t} {}) (bvsge {t} {n}))", lit(-(len as i128), w)),
                int_app("or", &[&int_app("<", &[ix, &neg], None), &int_app(">=", &[ix, &len_n], None)], None),
            )
        } else {
            (format!("(bvuge {t} {n})"), int_app(">=", &[ix, &len_n], None))
        };
        self.obligate(st, site, GoalKind::IndexOutOfBounds, cond, cond_int);
    }

    fn cast(&mut self, v: Sym, ty: &TypeDecl) -> Sym {
        match (v, int_of(ty)) {
            (Sym::Int { w, signed, t, n }, Some((tw, tsigned))) => {
                let t = if tw == w {
                    t.to_string()
                } else if tw > w {
                    let ext = if signed { "sign_extend" } else { "zero_extend" };
                    format!("((_ {ext} {}) {t})", tw - w)
                } else {
                    format!("((_ extract {} 0) {t})", tw - 1)
                };
                // The integer keeps its value when it fits the target;
                // otherwise the cast wraps (`u64 as i64`, `-1 as u8`).
                let n = if tw == w && tsigned == signed {
                    n
                } else {
                    n.map(|n| {
                        let mut nowrap: Vec<Rc<str>> = n.nowrap.to_vec();
                        nowrap.push(in_range(tw, tsigned, &n.term).into());
                        IntTerm { term: n.term, nowrap: Rc::from(nowrap) }
                    })
                };
                Sym::Int { w: tw, signed: tsigned, t: t.into(), n }
            }
            (Sym::Bool(t, n), None) if matches!(ty, TypeDecl::Bool) => Sym::Bool(t, n),
            _ => self.fresh_for_type(ty),
        }
    }

    fn eval_binary(&mut self, st: State, site: ExprRef, op: &Operator, l: ExprRef, r: ExprRef) -> Vec<(State, Sym)> {
        let op = op.clone();
        if matches!(op, Operator::LogicalAnd | Operator::LogicalOr) {
            return self.eval_logical(st, &op, l, r);
        }
        let mut out = Vec::new();
        for (mut s, vals) in self.eval_seq(st, &[l, r]) {
            let v = self.apply(&mut s, site, &op, &vals[0], &vals[1]);
            out.push((s, v));
        }
        out
    }

    /// `&&` / `||` evaluate the right side only on some paths, so a goal
    /// there is guarded by the left side. Split when collecting goals;
    /// read as one formula otherwise.
    fn eval_logical(&mut self, st: State, op: &Operator, l: ExprRef, r: ExprRef) -> Vec<(State, Sym)> {
        let and = matches!(op, Operator::LogicalAnd);
        let word = if and { "and" } else { "or" };
        let mut out = Vec::new();
        for (s, lv) in self.eval(st, &l) {
            let Sym::Bool(lt, ln) = &lv else {
                for (s2, _) in self.eval(s, &r) {
                    let v = self.fresh_bool();
                    out.push((s2, v));
                }
                continue;
            };
            if !self.collecting {
                for (s2, rv) in self.eval(s, &r) {
                    let v = match rv {
                        Sym::Bool(rt, rn) => Sym::Bool(format!("({word} {lt} {rt})").into(), int_app(word, &[ln, &rn], None)),
                        _ => self.fresh_bool(),
                    };
                    out.push((s2, v));
                }
                continue;
            }
            // Short-circuit path: the left side decided.
            let mut short = s.clone();
            short.assume_bool(&lv, !and);
            let decided = if and { "false" } else { "true" };
            out.push((short, Sym::Bool(Rc::from(decided), Some(IntTerm::plain(decided)))));
            // Long path: the right side decides.
            let mut long = s;
            long.assume_bool(&lv, and);
            for (s2, rv) in self.eval(long, &r) {
                let v = match rv {
                    Sym::Bool(..) => rv,
                    _ => self.fresh_bool(),
                };
                out.push((s2, v));
            }
        }
        out
    }

    fn apply(&mut self, st: &mut State, site: ExprRef, op: &Operator, a: &Sym, b: &Sym) -> Sym {
        use Operator::*;
        let comparison = matches!(op, EQ | NE | LT | LE | GT | GE);
        match (a, b) {
            (Sym::Int { w, signed, t: x, n: xn }, Sym::Int { w: w2, t: y, n: yn, signed: s2 }) if w == w2 => {
                let (w, signed) = (*w, *signed);
                // Operands read with different signs have no common
                // integer reading; the stage leaves them out.
                let (xn, yn) = if signed == *s2 { (xn.clone(), yn.clone()) } else { (None, None) };
                let fits = move |r: &str| in_range(w, signed, r);
                let int = |t: String, n: Option<IntTerm>| Sym::Int { w, signed, t: t.into(), n };
                let cmp = |t: String, n: Option<IntTerm>| Sym::Bool(t.into(), n);
                let tag = signed as u8;
                match op {
                    IAdd => int(format!("(bvadd {x} {y})"), int_app("+", &[&xn, &yn], Some(&fits))),
                    IMul => {
                        // A product of two unknowns is nonlinear: an
                        // uninterpreted function, read as `*` only for a
                        // goal asked `by nonlinear_arith` (see `int_query`).
                        let linear = [&xn, &yn].iter().any(|v| v.as_ref().is_some_and(|v| is_int_numeral(&v.term)));
                        let f = if linear { "*".to_string() } else { self.int_uf(&format!("toy_mul_{w}_{tag}"), 2) };
                        int(format!("(bvmul {x} {y})"), int_app(&f, &[&xn, &yn], Some(&fits)))
                    }
                    ISub => {
                        if !signed {
                            let under = int_app("<", &[&xn, &yn], None);
                            self.obligate(st, site, GoalKind::Underflow, format!("(bvult {x} {y})"), under);
                        }
                        int(format!("(bvsub {x} {y})"), int_app("-", &[&xn, &yn], Some(&fits)))
                    }
                    IDiv | IMod => {
                        let zero = Some(IntTerm::plain("0"));
                        let by_zero = int_app("=", &[&yn, &zero], None);
                        self.obligate(st, site, GoalKind::DivByZero, format!("(= {y} {})", lit(0, w)), by_zero);
                        if signed {
                            let min = Some(IntTerm::plain(int_lit(-(1i128 << (w - 1)))));
                            let minus_one = Some(IntTerm::plain("(- 1)"));
                            let overflow =
                                int_app("and", &[&int_app("=", &[&xn, &min], None), &int_app("=", &[&yn, &minus_one], None)], None);
                            self.obligate(
                                st,
                                site,
                                GoalKind::DivOverflow,
                                format!("(and (= {x} {}) (= {y} {}))", signed_min(w), lit(-1, w)),
                                overflow,
                            );
                        }
                        let f = match (op, signed) {
                            (IDiv, false) => "bvudiv",
                            (IDiv, true) => "bvsdiv",
                            (_, false) => "bvurem",
                            (_, true) => "bvsrem",
                        };
                        // Unsigned: SMT's `div` / `mod` agree with
                        // truncation on non-negative operands. Signed
                        // truncation is not SMT's (Euclidean) division.
                        let g = match (op, signed) {
                            (IDiv, false) => "div".to_string(),
                            (_, false) => "mod".to_string(),
                            (IDiv, true) => self.int_uf(&format!("toy_sdiv_{w}"), 2),
                            (_, true) => self.int_uf(&format!("toy_srem_{w}"), 2),
                        };
                        int(format!("({f} {x} {y})"), int_app(&g, &[&xn, &yn], None))
                    }
                    BitwiseAnd | BitwiseOr | BitwiseXor => {
                        let (f, name) = match op {
                            BitwiseAnd => ("bvand", "and"),
                            BitwiseOr => ("bvor", "or"),
                            _ => ("bvxor", "xor"),
                        };
                        let g = self.int_uf(&format!("toy_{name}_{w}_{tag}"), 2);
                        int(format!("({f} {x} {y})"), int_app(&g, &[&xn, &yn], None))
                    }
                    // Wrapping shifts by an amount mod the width; not
                    // modelled.
                    LeftShift | RightShift => self.fresh_int(w, signed),
                    EQ => cmp(format!("(= {x} {y})"), int_app("=", &[&xn, &yn], None)),
                    NE => cmp(format!("(not (= {x} {y}))"), int_not(&int_app("=", &[&xn, &yn], None))),
                    LT => cmp(format!("({} {x} {y})", if signed { "bvslt" } else { "bvult" }), int_app("<", &[&xn, &yn], None)),
                    LE => cmp(format!("({} {x} {y})", if signed { "bvsle" } else { "bvule" }), int_app("<=", &[&xn, &yn], None)),
                    GT => cmp(format!("({} {x} {y})", if signed { "bvsgt" } else { "bvugt" }), int_app(">", &[&xn, &yn], None)),
                    GE => cmp(format!("({} {x} {y})", if signed { "bvsge" } else { "bvuge" }), int_app(">=", &[&xn, &yn], None)),
                    LogicalAnd | LogicalOr => self.fresh_bool(),
                }
            }
            (Sym::Bool(x, xn), Sym::Bool(y, yn)) if matches!(op, EQ | NE) => {
                let eq = format!("(= {x} {y})");
                let eq_n = int_app("=", &[xn, yn], None);
                if matches!(op, EQ) {
                    Sym::Bool(eq.into(), eq_n)
                } else {
                    Sym::Bool(format!("(not {eq})").into(), int_not(&eq_n))
                }
            }
            _ if comparison => self.fresh_bool(),
            // One side unknown: the result has the known side's type,
            // and the trap conditions still apply with the unknown side
            // as a fresh value.
            (Sym::Int { w, signed, .. }, _) | (_, Sym::Int { w, signed, .. }) => {
                let (w, signed) = (*w, *signed);
                let fill = |me: &mut Self, s: &Sym| match s {
                    Sym::Int { .. } => s.clone(),
                    _ => me.fresh_int(w, signed),
                };
                let (a2, b2) = (fill(self, a), fill(self, b));
                self.apply(st, site, op, &a2, &b2)
            }
            _ => Sym::Unknown,
        }
    }

    // ---- solving ------------------------------------------------------

    fn query(
        &self,
        solver: &mut Solver,
        shared: &crate::SharedRunData<'_>,
        function: &Function,
        name: &str,
    ) -> Result<Outcome, String> {
        let mut findings: Vec<Finding> = Vec::new();
        let (mut proved, mut unknown, mut unconfirmed) = (0, 0, 0);
        // Per goal: refuted, or the first reason it fell short.
        let mut refuted: HashSet<(ExprRef, GoalKind)> = HashSet::default();
        let mut short: HashMap<(ExprRef, GoalKind), &'static str> = HashMap::default();
        let mut order: Vec<(ExprRef, GoalKind)> = Vec::new();
        // Per goal: how it was asked, and the stages that proved its paths.
        let mut modes: HashMap<(ExprRef, GoalKind), ProofMode> = HashMap::default();
        let mut stages: HashMap<(ExprRef, GoalKind), Vec<&'static str>> = HashMap::default();
        let int_stage = std::env::var("TOY_VERIFY_INT_STAGE").map(|v| v != "0").unwrap_or(true);
        let function_rc = self
            .program
            .function
            .iter()
            .find(|f| std::ptr::eq(f.as_ref(), function))
            .cloned()
            .ok_or("internal error: function not in program")?;

        solver.push()?;
        for d in &self.decls {
            solver.send(d)?;
        }
        for ob in &self.obligations {
            let key = (ob.site, ob.kind);
            if !order.contains(&key) {
                order.push(key);
            }
            if ob.mode != ProofMode::Default {
                modes.insert(key, ob.mode);
            }
            if refuted.contains(&key) {
                continue;
            }
            let Some(cond) = &ob.cond else {
                short.entry(key).or_insert("the condition could not be encoded");
                continue;
            };
            // VERIFY_PROOF_CONTROL §2: over the integers first. Only an
            // `unsat` counts; anything else leaves no trace and falls
            // through to the bit-vector query, which alone builds
            // counterexamples.
            if int_stage && ob.mode != ProofMode::BitVector {
                if let Some(stage) = self.int_query(solver, ob)? {
                    proved += 1;
                    stages.entry(key).or_default().push(stage);
                    continue;
                }
            }
            solver.push()?;
            for c in &ob.pc {
                solver.send(&format!("(assert {})", c.bv))?;
            }
            solver.send(&format!("(assert {cond})"))?;
            for attempt in 0..MODELS_PER_GOAL {
                match solver.check_sat()? {
                    SatResult::Unsat => {
                        if attempt == 0 {
                            proved += 1;
                            stages.entry(key).or_default().push("bit_vector");
                        }
                        break;
                    }
                    SatResult::Unknown => {
                        unknown += 1;
                        short.entry(key).or_insert("the solver gave up");
                        break;
                    }
                    SatResult::Sat => {}
                }
                let mut names = self.params.clone();
                names.extend(ob.draws.iter().map(|d| d.term.to_string()));
                let model = solver.get_values(&names)?;
                let Some(args) = self.args_from_model(function, &model) else {
                    unconfirmed += 1;
                    short.entry(key).or_insert("a candidate input could not be built");
                    break;
                };
                let draws = draw_values(&ob.draws, &model);
                match self.replay(shared, &function_rc, &args, ob, &draws) {
                    Some((message, at)) => {
                        refuted.insert(key);
                        findings.push(Finding {
                            function: name.to_string(),
                            kind: ob.kind,
                            site: self.program.location_pool.get_expr_location(&ob.site).copied(),
                            at,
                            inputs: function
                                .parameter
                                .iter()
                                .zip(&args)
                                .map(|((p, _), v)| {
                                    (self.interner.resolve(*p).unwrap_or("?").to_string(), render(v))
                                })
                                .chain(ob.draws.iter().zip(&draws).enumerate().map(|(i, (d, v))| {
                                    let name = match d.name {
                                        Some(n) => self.interner.resolve(n).unwrap_or("?").to_string(),
                                        None => format!("any #{}", i + 1),
                                    };
                                    (name, render(v))
                                }))
                                .collect(),
                            message,
                        });
                        break;
                    }
                    None => {
                        unconfirmed += 1;
                        short.entry(key).or_insert(match ob.kind {
                            GoalKind::InvariantKept => {
                                "not inductive: an iteration from some state the invariant allows breaks it (strengthen the invariant)"
                            }
                            _ if self.used_contract => "a counterexample exists, but running its inputs did not fail: a fact is missing (a loop invariant too weak, or a callee read from its `ensures` says too little: strengthen it, or `--inline` to follow its body)",
                            _ => "a counterexample exists, but running its inputs did not fail: a fact is missing (a loop invariant too weak, or a callee's result the encoder does not know)",
                        });
                        // Ask for a different input next time.
                        let block: Vec<String> =
                            model.iter().map(|(n, v)| format!("(= {n} {v})")).collect();
                        if block.is_empty() {
                            break;
                        }
                        solver.send(&format!("(assert (not (and {})))", block.join(" ")))?;
                    }
                }
            }
            solver.pop()?;
        }
        solver.pop()?;
        if let Some(t) = solver.transcript() {
            eprintln!("--- SMT transcript after `{name}` ---\n{t}");
        }
        let goals = order
            .into_iter()
            .map(|key| {
                let status = if refuted.contains(&key) {
                    GoalStatus::Refuted
                } else if let Some(reason) = short.get(&key) {
                    GoalStatus::Unproved(reason)
                } else if self.truncated {
                    GoalStatus::Unproved("some paths were not explored (budget)")
                } else {
                    GoalStatus::Proved
                };
                // The stage that proved the goal: the bit-vector one if
                // any path needed it.
                let proved_by = match status {
                    GoalStatus::Proved => stages.get(&key).map(|v| {
                        if v.contains(&"bit_vector") {
                            "bit_vector"
                        } else if v.contains(&"nonlinear_arith") {
                            "nonlinear_arith"
                        } else {
                            "int"
                        }
                    }),
                    _ => None,
                };
                Goal {
                    kind: key.1,
                    site: self.program.location_pool.get_expr_location(&key.0).copied(),
                    status,
                    mode: modes.get(&key).copied().unwrap_or(ProofMode::Default),
                    proved_by,
                }
            })
            .collect();
        Ok(Outcome {
            status: FunctionStatus::Analyzed {
                sites: self.obligations.len(),
                proved,
                unknown,
                unconfirmed,
                truncated: self.truncated,
                goals,
            },
            findings,
        })
    }

    /// VERIFY_PROOF_CONTROL §2.3: whether `ob` holds on every input,
    /// asked over the integers. The facts nest in program order -- a
    /// fact is assumed, its no-wrap conditions are claimed -- so the
    /// query is valid only when no operation on the path wraps and the
    /// goal holds:
    ///
    ///   W(f1) ∧ (P(f1) ⇒ (W(f2) ∧ (P(f2) ⇒ ... (W(g) ∧ ¬g))))
    ///
    /// `Some(stage)` when the negation is unsat.
    fn int_query(&self, solver: &mut Solver, ob: &Obligation) -> Result<Option<&'static str>, String> {
        let Some(g) = &ob.cond_int else { return Ok(None) };
        let conj = |w: &[Rc<str>], inner: String| -> String {
            if w.is_empty() { inner } else { format!("(and {} {inner})", w.join(" ")) }
        };
        let mut acc = conj(&g.nowrap, format!("(not {})", g.term));
        for f in ob.pc.iter().rev() {
            let Some(n) = &f.int else { continue };
            acc = conj(&n.nowrap, format!("(=> {} {acc})", n.term));
        }
        let nonlinear = ob.mode == ProofMode::NonlinearArith;
        if nonlinear {
            // Products are real multiplication for this goal.
            for name in &self.ufs {
                if name.starts_with("toy_mul_") {
                    acc = acc.replace(&format!("({name} "), "(* ");
                }
            }
        }
        let query = format!("(assert (not {acc}))");
        // Only the integer constants and functions the query names: a
        // function's exploration declares tens of thousands.
        let mut used: Vec<&String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::default();
        for token in query.split(|c: char| c == '(' || c == ')' || c.is_whitespace()) {
            if let Some(d) = self.int_decls.get(token) {
                if seen.insert(token) {
                    used.push(d);
                }
            }
        }
        solver.push()?;
        for d in &used {
            solver.send(d)?;
        }
        solver.send(&query)?;
        let answer = solver.check_sat()?;
        solver.pop()?;
        let stage = if nonlinear { "nonlinear_arith" } else { "int" };
        match answer {
            SatResult::Unsat => Ok(Some(stage)),
            // Inside `push`, z3 skips preprocessing that a fresh process
            // runs; a nonlinear goal gets one more try there.
            SatResult::Unknown if nonlinear => {
                let Some(path) = solver::locate() else { return Ok(None) };
                let mut one = Solver::spawn(&path, solver::DEFAULT_RLIMIT)?;
                for d in self.decls.iter().chain(used.iter().copied()) {
                    one.send(d)?;
                }
                one.send(&query)?;
                Ok((one.check_sat()? == SatResult::Unsat).then_some(stage))
            }
            _ => Ok(None),
        }
    }

    fn args_from_model(&self, function: &Function, model: &[(String, String)]) -> Option<Vec<Value>> {
        let mut args = Vec::new();
        for (i, (_, ty)) in function.parameter.iter().enumerate() {
            let raw = &model.iter().find(|(n, _)| *n == self.params[i])?.1;
            let v = if matches!(ty, TypeDecl::Bool) {
                Value::Bool(raw.trim() == "true")
            } else {
                let bits = solver::parse_bv(raw)?;
                match ty {
                    TypeDecl::UInt64 => Value::UInt64(bits as u64),
                    TypeDecl::Int64 => Value::Int64(bits as u64 as i64),
                    TypeDecl::UInt32 => Value::UInt32(bits as u32),
                    TypeDecl::Int32 => Value::Int32(bits as u32 as i32),
                    TypeDecl::UInt16 => Value::UInt16(bits as u16),
                    TypeDecl::Int16 => Value::Int16(bits as u16 as i16),
                    TypeDecl::UInt8 => Value::UInt8(bits as u8),
                    TypeDecl::Int8 => Value::Int8(bits as u8 as i8),
                    _ => return None,
                }
            };
            args.push(v);
        }
        Some(args)
    }

    /// Run the candidate on the tree-walker (the oracle). `Some` only
    /// when it failed the way the goal says it can.
    fn replay(
        &self,
        shared: &crate::SharedRunData<'_>,
        function: &Rc<Function>,
        args: &[Value],
        ob: &Obligation,
        draws: &[Value],
    ) -> Option<(String, Option<SourceLocation>)> {
        // Each `any()` takes the value, then a 7 ("the value itself",
        // `core/std/testing.t`).
        let queue: Vec<u64> = draws.iter().flat_map(|v| [raw_bits(v), 7]).collect();
        crate::evaluation::extern_io::set_random_replay(queue);
        let outcome = crate::execute_function_with_values_shared(
            shared,
            self.interner,
            function.clone(),
            args,
            Some(REPLAY_STEP_BUDGET),
        );
        crate::evaluation::extern_io::set_random_replay(Vec::new());
        let site = self.program.location_pool.get_expr_location(&ob.site);
        let same_place = |at: &Option<SourceLocation>| match (at, site) {
            (Some(a), Some(b)) => a.line == b.line && a.column == b.column,
            _ => false,
        };
        match (outcome, ob.kind) {
            (Err(InterpreterError::Panic { message, location, .. }), kind)
                if !kind.is_contract() && is_trap_message(&message) =>
            {
                Some((message, location))
            }
            (Err(InterpreterError::Panic { message, location, .. }), GoalKind::Assert)
                if same_place(&location) =>
            {
                Some((message, location))
            }
            (
                Err(InterpreterError::Panic { message, location, .. }),
                GoalKind::InvariantEntry | GoalKind::InvariantKept,
            ) if message == compiler_ir::LOOP_INVARIANT_VIOLATION && same_place(&location) => {
                Some((message, location))
            }
            (Err(InterpreterError::ContractViolation(v)), GoalKind::CallRequires(callee))
                if v.kind == "requires" && v.function == self.name_of(callee) =>
            {
                let location = v.location;
                Some((InterpreterError::ContractViolation(v).to_string(), location))
            }
            (Err(InterpreterError::ContractViolation(v)), GoalKind::Ensures(k))
                if v.kind == "ensures" && v.clause_index == k =>
            {
                let location = v.location;
                Some((InterpreterError::ContractViolation(v).to_string(), location))
            }
            _ => None,
        }
    }
}

/// The model's value for each draw, as the toylang value it stands for.
fn draw_values(draws: &[Draw], model: &[(String, String)]) -> Vec<Value> {
    draws
        .iter()
        .map(|d| {
            let raw = model.iter().find(|(n, _)| **n == *d.term).map(|(_, v)| v.as_str()).unwrap_or("#x0");
            if matches!(d.ty, TypeDecl::Bool) {
                return Value::Bool(raw.trim() == "true");
            }
            let bits = solver::parse_bv(raw).unwrap_or(0);
            match d.ty {
                TypeDecl::UInt64 => Value::UInt64(bits as u64),
                TypeDecl::Int64 => Value::Int64(bits as u64 as i64),
                TypeDecl::UInt32 => Value::UInt32(bits as u32),
                TypeDecl::Int32 => Value::Int32(bits as u32 as i32),
                TypeDecl::UInt16 => Value::UInt16(bits as u16),
                TypeDecl::Int16 => Value::Int16(bits as u16 as i16),
                TypeDecl::UInt8 => Value::UInt8(bits as u8),
                _ => Value::Int8(bits as u8 as i8),
            }
        })
        .collect()
}

/// What `random()` must return for `__verify_any_*` to produce `v`
/// (it truncates with `as`).
fn raw_bits(v: &Value) -> u64 {
    match v {
        Value::Bool(b) => *b as u64,
        Value::UInt64(x) => *x,
        Value::Int64(x) => *x as u64,
        Value::UInt32(x) => *x as u64,
        Value::Int32(x) => *x as u32 as u64,
        Value::UInt16(x) => *x as u64,
        Value::Int16(x) => *x as u16 as u64,
        Value::UInt8(x) => *x as u64,
        Value::Int8(x) => *x as u8 as u64,
        _ => 0,
    }
}

/// Expressions a statement holds.
fn stmt_children(stmt: &Stmt, out: &mut Vec<ExprRef>) {
    match stmt {
        Stmt::Expression(e) | Stmt::Val(_, _, e) | Stmt::Var(_, _, Some(e)) | Stmt::Return(Some(e)) => out.push(*e),
        Stmt::For(_, _, a, b, c) => out.extend([*a, *b, *c]),
        Stmt::While(_, a, b) => out.extend([*a, *b]),
        _ => {}
    }
}

fn render(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::UInt64(x) => format!("{x}u64"),
        Value::Int64(x) => format!("{x}i64"),
        Value::UInt32(x) => format!("{x}u32"),
        Value::Int32(x) => format!("{x}i32"),
        Value::UInt16(x) => format!("{x}u16"),
        Value::Int16(x) => format!("{x}i16"),
        Value::UInt8(x) => format!("{x}u8"),
        Value::Int8(x) => format!("{x}i8"),
        _ => "?".to_string(),
    }
}

// ---- reporting ------------------------------------------------------

fn place(program: &File, loc: &SourceLocation) -> serde_json::Value {
    let map = &program.source_map;
    let loc = if loc.line == 0 {
        map.location(loc.file, loc.offset as usize, loc.end_offset as usize).unwrap_or(*loc)
    } else {
        *loc
    };
    serde_json::json!({
        "file": map.path(loc.file).unwrap_or("?"),
        "line": loc.line,
        "column": loc.column,
    })
}

fn place_text(program: &File, loc: Option<&SourceLocation>) -> String {
    loc.map(|l| {
        let p = place(program, l);
        format!("{}:{}:{}", p["file"].as_str().unwrap_or("?"), p["line"], p["column"])
    })
    .unwrap_or_else(|| "?".to_string())
}

impl VerifyReport {
    pub fn to_json(&self, program: &File) -> serde_json::Value {
        let findings: Vec<serde_json::Value> = self
            .findings
            .iter()
            .map(|f| {
                let site = f.site.as_ref().or(f.at.as_ref()).map(|l| place(program, l));
                serde_json::json!({
                    "code": frontend::diagnostic::codes::TRAP_REACHABLE,
                    "severity": "warning",
                    "function": f.function,
                    "kind": f.kind.slug(),
                    "goal": f.kind.name(),
                    "at": site,
                    "stopped_at": f.at.as_ref().map(|l| place(program, l)),
                    "inputs": f.inputs.iter().map(|(n, v)| serde_json::json!({"name": n, "value": v})).collect::<Vec<_>>(),
                    "message": f.message,
                })
            })
            .collect();
        let functions: Vec<serde_json::Value> = self
            .functions
            .iter()
            .map(|r| match &r.status {
                FunctionStatus::Analyzed { sites, proved, unknown, unconfirmed, truncated, goals } => {
                    let goals: Vec<serde_json::Value> = goals
                        .iter()
                        .map(|g| {
                            let (status, reason) = match g.status {
                                GoalStatus::Proved => ("proved", None),
                                GoalStatus::Refuted => ("refuted", None),
                                GoalStatus::Unproved(r) => ("unproved", Some(r)),
                            };
                            let mut doc = serde_json::json!({
                                "kind": g.kind.slug(),
                                "goal": g.kind.name(),
                                "at": g.site.as_ref().map(|l| place(program, l)),
                                "status": status,
                                "reason": reason,
                            });
                            if let Some(by) = g.proved_by {
                                doc["proved_by"] = serde_json::json!(by);
                            }
                            if let Some(mode) = g.mode.slug() {
                                doc["mode"] = serde_json::json!(mode);
                            }
                            doc
                        })
                        .collect();
                    serde_json::json!({
                        "function": r.function, "status": "analyzed", "sites": sites, "proved": proved,
                        "unknown": unknown, "unconfirmed": unconfirmed, "truncated": truncated,
                        "goals": goals,
                    })
                }
                FunctionStatus::Skipped(reason) => serde_json::json!({
                    "function": r.function, "status": "skipped", "reason": reason,
                }),
            })
            .collect();
        serde_json::json!({
            "solver": self.solver,
            "findings": findings,
            "functions": functions,
        })
    }

    /// One line per failure (`file:line:col: warning E0051 ...`) and one
    /// per contract the user wrote, proved or not ([`summary`] ends it).
    pub fn to_text(&self, program: &File) -> String {
        let mut out = String::new();
        for f in &self.findings {
            let inputs: Vec<String> = f.inputs.iter().map(|(n, v)| format!("{n} = {v}")).collect();
            out.push_str(&format!(
                "{}: warning {}: `{}` fails: {} when {}\n    replayed: {}\n",
                place_text(program, f.site.as_ref().or(f.at.as_ref())),
                frontend::diagnostic::codes::TRAP_REACHABLE,
                f.function,
                f.kind.name(),
                inputs.join(", "),
                f.message,
            ));
        }
        for r in &self.functions {
            let FunctionStatus::Analyzed { goals, .. } = &r.status else { continue };
            for g in goals.iter().filter(|g| g.kind.is_contract()) {
                let at = place_text(program, g.site.as_ref());
                match g.status {
                    GoalStatus::Proved => {
                        out.push_str(&format!("{at}: proved: {} of `{}`\n", g.kind.name(), r.function));
                    }
                    GoalStatus::Unproved(reason) => {
                        out.push_str(&format!(
                            "{at}: not proved: {} of `{}`: {reason}\n",
                            g.kind.name(),
                            r.function
                        ));
                    }
                    GoalStatus::Refuted => {}
                }
            }
        }
        out
    }
}

/// The last line of `toy verify`'s text report, over every program it
/// looked at (the entry and each `tests/*.t`).
pub fn summary(reports: &[VerifyReport]) -> String {
    let (mut analyzed, mut skipped, mut found, mut proved, mut unproved) = (0, 0, 0, 0, 0);
    for r in reports {
        found += r.findings.len();
        for f in &r.functions {
            match &f.status {
                FunctionStatus::Analyzed { goals, .. } => {
                    analyzed += 1;
                    for g in goals.iter().filter(|g| g.kind.is_contract()) {
                        match g.status {
                            GoalStatus::Proved => proved += 1,
                            GoalStatus::Unproved(_) => unproved += 1,
                            GoalStatus::Refuted => {}
                        }
                    }
                }
                FunctionStatus::Skipped(_) => skipped += 1,
            }
        }
    }
    let solver = reports.first().map(|r| r.solver.as_str()).unwrap_or("no solver run");
    format!(
        "toy verify: {analyzed} function(s) analyzed, {skipped} skipped; {found} failure(s) found, \
         {proved} contract(s) proved, {unproved} not proved ({solver})\n"
    )
}
