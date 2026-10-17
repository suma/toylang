//! SMT §10.3: find inputs that make a function trap (`toy verify`).
//!
//! A free function whose parameters are all integers or `bool` is run
//! symbolically: each path through the body carries a path condition,
//! and at every RUNTIME-TRAP site (unsigned subtraction, integer `/` and
//! `%`, signed `MIN / -1`, a fixed-size array index) the condition under
//! which that site traps becomes a query for the solver. A `sat` answer
//! is a candidate input; it is **replayed on the tree-walker** and only
//! reported when the run really stops with a trap
//! (`design-docs/SMT.md` §5). So the encoder may over-approximate —
//! anything it does not model becomes an unknown value — and the
//! report still contains only inputs that were seen to fail.
//!
//! What the encoder does not model, and therefore treats as an
//! arbitrary value of the right type: calls (their results), loops
//! (every name the loop may write is forgotten after it, and the body
//! is explored once with those names unknown), shifts, fields, floats,
//! and anything that is not an integer, `bool` or fixed-size array.
//! Those cost precision (a missed trap, or a candidate the replay
//! rejects), never a wrong report.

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
/// Dropping is safe: it only means some traps are not looked for.
const MAX_PATHS: usize = 64;
/// Trap queries per function.
const MAX_OBLIGATIONS: usize = 256;
/// Candidate inputs tried per trap site before giving up on it.
const MODELS_PER_SITE: usize = 3;
/// Loop iterations a replay may run (same budget as `--check`).
const REPLAY_STEP_BUDGET: u64 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrapKind {
    Underflow,
    DivByZero,
    DivOverflow,
    IndexOutOfBounds,
}

impl TrapKind {
    pub fn name(self) -> &'static str {
        match self {
            TrapKind::Underflow => "unsigned subtraction underflow",
            TrapKind::DivByZero => "integer division by zero",
            TrapKind::DivOverflow => "signed division overflow (MIN / -1)",
            TrapKind::IndexOutOfBounds => "array index out of bounds",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            TrapKind::Underflow => "underflow",
            TrapKind::DivByZero => "div_by_zero",
            TrapKind::DivOverflow => "div_overflow",
            TrapKind::IndexOutOfBounds => "index_out_of_bounds",
        }
    }
}

/// The messages the engines stop with for a RUNTIME-TRAP. A replay
/// that stops with anything else (a user `panic`, a failed `assert`)
/// did not reach the trap the solver aimed at.
fn is_trap_message(message: &str) -> bool {
    message.contains("subtraction underflowed")
        || message.starts_with("integer division by zero")
        || message.starts_with("integer division overflowed")
        || message.starts_with("array index out of bounds")
}

/// One confirmed trap.
#[derive(Debug, Clone)]
pub struct Finding {
    pub function: String,
    pub kind: TrapKind,
    /// The site the solver aimed at.
    pub site: Option<SourceLocation>,
    /// Where the replay stopped (normally the same place).
    pub at: Option<SourceLocation>,
    /// `(parameter, value)` in declaration order.
    pub inputs: Vec<(String, String)>,
    /// The runtime message from the replay.
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum FunctionStatus {
    Analyzed {
        /// Trap sites looked at (after path splitting, per path).
        sites: usize,
        /// Paths the solver proved cannot trap.
        proved: usize,
        /// Queries the solver gave up on.
        unknown: usize,
        /// Candidates the replay did not confirm.
        unconfirmed: usize,
        /// Some paths or sites were dropped by the budgets.
        truncated: bool,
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

/// Analyse every function `select` accepts (it gets the function and
/// the path of the file it is written in).
pub fn verify_program(
    program: &File,
    interner: &mut DefaultStringInterner,
    solver_path: &std::path::PathBuf,
    select: &dyn Fn(&Function, &str) -> bool,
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

    let mut functions = Vec::new();
    let mut findings = Vec::new();
    for function in &program.function {
        let name = interner.resolve(function.name).unwrap_or("?").to_string();
        if name.starts_with("__test_") || function.is_extern {
            continue;
        }
        let file = program
            .location_pool
            .get_stmt_location(&function.code)
            .and_then(|l| program.source_map.path(l.file))
            .unwrap_or("");
        if !select(function, file) {
            continue;
        }
        let status = match skip_reason(function) {
            Some(reason) => FunctionStatus::Skipped(reason),
            None => {
                let mut engine = Engine::new(program, interner, &fn_returns);
                engine.explore(function);
                let outcome = engine.query(&mut solver, &shared, function, &name)?;
                findings.extend(outcome.findings);
                outcome.status
            }
        };
        functions.push(FunctionResult { function: name, status });
    }
    Ok(VerifyReport { solver: solver_version, functions, findings })
}

fn skip_reason(function: &Function) -> Option<String> {
    if !function.generic_params.is_empty() {
        return Some("generic".to_string());
    }
    if function.parameter.is_empty() {
        return Some("no parameters: the inputs are fixed, so a trap shows on the first run".to_string());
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

/// A symbolic value: an SMT term with the toylang type it stands for.
#[derive(Clone, Debug)]
enum Sym {
    Int { w: u32, signed: bool, t: Rc<str> },
    Bool(Rc<str>),
    /// A fixed-size array; the elements are not tracked.
    Array { len: u64, elem: Rc<TypeDecl> },
    Unknown,
}

fn lit(value: i128, w: u32) -> String {
    let mask: u128 = if w >= 128 { u128::MAX } else { (1u128 << w) - 1 };
    format!("(_ bv{} {w})", (value as u128) & mask)
}

fn signed_min(w: u32) -> String {
    format!("(_ bv{} {w})", 1u128 << (w - 1))
}

#[derive(Clone)]
struct State {
    pc: Vec<Rc<str>>,
    scopes: Vec<HashMap<DefaultSymbol, Sym>>,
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

    fn assume(&mut self, term: &str) {
        self.pc.push(Rc::from(term));
    }
}

struct Obligation {
    site: ExprRef,
    kind: TrapKind,
    pc: Vec<Rc<str>>,
    cond: String,
}

struct Outcome {
    status: FunctionStatus,
    findings: Vec<Finding>,
}

struct Engine<'a> {
    program: &'a File,
    interner: &'a DefaultStringInterner,
    fn_returns: &'a HashMap<DefaultSymbol, TypeDecl>,
    decls: Vec<String>,
    fresh: u32,
    obligations: Vec<Obligation>,
    truncated: bool,
    /// False while evaluating `requires`: a clause is read for what it
    /// assumes, not searched for traps, and `&&` does not split.
    collecting: bool,
    /// Parameter names in the solver (`p0`, `p1`, ...).
    params: Vec<String>,
}

impl<'a> Engine<'a> {
    fn new(
        program: &'a File,
        interner: &'a DefaultStringInterner,
        fn_returns: &'a HashMap<DefaultSymbol, TypeDecl>,
    ) -> Self {
        Engine {
            program,
            interner,
            fn_returns,
            decls: Vec::new(),
            fresh: 0,
            obligations: Vec::new(),
            truncated: false,
            collecting: true,
            params: Vec::new(),
        }
    }

    // ---- fresh values -------------------------------------------------

    fn fresh_int(&mut self, w: u32, signed: bool) -> Sym {
        let n = format!("u{}", self.fresh);
        self.fresh += 1;
        self.decls.push(format!("(declare-const {n} (_ BitVec {w}))"));
        Sym::Int { w, signed, t: Rc::from(n.as_str()) }
    }

    fn fresh_bool(&mut self) -> Sym {
        let n = format!("u{}", self.fresh);
        self.fresh += 1;
        self.decls.push(format!("(declare-const {n} Bool)"));
        Sym::Bool(Rc::from(n.as_str()))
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
            Sym::Bool(_) => self.fresh_bool(),
            other => other.clone(),
        }
    }

    fn expr(&self, e: &ExprRef) -> Option<&'a Expr> {
        self.program.expression.get_ref(e)
    }

    fn stmt(&self, s: &StmtRef) -> Option<&'a Stmt> {
        self.program.statement.get_ref(s)
    }

    fn obligate(&mut self, st: &mut State, site: ExprRef, kind: TrapKind, cond: String) {
        if self.collecting {
            if self.obligations.len() < MAX_OBLIGATIONS {
                self.obligations.push(Obligation { site, kind, pc: st.pc.clone(), cond: cond.clone() });
            } else {
                self.truncated = true;
            }
        }
        // Past this point the program did not trap.
        st.assume(&format!("(not {cond})"));
    }

    fn cap<T>(&mut self, mut v: Vec<T>) -> Vec<T> {
        if v.len() > MAX_PATHS {
            v.truncate(MAX_PATHS);
            self.truncated = true;
        }
        v
    }

    // ---- entry --------------------------------------------------------

    fn explore(&mut self, function: &Function) {
        let mut st = State { pc: Vec::new(), scopes: vec![HashMap::default()] };
        for (i, (name, ty)) in function.parameter.iter().enumerate() {
            let p = format!("p{i}");
            let value = if let Some((w, signed)) = int_of(ty) {
                self.decls.push(format!("(declare-const {p} (_ BitVec {w}))"));
                Sym::Int { w, signed, t: Rc::from(p.as_str()) }
            } else {
                self.decls.push(format!("(declare-const {p} Bool)"));
                Sym::Bool(Rc::from(p.as_str()))
            };
            self.params.push(p);
            st.declare(*name, value);
        }
        // `requires` is what the caller promised: an input that breaks
        // it is not a counterexample (the replay would discard it too).
        self.collecting = false;
        for clause in &function.requires {
            let results = self.eval(st.clone(), clause);
            if let [(_, Sym::Bool(t))] = results.as_slice() {
                st.assume(t);
            }
        }
        self.collecting = true;
        let body = function.code;
        self.exec_stmt(st, &body);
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
                let out = self.eval(st, e);
                out.into_iter()
                    .map(|(mut s, v)| {
                        let v = match (&v, &ann) {
                            (Sym::Unknown, Some(ty)) => self.fresh_for_type(ty),
                            _ => v,
                        };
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
                if let Some(e) = e {
                    self.eval(st, e);
                }
                Vec::new()
            }
            Stmt::Break(_) | Stmt::Continue(_) => Vec::new(),
            Stmt::For(_, var, start, end, block) => {
                let (var, start, end, block) = (*var, *start, *end, *block);
                let mut out = Vec::new();
                for (s, vals) in self.eval_seq(st, &[start, end]) {
                    let written = self.written_names(&[block]);
                    // One pass over the body with every written name
                    // unknown stands for every iteration.
                    let mut body = s.clone();
                    self.havoc(&mut body, &written);
                    body.scopes.push(HashMap::default());
                    let induction = match (&vals[0], &vals[1]) {
                        (Sym::Int { w, signed, t: lo }, Sym::Int { t: hi, .. }) => {
                            let (w, signed) = (*w, *signed);
                            let i = self.fresh_int(w, signed);
                            if let Sym::Int { t, .. } = &i {
                                let (le, lt) = if signed { ("bvsle", "bvslt") } else { ("bvule", "bvult") };
                                body.assume(&format!("({le} {lo} {t})"));
                                body.assume(&format!("({lt} {t} {hi})"));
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
                    self.eval(body, &block);
                    let mut after = s;
                    self.havoc(&mut after, &written);
                    out.push((after, Sym::Unknown));
                }
                out
            }
            Stmt::While(_, cond, block) => {
                let (cond, block) = (*cond, *block);
                let written = self.written_names(&[cond, block]);
                let mut body = st.clone();
                self.havoc(&mut body, &written);
                for (mut s, c) in self.eval(body, &cond) {
                    if let Sym::Bool(t) = &c {
                        s.assume(t);
                    }
                    self.eval(s, &block);
                }
                // Not `!cond` afterwards: a `break` leaves with the
                // condition still true (`while true { .. break }`).
                let mut after = st;
                self.havoc(&mut after, &written);
                vec![(after, Sym::Unknown)]
            }
            _ => vec![(st, Sym::Unknown)],
        }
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
    /// used as a method receiver. Deliberately blunt (GUARD_ELISION's
    /// rule): a name counted by mistake only costs precision.
    fn written_names(&self, roots: &[ExprRef]) -> HashSet<DefaultSymbol> {
        let mut out = HashSet::default();
        let mut stack: Vec<ExprRef> = roots.to_vec();
        let mut seen: HashSet<ExprRef> = HashSet::default();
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
                    if let Some(Expr::Identifier(n)) = self.expr(recv) {
                        out.insert(*n);
                    }
                }
                _ => {}
            }
            self.children(expr, &mut stack);
        }
        out
    }

    /// Sub-expressions of `expr`, statements included.
    fn children(&self, expr: &Expr, out: &mut Vec<ExprRef>) {
        let stmt_exprs = |s: &StmtRef, out: &mut Vec<ExprRef>| {
            if let Some(stmt) = self.stmt(s) {
                match stmt {
                    Stmt::Expression(e) | Stmt::Val(_, _, e) | Stmt::Var(_, _, Some(e)) | Stmt::Return(Some(e)) => out.push(*e),
                    Stmt::For(_, _, a, b, c) => out.extend([*a, *b, *c]),
                    Stmt::While(_, a, b) => out.extend([*a, *b]),
                    _ => {}
                }
            }
        };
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
                    stmt_exprs(s, out);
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

    fn eval_inner(&mut self, mut st: State, e: &ExprRef) -> Vec<(State, Sym)> {
        let e = *e;
        let Some(expr) = self.expr(&e) else { return vec![(st, Sym::Unknown)] };
        let one = |st: State, v: Sym| vec![(st, v)];
        match expr {
            Expr::True => one(st, Sym::Bool(Rc::from("true"))),
            Expr::False => one(st, Sym::Bool(Rc::from("false"))),
            Expr::UInt64(v) => one(st, Sym::Int { w: 64, signed: false, t: lit(*v as i128, 64).into() }),
            Expr::Int64(v) => one(st, Sym::Int { w: 64, signed: true, t: lit(*v as i128, 64).into() }),
            Expr::UInt32(v) => one(st, Sym::Int { w: 32, signed: false, t: lit(*v as i128, 32).into() }),
            Expr::Int32(v) => one(st, Sym::Int { w: 32, signed: true, t: lit(*v as i128, 32).into() }),
            Expr::UInt16(v) => one(st, Sym::Int { w: 16, signed: false, t: lit(*v as i128, 16).into() }),
            Expr::Int16(v) => one(st, Sym::Int { w: 16, signed: true, t: lit(*v as i128, 16).into() }),
            Expr::UInt8(v) => one(st, Sym::Int { w: 8, signed: false, t: lit(*v as i128, 8).into() }),
            Expr::Int8(v) => one(st, Sym::Int { w: 8, signed: true, t: lit(*v as i128, 8).into() }),
            Expr::CharLiteral(v) => one(st, Sym::Int { w: 32, signed: false, t: lit(*v as i128, 32).into() }),
            Expr::Identifier(name) => {
                let v = st.lookup(*name).cloned().unwrap_or(Sym::Unknown);
                one(st, v)
            }
            Expr::Block(stmts) => self.eval_block(st, stmts),
            Expr::With(_, body) => self.eval(st, body),
            Expr::Binary(op, l, r) => self.eval_binary(st, e, op, *l, *r),
            Expr::Unary(op, inner) => {
                let op = op.clone();
                self.eval(st, inner)
                    .into_iter()
                    .map(|(s, v)| {
                        let v = match (&op, v) {
                            (UnaryOp::LogicalNot, Sym::Bool(t)) => Sym::Bool(format!("(not {t})").into()),
                            (UnaryOp::BitwiseNot, Sym::Int { w, signed, t }) => {
                                Sym::Int { w, signed, t: format!("(bvnot {t})").into() }
                            }
                            // `wrapping_neg`: `-MIN` is `MIN`, as bvneg.
                            (UnaryOp::Negate, Sym::Int { w, signed, t }) => {
                                Sym::Int { w, signed, t: format!("(bvneg {t})").into() }
                            }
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
                let written = self.mut_borrowed(&arg_list);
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
            Expr::BuiltinCall(func, args) => {
                let func = func.clone();
                let args = args.clone();
                let results = self.eval_seq(st, &args);
                match func {
                    // Diverges: nothing after it on this path runs.
                    BuiltinFunction::Panic => Vec::new(),
                    BuiltinFunction::Assert => results
                        .into_iter()
                        .map(|(mut s, vals)| {
                            if let Some(Sym::Bool(t)) = vals.first() {
                                s.assume(t);
                            }
                            (s, Sym::Unknown)
                        })
                        .collect(),
                    _ => results.into_iter().map(|(s, _)| (s, Sym::Unknown)).collect(),
                }
            }
            Expr::MethodCall(recv, _, args) | Expr::BuiltinMethodCall(recv, _, args) => {
                let mut all = vec![*recv];
                all.extend(args.iter().copied());
                let mut written = self.mut_borrowed(&all);
                if let Some(Expr::Identifier(n)) = self.expr(recv) {
                    written.insert(*n);
                }
                self.eval_seq(st, &all)
                    .into_iter()
                    .map(|(mut s, _)| {
                        self.havoc(&mut s, &written);
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Expr::AssociatedFunctionCall(_, _, args)
            | Expr::ExprList(args)
            | Expr::TupleLiteral(args) => {
                let args = args.clone();
                let written = self.mut_borrowed(&args);
                self.eval_seq(st, &args)
                    .into_iter()
                    .map(|(mut s, _)| {
                        self.havoc(&mut s, &written);
                        (s, Sym::Unknown)
                    })
                    .collect()
            }
            Expr::ArrayLiteral(items) => {
                let items = items.clone();
                let len = items.len() as u64;
                self.eval_seq(st, &items)
                    .into_iter()
                    .map(|(s, vals)| {
                        let elem = match vals.first() {
                            Some(Sym::Int { w, signed, .. }) => int_type(*w, *signed),
                            Some(Sym::Bool(_)) => TypeDecl::Bool,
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
                        let mut guarded = vec![(a, Sym::Unknown)];
                        if let Some(g) = arm.guard {
                            guarded = self
                                .eval(guarded.pop().unwrap().0, &g)
                                .into_iter()
                                .map(|(mut s, v)| {
                                    if let Sym::Bool(t) = &v {
                                        s.assume(t);
                                    }
                                    (s, Sym::Unknown)
                                })
                                .collect();
                        }
                        for (g, _) in guarded {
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
            _ => {
                let _ = &mut st;
                one(st, Sym::Unknown)
            }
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

    fn eval_if(&mut self, st: State, branches: &[(ExprRef, ExprRef)], els: ExprRef) -> Vec<(State, Sym)> {
        let Some(((cond, body), rest)) = branches.split_first() else {
            return self.eval(st, &els);
        };
        let mut out = Vec::new();
        for (s, c) in self.eval(st, cond) {
            let mut taken = s.clone();
            let mut not_taken = s;
            if let Sym::Bool(t) = &c {
                taken.assume(t);
                not_taken.assume(&format!("(not {t})"));
            }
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
                if let (Sym::Int { w, t, .. }, Some(v)) = (value, self.int_literal(e)) {
                    st.assume(&format!("(= {t} {})", lit(v, *w)));
                } else if let (Sym::Bool(t), Some(b)) = (value, self.bool_literal(e)) {
                    st.assume(&if b { t.to_string() } else { format!("(not {t})") });
                }
            }
            Pattern::Range(lo, hi) => {
                if let (Sym::Int { w, signed, t }, Some(lo), Some(hi)) =
                    (value, self.int_literal(lo), self.int_literal(hi))
                {
                    let (le, lt) = if *signed { ("bvsle", "bvslt") } else { ("bvule", "bvult") };
                    st.assume(&format!("({le} {} {t})", lit(lo, *w)));
                    st.assume(&format!("({lt} {t} {})", lit(hi, *w)));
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
        let Sym::Int { w, signed, t } = index else { return };
        let (w, signed) = (*w, *signed);
        // A length the index type cannot even hold bounds nothing.
        if w < 64 && len >= (1u64 << (w - signed as u32)) {
            return;
        }
        let n = lit(len as i128, w);
        let cond = if signed {
            // Negative indices count from the end: legal is -len..len.
            format!("(or (bvslt {t} {}) (bvsge {t} {n}))", lit(-(len as i128), w))
        } else {
            format!("(bvuge {t} {n})")
        };
        self.obligate(st, site, TrapKind::IndexOutOfBounds, cond);
    }

    fn cast(&mut self, v: Sym, ty: &TypeDecl) -> Sym {
        match (v, int_of(ty)) {
            (Sym::Int { w, signed, t }, Some((tw, tsigned))) => {
                let t = if tw == w {
                    t.to_string()
                } else if tw > w {
                    let ext = if signed { "sign_extend" } else { "zero_extend" };
                    format!("((_ {ext} {}) {t})", tw - w)
                } else {
                    format!("((_ extract {} 0) {t})", tw - 1)
                };
                Sym::Int { w: tw, signed: tsigned, t: t.into() }
            }
            (Sym::Bool(t), None) if matches!(ty, TypeDecl::Bool) => Sym::Bool(t),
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

    /// `&&` / `||` evaluate the right side only on some paths, so a trap
    /// there is guarded by the left side. Split when searching for
    /// traps; read as one formula inside `requires`.
    fn eval_logical(&mut self, st: State, op: &Operator, l: ExprRef, r: ExprRef) -> Vec<(State, Sym)> {
        let and = matches!(op, Operator::LogicalAnd);
        let mut out = Vec::new();
        for (s, lv) in self.eval(st, &l) {
            let Sym::Bool(lt) = &lv else {
                for (s2, _) in self.eval(s, &r) {
                    let v = self.fresh_bool();
                    out.push((s2, v));
                }
                continue;
            };
            if !self.collecting {
                for (s2, rv) in self.eval(s, &r) {
                    let v = match rv {
                        Sym::Bool(rt) => {
                            Sym::Bool(format!("({} {lt} {rt})", if and { "and" } else { "or" }).into())
                        }
                        _ => Sym::Unknown,
                    };
                    out.push((s2, v));
                }
                continue;
            }
            // Short-circuit path: the left side decided.
            let mut short = s.clone();
            short.assume(&if and { format!("(not {lt})") } else { lt.to_string() });
            out.push((short, Sym::Bool(Rc::from(if and { "false" } else { "true" }))));
            // Long path: the right side decides.
            let mut long = s;
            long.assume(&if and { lt.to_string() } else { format!("(not {lt})") });
            for (s2, rv) in self.eval(long, &r) {
                let v = match rv {
                    Sym::Bool(t) => Sym::Bool(t),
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
            (Sym::Int { w, signed, t: x }, Sym::Int { w: w2, t: y, .. }) if w == w2 => {
                let (w, signed) = (*w, *signed);
                let int = |t: String| Sym::Int { w, signed, t: t.into() };
                let cmp = |t: String| Sym::Bool(t.into());
                match op {
                    IAdd => int(format!("(bvadd {x} {y})")),
                    IMul => int(format!("(bvmul {x} {y})")),
                    ISub => {
                        if !signed {
                            self.obligate(st, site, TrapKind::Underflow, format!("(bvult {x} {y})"));
                        }
                        int(format!("(bvsub {x} {y})"))
                    }
                    IDiv | IMod => {
                        self.obligate(st, site, TrapKind::DivByZero, format!("(= {y} {})", lit(0, w)));
                        if signed {
                            self.obligate(
                                st,
                                site,
                                TrapKind::DivOverflow,
                                format!("(and (= {x} {}) (= {y} {}))", signed_min(w), lit(-1, w)),
                            );
                        }
                        let f = match (op, signed) {
                            (IDiv, false) => "bvudiv",
                            (IDiv, true) => "bvsdiv",
                            (_, false) => "bvurem",
                            (_, true) => "bvsrem",
                        };
                        int(format!("({f} {x} {y})"))
                    }
                    BitwiseAnd => int(format!("(bvand {x} {y})")),
                    BitwiseOr => int(format!("(bvor {x} {y})")),
                    BitwiseXor => int(format!("(bvxor {x} {y})")),
                    // Wrapping shifts by an amount mod the width; not
                    // modelled.
                    LeftShift | RightShift => self.fresh_int(w, signed),
                    EQ => cmp(format!("(= {x} {y})")),
                    NE => cmp(format!("(not (= {x} {y}))")),
                    LT => cmp(format!("({} {x} {y})", if signed { "bvslt" } else { "bvult" })),
                    LE => cmp(format!("({} {x} {y})", if signed { "bvsle" } else { "bvule" })),
                    GT => cmp(format!("({} {x} {y})", if signed { "bvsgt" } else { "bvugt" })),
                    GE => cmp(format!("({} {x} {y})", if signed { "bvsge" } else { "bvuge" })),
                    LogicalAnd | LogicalOr => self.fresh_bool(),
                }
            }
            (Sym::Bool(x), Sym::Bool(y)) if matches!(op, EQ | NE) => {
                let eq = format!("(= {x} {y})");
                Sym::Bool(if matches!(op, EQ) { eq } else { format!("(not {eq})") }.into())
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
        let mut confirmed: HashSet<(ExprRef, TrapKind)> = HashSet::default();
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
            if confirmed.contains(&(ob.site, ob.kind)) {
                continue;
            }
            solver.push()?;
            for c in &ob.pc {
                solver.send(&format!("(assert {c})"))?;
            }
            solver.send(&format!("(assert {})", ob.cond))?;
            for _ in 0..MODELS_PER_SITE {
                match solver.check_sat()? {
                    SatResult::Unsat => {
                        proved += 1;
                        break;
                    }
                    SatResult::Unknown => {
                        unknown += 1;
                        break;
                    }
                    SatResult::Sat => {}
                }
                let model = solver.get_values(&self.params)?;
                let Some(args) = self.args_from_model(function, &model) else {
                    unconfirmed += 1;
                    break;
                };
                match self.replay(shared, &function_rc, &args) {
                    Some((message, at)) => {
                        confirmed.insert((ob.site, ob.kind));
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
                                .collect(),
                            message,
                        });
                        break;
                    }
                    None => {
                        unconfirmed += 1;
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
        Ok(Outcome {
            status: FunctionStatus::Analyzed {
                sites: self.obligations.len(),
                proved,
                unknown,
                unconfirmed,
                truncated: self.truncated,
            },
            findings,
        })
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
    /// when it stopped with a RUNTIME-TRAP.
    fn replay(
        &self,
        shared: &crate::SharedRunData<'_>,
        function: &Rc<Function>,
        args: &[Value],
    ) -> Option<(String, Option<SourceLocation>)> {
        let outcome = crate::execute_function_with_values_shared(
            shared,
            self.interner,
            function.clone(),
            args,
            Some(REPLAY_STEP_BUDGET),
        );
        match outcome {
            Err(InterpreterError::Panic { message, location, .. }) if is_trap_message(&message) => {
                Some((message, location))
            }
            _ => None,
        }
    }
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
                FunctionStatus::Analyzed { sites, proved, unknown, unconfirmed, truncated } => serde_json::json!({
                    "function": r.function, "status": "analyzed", "sites": sites, "proved": proved,
                    "unknown": unknown, "unconfirmed": unconfirmed, "truncated": truncated,
                }),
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

    /// One line per finding (`file:line:col: warning E0051 ...`), then a
    /// summary.
    pub fn to_text(&self, program: &File) -> String {
        let mut out = String::new();
        for f in &self.findings {
            let at = f
                .site
                .as_ref()
                .or(f.at.as_ref())
                .map(|l| {
                    let p = place(program, l);
                    format!("{}:{}:{}", p["file"].as_str().unwrap_or("?"), p["line"], p["column"])
                })
                .unwrap_or_else(|| "?".to_string());
            let inputs: Vec<String> = f.inputs.iter().map(|(n, v)| format!("{n} = {v}")).collect();
            out.push_str(&format!(
                "{at}: warning {}: `{}` can trap: {} when {}\n    replayed: {}\n",
                frontend::diagnostic::codes::TRAP_REACHABLE,
                f.function,
                f.kind.name(),
                inputs.join(", "),
                f.message,
            ));
        }
        let analyzed = self.functions.iter().filter(|r| matches!(r.status, FunctionStatus::Analyzed { .. })).count();
        let skipped = self.functions.len() - analyzed;
        out.push_str(&format!(
            "toy verify: {analyzed} function(s) analyzed, {skipped} skipped, {} trap(s) found ({})\n",
            self.findings.len(),
            self.solver,
        ));
        out
    }
}
