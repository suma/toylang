use rustc_hash::FxHashMap as HashMap;
use std::rc::Rc;
use string_interner::DefaultSymbol;
use crate::type_decl::TypeDecl;
use crate::source_map::SourceMap;
use crate::type_checker::SourceLocation;
use crate::ast::MemStat;
use super::{StmtRef, ExprRef, StmtPool, ExprPool, LocationPool, Expr};

/// MOVE-CONDITIONAL: a binding handed over inside a branch, or inside a
/// loop body that is left right after, owns its value on some paths
/// and not on others. Its drop is kept behind a run-time flag: set
/// when the binding is made, cleared where the value leaves, read at
/// the drop.
///
/// Where it leaves is named by an *anchor*: the innermost statement
/// holding the hand-over, or a `match` arm's body when the arm has no
/// braces. Clearing just before the anchor is the same as clearing at
/// the hand-over itself -- nothing between the two can leave the scope
/// (a nested block or arm would be the anchor instead) -- and anchors
/// are points every backend already visits one by one.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DropFlags {
    /// The `val` / `var` statements whose drop is behind a flag.
    pub bindings: rustc_hash::FxHashSet<StmtRef>,
    /// Before this statement runs, clear these bindings' flags.
    pub clear_before_stmt: HashMap<StmtRef, Vec<StmtRef>>,
    /// Before this expression is evaluated, clear these bindings'
    /// flags: an arm body, and the expression of an expression
    /// statement (a block's tail is lowered from its expression
    /// alone in places).
    pub clear_before_expr: HashMap<ExprRef, Vec<StmtRef>>,
    /// MOVE-REINIT: a whole-binding assignment `x = e`, keyed by its
    /// left-hand `x`, to the binding's `val` / `var`. After `e` is
    /// evaluated the backend drops the old value if the binding still
    /// owns it, stores the new one and sets the flag.
    pub reinit: HashMap<ExprRef, StmtRef>,
    /// LEND-FREEING-CALLEE: per function / method body, the by-value
    /// parameters the callee owns and drops at its end (unless it hands
    /// them on), each with the stand-in `val` it is known by here.
    /// A stand-in is `StmtRef(u32::MAX - 1 - k)`: never a real statement,
    /// only a key -- `transferred_bindings` and the flag maps hold it
    /// like any other binding.
    pub param_drops: HashMap<StmtRef, Vec<(string_interner::DefaultSymbol, StmtRef)>>,
}

impl DropFlags {
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct File {
    /// Identity that survives the address being reused.
    ///
    /// The JIT keyed its compiled-`main` cache on the *pointer* of the
    /// `File`, on the reasoning that a freshly parsed program always
    /// misses. It does not: parse a program, drop it, parse another,
    /// and the allocator can hand back the same address — at which
    /// point the second program runs the first one's compiled code.
    /// Harmless when a process runs one program; wrong for anything
    /// that runs several (a benchmark harness, an embedding, the
    /// example sweep in `compiler/tests/example_consistency.rs`, which
    /// is what surfaced it).
    pub id: u64,
    pub node: Node,
    pub package_decl: Option<PackageDecl>,
    pub imports: Vec<ImportDecl>,
    pub function: Vec<Rc<Function>>,
    /// Module origin per function entry (parallel to `function`). For each
    /// `function[i]`, this holds:
    ///   - `None` if the function was authored in the user's source file.
    ///   - `Some(path)` if it came in via integration; `path` is the
    ///     dotted module path (`["std", "math"]` for `core/std/math.t`).
    ///
    /// Used to disambiguate same-name `pub fn`s across modules at the IR
    /// `function_index` level (see compiler todo #193). Empty before
    /// integration; `module_integration` pushes one entry per integrated
    /// function — entries already in `function` at integration time get
    /// `None` retroactively if they don't already have an entry.
    pub function_module_paths: Vec<Option<Vec<DefaultSymbol>>>,
    /// Which module root each function came from, parallel to
    /// `function`. Higher wins.
    ///
    /// BUILD-TOOL B0 gave a later `--core-modules` root the win over
    /// an earlier one for a module *path*; this is the same rule one
    /// level down, for the bare name a call may use without a
    /// qualifier. Without it a package's own `fn parse` is merely a
    /// third candidate against `std::json::parse` and every bare call
    /// becomes `[E0010] ambiguous module path` -- so a private helper
    /// breaks the day the stdlib grows a function of the same name
    /// (BUILD_TOOL.md §1, hole 2). `0` is the stdlib and user-authored
    /// top-level functions do not appear here at all: they win
    /// outright, as they always did.
    pub function_module_ranks: Vec<u32>,
    /// Top-level `const NAME: Type = expr` declarations. Evaluated once
    /// at program startup and bound as immutable globals so any function
    /// body (including `main`) can reference them.
    pub consts: Vec<ConstDecl>,
    /// `test "name" { ... }` blocks (LLM-LOOP P4).
    ///
    /// Each one is lowered to an ordinary zero-argument function pushed
    /// onto `function`, so type checking and every backend handle test
    /// bodies with no special cases; this list only records which of
    /// those functions are tests and what the author called them.
    /// Normal execution never calls them.
    pub tests: Vec<TestCase>,

    /// Declaration statements of bindings whose value was handed to
    /// something that outlives them (BOX-T phase C/D).
    ///
    /// Filled by `type_checker::check_moves` after the bodies are
    /// checked, and read by every backend's auto-drop registration: a
    /// binding in this set must *not* drop, because whatever it was
    /// given to now holds the resource. Keyed by the `val` / `var`
    /// statement rather than by name, since a name means different
    /// values in different scopes.
    ///
    /// Empty until the checker runs, which is the right default — an
    /// empty set is exactly the pre-ownership behaviour.
    pub transferred_bindings: rustc_hash::FxHashSet<StmtRef>,
    /// MOVE-CONDITIONAL: bindings handed over on some paths only, and
    /// where each path does it. Filled by `check_moves` like
    /// `transferred_bindings`.
    pub drop_flags: DropFlags,
    /// COMPOUND-BLOCK-DROP-TIMING: calls whose value shares nothing with
    /// their receiver or arguments -- a scalar, or a fresh owning value
    /// (not an element read). A block's tail that names a binding only
    /// inside one of these cannot be handing that binding out. Filled
    /// by `bind_owning_temporaries`, which has the checked types the
    /// lowering does not.
    pub independent_calls: rustc_hash::FxHashSet<ExprRef>,
    /// PARTIAL-MOVE: bindings (by `val` / stand-in declaration) that
    /// handed over some of their owning fields, with those fields'
    /// names. Filled by `check_moves`; a backend drops the other
    /// owning fields of such a binding one by one, instead of the
    /// whole value.
    pub partial_moves: rustc_hash::FxHashMap<StmtRef, Vec<DefaultSymbol>>,
    /// CONCURRENCY A1: the `for` statements written `parallel for`.
    ///
    /// A parallel loop *is* a `Stmt::For` — the modifier says the
    /// iterations may run in any order and in parallel, not that the
    /// loop has a different shape. Recording it beside the tree
    /// rather than as a variant means every pass that does not care
    /// (and most do not) is unchanged, and the sequential lanes are
    /// correct implementations by construction.
    /// The location is the `parallel` keyword's own: a `Stmt::For`
    /// records where the parser *finished* the loop, which is past
    /// the closing brace and no use to a reader.
    pub parallel_loops: rustc_hash::FxHashMap<StmtRef, crate::type_checker::SourceLocation>,
    /// CONCURRENCY B: the body of every `spawn { ... }`, keyed by its
    /// block, with the location of the `spawn` keyword.
    ///
    /// The parser writes `spawn { body }` as `Task::__ready(body)`, which
    /// is exactly what a sequential lane runs: the body in place, its
    /// value wrapped as a finished task. What makes the block a spawn
    /// body is this entry — the move check moves the owned names it
    /// captures into it, `spawn_check` refuses what a body on another
    /// thread cannot do, and the compiled lanes outline it.
    pub spawn_blocks: rustc_hash::FxHashMap<ExprRef, SpawnSite>,
    /// CONCURRENCY B: what each spawn body captures — the names from
    /// outside it that it reads, in first-mention order, with their
    /// types. Filled by the type checker, which is the one pass that
    /// still has the enclosing scope when the body has been checked;
    /// every later consumer (the move check, `spawn_check`, the
    /// lowering) reads this rather than re-deriving it.
    pub spawn_captures: rustc_hash::FxHashMap<ExprRef, Vec<(DefaultSymbol, crate::type_decl::TypeDecl)>>,
    /// MODULE-SYSTEM P3: the full qualifier of every call written with
    /// more than one module segment. See `Parser::call_paths`.
    pub call_paths: rustc_hash::FxHashMap<ExprRef, Vec<DefaultSymbol>>,
    /// The string literals `__builtin_function_name()` became inside a
    /// free function or a `test` body. The parser knows the name but
    /// not the module (most stdlib files have no `package` line), so
    /// module integration prefixes the module path, naming the function
    /// the way its backtrace frame does (`a::f`, `test "a::t"`).
    pub function_name_sites: Vec<ExprRef>,
    /// Every top-level declaration the parser met, with the byte range
    /// it spans and the name it declares — the ones that failed to parse
    /// included, which the tree cannot hold. A diagnosis after a parse
    /// error uses it to leave a broken declaration, and what only fails
    /// because of it, out of the type errors it reports.
    pub declaration_spans: Vec<DeclarationSpan>,
    /// The names written in patterns (`match` arms, `if val`, `while
    /// val`), which the tree records without a position: the variant of
    /// `Shape::Circle(r)` and the `r` it binds. A tool asking what the
    /// name at a position means reads them here.
    pub pattern_sites: Vec<PatternSite>,

    pub statement: StmtPool,
    pub expression: ExprPool,
    pub location_pool: LocationPool,
    /// Every file this program was built from (DEBUG-OBS D2).
    ///
    /// Empty as the parser leaves it — a parser is handed text, not a
    /// path. The driver fills in [`FileId::ENTRY`] once it knows what
    /// the user called the file, and `module_integration` adds one
    /// entry per module it copies in. Anything drawing an excerpt
    /// resolves a location's `file` here.
    pub source_map: SourceMap,
}

/// See [`File::pattern_sites`].
#[derive(Debug, PartialEq, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PatternSite {
    /// The variant (`Circle`), or the name bound (`r`).
    pub name: DefaultSymbol,
    /// The enum a variant belongs to; `None` for a binding.
    pub owner: Option<DefaultSymbol>,
    /// Where the name is written.
    pub at: crate::type_checker::SourceLocation,
    /// A binding is visible from `at` up to this offset: the end of the
    /// arm or block the pattern guards.
    pub scope_end: u32,
}

/// See [`File::declaration_spans`].
#[derive(Debug, PartialEq, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DeclarationSpan {
    pub start: usize,
    pub end: usize,
    /// What it declares, when it names something (`fn f`, `struct P`).
    pub name: Option<String>,
}

/// SMT §13.1: the loop label a `verify` block's trials run under; an
/// `assume` that fails continues it.
pub const VERIFY_TRIAL_LABEL: &str = "__verify_trial";
/// SMT §13.1: `val x: u8 = any()` calls `__verify_any_u8()`.
pub const VERIFY_ANY_PREFIX: &str = "__verify_any_";
/// VERIFY_PROOF_CONTROL §3 / §4: `assert(c, m) by bit_vector` is
/// `assert(__proof_bit_vector(c), m)`; the `__proof_*` functions of
/// `core/std/testing.t` return `c` and tell `toy verify` how to ask.
pub const PROOF_MODE_PREFIX: &str = "__proof_";
pub const PROOF_BIT_VECTOR: &str = "__proof_bit_vector";
pub const PROOF_NONLINEAR_ARITH: &str = "__proof_nonlinear_arith";
pub const PROOF_ASSERT_BY: &str = "__proof_assert_by";
/// SMT §13.1: the generated function of `verify "name" { }` is
/// `__test_verify_N` -- a test (so `toy test` runs it), told apart by
/// the prefix.
pub const VERIFY_FUNCTION_PREFIX: &str = "__test_verify_";
/// Trials `toy test` runs a `verify` block for.
pub const VERIFY_TRIALS: u64 = 100;

/// A `test "name" { ... }` block, paired with the synthesized function
/// that holds its body.
#[derive(Debug, PartialEq, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TestCase {
    /// What the author wrote between the quotes; used in the report.
    pub name: String,
    /// The generated zero-argument function in `File::function`.
    pub function: DefaultSymbol,
    /// Where the `test` keyword is, so a failure can cite the block.
    pub line: u32,
    /// TEST-TOOL T4: the block is expected to **panic**.
    ///
    /// `test "..." panics { }` inverts the outcome — the block passes
    /// by stopping the program. Written because there was no way at
    /// all to check that a contract holds: VEC-CONTRACTS turned
    /// `Vec`'s bounds into `requires` clauses and nothing could
    /// confirm one ever fires.
    ///
    /// `Some(None)` accepts any panic; `Some(Some(text))` requires the
    /// message to contain `text`, because "something died" is not a
    /// test of *which* contract was broken.
    pub expect_panic: Option<Option<String>>,
    /// TEST-PARALLEL P5: the block must not run beside another test.
    ///
    /// `test "..." serial { }` for a test that touches something the
    /// others also touch — a fixed path, a fixed port, a file named
    /// relative to the working directory. The runner collects these
    /// and runs them **last, one at a time**, after every parallel
    /// job is done.
    ///
    /// Written beside the test rather than decided by where its file
    /// sits: `panics` already says a property of a test next to the
    /// test, and a second rule that reads the directory instead would
    /// be one place too many to look.
    pub serial: bool,
    /// Which file the block is in, when it is not the entry.
    ///
    /// TEST-TOOL T0: a module's tests are carried into the program
    /// being run, so `line` alone names a position in the wrong file
    /// -- the report said `main.t:8` for a block in `src/mathx.t`.
    /// `None` means the entry, which the runner already knows the
    /// name of.
    pub file: Option<String>,
}

/// Top-level `const NAME: Type = expression` declaration. The `value`
/// expression lives in the same `ExprPool` as everything else; the
/// interpreter evaluates it once at startup with no parameters in scope.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ConstDecl {
    pub node: Node,
    pub name: DefaultSymbol,
    pub type_decl: TypeDecl,
    pub value: ExprRef,
    pub visibility: Visibility,
    /// MODULE-CONST-PATH: the module this `const` was written in, or
    /// `None` for the user's own file. What a written qualifier
    /// (`tbl::K`) is checked against — see
    /// [`crate::type_checker::check_module_paths`].
    pub module_path: Option<Vec<DefaultSymbol>>,
}

/// Source of [`File::id`]. Monotonic for the life of the process.
static NEXT_FILE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Allocate a fresh [`File::id`].
pub fn next_file_id() -> u64 {
    NEXT_FILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl File {
    pub fn get(&self, expr_ref: &ExprRef) -> Option<Expr> {
        self.expression.get(expr_ref)
    }

    pub fn len(&self) -> usize {
        self.expression.len()
    }

    pub fn is_empty(&self) -> bool {
        self.expression.is_empty()
    }
}

#[derive(Debug, PartialEq, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Function {
    pub node: Node,
    pub name: DefaultSymbol,
    pub generic_params: Vec<DefaultSymbol>,  // Generic type parameters like <T, U>
    // Optional bounds for each generic parameter, e.g. `<A: Allocator>`. Present only
    // when the programmer wrote a `: Type` after the parameter name. Lookup by symbol;
    // missing entries mean the parameter is unbounded.
    pub generic_bounds: HashMap<DefaultSymbol, TypeDecl>,
    pub parameter: ParameterList,
    pub return_type: Option<TypeDecl>,
    /// `requires` clauses (preconditions). Each entry is a bool-typed
    /// expression evaluated on function entry; AND-composed.
    pub requires: Vec<ExprRef>,
    /// `ensures` clauses (postconditions). Each entry is a bool-typed
    /// expression evaluated just before return; the special identifier
    /// `result` is in scope and refers to the return value.
    pub ensures: Vec<ExprRef>,
    /// ALLOC-CONTRACT: the expressions written inside `old(...)` in
    /// this function's `ensures` clauses, in the order the parser
    /// met them. Each is evaluated once on entry — after `requires`,
    /// before the body — and bound to the synthetic name `__old_<i>`
    /// that the parser left in the clause's place. A postcondition
    /// can therefore compare a value against the pre-state it had,
    /// which is what makes an allocation contract expressible:
    ///
    /// ```text
    /// ensures __builtin_live_bytes() == old(__builtin_live_bytes())
    /// ```
    ///
    /// Empty for the overwhelming majority of functions, and never
    /// evaluated when postconditions are switched off.
    pub old_exprs: Vec<ExprRef>,
    /// ALLOC-CONTRACT-SUGAR: one entry per `ensures` clause, in the
    /// same order. `Plain` for anything a user wrote by hand.
    pub ensures_kinds: Vec<EnsuresKind>,
    /// NEVER-ALLOCATES: the function was declared `never_allocates`,
    /// so the type checker refuses it if any path from here can reach
    /// `__builtin_heap_alloc` / `__builtin_heap_realloc`.
    ///
    /// The static counterpart to `ensures allocates(0u64)`: that one
    /// measures a call, this one rules the possibility out. On an
    /// `extern fn` it is a *declaration* rather than a check — the
    /// implementation lives outside the language and cannot be walked.
    pub never_allocates: bool,
    /// COMPILE-TIME-EVAL C1: the function was declared `const fn`, so
    /// it may be evaluated at compile time when every argument is a
    /// constant. The type checker refuses the declaration if any path
    /// from here reaches something that cannot run in the compiler
    /// (the allocator, `print`, an `extern fn`, a closure call).
    ///
    /// The spelling is C++'s `constexpr` rather than `consteval`: it
    /// says the function *can* be folded, never that it must be. What
    /// forces the fold is the use site — a `const NAME = f(1u64)`
    /// initialiser, or (later) an array length.
    pub const_fn: bool,
    /// POINTER P6: the function was declared `unsafe fn` — it may
    /// perform raw memory access (`__builtin_ptr_read` /
    /// `__builtin_ptr_write` / the mem-move family) in its own body.
    /// The checker refuses a body that reaches a `RawRead` / `RawWrite`
    /// builtin without the declaration; going through the stdlib's
    /// `Ptr<T>` / `Span<T>` keeps the caller safe. Direct calls only —
    /// calling an `unsafe fn` does not make the caller unsafe.
    pub is_unsafe: bool,
    /// Body block. For `extern fn` declarations this points at a
    /// placeholder `Stmt::Break`; backends look at `is_extern`
    /// before walking the body.
    pub code: StmtRef,
    /// `extern fn name(args) -> T` — declared signature only, with
    /// the implementation provided by the runtime / linker. Each
    /// backend resolves `name` against its own dispatch:
    /// the interpreter consults a Rust-side registry, the JIT looks
    /// up a same-named helper, and the AOT compiler emits an
    /// import that the linker resolves (e.g. against libm). Used
    /// to keep math intrinsics (`sin`, `cos`, ...) out of the
    /// frontend's `BuiltinFunction` enum and inside a stdlib
    /// `.t` file instead.
    pub is_extern: bool,
    /// FFI_PLAN P1: `extern fn ... from "lib" [as "sym"]`. When
    /// present, the symbol name comes from the declaration instead
    /// of the backend's built-in dispatch, and the AOT linker gets
    /// `-l<lib>`. `None` for every non-extern function.
    pub extern_link: Option<ExternLink>,
    pub visibility: Visibility,
    /// STDLIB-FN-SHADOWED-BY-USER-FN: the module this function was
    /// written in, as a full dotted path (`["std", "time"]`), or
    /// `None` for one the user wrote.
    ///
    /// The same fact as `File::function_module_paths[i]`, carried by
    /// the function instead of by its index — because **a bare call
    /// inside a body resolves against the body's own module first**,
    /// and the three resolvers that have to agree about that
    /// (the type checker, the tree-walker, the lowering) each hold a
    /// function rather than an index into the file that declared it.
    /// Without it, `core/std/time.t` calling its own `pad2_field`
    /// reached a user function of that name: the stdlib body was
    /// checked against the wrong signature, and — where the
    /// signatures happened to match — silently *called* the wrong
    /// function on every lane.
    pub module_path: Option<Vec<DefaultSymbol>>,
}

/// CONCURRENCY B: where a `spawn { body }` was written, and the names
/// the parser set aside for it (the type checker cannot intern new
/// ones). See `File::spawn_blocks`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpawnSite {
    /// The `spawn` keyword.
    pub at: crate::type_checker::SourceLocation,
    /// `val __spawn_N = <body>`, the statement that binds the body's
    /// value before `Task::__ready` takes it.
    pub binding: StmtRef,
    /// `__spawn_body_N`, the function `outline_spawn_bodies` makes of
    /// the body.
    pub function: DefaultSymbol,
    /// `__spawn_run_N`, the function that calls the body and stores
    /// its value in the task's result slot — the one a compiled lane
    /// starts a thread on (`InstKind::TaskSpawn`).
    pub run: DefaultSymbol,
    /// The block `spawn { .. }` was written as, which
    /// `outline_spawn_bodies` rewrites in place.
    pub wrapper: ExprRef,
}

/// `from "lib" as "sym"` on an `extern fn` declaration (FFI_PLAN 論点 1).
/// `lib` is the linker `-l` name (no `lib` prefix / extension);
/// `symbol` defaults to the function's own name when `as` is absent.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExternLink {
    pub lib: DefaultSymbol,
    pub symbol: Option<DefaultSymbol>,
}

pub type Parameter = (DefaultSymbol, TypeDecl);
pub type ParameterList = Vec<Parameter>;

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StructField {
    pub name: String,
    pub type_decl: TypeDecl,
    pub visibility: Visibility,
}

impl StructField {
    /// Whether this field came from a tuple struct (`struct Meters(i64)`),
    /// whose fields the parser names by their index -- `"0"`, `"1"`, ...
    ///
    /// A named field can never collide with one: the parser only accepts
    /// an `Identifier` in field position, and identifiers cannot start
    /// with a digit. So the leading byte is a sound discriminator and no
    /// extra flag has to be threaded through the pool, the module
    /// interface, and the AST cache.
    pub fn is_positional(&self) -> bool {
        self.name.as_bytes().first().is_some_and(u8::is_ascii_digit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Visibility {
    Public,
    Private,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImplBlock {
    pub target_type: String,
    pub methods: Vec<Rc<MethodFunction>>,
    /// Some(name) when this block is `impl <Trait> for <Type>`,
    /// None for inherent `impl <Type>`.
    pub trait_name: Option<DefaultSymbol>,
}

/// ALLOC-CONTRACT-SUGAR: what an `ensures` clause is, when that is
/// more than "a bool expression".
///
/// Carried alongside `ensures` (same length, same order) rather than
/// replacing it, so every reader that only needs the predicate — the
/// type checker, the lowering's contract emitter — is untouched, and
/// only the code that reports a violation looks at the kind.
///
/// Deliberately holds no `ExprRef`: the pieces a diagnostic needs are
/// recoverable from the clause expression itself (which is
/// `counter() <= __old_N + budget` by construction), so module
/// integration has nothing extra to remap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EnsuresKind {
    /// An ordinary predicate. Violation reports the clause index.
    Plain,
    /// An allocation budget written as `allocates(N)` / `retains(N)` /
    /// `allocations(N)`. `old_index` is the entry snapshot's position
    /// in `old_exprs`, which is what turns the two absolute counter
    /// readings into the delta a reader wants to see.
    AllocBudget { stat: MemStat, old_index: usize },
}

/// A method signature appearing in a `trait` declaration. The body is absent;
/// only the contract (parameters, return type, optional `requires` / `ensures`)
/// participates in conformance checking. This intentionally mirrors the
/// non-body portion of `MethodFunction` so registering a trait impl as an
/// inherent method is straightforward.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TraitMethodSignature {
    /// STDLIB-FN-SHADOWED-BY-USER-FN: the module the trait was
    /// declared in. A **default body** is the trait's own code, so a
    /// bare call in it resolves in the trait's module even when the
    /// impl that inherited it lives somewhere else.
    pub module_path: Option<Vec<DefaultSymbol>>,
    pub node: Node,
    pub name: DefaultSymbol,
    pub generic_params: Vec<DefaultSymbol>,
    pub generic_bounds: HashMap<DefaultSymbol, TypeDecl>,
    pub parameter: ParameterList,
    pub return_type: Option<TypeDecl>,
    pub requires: Vec<ExprRef>,
    pub ensures: Vec<ExprRef>,
    /// ALLOC-CONTRACT: the expressions written inside `old(...)` in
    /// this function's `ensures` clauses, in the order the parser
    /// met them. Each is evaluated once on entry — after `requires`,
    /// before the body — and bound to the synthetic name `__old_<i>`
    /// that the parser left in the clause's place. A postcondition
    /// can therefore compare a value against the pre-state it had,
    /// which is what makes an allocation contract expressible:
    ///
    /// ```text
    /// ensures __builtin_live_bytes() == old(__builtin_live_bytes())
    /// ```
    ///
    /// Empty for the overwhelming majority of functions, and never
    /// evaluated when postconditions are switched off.
    pub old_exprs: Vec<ExprRef>,
    /// ALLOC-CONTRACT-SUGAR: one entry per `ensures` clause, in the
    /// same order. `Plain` for anything a user wrote by hand.
    pub ensures_kinds: Vec<EnsuresKind>,
    /// NEVER-ALLOCATES: the function was declared `never_allocates`,
    /// so the type checker refuses it if any path from here can reach
    /// `__builtin_heap_alloc` / `__builtin_heap_realloc`.
    ///
    /// The static counterpart to `ensures allocates(0u64)`: that one
    /// measures a call, this one rules the possibility out. On an
    /// `extern fn` it is a *declaration* rather than a check — the
    /// implementation lives outside the language and cannot be walked.
    pub never_allocates: bool,
    /// POINTER P6: the signature was declared `unsafe fn`. A trait
    /// signature has no body of its own, so this only travels: a
    /// default body inherits it, and an impl that omits the method
    /// gets a method declared the same way. An impl writing its own
    /// override declares `unsafe` itself — conformance does not
    /// compare the two, because the check is about a body, not a
    /// signature.
    pub is_unsafe: bool,
    pub has_self_param: bool,
    /// `true` when the receiver was written `&mut self` (mutable
    /// reference). Only meaningful when `has_self_param == true`.
    /// Stage 1 of the `&` references work — used by trait
    /// conformance to require matching kinds and by the AOT
    /// codegen to emit a Self-out-parameter writeback.
    pub self_is_mut: bool,
    /// Optional default body. When `Some(stmt_ref)`, an
    /// `impl <Trait> for <T>` that omits this method gets the
    /// default body installed as an inherent method on `T`. When
    /// `None`, every impl must provide the method explicitly.
    /// Inside the body, `Self` and `self` resolve to the impl's
    /// target type at type-check time.
    pub body: Option<StmtRef>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MethodFunction {
    pub node: Node,
    pub name: DefaultSymbol,
    pub generic_params: Vec<DefaultSymbol>,  // Generic type parameters like <T, U>
    // Bounds inherited from the enclosing `impl<A: Allocator>` block plus any
    // method-level bounds. Missing entries mean the parameter is unbounded.
    pub generic_bounds: HashMap<DefaultSymbol, TypeDecl>,
    pub parameter: ParameterList,
    pub return_type: Option<TypeDecl>,
    pub requires: Vec<ExprRef>,
    pub ensures: Vec<ExprRef>,
    /// ALLOC-CONTRACT: the expressions written inside `old(...)` in
    /// this function's `ensures` clauses, in the order the parser
    /// met them. Each is evaluated once on entry — after `requires`,
    /// before the body — and bound to the synthetic name `__old_<i>`
    /// that the parser left in the clause's place. A postcondition
    /// can therefore compare a value against the pre-state it had,
    /// which is what makes an allocation contract expressible:
    ///
    /// ```text
    /// ensures __builtin_live_bytes() == old(__builtin_live_bytes())
    /// ```
    ///
    /// Empty for the overwhelming majority of functions, and never
    /// evaluated when postconditions are switched off.
    pub old_exprs: Vec<ExprRef>,
    /// ALLOC-CONTRACT-SUGAR: one entry per `ensures` clause, in the
    /// same order. `Plain` for anything a user wrote by hand.
    pub ensures_kinds: Vec<EnsuresKind>,
    /// NEVER-ALLOCATES: the function was declared `never_allocates`,
    /// so the type checker refuses it if any path from here can reach
    /// `__builtin_heap_alloc` / `__builtin_heap_realloc`.
    ///
    /// The static counterpart to `ensures allocates(0u64)`: that one
    /// measures a call, this one rules the possibility out. On an
    /// `extern fn` it is a *declaration* rather than a check — the
    /// implementation lives outside the language and cannot be walked.
    pub never_allocates: bool,
    /// POINTER P6: the method was declared `unsafe fn` — its own body
    /// may reach a raw-memory builtin. Enforced like the free-function
    /// form; see [`Function::is_unsafe`].
    pub is_unsafe: bool,
    pub code: StmtRef,
    pub has_self_param: bool, // true if first parameter is &self
    /// `true` when the receiver was written `&mut self` (mutable
    /// reference). Only meaningful when `has_self_param == true`.
    /// Drives the AOT Self-out-parameter writeback path that lets
    /// `core/std/dict.t::insert` mutations propagate to the caller.
    /// Interpreter ignores this (RefCell already gives reference
    /// semantics on every receiver kind).
    pub self_is_mut: bool,
    pub visibility: Visibility,
    /// STDLIB-FN-SHADOWED-BY-USER-FN: the module this method was
    /// written in. Same rule and same reason as
    /// [`Function::module_path`] — `DateTime::to_str` calls its
    /// file's own `pad2_field`, and a user function of that name must
    /// not answer for it.
    pub module_path: Option<Vec<DefaultSymbol>>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PackageDecl {
    pub name: Vec<DefaultSymbol>,  // package path components: [math_symbol, basic_symbol]
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImportDecl {
    pub module_path: Vec<DefaultSymbol>,  // module path: [math_symbol, basic_symbol]
    pub alias: Option<DefaultSymbol>,     // alias from "as" clause
}

#[derive(Debug, PartialEq, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Node {
    pub start: usize,
    pub end: usize,
}

impl Node {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

}

/// AST node with optional source location metadata.
#[derive(Debug, PartialEq, Clone)]
pub struct NodeWithLocation<T> {
    pub node: T,
    pub location: Option<SourceLocation>,
}

impl<T> NodeWithLocation<T> {
    pub fn new(node: T) -> Self {
        Self {
            node,
            location: None,
        }
    }

    pub fn with_location(node: T, location: SourceLocation) -> Self {
        Self {
            node,
            location: Some(location),
        }
    }
}
