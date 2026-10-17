use crate::token::DescribeToken;
use rustc_hash::FxHashMap as HashMap;
use string_interner::DefaultSymbol;

use crate::ast::*;
use crate::token::Kind;
use crate::type_decl::TypeDecl;
use crate::type_checker::SourceLocation;
use super::token_source::{TokenProvider, LexerTokenSource, TokenNormalizationContext};

use string_interner::DefaultStringInterner;
use crate::parser::error::{ParserError, ParserResult, MultipleParserResult};

// rflex's output is machine-written: lint it as generated code rather
// than chasing its style. (`clippy::question_mark` joined the list
// when a `match ... { None => return None }` in it started being
// flagged; there is no source file here to fix.)
#[allow(clippy::slow_vector_initialization, clippy::question_mark)]
pub mod lexer {
    include!(concat!(env!("OUT_DIR"), "/lexer.rs"));
}

/// Parser wrapper that owns its string interner (for backward compatibility)
pub struct ParserWithInterner {
    input: String,
    string_interner: DefaultStringInterner,
    parser: Option<Parser<'static>>,
    pub errors: Vec<ParserError>,
}

impl ParserWithInterner {
    pub fn new(input: &str) -> Self {
        Self {
            input: input.to_string(),
            string_interner: DefaultStringInterner::with_capacity(256),
            parser: None,
            errors: Vec::with_capacity(16),
        }
    }

    fn ensure_parser(&mut self) {
        if self.parser.is_none() {
            // Create parser with 'static lifetime hack - safe because we own the input string
            let parser = unsafe {
                let input_ref: &'static str = std::mem::transmute(self.input.as_str());
                let interner_ref: &'static mut DefaultStringInterner = std::mem::transmute(&mut self.string_interner);
                Parser::new(input_ref, interner_ref)
            };
            self.parser = Some(parser);
        }
    }

    fn get_parser(&mut self) -> &mut Parser<'static> {
        self.ensure_parser();
        self.parser.as_mut().unwrap()
    }

    /// Helper method to execute parser method and copy errors
    fn call_parser_with_error_copy<T, F>(&mut self, f: F) -> T
    where
        F: FnOnce(&mut Parser<'static>) -> T,
    {
        let result = {
            let parser = self.get_parser();
            let result = f(parser);
            // Lex failures are recorded by the token source as the
            // parse runs; surface them into `parser.errors` so every
            // entry point (`parse_program` / `parse_stmt` /
            // `parse_expr_impl` / ...) reports them. Draining makes
            // repeated calls idempotent.
            parser.merge_lex_errors();
            result
        };
        // Copy errors from the internal parser
        self.errors = self.get_parser().errors.clone();
        result
    }

    pub fn parse_program(&mut self) -> ParserResult<File> {
        self.call_parser_with_error_copy(|parser| parser.parse_program())
    }

    /// Forward to the inner parser's `set_source_file`. Powers the
    /// parser-level `__builtin_source_file()` substitution.
    pub fn set_source_file(&mut self, path: impl Into<String>) {
        let path = path.into();
        self.get_parser().set_source_file(path);
    }

    pub fn get_string_interner(&mut self) -> &mut DefaultStringInterner {
        &mut self.string_interner
    }

    pub fn parse_param_def(&mut self) -> ParserResult<Parameter> {
        self.call_parser_with_error_copy(|parser| parser.parse_param_def())
    }

    pub fn parse_param_def_list(&mut self, args: Vec<Parameter>) -> ParserResult<Vec<Parameter>> {
        self.call_parser_with_error_copy(|parser| parser.parse_param_def_list(args))
    }

    pub fn parse_program_multiple_errors(&mut self) -> MultipleParserResult<File> {
        self.call_parser_with_error_copy(|parser| parser.parse_program_multiple_errors())
    }

    /// As [`Self::parse_program_multiple_errors`], but with a tree even
    /// when there are errors, as long as parsing reached the end. The
    /// declarations that hold an error are not what was written; the
    /// rest are, which is what lets a diagnosis type-check them in the
    /// same run instead of stopping at the first parse error.
    pub fn parse_program_recovering(&mut self) -> MultipleParserResult<File> {
        self.call_parser_with_error_copy(|parser| {
            parser.keep_tree_on_error = true;
            parser.parse_program_multiple_errors()
        })
    }

    // Forward methods to internal parser
    pub fn peek(&mut self) -> Option<&Kind> {
        self.get_parser().peek()
    }

    pub fn peek_n(&mut self, pos: usize) -> Option<&Kind> {
        self.get_parser().peek_n(pos)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Kind> {
        let token = self.get_parser().peek().cloned();
        self.get_parser().next();
        token
    }

    pub fn parse_stmt(&mut self) -> ParserResult<StmtRef> {
        self.call_parser_with_error_copy(|parser| parser.parse_stmt())
    }

    pub fn parse_expr_impl(&mut self) -> ParserResult<ExprRef> {
        self.call_parser_with_error_copy(|parser| parser.parse_expr_impl())
    }

    pub fn get_expr_pool(&self) -> &ExprPool {
        match &self.parser {
            Some(parser) => parser.get_expr_pool(),
            None => {
                // Return reference to an empty pool - using thread_local for safety
                thread_local! {
                    static EMPTY_EXPR_POOL: ExprPool = ExprPool::new();
                }
                EMPTY_EXPR_POOL.with(|pool| unsafe {
                    std::mem::transmute::<&ExprPool, &'static ExprPool>(pool)
                })
            }
        }
    }

    pub fn get_stmt_pool(&self) -> &StmtPool {
        match &self.parser {
            Some(parser) => parser.get_stmt_pool(),
            None => {
                // Return reference to an empty pool - using thread_local for safety
                thread_local! {
                    static EMPTY_STMT_POOL: StmtPool = StmtPool::new();
                }
                EMPTY_STMT_POOL.with(|pool| unsafe {
                    std::mem::transmute::<&StmtPool, &'static StmtPool>(pool)
                })
            }
        }
    }
}

/// Parsing context to track where we are in the syntax tree
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseContext {
    /// Normal expression context where struct literals are allowed
    Expression,
    /// Condition context (while, if conditions) where struct literals are not allowed
    Condition,
    /// Statement context where struct literals may be restricted
    Statement,
}

pub struct Parser<'a> {
    token_provider: TokenProvider<LexerTokenSource<'a>>,
    pub ast_builder: AstBuilder,
    pub string_interner: &'a mut DefaultStringInterner,
    pub builtin_symbols: BuiltinFunctionSymbols,
    pub errors: Vec<ParserError>,
    /// Index into `errors` marking where the current top-level
    /// declaration started. See [`Parser::report_error`].
    decl_error_floor: usize,
    /// Hand back the tree even when errors were collected (LLM-TOOLING
    /// #6). Only for diagnosis: the tree is not what was written inside
    /// the declarations that hold an error, so a caller may use it only
    /// to check the declarations that do not — see
    /// [`ParserWithInterner::parse_program_recovering`].
    pub(crate) keep_tree_on_error: bool,
    /// See [`crate::ast::File::declaration_spans`].
    pub(crate) declaration_spans: Vec<crate::ast::DeclarationSpan>,
    /// See [`crate::ast::File::pattern_sites`].
    pub(crate) pattern_sites: Vec<crate::ast::PatternSite>,
    /// The text being parsed. Also seeds the program's `SourceMap`
    /// entry slot (DEBUG-OBS D2) so an excerpt can be drawn from a
    /// module whose file is long gone.
    pub(super) input: &'a str,
    recursion_depth: u32,
    max_recursion_depth: u32,
    /// Context for format-independent token processing
    normalization_context: TokenNormalizationContext,
    /// Stack of parsing contexts to track where we are
    context_stack: Vec<ParseContext>,
    /// Extra statements produced as a side effect of parsing a single
    /// `val`/`var` form — used by the tuple-destructuring desugaring
    /// (`val (a, b) = expr` expands to a temporary plus per-name
    /// bindings). `parse_block_impl` drains this buffer immediately
    /// before the return value of `parse_stmt`, preserving source
    /// order.
    pub pending_prelude_stmts: Vec<StmtRef>,
    /// BREAK-WITH-VALUE: the loops enclosing the cursor, innermost
    /// last, so a `break` knows which loop it leaves and whether that
    /// loop is a value (and so needs one). A closure body starts an
    /// empty stack of its own.
    pub loop_stack: Vec<LoopFrame>,
    /// CONCURRENCY A1: the `for` statements written `parallel for`.
    /// Handed to `File::parallel_loops` when the program is built —
    /// the loop itself is an ordinary `Stmt::For`, so a pass that
    /// does not care never learns a second shape.
    pub parallel_loops:
        rustc_hash::FxHashMap<StmtRef, crate::type_checker::SourceLocation>,
    /// CONCURRENCY B: the bodies written `spawn { ... }`, keyed by the
    /// body block. The expression itself is an ordinary call,
    /// `Task::__ready(<body>)`; see `File::spawn_blocks`.
    pub spawn_blocks: rustc_hash::FxHashMap<ExprRef, crate::ast::SpawnSite>,
    /// MODULE-SYSTEM P3: the full qualifier of a call written with
    /// more than one module segment (`a::b::f(..)` records `[a, b]`).
    /// Resolution uses the nearest segment, as it always has; this is
    /// what lets the rest be checked instead of dropped.
    pub call_paths: rustc_hash::FxHashMap<ExprRef, Vec<DefaultSymbol>>,
    /// ALLOC-CONTRACT: set while parsing an `ensures` predicate, so
    /// `old(...)` is recognised there and refused everywhere else.
    /// Cleared around the argument of an `old` so a nested
    /// `old(old(x))` — which would snapshot the same instant — is a
    /// parse error rather than a silently accepted no-op.
    pub(super) in_ensures_clause: bool,
    /// SMT §13.1: set while parsing a `verify "name" { }` body, where
    /// `any()` and `assume(c)` mean something.
    pub(super) in_verify_block: bool,
    /// `any()` calls not yet given a type by a `val x: T = any()`; one
    /// left over when the block ends is a parse error.
    pub(super) untyped_any: Vec<(ExprRef, crate::type_checker::SourceLocation)>,
    /// ALLOC-CONTRACT: the expressions collected from `old(...)` in
    /// the contract clauses of the function being parsed, in the
    /// order met. `parse_contract_clauses` takes this and hands it to
    /// the `Function` / `MethodFunction` it is building; each entry's
    /// index is the `N` in the `__old_N` identifier left behind in
    /// the clause.
    pub(super) old_exprs: Vec<ExprRef>,
    /// ALLOC-CONTRACT-SUGAR: the clause root the last budget sugar
    /// expanded to, and which counter it read. `parse_contract_clauses`
    /// compares the root against the finished clause to tell
    /// `ensures retains(0u64)` (a budget) from
    /// `ensures retains(0u64) && result > 0u64` (a plain predicate
    /// with a budget inside it).
    pub(super) last_alloc_budget: Option<(ExprRef, crate::ast::EnsuresKind)>,
    /// Counter feeding fresh synthetic identifiers (e.g.
    /// `__tuple_tmp_0`, `__tuple_tmp_1`) during desugaring.
    pub synthetic_counter: u32,
    /// Top-level `type Name = TargetType` aliases. Populated as the
    /// parser encounters each declaration; consulted in
    /// `parse_type_declaration` so that any subsequent occurrence of
    /// `Name` in a type position is replaced with `TargetType`. Forward
    /// references are NOT supported — the alias must be declared before
    /// its first use. Each entry stores `(generic_params, target)`:
    /// non-generic aliases have an empty params vector; generic aliases
    /// like `type Pair<T> = (T, T)` carry the parameter symbols and the
    /// target keeps `Generic(T)` placeholders that get substituted at
    /// the use site via `substitute_generics`.
    pub type_aliases: HashMap<DefaultSymbol, (Vec<DefaultSymbol>, TypeDecl)>,
    /// MODULE-IMPORTS D1: `import a.b as h` binds `h` to the module
    /// `a.b`, so `h::f(...)` means `b::f(...)`. Maps the alias to the
    /// module path's **last** segment, which is what a qualifier is
    /// matched against (MODULE-SYSTEM P2 resolves a qualifier against
    /// the tail of each module path).
    ///
    /// Substituting here rather than downstream is what keeps the
    /// alias from becoming a fourth name-resolution rule: the same
    /// question is already answered independently by the type
    /// checker, the tree-walker and the IR lowerer, and a rule that
    /// lives in three places drifts (`File::function_module_ranks`
    /// was dropped in one of them and a program type-checked against
    /// one function while running another). An import alias is
    /// file-local by definition, so the parser -- which sees exactly
    /// one file -- is the one place that can resolve it completely.
    ///
    /// Imports are parsed before any declaration, so every body in
    /// the file sees a complete map. Same shape and same
    /// no-forward-reference rule as `type_aliases` above.
    pub import_aliases: HashMap<DefaultSymbol, DefaultSymbol>,
    /// COMPILE-TIME-EVAL C5: the value of each top-level `const` whose
    /// initialiser is an integer literal, so an array length can name
    /// it: `const N: u64 = 3u64` then `val a: [i64; N]`.
    ///
    /// Populated as the parser meets each declaration, and consulted
    /// in `parse_type_declaration` — the same shape, and the same
    /// no-forward-references rule, as `type_aliases` above. It has to
    /// work this way round: a length is baked into `TypeDecl::Array`
    /// while parsing, and every later pass reads it as a number.
    ///
    /// Only literals and chains of them. Arithmetic would mean a
    /// fourth evaluator living in the parser, which is the thing
    /// `COMPILE_TIME_EVAL.md` exists to prevent; a length that needs
    /// computing is refused with a message saying so.
    pub const_lengths: HashMap<DefaultSymbol, u64>,
    /// Generic parameters declared on each `struct` / `enum`, by type
    /// name.
    ///
    /// Exists so `impl Container<T>` can mean what the language
    /// reference says it means — "the type parameter list on `impl` is
    /// implicit, re-using the parameter declared on `struct`". Without
    /// the declaration to compare against, the parser cannot tell that
    /// `T` from the `u8` in `impl Vec<u8>`: both are just a type
    /// argument at that position. Matching against the declaration is
    /// what distinguishes them, so the concrete-args form keeps
    /// working unchanged.
    ///
    /// Consequence: the type has to be declared before the `impl` that
    /// uses the implicit form. The explicit `impl<T> Container<T>`
    /// has no such ordering requirement.
    pub declared_type_generics: HashMap<DefaultSymbol, Vec<DefaultSymbol>>,
    /// Enclosing function, for `__builtin_function_name()`
    /// (DEBUG-OBS D5).
    ///
    /// Qualified the way a backtrace frame is (`S::boom`) so the two
    /// name the same thing. `None` outside any function body — a
    /// top-level `const` initialiser, say — where the macro reports
    /// `<toplevel>` rather than inventing a caller.
    pub current_function: Option<String>,
    /// Whether `current_function` is a free function or a `test`, whose
    /// name module integration qualifies (`File::function_name_sites`).
    /// A method is named by its type (`S::m`), as its frame is.
    pub current_function_is_free: bool,
    /// See `File::function_name_sites`.
    pub function_name_sites: Vec<ExprRef>,
    /// The type an `impl` block is for, so a method body can name
    /// itself `S::boom` (DEBUG-OBS D5).
    pub current_impl_target: Option<String>,
    /// Source file path for `__builtin_source_file()` substitution.
    /// `None` defaults to `"<source>"`. Set via `set_source_file` when
    /// the entry point knows the on-disk path (e.g. `interpreter` CLI,
    /// module loader); test / bench / inline-string parser sites
    /// typically leave it unset.
    pub source_file: Option<String>,
    /// Byte offset of the start of every line, built once in `new`.
    /// FRONTEND-PERF: `offset_to_line_col` used to walk the whole input
    /// from the top on every call (141 call sites), making the parse
    /// O(n²) on large files (20k lines ~100s). A binary search over
    /// this table is O(log lines) plus one line-length char count.
    line_starts: Vec<usize>,
}

/// Offsets where each line begins (line 1 starts at 0, every later
/// line right after a `\n`).
fn build_line_starts(input: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity(input.len() / 32 + 1);
    starts.push(0);
    for (i, b) in input.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

impl<'a> Parser<'a> {
    pub fn new(input: &'a str, string_interner: &'a mut DefaultStringInterner) -> Self {
        let source = LexerTokenSource::new(input);
        let builtin_symbols = BuiltinFunctionSymbols::new(string_interner);
        Parser {
            token_provider: TokenProvider::with_format_normalization(source, 128, 64),
            // Increased initial capacity for large codebases (1000-10000 lines)
            // Expression density: ~3000-5000 nodes per 1000 lines
            // Statement density: ~1500-2500 nodes per 1000 lines
            ast_builder: AstBuilder::with_capacity(16384, 8192),
            string_interner,
            builtin_symbols,
            errors: Vec::with_capacity(4),
            decl_error_floor: 0,
            keep_tree_on_error: false,
            input,
            recursion_depth: 0,
            max_recursion_depth: 500,
            normalization_context: TokenNormalizationContext::new(),
            context_stack: vec![ParseContext::Expression],
            pending_prelude_stmts: Vec::new(),
            loop_stack: Vec::new(),
            parallel_loops: rustc_hash::FxHashMap::default(),
            spawn_blocks: rustc_hash::FxHashMap::default(),
            declaration_spans: Vec::new(),
            pattern_sites: Vec::new(),
            call_paths: rustc_hash::FxHashMap::default(),
            synthetic_counter: 0,
            in_ensures_clause: false,
            in_verify_block: false,
            untyped_any: Vec::new(),
            old_exprs: Vec::new(),
            last_alloc_budget: None,
            type_aliases: HashMap::default(),
            import_aliases: HashMap::default(),
            const_lengths: HashMap::default(),
            declared_type_generics: HashMap::default(),
            source_file: None,
            current_function: None,
            current_function_is_free: false,
            function_name_sites: Vec::new(),
            current_impl_target: None,
            line_starts: build_line_starts(input),
        }
    }

    /// Set the source file path used by `__builtin_source_file()`
    /// substitution. Call this immediately after `Parser::new` from
    /// any entry point that knows the on-disk path (e.g. the
    /// interpreter binary's main loop, or the module loader).
    pub fn set_source_file(&mut self, path: impl Into<String>) {
        self.source_file = Some(path.into());
    }

    /// Borrow a substring of the original source. Used by
    /// `__builtin_dbg(expr)` to recover the textual form of `expr`
    /// from the byte range of its tokens.
    pub fn source_substring(&self, range: std::ops::Range<usize>) -> &str {
        &self.input[range]
    }

    /// Push a new parsing context onto the stack
    pub fn push_context(&mut self, context: ParseContext) {
        self.context_stack.push(context);
    }

    /// Pop the current parsing context from the stack
    pub fn pop_context(&mut self) {
        if self.context_stack.len() > 1 {
            self.context_stack.pop();
        }
    }

    /// Get the current parsing context
    pub fn current_context(&self) -> ParseContext {
        *self.context_stack.last().unwrap_or(&ParseContext::Expression)
    }

    /// ENUM-STRUCT-VARIANT: `Enum::Variant` as the one symbol a
    /// struct-variant literal (`E::A { x: 1u64 }`) or pattern
    /// (`E::A { x, .. }`) carries until the type checker resolves it.
    ///
    /// The literal and the pattern reuse the struct forms
    /// (`Expr::StructLiteral` / `Pattern::Struct`), which name one
    /// symbol; the parser cannot turn them into the tuple-variant forms
    /// itself, because the field order lives in the enum's
    /// declaration, which may come later or from a module. The checker
    /// splits the name at `::`, reorders, and rewrites -- nothing past
    /// it sees the joined symbol.
    pub fn enum_variant_path_symbol(&mut self, enum_name: DefaultSymbol, variant: DefaultSymbol) -> DefaultSymbol {
        let e = self.string_interner.resolve(enum_name).unwrap_or("").to_string();
        let v = self.string_interner.resolve(variant).unwrap_or("").to_string();
        self.string_interner.get_or_intern(format!("{e}::{v}"))
    }

    /// ENUM-STRUCT-VARIANT: the tokens after the current `{` read
    /// `name :` -- the start of a field list, not of a block or of match
    /// arms. Newlines between them are skipped. STRUCT-SUGAR-GAP: the
    /// shorthand `name ,` and `name }` open one too.
    pub fn brace_opens_field_list(&mut self) -> bool {
        let mut k = 1;
        while matches!(self.peek_n(k), Some(Kind::NewLine)) {
            k += 1;
        }
        if !matches!(self.peek_n(k), Some(Kind::Identifier(_))) {
            return false;
        }
        matches!(self.peek_n(k + 1), Some(Kind::Colon | Kind::Comma | Kind::BraceClose))
    }

    /// Check if struct literals are allowed in the current context
    pub fn is_struct_literal_allowed(&self) -> bool {
        match self.current_context() {
            ParseContext::Expression => true,
            ParseContext::Condition => false,
            ParseContext::Statement => false,
        }
    }

    pub fn peek(&mut self) -> Option<&Kind> {
        self.token_provider.peek()
    }

    pub fn peek_n(&mut self, pos: usize) -> Option<&Kind> {
        self.token_provider.peek_at(pos)
    }

    pub fn peek_position_n(&mut self, pos: usize) -> Option<&std::ops::Range<usize>> {
        self.token_provider.peek_position_at(pos)
    }

    pub fn current_position(&mut self) -> Option<&std::ops::Range<usize>> {
        self.token_provider.peek_position_at(0)
    }

    /// A [`SourceLocation`] for an arbitrary byte span, rather than
    /// for the token at the cursor. INTERP-DIAG-SPAN: the
    /// string-interpolation desugaring reports against spans it
    /// recorded before consuming the literal, so it cannot use
    /// [`current_source_location`].
    pub(super) fn location_from_span(
        &self,
        span: &std::ops::Range<usize>,
    ) -> SourceLocation {
        let (line, column) = self.offset_to_line_col(span.start);
        SourceLocation::new(line, column, span.start as u32, span.end as u32)
    }

    /// A span running from `start` to wherever the cursor now sits.
    ///
    /// A node's own location is the token that *names* it — a binary
    /// expression is located at its operator, a qualified path at its
    /// first segment. That is enough to point a caret at, but not
    /// enough to quote: `suggest_numeric_cast` builds its replacement
    /// out of the span's source text, so a span narrower than the
    /// expression yields an edit that does not mean what it says
    /// (`a + b` produced `+ as i64`). Callers that have just finished
    /// consuming a construct widen its location with this.
    ///
    /// The end is derived from the *start* of the following token and
    /// then walked back over whitespace, since the token source does
    /// not expose the previous token's end. Without the walk-back a
    /// span reaches to the next token — across the newline and the
    /// indentation when the construct ends a line — and the caret runs
    /// to the end of its line.
    pub fn span_to_cursor(&mut self, start: SourceLocation) -> SourceLocation {
        let cursor = self
            .current_position()
            .map(|p| p.start)
            .unwrap_or(self.input.len());
        let end = self.input[..cursor.min(self.input.len())]
            .trim_end()
            .len() as u32;
        SourceLocation::new(
            start.line,
            start.column,
            start.offset,
            end.max(start.end_offset),
        )
    }

    /// Get current source location with line and column information
    /// Record a name written in a pattern (`File::pattern_sites`); a
    /// binding's scope is set once the arm it guards has been parsed.
    pub(crate) fn record_pattern_name(
        &mut self,
        name: DefaultSymbol,
        owner: Option<DefaultSymbol>,
        at: SourceLocation,
    ) {
        self.pattern_sites.push(crate::ast::PatternSite { name, owner, at, scope_end: at.end_offset });
    }

    /// Give the bindings recorded since `from` (the pattern just
    /// parsed) the scope that ends at the cursor.
    pub(crate) fn scope_pattern_bindings(&mut self, from: usize, to: usize) {
        let end = self.current_position().map(|p| p.start).unwrap_or(self.input.len()) as u32;
        for site in &mut self.pattern_sites[from..to] {
            if site.owner.is_none() {
                site.scope_end = end;
            }
        }
    }

    pub fn current_source_location(&mut self) -> SourceLocation {
        if let Some(position) = self.current_position() {
            let offset = position.start;
            // The current token's extent, so a diagnostic anchored here
            // gets a caret the width of the token rather than a guess.
            let end = position.end;
            let (line, column) = self.offset_to_line_col(offset);
            SourceLocation::new(line, column, offset as u32, end as u32)
        } else {
            // Default location when no position is available (e.g., at EOF)
            let input_len = self.input.len();
            let (line, column) = self.offset_to_line_col(input_len);
            // Nothing left to underline at EOF.
            SourceLocation::new(line, column, input_len as u32, input_len as u32)
        }
    }

    /// Calculate line and column from absolute offset.
    ///
    /// FRONTEND-PERF: binary search over the precomputed line-start
    /// table. Line is 1-based; column is the 1-based count of chars
    /// from the start of the line to `offset` (not bytes — the old
    /// linear walk counted `char_indices`, so diagnostics report
    /// columns in characters).
    fn offset_to_line_col(&self, offset: usize) -> (u32, u32) {
        let offset = offset.min(self.input.len());
        // `partition_point` counts the line starts <= offset; the first
        // entry is 0 so the count is at least 1.
        let line_index = self.line_starts.partition_point(|&s| s <= offset) - 1;
        let line_start = self.line_starts[line_index];
        let column = self.input[line_start..offset].chars().count() as u32 + 1;
        (line_index as u32 + 1, column)
    }

    pub fn next(&mut self) {
        self.token_provider.advance();
    }

    pub fn line_count(&mut self) -> usize {
        self.token_provider.line_count()
    }

    /// Collect lexical failures recorded by the token source into
    /// `self.errors` as ordinary parse errors, so they surface through
    /// the existing parse-error reporting and fail the parse.
    ///
    /// The lexer *skips* a failing token (or a single character when
    /// no rule matched at all) and keeps going, so the parser runs to
    /// the end; the error is only recorded here. That is deliberate:
    /// the token source has no way to reach `self.errors`, and
    /// reporting the token stream's damage instead — "expected
    /// expression" at the next statement — is exactly the misleading
    /// diagnostic this replaces.
    ///
    /// Lex errors are inserted at the *front* of the error list: a
    /// lexical failure usually desynchronises the parse around it, so
    /// in the single-error path (`parse_program`) the root cause is
    /// what gets reported. The multi-error path sorts by position
    /// anyway, so the insertion order is invisible there.
    pub fn merge_lex_errors(&mut self) {
        let lex_errors = self.token_provider.drain_lex_errors();
        if lex_errors.is_empty() {
            return;
        }
        for lex in lex_errors {
            let start = lex.span.start.min(self.input.len());
            let mut end = lex.span.end.min(self.input.len());
            // A failed token can span several lines (an unterminated
            // string matches to end of input); quoting everything to
            // EOF would drown the message in the rest of the file.
            // Clamp to the end of the first line.
            if let Some(nl) = self.input[start..end].find('\n') {
                end = start + nl;
            }
            let (line, column) = self.offset_to_line_col(start);
            let text = &self.input[start..end];
            let error = ParserError::lex_error(
                SourceLocation::new(line, column, start as u32, end as u32),
                lex.kind.describe(text),
            );
            self.errors.insert(0, error);
        }
    }

    /// Push a synthetic token to the front of the token stream.
    /// Used for rewriting `>>` into two `>` tokens in nested generic contexts.
    pub(super) fn insert_token(&mut self, token: Kind) {
        self.token_provider.insert_token(token);
    }

    /// Insert a synthesized token with the span it should report
    /// (INTERP-DIAG-SPAN). See
    /// [`TokenProvider::insert_token_at`][super::token_source].
    pub(super) fn insert_token_at(
        &mut self,
        token: Kind,
        position: std::ops::Range<usize>,
    ) {
        self.token_provider.insert_token_at(token, position);
    }

    pub fn expect(&mut self, accept: &Kind) -> ParserResult<()> {
        let tk = self.peek();
        if tk.is_some() && *tk.unwrap() == *accept {
            self.next();
            Ok(())
        } else {
            let current = self.peek().cloned().unwrap_or(Kind::EOF);
            let location = self.current_source_location();
            Err(ParserError::generic_error(location,
                format!("expected {}, found {}", accept.describe_token(), current.describe_token())))
        }
    }

    pub fn expect_err(&mut self, accept: &Kind) -> ParserResult<()> {
        let tk = self.peek();
        if tk.is_some() && *tk.unwrap() == *accept {
            self.next();
            Ok(())
        } else {
            let found = self.peek().describe_token();
            let location = self.current_source_location();
            let error = ParserError::unexpected_token(
                location,
                format!("expected {}, found {found}", accept.describe_token()),
            );
            self.report_error(error);
            self.next();
            Ok(())
        }
    }

    /// Collect error without stopping parse, used for multiple error collection
    /// Where the declaration just parsed ends, for its `Node`: the end
    /// of the token after it, or the end of the input when there is
    /// none. The last declaration of a file used to get `0` here, an end
    /// before its own start (PARSER-DECL-END).
    pub(crate) fn declaration_end(&mut self) -> usize {
        match self.peek_position_n(0) {
            Some(position) => position.end,
            None => self.input.len(),
        }
    }

    /// The start of the declaration at the cursor and the name it
    /// declares, read ahead over modifiers (`pub`, `unsafe`, ...). `None`
    /// when the cursor is not at a declaration.
    pub(crate) fn declaration_start(&mut self) -> Option<crate::ast::DeclarationSpan> {
        let start = self.peek_position_n(0)?.start;
        let mut n = 0;
        loop {
            let here = self.peek_n(n).cloned();
            let next = self.peek_n(n + 1).cloned();
            match here {
                Some(Kind::Public) | Some(Kind::Extern) => n += 1,
                Some(Kind::Identifier(s)) if s == "unsafe" || s == "never_allocates" => n += 1,
                Some(Kind::Const) if matches!(next, Some(Kind::Function) | Some(Kind::Extern)) => n += 1,
                _ => break,
            }
        }
        let named = matches!(
            self.peek_n(n),
            Some(Kind::Function) | Some(Kind::Struct) | Some(Kind::Enum) | Some(Kind::Trait) | Some(Kind::Const) | Some(Kind::Type)
        );
        let is_decl = named || matches!(self.peek_n(n), Some(Kind::Impl));
        if !is_decl {
            return None;
        }
        let name = match (named, self.peek_n(n + 1)) {
            (true, Some(Kind::Identifier(s))) => Some(s.clone()),
            _ => None,
        };
        Some(crate::ast::DeclarationSpan { start, end: start, name })
    }

    /// Where the declaration just parsed ends: the start of the next
    /// token, or the end of the input.
    pub(crate) fn declaration_end_before_next(&mut self) -> usize {
        match self.peek_position_n(0) {
            Some(position) => position.start,
            None => self.input.len(),
        }
    }

    /// After a declaration failed to parse (diagnosis mode only): skip
    /// to the next token that starts a line with a declaration keyword,
    /// or to the end.
    pub(crate) fn skip_to_next_declaration(&mut self) {
        loop {
            let starts_declaration = match self.peek() {
                None | Some(Kind::EOF) => return,
                Some(Kind::Function) | Some(Kind::Struct) | Some(Kind::Enum) | Some(Kind::Trait)
                | Some(Kind::Impl) | Some(Kind::Const) | Some(Kind::Type) | Some(Kind::Public)
                | Some(Kind::Extern) => true,
                _ => false,
            };
            if starts_declaration && self.has_newline_before_current_token() {
                return;
            }
            self.next();
        }
    }

    /// Mark the start of a top-level declaration.
    ///
    /// LLM-LOOP P1: the parser resynchronises reliably at declaration
    /// boundaries but not inside one — after a bad token it keeps
    /// stumbling through the rest of the body, collecting consequences
    /// of the same mistake ("unexpected token: x", "unexpected token:
    /// }"). Those read as separate problems and send a reader chasing
    /// code that is fine. One report per declaration keeps the errors
    /// that are genuinely independent (one per broken declaration) and
    /// drops the derivative ones.
    pub fn begin_declaration(&mut self) {
        self.decl_error_floor = self.errors.len();
    }

    /// Record a parse error, subject to the one-per-declaration rule.
    pub fn report_error(&mut self, error: ParserError) {
        if self.errors.len() > self.decl_error_floor {
            return;
        }
        self.errors.push(error);
    }

    /// Record a parse error the parser has fully recovered from — one
    /// found by the shape of a few tokens, after which parsing goes on
    /// exactly as if the code had been right. It cannot be a
    /// consequence of an earlier mistake nor cause a later one, so it
    /// is always kept and does not use up the declaration's one report.
    pub fn report_recovered_error(&mut self, mut error: ParserError) {
        error.recovered = true;
        let nothing_reported_yet = self.errors.len() == self.decl_error_floor;
        self.errors.push(error);
        if nothing_reported_yet {
            self.decl_error_floor = self.errors.len();
        }
    }

    /// A declaration typed `f32` whose initializer is a suffix-less
    /// float literal (`val a: f32 = 1.5`): the fix is `1.5f32`, not
    /// the `f64` a literal gets by default. Only the literal that *is*
    /// the initializer — inside a larger expression the annotation
    /// says nothing about it.
    pub fn retarget_float_suffix(&mut self, since: usize, declared: &TypeDecl, value: ExprRef) {
        if !matches!(declared, TypeDecl::Float32) {
            return;
        }
        let Some(start) = self.ast_builder.location_pool.get_expr_location(&value).map(|l| l.offset)
        else {
            return;
        };
        for error in self.errors.iter_mut().skip(since) {
            if error.location.offset == start {
                error.use_f32_suffix();
            }
        }
    }

    pub fn collect_error(&mut self, error_msg: &str) {
        let location = self.current_source_location();
        let error = ParserError::unexpected_token(location, error_msg.to_string());
        self.report_error(error);
    }

    /// Check recursion depth using normalized complexity scoring
    pub fn check_and_increment_recursion(&mut self) -> ParserResult<()> {
        // Use significantly more aggressive depth management for format-independent parsing
        let complexity_score = self.normalization_context.complexity_score();

        // For format-normalized parsing, be much more permissive
        let base_depth = if self.token_provider.normalize_formatting { 800 } else { self.max_recursion_depth };
        let adjusted_max_depth = base_depth + (complexity_score / 2) as u32;

        if self.recursion_depth >= adjusted_max_depth {
            self.collect_error(&format!("Maximum recursion depth reached in parser (depth: {}, complexity: {}, adjusted_max: {})",
                                      self.recursion_depth, complexity_score, adjusted_max_depth));
            let location = self.current_source_location();
            return Err(ParserError::recursion_limit_exceeded(location));
        }
        self.recursion_depth += 1;
        Ok(())
    }

    /// Decrement recursion depth
    pub fn decrement_recursion(&mut self) {
        if self.recursion_depth > 0 {
            self.recursion_depth -= 1;
        }
    }

    /// Enter a nested structure context (for format-independent parsing)
    pub fn enter_nested_structure(&mut self, is_struct: bool) {
        self.normalization_context.enter_nested_structure(is_struct);
    }

    /// Exit a nested structure context
    pub fn exit_nested_structure(&mut self, is_struct: bool) {
        self.normalization_context.exit_nested_structure(is_struct);
    }

    /// Get current parsing complexity score
    pub fn get_complexity_score(&self) -> usize {
        self.normalization_context.complexity_score()
    }

    pub fn get_expr_pool(&self) -> &ExprPool {
        self.ast_builder.get_expr_pool()
    }

    pub fn get_stmt_pool(&self) -> &StmtPool {
        self.ast_builder.get_stmt_pool()
    }

    pub fn get_string_interner(&mut self) -> &mut DefaultStringInterner {
        self.string_interner
    }

    pub fn skip_newlines(&mut self) {
        while let Some(Kind::NewLine) = self.peek() {
            self.next();
        }
    }

    /// Check if there is a newline in the original source text before the current token.
    /// This is useful for disambiguating postfix operators (like `[`) from new expressions
    /// when format normalization removes newline tokens.
    pub fn has_newline_before_current_token(&mut self) -> bool {
        if let Some(position) = self.current_position() {
            let current_offset = position.start;
            if current_offset > 0 {
                // Scan backwards from current token to find the previous non-whitespace character
                let bytes = self.input.as_bytes();
                let mut i = current_offset;
                while i > 0 {
                    i -= 1;
                    let ch = bytes[i];
                    if ch == b'\n' {
                        return true;
                    }
                    if !ch.is_ascii_whitespace() {
                        return false;
                    }
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod offset_to_line_col_tests {
    use super::*;

    /// FRONTEND-PERF (a): pin the binary-search `offset_to_line_col`
    /// against the linear walk it replaced. Columns are counted in
    /// characters, not bytes — a multi-byte char before the offset
    /// advances the column by one (offset 6 in the input below is
    /// `c`, which follows the 3-byte `雪`), and lines are 1-based with
    /// the first line starting at offset 0.
    #[test]
    fn offset_to_line_col_counts_characters_and_lines() {
        let mut interner = DefaultStringInterner::new();
        // a b \n 雪(3 bytes) c \n
        let input = "ab\n\u{96ea}c\n";
        let parser = Parser::new(input, &mut interner);
        assert_eq!(parser.offset_to_line_col(0), (1, 1));
        assert_eq!(parser.offset_to_line_col(1), (1, 2));
        assert_eq!(parser.offset_to_line_col(2), (1, 3));
        assert_eq!(parser.offset_to_line_col(3), (2, 1)); // `雪` first byte
        assert_eq!(parser.offset_to_line_col(6), (2, 2)); // `c` — one char after `雪`
        assert_eq!(parser.offset_to_line_col(7), (2, 3)); // `\n` on line 2
        assert_eq!(parser.offset_to_line_col(8), (3, 1)); // EOF after trailing `\n`
    }

    #[test]
    fn offset_past_end_clamps_to_input_len() {
        let mut interner = DefaultStringInterner::new();
        let input = "hi";
        let parser = Parser::new(input, &mut interner);
        assert_eq!(parser.offset_to_line_col(99), (1, 3)); // clamps to len 2 -> column 3
    }
}

/// One loop enclosing the parser's cursor (BREAK-WITH-VALUE).
#[derive(Debug, Clone, Copy)]
pub struct LoopFrame {
    pub label: Option<DefaultSymbol>,
    /// The hidden `var` a `loop` keeps a `break <value>` in. `None`
    /// for `while` / `for`, which cannot be values.
    pub value: Option<DefaultSymbol>,
    /// How many `break`s leave this loop with a value, and without.
    /// A `loop` with any of the first is a value, and then may not
    /// have any of the second.
    pub value_breaks: u32,
    pub plain_breaks: u32,
    /// Where the first plain `break` is, for the error when both kinds
    /// turn up.
    pub first_plain: Option<crate::type_checker::SourceLocation>,
}
