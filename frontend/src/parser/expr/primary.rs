use crate::token::DescribeToken;
use crate::ast::*;
use crate::token::{Kind, StringPart};
use crate::format_spec::FormatSpec;
use crate::parser::core::Parser;
use crate::parser::error::{ParserResult, ParserError};
use string_interner::DefaultSymbol;
use crate::type_checker::SourceLocation;

use super::{
    parse_logical_expr, parse_block, parse_expr_list,
    parse_if, parse_with, parse_dict_literal, parse_match,
    parse_postfix, try_intercept_parser_macro,
};

/// `__simd_shuffle(a, b, [k...])` — replace the mask array literal
/// with the two packed `u64` words every later pass reads
/// ([`SimdOp::pack_shuffle_mask`]).
///
/// In the parser because the fold is purely syntactic and because
/// *every* consumer has to see the folded form. Doing it during type
/// checking would not: three drivers run the checker with their own
/// statement loops, and several expression positions — a bare
/// expression statement, a binary operand, an `if` condition — never
/// reach the prologue in `visit_expr` where the other SIMD rewrites
/// live. The mask is also not a value: leaving the array in the tree
/// would make the tree-walker allocate one per call, since it
/// evaluates every argument of an intrinsic.
///
/// Only the *encoding* is decided here. Whether the mask has one
/// index per lane and whether each index is in range needs the
/// vector type, so it is checked in
/// `type_checker::simd::check_simd_shuffle` — a mask this cannot
/// read is left alone for that routine to report against the lane
/// count it can name.
fn fold_simd_shuffle_mask(parser: &mut Parser, args: &[ExprRef]) -> Option<Vec<ExprRef>> {
    if args.len() != SimdOp::Shuffle.arity() {
        return None;
    }
    let Some(Expr::ArrayLiteral(elements)) =
        parser.ast_builder.get_expr_pool().get(&args[2])
    else {
        return None;
    };
    let mut indices = Vec::with_capacity(elements.len());
    for element in &elements {
        indices.push(shuffle_mask_index(parser, element)?);
    }
    let (lo, hi) = SimdOp::pack_shuffle_mask(&indices)?;
    Some(vec![
        args[0],
        args[1],
        parser.ast_builder.add_expr(Expr::UInt64(lo)),
        parser.ast_builder.add_expr(Expr::UInt64(hi)),
    ])
}

/// One mask entry, which has to be a non-negative integer literal.
/// A suffix-less literal is still `Expr::Number` at this point, so
/// both spellings (`0` and `0u64`) are read.
fn shuffle_mask_index(parser: &Parser, element: &ExprRef) -> Option<u64> {
    match parser.ast_builder.get_expr_pool().get(element)? {
        Expr::UInt64(v) => Some(v),
        Expr::Int64(v) if v >= 0 => Some(v as u64),
        Expr::UInt32(v) => Some(v as u64),
        Expr::UInt16(v) => Some(v as u64),
        Expr::UInt8(v) => Some(v as u64),
        Expr::Int32(v) if v >= 0 => Some(v as u64),
        Expr::Number(sym) => parser
            .string_interner
            .resolve(sym)
            .and_then(|s| s.parse::<u64>().ok()),
        _ => None,
    }
}

/// Parse bracket access syntax: [index], [start..end], [..end], [start..], [..]
pub(super) fn parse_bracket_access(parser: &mut Parser, object_expr: ExprRef, location: crate::type_checker::SourceLocation) -> ParserResult<ExprRef> {
    if parser.peek() == Some(&Kind::DotDot) {
        parser.next();
        if parser.peek() == Some(&Kind::BracketClose) {
            parser.next();
            let slice_info = SliceInfo::range_slice(None, None);
            Ok(parser.ast_builder.slice_access_expr(object_expr, slice_info, Some(location)))
        } else {
            let end = parse_logical_expr(parser)?;
            parser.expect_err(&Kind::BracketClose)?;
            let slice_info = SliceInfo::range_slice(None, Some(end));
            Ok(parser.ast_builder.slice_access_expr(object_expr, slice_info, Some(location)))
        }
    } else {
        let first_expr = parse_logical_expr(parser)?;
        if parser.peek() == Some(&Kind::DotDot) {
            parser.next();
            if parser.peek() == Some(&Kind::BracketClose) {
                parser.next();
                let slice_info = SliceInfo::range_slice(Some(first_expr), None);
                Ok(parser.ast_builder.slice_access_expr(object_expr, slice_info, Some(location)))
            } else {
                let end = parse_logical_expr(parser)?;
                parser.expect_err(&Kind::BracketClose)?;
                let slice_info = SliceInfo::range_slice(Some(first_expr), Some(end));
                Ok(parser.ast_builder.slice_access_expr(object_expr, slice_info, Some(location)))
            }
        } else {
            parser.expect_err(&Kind::BracketClose)?;
            let slice_info = SliceInfo::single_element(first_expr);
            Ok(parser.ast_builder.slice_access_expr(object_expr, slice_info, Some(location)))
        }
    }
}

/// Parse a closure / lambda literal: `fn(params) -> Ret { body }`.
fn parse_closure_expr(parser: &mut Parser) -> ParserResult<ExprRef> {
    let location = parser.current_source_location();
    parser.expect_err(&Kind::Function)?;
    parser.expect_err(&Kind::ParenOpen)?;
    let params = parser.parse_param_def_list(vec![])?;
    parser.expect_err(&Kind::ParenClose)?;
    let return_type = if parser.peek() == Some(&Kind::Arrow) {
        parser.next();
        Some(parser.parse_type_declaration()?)
    } else {
        None
    };
    // A `break` in a closure body cannot leave a loop around the
    // closure, so the body starts with no enclosing loops.
    let outer_loops = std::mem::take(&mut parser.loop_stack);
    let body = parse_block(parser);
    parser.loop_stack = outer_loops;
    let body = body?;
    Ok(parser.ast_builder.closure_expr(params, return_type, body, Some(location)))
}

/// String interpolation desugaring: `"hello {x}"` → concat chain.
fn parse_interpolated_string(parser: &mut Parser) -> ParserResult<ExprRef> {
    let parts: Vec<StringPart> = match parser.peek() {
        Some(Kind::InterpolatedString(p)) => p.clone(),
        _ => return Err(ParserError::generic_error(
            parser.current_source_location(),
            "parse_interpolated_string called without InterpolatedString token".to_string(),
        )),
    };
    // INTERP-DIAG-SPAN: the literal's own span, used for the tokens
    // this desugaring invents (`concat`, the builtin name, parens).
    // Sub-expression tokens get their real position instead — see
    // below — so only the scaffolding points at the literal as a
    // whole.
    let literal_span = parser
        .peek_position_n(0)
        .cloned()
        .unwrap_or(0..0);
    // The scaffolding tokens sit at the literal's *closing* quote
    // rather than its start. Position-sensitive parse rules read the
    // source immediately before a token — `has_newline_before_current_token`
    // decides whether a `(` opens this field's argument list or a new
    // statement — and a literal that starts a line (`\n    "a {b}"`)
    // would otherwise make the synthesized `.concat(` look like a
    // fresh expression. Anchoring at the closing quote puts a
    // non-whitespace byte immediately before every synthesized token.
    let scaffold_span = literal_span.end.saturating_sub(1)..literal_span.end;
    parser.next();

    let parts: Vec<StringPart> = parts
        .into_iter()
        .filter(|p| !matches!(p, StringPart::Literal(s) if s.is_empty()))
        .collect();

    if parts.is_empty() {
        let location = parser.current_source_location();
        let sym = parser.string_interner.get_or_intern("");
        return Ok(parser.ast_builder.string_expr(sym, Some(location)));
    }

    // (token, span) pairs — see `literal_span` / `scaffold_span` above.
    let mut tokens: Vec<(Kind, std::ops::Range<usize>)> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            tokens.push((Kind::Dot, scaffold_span.clone()));
            tokens.push((Kind::Identifier("concat".to_string()), scaffold_span.clone()));
            tokens.push((Kind::ParenOpen, scaffold_span.clone()));
        }
        match part {
            StringPart::Literal(s) => {
                tokens.push((Kind::String(s.clone()), scaffold_span.clone()));
            }
            StringPart::Expr { text: expr_text, spec, offset } => {
                // STR-INTERP-FMT: a segment carrying a spec lowers to
                // `__builtin_format(expr, <packed>)` instead of
                // `__builtin_to_string(expr)`. The spec is constant
                // here, so it is validated and packed at parse time —
                // the backends only ever see one extra u64 argument.
                // A spec that asks for nothing (`"{x:}"`) keeps the
                // plain `to_string` shape.
                let packed = match spec {
                    Some(spec_text) => match FormatSpec::parse(spec_text) {
                        Ok(parsed) if parsed.is_default() => None,
                        Ok(parsed) => Some(parsed.pack()),
                        Err(reason) => {
                            // Collect rather than bail: returning `Err`
                            // here leaves the synthesized token stream
                            // half-built, and the recovery path then
                            // reports whatever it trips over next
                            // instead of the spec that is actually
                            // wrong. Recording the diagnostic and
                            // rendering the segment without a spec
                            // keeps the rest of the parse honest.
                            let location = parser.location_from_span(&literal_span);
                            parser.report_error(ParserError::unexpected_token(
                                location,
                                format!(
                                    "invalid format spec `{{{}:{}}}`: {}",
                                    expr_text, spec_text, reason
                                ),
                            ));
                            None
                        }
                    },
                    None => None,
                };
                let builtin_name = if packed.is_some() {
                    "__builtin_format"
                } else {
                    "__builtin_to_string"
                };
                tokens.push((Kind::Identifier(builtin_name.to_string()), scaffold_span.clone()));
                tokens.push((Kind::ParenOpen, scaffold_span.clone()));
                let mut sub_lex = crate::parser::core::lexer::Lexer::new(expr_text, 1, None);
                loop {
                    match sub_lex.yylex() {
                        Ok(tok) => {
                            if matches!(tok.kind, Kind::NewLine | Kind::Comment(_)) {
                                continue;
                            }
                            // INTERP-DIAG-SPAN: the sub-lexer counts
                            // from zero within `expr_text`; shift by
                            // where that text starts in the file so
                            // diagnostics land on the sub-expression
                            // the user wrote.
                            let span = (offset + tok.position.start)..(offset + tok.position.end);
                            tokens.push((tok.kind, span));
                        }
                        Err(crate::parser::core::lexer::Error::EOF) => break,
                        Err(e) => {
                            return Err(ParserError::generic_error(
                                parser.current_source_location(),
                                format!(
                                    "invalid expression in string interpolation `{}`: lex error {:?}",
                                    expr_text, e
                                ),
                            ));
                        }
                    }
                }
                if let Some(code) = packed {
                    tokens.push((Kind::Comma, scaffold_span.clone()));
                    tokens.push((Kind::UInt64(code), scaffold_span.clone()));
                }
                tokens.push((Kind::ParenClose, scaffold_span.clone()));
            }
        }
        if i > 0 {
            tokens.push((Kind::ParenClose, scaffold_span.clone()));
        }
    }

    for (tok, span) in tokens.into_iter().rev() {
        parser.insert_token_at(tok, span);
    }

    parse_postfix(parser)
}

/// Parse `(a, b)` tuple or `(expr)` grouped expression.
fn parse_tuple_or_grouped_expr(parser: &mut Parser) -> ParserResult<ExprRef> {
    let open = parser.current_source_location();
    parser.next();
    parser.skip_newlines();
    if parser.peek() == Some(&Kind::ParenClose) {
        parser.next();
        let location = parser.span_to_cursor(open);
        return Ok(parser.ast_builder.tuple_literal_expr(vec![], Some(location)));
    }
    let first = parser.parse_expr_impl()?;
    parser.skip_newlines();
    if parser.peek() == Some(&Kind::Comma) {
        let mut elements = vec![first];
        loop {
            parser.next();
            parser.skip_newlines();
            if parser.peek() == Some(&Kind::ParenClose) {
                break;
            }
            elements.push(parser.parse_expr_impl()?);
            parser.skip_newlines();
            if parser.peek() != Some(&Kind::Comma) {
                break;
            }
        }
        parser.expect_err(&Kind::ParenClose)?;
        let location = parser.span_to_cursor(open);
        Ok(parser.ast_builder.tuple_literal_expr(elements, Some(location)))
    } else {
        parser.expect_err(&Kind::ParenClose)?;
        Ok(first)
    }
}

/// Top-level primary dispatch.
pub fn parse_primary(parser: &mut Parser) -> ParserResult<ExprRef> {
    parse_primary_impl(parser)
}

fn parse_primary_impl(parser: &mut Parser) -> ParserResult<ExprRef> {
    if matches!(parser.peek(), Some(Kind::Function))
        && matches!(parser.peek_n(1), Some(Kind::ParenOpen))
    {
        return parse_closure_expr(parser);
    }
    if matches!(parser.peek(), Some(Kind::InterpolatedString(_))) {
        return parse_interpolated_string(parser);
    }
    if matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "spawn")
        && matches!(parser.peek_n(1), Some(Kind::BraceOpen))
    {
        return parse_spawn(parser);
    }
    // SMT §13.1: inside a `verify` block, `any()` and `assume(c)`.
    if parser.in_verify_block
        && matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "any" || s == "assume")
        && matches!(parser.peek_n(1), Some(Kind::ParenOpen))
    {
        return parse_verify_builtin(parser);
    }
    // SMT §12: `forall i in a..b { e }` / `exists ...`. Contextual: only
    // a keyword when a name and `in` follow, so `val forall = 1u64`
    // keeps working.
    if matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "forall" || s == "exists")
        && matches!(parser.peek_n(1), Some(Kind::Identifier(_)))
        && matches!(parser.peek_n(2), Some(Kind::In))
    {
        return parse_quantifier(parser);
    }
    match parser.peek() {
        Some(Kind::ParenOpen) => parse_tuple_or_grouped_expr(parser),
        Some(ref kind) if kind.is_keyword() && !matches!(kind, Kind::True | Kind::False | Kind::Null | Kind::If | Kind::Dict | Kind::Self_ | Kind::With | Kind::Ambient | Kind::Match | Kind::Loop) => {
            let location = parser.current_source_location();
            Err(ParserError::generic_error(location, "parse_primary_impl: reserved keyword cannot be used as identifier".to_string()))
        }
        Some(Kind::Identifier(s)) => {
            let s = s.to_string();
            let s = parser.string_interner.get_or_intern(s);
            // LLM-LOOP P2: capture the identifier's own span before
            // consuming it. Everything built below (calls, indexing,
            // qualified paths) used to be located at whatever token
            // followed the name -- so a `foo(...)` diagnostic pointed
            // its caret at the `(` instead of at `foo`.
            let name_location = parser.current_source_location();
            parser.next();
            parse_primary_after_identifier(parser, s, name_location)
        }
        _ => parse_primary_atom_or_form(parser),
    }
}

/// CONCURRENCY B: `spawn { body }`.
///
/// `spawn` is contextual — a keyword only when a `{` follows — so a
/// program's own `spawn` function or binding is untouched. The result
/// is the call a sequential lane runs, `Task::__ready(body)`: the body
/// in place and its value wrapped as a finished task. The body is
/// recorded in `spawn_blocks`, which is what the later passes key on.
///
/// The body starts with no enclosing loops, as a closure's does: it is
/// a function of its own on a compiled lane, so a `break` in it has
/// nothing to leave.
fn parse_spawn(parser: &mut Parser) -> ParserResult<ExprRef> {
    let at = parser.current_source_location();
    parser.next();
    let outer_loops = std::mem::take(&mut parser.loop_stack);
    let body = super::parse_block(parser);
    parser.loop_stack = outer_loops;
    let body = body?;
    // `{ val __spawn_N = body  Task::__ready(__spawn_N) }`: the body's
    // value is bound before it is handed over, because the compiled
    // lanes cannot pass a block of compound type as a call argument.
    let n = parser.spawn_blocks.len();
    let temp = parser.string_interner.get_or_intern(format!("__spawn_{n}"));
    let function = parser.string_interner.get_or_intern(format!("__spawn_body_{n}"));
    let run = parser.string_interner.get_or_intern(format!("__spawn_run_{n}"));
    let bind = parser.ast_builder.val_stmt(temp, None, body, Some(at));
    let task = parser.string_interner.get_or_intern("Task");
    let ready = parser.string_interner.get_or_intern("__ready");
    let value = parser.ast_builder.identifier_expr(temp, Some(at));
    let call = parser.ast_builder.add_expr_with_location(
        crate::ast::Expr::AssociatedFunctionCall(task, ready, vec![value]),
        Some(at),
    );
    let tail = parser.ast_builder.expression_stmt(call, Some(at));
    let wrapper = parser.ast_builder.block_expr(vec![bind, tail], Some(at));
    parser.spawn_blocks.insert(
        body,
        crate::ast::SpawnSite { at, binding: bind, function, run, wrapper },
    );
    Ok(wrapper)
}

/// ALLOC-CONTRACT: `old(expr)` in an `ensures` clause — the value
/// `expr` had on entry to the function.
///
/// Desugared here rather than carried as its own AST node: the
/// expression is moved to the function's `old_exprs` list and the call
/// is replaced by a reference to the synthetic binding `__old_<index>`
/// that every backend materialises on entry. Backends therefore see an
/// ordinary identifier, and `old` stays a contextual name that
/// programs can still use for their own functions and variables
/// everywhere else.
fn parse_old_snapshot(
    parser: &mut Parser,
    location: crate::type_checker::SourceLocation,
) -> ParserResult<ExprRef> {
    debug_assert!(parser.in_ensures_clause, "caller checks the context");
    parser.expect_err(&Kind::ParenOpen)?;
    // A nested `old` would snapshot the same instant as the outer one,
    // so it is refused rather than silently accepted as a no-op.
    parser.in_ensures_clause = false;
    let inner = parser.parse_expr_impl();
    parser.in_ensures_clause = true;
    let inner = inner?;
    parser.expect_err(&Kind::ParenClose)?;

    let index = parser.old_exprs.len();
    parser.old_exprs.push(inner);
    let sym = parser
        .string_interner
        .get_or_intern(format!("__old_{index}"));
    Ok(parser.ast_builder.identifier_expr(sym, Some(location)))
}

/// ALLOC-CONTRACT-SUGAR: the counter an allocation-budget clause reads,
/// or `None` for any other name.
///
/// Three axes, because they answer different questions and collapsing
/// them would make the sugar say less than the expression it replaces:
/// a zero `retains` delta also holds for a function that allocated and
/// freed, while a zero `allocates` delta means nothing was requested
/// at all.
fn alloc_budget_stat(name: &str) -> Option<crate::ast::MemStat> {
    match name {
        // "requested this much, in total"
        "allocates" => Some(crate::ast::MemStat::CumulativeBytes),
        // "did not hand back this much"
        "retains" => Some(crate::ast::MemStat::LiveBytes),
        // "asked the allocator this many times"
        "allocations" => Some(crate::ast::MemStat::AllocCount),
        _ => None,
    }
}

/// ALLOC-CONTRACT-SUGAR: `allocates(N)` / `retains(N)` /
/// `allocations(N)` in an `ensures` clause.
///
/// Desugars to `counter() <= old(counter()) + N`, reusing the
/// `old(...)` machinery for the entry snapshot. Note the shape:
/// **not** `counter() - old(counter()) <= N`, which is what one writes
/// by hand and which panics with a u64 underflow whenever the counter
/// goes *down* — a function that frees a pointer it was handed leaves
/// `live_bytes` below where it started. Moving the term to the other
/// side says the same thing and cannot wrap.
fn parse_alloc_budget(
    parser: &mut Parser,
    stat: crate::ast::MemStat,
    location: crate::type_checker::SourceLocation,
) -> ParserResult<ExprRef> {
    use crate::ast::BuiltinFunction;

    parser.expect_err(&Kind::ParenOpen)?;
    // The budget is an ordinary expression, but it is evaluated at
    // exit like the rest of the clause — `old` inside it would be a
    // different question, so the context is dropped while it parses.
    parser.in_ensures_clause = false;
    let budget = parser.parse_expr_impl();
    parser.in_ensures_clause = true;
    let budget = budget?;
    parser.expect_err(&Kind::ParenClose)?;

    let entry_read = parser.ast_builder.builtin_call_expr(
        BuiltinFunction::MemStat(stat),
        vec![],
        Some(location),
    );
    let index = parser.old_exprs.len();
    parser.old_exprs.push(entry_read);
    let old_sym = parser
        .string_interner
        .get_or_intern(format!("__old_{index}"));
    let entry_value = parser.ast_builder.identifier_expr(old_sym, Some(location));

    let limit = parser.ast_builder.binary_expr(
        Operator::IAdd,
        entry_value,
        budget,
        Some(location),
    );
    let current = parser.ast_builder.builtin_call_expr(
        BuiltinFunction::MemStat(stat),
        vec![],
        Some(location),
    );
    let clause = parser
        .ast_builder
        .binary_expr(Operator::LE, current, limit, Some(location));
    parser.last_alloc_budget = Some((
        clause,
        crate::ast::EnsuresKind::AllocBudget { stat, old_index: index },
    ));
    Ok(clause)
}

/// Parse what follows an identifier head in primary position.
fn parse_primary_after_identifier(
    parser: &mut Parser,
    name: DefaultSymbol,
    name_location: crate::type_checker::SourceLocation,
) -> ParserResult<ExprRef> {
    // ALLOC-CONTRACT: `old(...)` is contextual — only a call spelled
    // `old` directly inside an `ensures` clause means the snapshot.
    if parser.peek() == Some(&Kind::ParenOpen) && parser.in_ensures_clause {
        let spelling = parser.string_interner.resolve(name).map(str::to_string);
        if spelling.as_deref() == Some("old") {
            return parse_old_snapshot(parser, name_location);
        }
        // ALLOC-CONTRACT-SUGAR: same contextual treatment — a program
        // that already has a function called `allocates` keeps it
        // everywhere except inside an `ensures` clause.
        if let Some(stat) = spelling.as_deref().and_then(alloc_budget_stat) {
            return parse_alloc_budget(parser, stat, name_location);
        }
    }
    if parser.peek() == Some(&Kind::DoubleColon) {
        // POINTER P1: the builtin type-argument form,
        // `__builtin_sizeof::<T>()`. Only `sizeof` takes a type
        // argument today, so the interception is keyed on the builtin
        // symbol: any other `name::<` still flows into the
        // qualified-path branch below and reports its own error.
        // The type is parsed without generic context, so a generic
        // parameter arrives as `TypeDecl::Identifier(T)` — every
        // backend resolves that through its active substitution, the
        // same way a named type argument resolves through the
        // struct / enum tables.
        // MEMORY-ACCESS M1: `__builtin_ptr_read::<T>(p, off)` joins
        // `sizeof` in taking a type argument, so the two share the
        // `::<T>` parse and differ only in what follows it.
        let typed_builtin = if parser.peek_n(1) == Some(&Kind::LT) {
            match parser.builtin_symbols.symbol_to_builtin(name) {
                Some(BuiltinFunction::SizeOf) => Some(false),
                Some(BuiltinFunction::PtrRead) => Some(true),
                // ELEMENT-BORROW E1: same `::<T>` shape, answering a
                // borrow instead of a value.
                Some(BuiltinFunction::PtrRef) => Some(true),
                _ => None,
            }
        } else {
            None
        };
        if let Some(takes_args) = typed_builtin {
            parser.next(); // consume `::`
            parser.next(); // consume `<`
            let empty_generic_context = rustc_hash::FxHashSet::default();
            let ty = parser.parse_type_declaration_with_generic_context(&empty_generic_context)?;
            parser.expect_err(&Kind::GT)?;
            parser.expect_err(&Kind::ParenOpen)?;
            let args = if takes_args {
                let args = parse_expr_list(parser, vec![])?;
                parser.expect_err(&Kind::ParenClose)?;
                args
            } else {
                parser.expect_err(&Kind::ParenClose)?;
                vec![]
            };
            // Span the whole `__builtin_sizeof::<T>()`, not just the name.
            let location = parser.span_to_cursor(name_location);
            let func = if takes_args {
                match parser.builtin_symbols.symbol_to_builtin(name) {
                    Some(BuiltinFunction::PtrRef) => BuiltinFunction::PtrRefTyped(ty),
                    _ => BuiltinFunction::PtrReadTyped(ty),
                }
            } else {
                BuiltinFunction::SizeOfType(ty)
            };
            return Ok(parser.ast_builder.builtin_call_expr(func, args, Some(location)));
        }
        let mut qualified_path = vec![name];
        while parser.peek() == Some(&Kind::DoubleColon) {
            parser.next();
            if let Some(Kind::Identifier(next_part)) = parser.peek() {
                let next_part = next_part.to_string();
                let next_symbol = parser.string_interner.get_or_intern(next_part);
                qualified_path.push(next_symbol);
                parser.next();
            } else {
                parser.collect_error("expected identifier after '::'");
                break;
            }
        }
        // MODULE-IMPORTS D1: `import a.b as h` makes `h::f(...)` mean
        // `b::f(...)`. Only the leading segment is a module
        // qualifier, and the substitution happens here so that
        // nothing downstream -- type checker, tree-walker, IR
        // lowerer -- has to learn about aliases at all
        // (`Parser::import_aliases` says why that matters).
        if qualified_path.len() > 1
            && let Some(target) = parser.import_aliases.get(&qualified_path[0]).copied()
        {
            qualified_path[0] = target;
        }
        let field_list_follows = qualified_path.len() == 2
            && matches!(parser.peek(), Some(Kind::BraceOpen))
            && parser.is_struct_literal_allowed()
            && parser.brace_opens_field_list();
        return match parser.peek() {
            // ENUM-STRUCT-VARIANT: `E::A { x: 1u64, y: 2u64 }`. Only
            // where a struct literal may appear, and only when the
            // brace opens a field list -- `match E::A { E::A => .. }`
            // and `if c == E::A { .. }` keep their meaning.
            Some(Kind::BraceOpen) if field_list_follows => {
                parser.next(); // `{`
                let (fields, base) = parse_struct_literal_fields(parser, vec![])?;
                parser.expect_err(&Kind::BraceClose)?;
                let location = parser.span_to_cursor(name_location);
                if base.is_some() {
                    return Err(ParserError::generic_error(
                        location,
                        "`..base` is not available for an enum variant: write every field".to_string(),
                    ));
                }
                let path = parser.enum_variant_path_symbol(qualified_path[0], qualified_path[1]);
                Ok(parser.ast_builder.struct_literal_expr(path, fields, Some(location)))
            }
            Some(Kind::ParenOpen) => {
                let location = name_location;
                parser.next();
                let args = parse_expr_list(parser, vec![])?;
                parser.expect_err(&Kind::ParenClose)?;
                if qualified_path.len() == 2 {
                    let struct_name = qualified_path[0];
                    let function_name = qualified_path[1];
                    Ok(parser.ast_builder.associated_function_call_expr(struct_name, function_name, args, Some(location)))
                } else {
                    // MODULE-SYSTEM P3: a longer path used to become a
                    // *bare* call — every segment dropped, so
                    // `zzz::math::min_i64(..)` resolved as
                    // `min_i64(..)` and a path nobody could follow was
                    // accepted in silence. The call keeps the shape
                    // resolution uses (the nearest qualifier), and the
                    // whole path is recorded beside the tree for
                    // `check_module_paths` to verify.
                    let function_name = qualified_path.last().copied().unwrap_or(name);
                    let nearest = qualified_path[qualified_path.len() - 2];
                    let call = parser.ast_builder.associated_function_call_expr(
                        nearest,
                        function_name,
                        args,
                        Some(location),
                    );
                    let mut segments = qualified_path.clone();
                    segments.pop();
                    parser.call_paths.insert(call, segments);
                    Ok(call)
                }
            }
            _ => {
                // Span the whole path (`math::add`), not the token
                // after it — same defect as the bare-identifier arm.
                let location = parser.span_to_cursor(name_location);
                Ok(parser.ast_builder.qualified_identifier_expr(qualified_path, Some(location)))
            }
        };
    }

    let struct_literal_allowed = parser.is_struct_literal_allowed();
    match parser.peek() {
        Some(Kind::ParenOpen) => {
            let location = name_location;
            if let Some(rewritten) = try_intercept_parser_macro(parser, name, location)? {
                return Ok(rewritten);
            }
            parser.next();
            let args = parse_expr_list(parser, vec![])?;
            parser.expect_err(&Kind::ParenClose)?;
            if let Some(builtin_func) = parser.builtin_symbols.symbol_to_builtin(name) {
                // MEMORY-ACCESS: the untyped `__builtin_ptr_read(p, off)`
                // took its width from the surrounding annotation, which
                // made the read a statement rather than an expression
                // and let three engines give three answers. It is gone;
                // the element type is part of the call.
                if matches!(builtin_func, BuiltinFunction::PtrRead) {
                    return Err(ParserError::generic_error(
                        location,
                        "`__builtin_ptr_read` needs its element type: write \
                         `__builtin_ptr_read::<T>(p, offset)`"
                            .to_string(),
                    ));
                }
                // SIMD: `__simd_shuffle`'s mask is a constant, not a
                // value. Fold it here so nothing downstream sees the
                // array literal.
                let args = match builtin_func {
                    BuiltinFunction::Simd(SimdOp::Shuffle) => {
                        fold_simd_shuffle_mask(parser, &args).unwrap_or(args)
                    }
                    _ => args,
                };
                if matches!(builtin_func, BuiltinFunction::Assert) && at_assert_by(parser) {
                    return parse_assert_by(parser, args, location);
                }
                Ok(parser.ast_builder.builtin_call_expr(builtin_func, args, Some(location)))
            } else {
                Ok(parser.ast_builder.call_expr(name, args, Some(location)))
            }
        }
        Some(Kind::BracketOpen) => {
            let location = parser.current_source_location();
            parser.next();
            let object_ref = parser.ast_builder.identifier_expr(name, None);
            let access = parse_bracket_access(parser, object_ref, location)?;
            // `a[0]` never reaches the postfix loop's re-spanning pass,
            // so widen it here: located at the `[`, it quotes as `[`.
            let span = parser.span_to_cursor(name_location);
            parser.ast_builder.get_location_pool_mut().set_expr_location(&access, span);
            Ok(access)
        }
        Some(Kind::BraceOpen) if struct_literal_allowed => {
            parser.next();
            let (fields, base) = parse_struct_literal_fields(parser, vec![])?;
            parser.expect_err(&Kind::BraceClose)?;
            // From the type name through the closing brace, so the
            // caret covers `P { x: 1u64 }` rather than the `{`.
            let location = parser.span_to_cursor(name_location);
            match base {
                // STRUCT-UPDATE: `P { x: 1i64, ..base }`. The parser
                // cannot fill in the omitted fields (the struct may be
                // declared later, or imported), so it emits a node the
                // type checker desugars once it knows the field list.
                // The synthetic binding is pre-interned here because
                // the type checker holds an immutable interner.
                Some(base) => {
                    let counter = parser.synthetic_counter;
                    parser.synthetic_counter += 1;
                    let base_binding = parser
                        .string_interner
                        .get_or_intern(format!("__su_{}", counter).as_str());
                    Ok(parser.ast_builder.struct_update_expr(
                        name,
                        fields,
                        base,
                        base_binding,
                        Some(location),
                    ))
                }
                None => Ok(parser.ast_builder.struct_literal_expr(name, fields, Some(location))),
            }
        }
        _ => {
            // LLM-LOOP P2 (completing it): the name was consumed by the
            // caller, so `current_source_location()` here is the *next*
            // token — every diagnostic about a bare identifier pointed
            // one token to the right. The call / index / struct-literal
            // arms above were already fixed to use `name_location`;
            // this one was missed, which is what made an argument type
            // mismatch on `f(a)` anchor at the `)`.
            Ok(parser.ast_builder.identifier_expr(name, Some(name_location)))
        }
    }
}

/// Parse atomic literal or structured form.
fn parse_primary_atom_or_form(parser: &mut Parser) -> ParserResult<ExprRef> {
    let x = parser.peek();
    let e = Ok(match x {
        Some(&Kind::UInt64(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.uint64_expr(num, Some(location))
        }
        Some(&Kind::Int64(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.int64_expr(num, Some(location))
        }
        Some(&Kind::UInt32(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.uint32_expr(num, Some(location))
        }
        Some(&Kind::CharLiteral(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.char_literal_expr(num, Some(location))
        }
        Some(&Kind::Int32(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.int32_expr(num, Some(location))
        }
        Some(&Kind::UInt16(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.uint16_expr(num, Some(location))
        }
        Some(&Kind::Int16(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.int16_expr(num, Some(location))
        }
        Some(&Kind::UInt8(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.uint8_expr(num, Some(location))
        }
        Some(&Kind::Int8(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.int8_expr(num, Some(location))
        }
        Some(&Kind::Float64(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.float64_expr(num, Some(location))
        }
        Some(&Kind::Float32(num)) => {
            let location = parser.current_source_location();
            parser.ast_builder.float32_expr(num, Some(location))
        }
        Some(&Kind::Null) => {
            let location = parser.current_source_location();
            parser.ast_builder.null_expr(Some(location))
        }
        Some(&Kind::True) => {
            let location = parser.current_source_location();
            parser.ast_builder.bool_true_expr(Some(location))
        }
        Some(&Kind::False) => {
            let location = parser.current_source_location();
            parser.ast_builder.bool_false_expr(Some(location))
        }
        Some(Kind::String(s)) => {
            let s_copy = s.to_string();
            let location = parser.current_source_location();
            let s = parser.string_interner.get_or_intern(s_copy);
            parser.ast_builder.string_expr(s, Some(location))
        }
        Some(Kind::Integer(s)) => {
            let s_copy = s.to_string();
            let location = parser.current_source_location();
            let s = parser.string_interner.get_or_intern(s_copy);
            parser.ast_builder.number_expr(s, Some(location))
        }
        _ => return parse_primary_keyword_form(parser),
    });
    parser.next();
    e
}

/// Parse a keyword-introduced form, anchoring the result at the
/// keyword.
///
/// These builders take their location at the end of parsing, by which
/// point the cursor has left the construct entirely — an `if`
/// expression came out located at the *first token of the next
/// statement*, so a diagnostic about it underlined innocent code on
/// another line. That is the failure P2 set out to remove, and it is
/// worse than no location at all.
///
/// The keyword alone, rather than the whole construct: `if` and `match`
/// span several lines, and the caret is clamped to the line it
/// annotates, so a full extent would just underline the rest of the
/// first line.
fn keyword_form(
    parser: &mut Parser,
    parse: fn(&mut Parser) -> ParserResult<ExprRef>,
) -> ParserResult<ExprRef> {
    let keyword = parser.current_source_location();
    parser.next();
    let expr = parse(parser)?;
    parser.ast_builder.get_location_pool_mut().set_expr_location(&expr, keyword);
    Ok(expr)
}

/// Parse primary expression starting with keyword or punctuation.
fn parse_primary_keyword_form(parser: &mut Parser) -> ParserResult<ExprRef> {
    // BREAK-WITH-VALUE: `@label: loop { .. }` as a value, so a
    // `break @label v` from an inner loop can name it.
    if matches!(parser.peek(), Some(Kind::At))
        && matches!(parser.peek_n(1), Some(Kind::Identifier(_)))
        && matches!(parser.peek_n(2), Some(Kind::Colon))
        && matches!(parser.peek_n(3), Some(Kind::Loop))
    {
        parser.next();
        let label = match parser.peek().cloned() {
            Some(Kind::Identifier(s)) => parser.string_interner.get_or_intern(s),
            _ => unreachable!("peeked above"),
        };
        parser.next();
        parser.next();
        return crate::parser::stmt::parse_loop_expr(parser, Some(label));
    }
    let x = parser.peek();
    match x {
        Some(Kind::ParenOpen) => {
            parser.next();
            let e = parser.parse_expr_impl()?;
            parser.expect_err(&Kind::ParenClose)?;
            Ok(e)
        }
        Some(Kind::BraceOpen) => parse_block(parser),
        Some(Kind::BracketOpen) => {
            let open = parser.current_source_location();
            parser.next();
            let elements = parse_array_elements(parser, vec![])?;
            parser.expect_err(&Kind::BracketClose)?;
            let location = parser.span_to_cursor(open);
            Ok(parser.ast_builder.array_literal_expr(elements, Some(location)))
        }
        Some(Kind::If) => keyword_form(parser, parse_if),
        Some(Kind::With) => keyword_form(parser, parse_with),
        Some(Kind::Ambient) => {
            let location = parser.current_source_location();
            parser.next();
            Ok(parser.ast_builder.builtin_call_expr(
                crate::ast::BuiltinFunction::CurrentAllocator,
                vec![],
                Some(location),
            ))
        }
        Some(Kind::Dict) => {
            parser.next();
            parse_dict_literal(parser)
        }
        Some(Kind::Match) => keyword_form(parser, parse_match),
        // BREAK-WITH-VALUE: `loop` where a value is expected.
        Some(Kind::Loop) => crate::parser::stmt::parse_loop_expr(parser, None),
        _ => {
            let x_cloned = x.cloned();
            parser.collect_error(&format!("expected an expression, found {}", x_cloned.describe_token()));
            Ok(parser.ast_builder.null_expr(None))
        }
    }
}

/// Parse array literal elements.
pub fn parse_array_elements(parser: &mut Parser, mut elements: Vec<ExprRef>) -> ParserResult<Vec<ExprRef>> {
    parser.enter_nested_structure(false);
    let base_max_elements = 2000;
    let complexity_score = parser.get_complexity_score();
    let max_elements = base_max_elements + (complexity_score * 100);
    let mut element_count = 0;

    loop {
        parser.skip_newlines();
        element_count += 1;
        if element_count > max_elements {
            parser.collect_error(&format!("too many elements in array literal (max: {}, complexity: {})",
                                         max_elements, complexity_score));
            parser.exit_nested_structure(false);
            return Ok(elements);
        }
        if let Some(Kind::BracketClose) = parser.peek() {
            parser.exit_nested_structure(false);
            return Ok(elements);
        }
        let expr = parser.parse_expr_impl();
        if expr.is_err() {
            parser.exit_nested_structure(false);
            return Ok(elements);
        }
        elements.push(expr?);
        match parser.peek() {
            Some(Kind::Comma) => {
                parser.next();
                parser.skip_newlines();
                match parser.peek() {
                    Some(Kind::BracketClose) => {
                        parser.exit_nested_structure(false);
                        return Ok(elements);
                    }
                    _ => continue,
                }
            }
            Some(Kind::BracketClose) => {
                parser.exit_nested_structure(false);
                return Ok(elements);
            }
            Some(Kind::NewLine) => {
                parser.skip_newlines();
                match parser.peek() {
                    Some(Kind::BracketClose) => {
                        parser.exit_nested_structure(false);
                        return Ok(elements);
                    }
                    _ => continue,
                }
            }
            // ARRAY-REPEAT-LITERAL: `[value; N]`. Expanded here, so
            // nothing downstream sees the sugar — the same treatment
            // `struct update` and tuple destructuring get.
            //
            // `value` has to be a literal and `N` a literal count.
            // Repeating an arbitrary expression would evaluate it
            // once per element, which is not what the form means (and
            // is why Rust asks for `Copy`); refusing to guess keeps
            // the one useful case honest.
            Some(Kind::Semicolon) => {
                parser.next();
                let repeated = match expand_array_repeat(parser, &elements) {
                    Some(v) => v,
                    None => {
                        parser.exit_nested_structure(false);
                        return Ok(elements);
                    }
                };
                parser.skip_newlines();
                if !matches!(parser.peek(), Some(Kind::BracketClose)) {
                    parser.collect_error("expected `]` after the length of `[value; N]`");
                }
                parser.exit_nested_structure(false);
                return Ok(repeated);
            }
            x => {
                let x_cloned = x.cloned();
                parser.collect_error(&format!("expected `,` or `]` in an array literal, found {}", x_cloned.describe_token()));
                parser.exit_nested_structure(false);
                return Ok(elements);
            }
        }
    }
}


/// ARRAY-REPEAT-LITERAL: turn `[value; N]` into `N` copies of the
/// value's node.
///
/// Distinct nodes rather than one `ExprRef` repeated: an expression
/// is keyed by its ref all over the compiler (types, locations,
/// rewrites), and giving eight array slots one identity would make
/// any of those speak for all of them.
fn expand_array_repeat(parser: &mut Parser, elements: &[ExprRef]) -> Option<Vec<ExprRef>> {
    if elements.len() != 1 {
        parser.collect_error("`[value; N]` takes one value before the `;`");
        return None;
    }
    let value_ref = elements[0];
    let value = parser.ast_builder.get_expr_pool_mut().get(&value_ref)?;
    if !is_repeatable_literal(&value) {
        parser.collect_error(
            "`[value; N]` repeats a literal; anything else would be evaluated once \
             per element, so write the elements out or fill the array in a loop",
        );
        return None;
    }
    let count = match parser.peek() {
        Some(Kind::UInt64(n)) => *n,
        Some(Kind::Int64(n)) if *n >= 0 => *n as u64,
        Some(Kind::Integer(text)) => match text.parse::<u64>() {
            Ok(n) => n,
            Err(_) => {
                parser.collect_error("`[value; N]` needs a length that fits in u64");
                return None;
            }
        },
        _ => {
            parser.collect_error("`[value; N]` needs a literal length");
            return None;
        }
    };
    parser.next();
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        out.push(parser.ast_builder.get_expr_pool_mut().add(value.clone()));
    }
    Some(out)
}

/// A value `[value; N]` may repeat: one with no sub-expressions and
/// no side effect, so `N` copies mean exactly what one does.
fn is_repeatable_literal(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Int64(_)
            | Expr::UInt64(_)
            | Expr::Int8(_)
            | Expr::UInt8(_)
            | Expr::Int16(_)
            | Expr::UInt16(_)
            | Expr::Int32(_)
            | Expr::UInt32(_)
            | Expr::CharLiteral(_)
            | Expr::Float64(_)
            | Expr::Float32(_)
            | Expr::Number(_)
            | Expr::String(_)
            | Expr::True
            | Expr::False
    )
}

/// Parse struct literal fields, plus the optional `..base` tail
/// (STRUCT-UPDATE). The second element of the result is `Some(base)`
/// exactly when the literal ended with `..expr`.
pub(crate) fn parse_struct_literal_fields(parser: &mut Parser, fields: Vec<(DefaultSymbol, ExprRef)>) -> ParserResult<(Vec<(DefaultSymbol, ExprRef)>, Option<ExprRef>)> {
    
    parse_struct_literal_fields_impl(parser, fields)
}

fn parse_struct_literal_fields_impl(parser: &mut Parser, mut fields: Vec<(DefaultSymbol, ExprRef)>) -> ParserResult<(Vec<(DefaultSymbol, ExprRef)>, Option<ExprRef>)> {
    loop {
        parser.skip_newlines();
        match parser.peek() {
            Some(Kind::BraceClose) | Some(Kind::EOF) | None => return Ok((fields, None)),
            // `..base` — the struct update tail. It must come last, so
            // the only thing accepted after it is the closing brace.
            Some(Kind::DotDot) => {
                parser.next();
                let base = parser.parse_expr_impl()?;
                parser.skip_newlines();
                if let Some(Kind::Comma) = parser.peek() {
                    parser.collect_error("`..base` must be the last item in a struct literal");
                }
                return Ok((fields, Some(base)));
            }
            _ => (),
        }
        let name_location = parser.current_source_location();
        let field_name = match parser.peek() {
            Some(Kind::Identifier(s)) => {
                let s = s.to_string();
                let sym = parser.string_interner.get_or_intern(s);
                parser.next();
                sym
            }
            Some(Kind::NewLine) => {
                parser.next();
                continue;
            }
            x => {
                let x_cloned = x.cloned();
                parser.collect_error(&format!("expected a field name in struct literal, found {}", x_cloned.describe_token()));
                return Ok((fields, None));
            }
        };
        // STRUCT-SUGAR-GAP: `P { x, y }` is `P { x: x, y: y }`, the
        // shorthand a struct pattern already accepts.
        let field_value = if matches!(
            parser.peek(),
            Some(Kind::Comma) | Some(Kind::BraceClose) | Some(Kind::NewLine)
        ) {
            parser.ast_builder.identifier_expr(field_name, Some(name_location))
        } else {
            parser.expect_err(&Kind::Colon)?;
            parser.parse_expr_impl()?
        };
        fields.push((field_name, field_value));
        parser.skip_newlines();
        match parser.peek() {
            Some(Kind::Comma) => {
                parser.next();
            }
            Some(Kind::BraceClose) | Some(Kind::EOF) | None => return Ok((fields, None)),
            _ => {
                parser.collect_error("expected ',' or '}' in struct literal");
                return Ok((fields, None));
            }
        }
    }
}

/// SMT §12: a quantifier over an integer range, desugared to the loop
/// that computes it, so every engine runs it as written:
///
/// ```text
/// forall i in LO..HI { BODY }      exists i in LO..HI { BODY }
///
/// {                                {
///     var __forall_N = true            var __exists_N = false
///     for i in LO..HI {                for i in LO..HI {
///         if BODY { } else {               if BODY {
///             __forall_N = false               __exists_N = true
///             break                            break
///         }                                } else { }
///     }                                }
///     __forall_N                       __exists_N
/// }                                }
/// ```
///
/// The range is half-open like `for`'s (`to` is accepted too). The
/// hidden name's prefix is what `toy verify` recognises to encode the
/// block as an SMT quantifier instead of a loop.
fn parse_quantifier(parser: &mut Parser) -> ParserResult<ExprRef> {
    let location = parser.current_source_location();
    let universal = matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "forall");
    parser.next();
    let var = match parser.peek().cloned() {
        Some(Kind::Identifier(s)) => parser.string_interner.get_or_intern(s),
        _ => unreachable!("checked by the caller"),
    };
    parser.next();
    parser.expect_err(&Kind::In)?;
    parser.push_context(crate::parser::core::ParseContext::Condition);
    let start = super::parse_logical_expr(parser);
    parser.pop_context();
    let start = start?;
    match parser.peek() {
        Some(Kind::DotDot) | Some(Kind::To) => {
            parser.next();
        }
        other => {
            let found = other.describe_token();
            let at = parser.current_source_location();
            let error = ParserError::generic_error(
                at,
                format!(
                    "a quantifier ranges over integers: write `{} i in lo..hi {{ .. }}`, found {found}",
                    if universal { "forall" } else { "exists" }
                ),
            );
            // Recorded where it points: returned alone, the block
            // parser would re-collect it at the cursor with its own text.
            parser.report_error(error.clone());
            return Err(error);
        }
    }
    parser.push_context(crate::parser::core::ParseContext::Condition);
    let end = super::parse_logical_expr(parser);
    parser.pop_context();
    let end = end?;
    let body = super::parse_block(parser)?;

    let counter = parser.synthetic_counter;
    parser.synthetic_counter += 1;
    let prefix = if universal { "__forall_" } else { "__exists_" };
    let flag = parser.string_interner.get_or_intern(format!("{prefix}{counter}"));
    let b = &mut parser.ast_builder;
    let init = if universal { b.bool_true_expr(Some(location)) } else { b.bool_false_expr(Some(location)) };
    let decl = b.var_stmt(flag, Some(crate::type_decl::TypeDecl::Bool), Some(init), Some(location));
    let decided = if universal { b.bool_false_expr(Some(location)) } else { b.bool_true_expr(Some(location)) };
    let target = b.identifier_expr(flag, Some(location));
    let store = b.add_expr_with_location(Expr::Assign(target, decided), Some(location));
    let store = b.expression_stmt(store, Some(location));
    let leave = b.break_stmt(Some(location));
    let decide = b.block_expr(vec![store, leave], Some(location));
    let nothing = b.block_expr(vec![], Some(location));
    let (then_block, else_block) = if universal { (nothing, decide) } else { (decide, nothing) };
    let test = b.add_expr_with_location(
        Expr::IfElifElse(body, then_block, vec![], else_block),
        Some(location),
    );
    let test = b.expression_stmt(test, Some(location));
    let loop_body = b.block_expr(vec![test], Some(location));
    let lp = b.for_stmt_with_label(None, var, start, end, loop_body, Some(location));
    let result = b.identifier_expr(flag, Some(location));
    let result = b.expression_stmt(result, Some(location));
    Ok(b.block_expr(vec![decl, lp, result], Some(location)))
}

/// SMT §13.1: `any()` / `assume(c)` in a `verify` block.
///
/// `any()` stands for "some value"; its type comes from the `val x: T =
/// any()` it initialises (`parse_var_def` swaps in the typed call), so
/// here it is a placeholder recorded in `untyped_any`.
///
/// `assume(c)` drops the inputs that fail `c`. It becomes
/// `if c { } else { continue @__verify_trial }`: the next trial of the
/// loop the block runs in (`toy test`), or a path that ends
/// (`toy verify`).
fn parse_verify_builtin(parser: &mut Parser) -> ParserResult<ExprRef> {
    let location = parser.current_source_location();
    let is_any = matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "any");
    parser.next();
    parser.expect_err(&Kind::ParenOpen)?;
    if is_any {
        parser.expect_err(&Kind::ParenClose)?;
        let placeholder = parser.string_interner.get_or_intern("__verify_any_untyped");
        let call = parser.ast_builder.call_expr(placeholder, vec![], Some(location));
        parser.untyped_any.push((call, location));
        return Ok(call);
    }
    let cond = parser.parse_expr_impl()?;
    parser.expect_err(&Kind::ParenClose)?;
    let label = parser.string_interner.get_or_intern(crate::ast::VERIFY_TRIAL_LABEL);
    let b = &mut parser.ast_builder;
    let skip = b.continue_stmt_with_label(Some(label), Some(location));
    let reject = b.block_expr(vec![skip], Some(location));
    let accept = b.block_expr(vec![], Some(location));
    Ok(b.add_expr_with_location(Expr::IfElifElse(cond, accept, vec![], reject), Some(location)))
}

/// VERIFY_PROOF_CONTROL §3 / §4: `by` after an `assert(..)` -- contextual,
/// so only when one of the modes or a block follows.
fn at_assert_by(parser: &mut Parser) -> bool {
    matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "by")
        && match parser.peek_n(1) {
            Some(Kind::Identifier(m)) => m == "bit_vector" || m == "nonlinear_arith",
            Some(Kind::BraceOpen) => true,
            _ => false,
        }
}

/// `assert(c, m) by bit_vector` / `by nonlinear_arith` wrap `c` in the
/// `__proof_*` function of `core/std/testing.t` that returns it, so
/// every engine runs a plain call and `toy verify` reads the mode.
///
/// `assert(c, m) by { P }` becomes `{ { P }  assert(__proof_assert_by(c), m) }`:
/// P runs first, then `c` is checked, as written. `toy verify` proves
/// `c` from P and keeps only `c` afterwards. P may not leave by
/// `return` / `break` / `continue`.
fn parse_assert_by(parser: &mut Parser, mut args: Vec<ExprRef>, location: SourceLocation) -> ParserResult<ExprRef> {
    parser.next(); // `by`
    let Some(cond) = args.first().copied() else {
        return Err(ParserError::generic_error(location, "`assert(..) by ..` needs a condition".to_string()));
    };
    let marker = |parser: &mut Parser, name: &str| parser.string_interner.get_or_intern(name);
    if let Some(Kind::Identifier(mode)) = parser.peek().cloned() {
        parser.next();
        let name = if mode == "bit_vector" { PROOF_BIT_VECTOR } else { PROOF_NONLINEAR_ARITH };
        let f = marker(parser, name);
        args[0] = parser.ast_builder.call_expr(f, vec![cond], Some(location));
        return Ok(parser.ast_builder.builtin_call_expr(BuiltinFunction::Assert, args, Some(location)));
    }
    let block_location = parser.current_source_location();
    let proof = parse_block(parser)?;
    // Reported, not returned: the tree is well formed either way, and an
    // `Err` from here can be undone by a caller that backtracks.
    if let Some(at) = escaping_jump(parser, proof, 0, &[]) {
        parser.report_recovered_error(ParserError::generic_error(
            at.unwrap_or(block_location),
            "the proof block of `assert(..) by { .. }` cannot leave by `return`, `break` or `continue`".to_string(),
        ));
    }
    let f = marker(parser, PROOF_ASSERT_BY);
    args[0] = parser.ast_builder.call_expr(f, vec![cond], Some(location));
    let check = parser.ast_builder.builtin_call_expr(BuiltinFunction::Assert, args, Some(location));
    let proof_stmt = parser.ast_builder.expression_stmt(proof, Some(block_location));
    let check_stmt = parser.ast_builder.expression_stmt(check, Some(location));
    Ok(parser.ast_builder.block_expr(vec![proof_stmt, check_stmt], Some(location)))
}

/// A `return`, or a `break` / `continue` aimed outside `e`, within `e`
/// (closures excluded: their `return` is their own). `Some(location)`
/// of the first one; `Some(None)` when it has no location.
fn escaping_jump(
    parser: &Parser,
    e: ExprRef,
    loops: usize,
    labels: &[DefaultSymbol],
) -> Option<Option<SourceLocation>> {
    let expr = parser.ast_builder.get_expr_pool().get(&e)?;
    let mut kids: Vec<ExprRef> = Vec::new();
    match expr {
        Expr::Block(stmts) => {
            for s in &stmts {
                if let Some(found) = escaping_jump_stmt(parser, s, loops, labels) {
                    return Some(found);
                }
            }
        }
        Expr::IfElifElse(c, t, elifs, els) => {
            kids.extend([c, t, els]);
            for (a, b) in elifs {
                kids.extend([a, b]);
            }
        }
        Expr::Match(scrutinee, arms) => {
            kids.push(scrutinee);
            for arm in arms {
                kids.extend(arm.guard);
                kids.push(arm.body);
            }
        }
        Expr::With(a, b) | Expr::Binary(_, a, b) | Expr::Assign(a, b) => kids.extend([a, b]),
        Expr::Unary(_, a) => kids.push(a),
        _ => {}
    }
    kids.into_iter().find_map(|k| escaping_jump(parser, k, loops, labels))
}

fn escaping_jump_stmt(
    parser: &Parser,
    s: &StmtRef,
    loops: usize,
    labels: &[DefaultSymbol],
) -> Option<Option<SourceLocation>> {
    let stmt = parser.ast_builder.get_stmt_pool().get(s)?;
    let at = || parser.ast_builder.location_pool.get_stmt_location(s).copied();
    let leaves = |label: &Option<DefaultSymbol>| match label {
        None => loops == 0,
        Some(l) => !labels.contains(l),
    };
    match stmt {
        Stmt::Return(_) => Some(at()),
        Stmt::Break(label) | Stmt::Continue(label) if leaves(&label) => Some(at()),
        Stmt::Expression(e) | Stmt::Val(_, _, e) | Stmt::Var(_, _, Some(e)) => escaping_jump(parser, e, loops, labels),
        Stmt::For(label, _, a, b, body) => {
            let mut inner = labels.to_vec();
            inner.extend(label);
            escaping_jump(parser, a, loops, labels)
                .or_else(|| escaping_jump(parser, b, loops, labels))
                .or_else(|| escaping_jump(parser, body, loops + 1, &inner))
        }
        Stmt::While(label, head, body) => {
            let mut inner = labels.to_vec();
            inner.extend(label);
            escaping_jump(parser, head, loops + 1, &inner).or_else(|| escaping_jump(parser, body, loops + 1, &inner))
        }
        _ => None,
    }
}
