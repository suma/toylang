use crate::token::DescribeToken;
use std::rc::Rc;
use crate::ast::*;
use crate::type_decl::*;
use crate::token::Kind;
use super::core::Parser;
use crate::parser::error::{ParserResult, ParserError};
use string_interner::DefaultSymbol;

impl<'a> Parser<'a> {
    pub fn parse_stmt(&mut self) -> ParserResult<StmtRef> {
        parse_stmt(self)
    }
}

pub fn parse_stmt(parser: &mut Parser) -> ParserResult<StmtRef> {
    // CONCURRENCY A1: `parallel for ...`. Decided before the match
    // because the modifier is an *identifier* — it is only a keyword
    // when a `for` follows it, so `val parallel = 5u64` keeps
    // working — and the two-token look-ahead cannot happen inside a
    // `match` on `peek()`.
    let parallel_for = matches!(parser.peek(), Some(Kind::Identifier(name)) if name == "parallel")
        && matches!(parser.peek_n(1), Some(Kind::For));
    if parallel_for {
        let at = parser.current_source_location();
        parser.next();
        return parse_for_with_label(parser, None, Some(at));
    }
    match parser.peek() {
        Some(Kind::Val) | Some(Kind::Var) => {
            parse_var_def(parser)
        }
        // LABEL: `@label: while/for ...` — consume `@`, the label name,
        // and the `:`, then dispatch on the loop keyword. Bare `@`
        // (without a following loop) is a parser error.
        Some(Kind::At) => {
            parse_labelled_loop(parser)
        }
        Some(Kind::Break) => {
            let location = parser.current_source_location();
            parser.next();
            let label = parse_optional_loop_label(parser)?;
            let line_end = parser.current_position().map(|p| p.start).unwrap_or(0);
            parse_break_value(parser, label, location, line_end)
        }
        Some(Kind::Continue) => {
            let location = parser.current_source_location();
            parser.next();
            let label = parse_optional_loop_label(parser)?;
            Ok(parser.ast_builder.continue_stmt_with_label(label, Some(location)))
        }
        Some(Kind::Return) => {
            parser.next();
            match parser.peek() {
                // `return` as the last statement of a block. The `}` is
                // the block parser's to consume, so peek only. Without
                // this arm the `}` was taken as the start of a return
                // *value*, which collected a bogus "expected expression"
                // error — invisible for as long as `parse_program`
                // discarded collected errors, and a hard failure once it
                // stopped.
                Some(&Kind::BraceClose) => {
                    let location = parser.current_source_location();
                    Ok(parser.ast_builder.return_stmt(None, Some(location)))
                }
                Some(&Kind::NewLine) | Some(&Kind::BracketClose) | Some(Kind::EOF) => {
                    let location = parser.current_source_location();
                    parser.next();
                    Ok(parser.ast_builder.return_stmt(None, Some(location)))
                }
                None => {
                    let location = parser.current_source_location();
                    Ok(parser.ast_builder.return_stmt(None, Some(location)))
                },
                Some(_expr) => {
                    let location = parser.current_source_location();
                    let expr = parser.parse_expr_impl()?;
                    Ok(parser.ast_builder.return_stmt(Some(expr), Some(location)))
                }
            }
        }
        Some(Kind::For) => parse_for_with_label(parser, None, None),
        Some(Kind::While) => parse_while_with_label(parser, None),
        Some(Kind::Loop) => parse_loop_with_label(parser, None),
        _ => parser.parse_expr(),
    }
}

/// LABEL: parse `@label: while/for ...`. The leading `@` is at
/// `parser.peek()` on entry. Errors if the token after the label is
/// not a loop keyword.
fn parse_labelled_loop(parser: &mut Parser) -> ParserResult<StmtRef> {
    parser.expect_err(&Kind::At)?;
    let label_sym = match parser.peek().cloned() {
        Some(Kind::Identifier(s)) => {
            let sym = parser.string_interner.get_or_intern(s);
            parser.next();
            sym
        }
        other => {
            let location = parser.current_source_location();
            return Err(ParserError::generic_error(
                location,
                format!("expected a loop label after `@`, found {}", other.describe_token()),
            ));
        }
    };
    parser.expect_err(&Kind::Colon)?;
    match parser.peek() {
        Some(Kind::While) => parse_while_with_label(parser, Some(label_sym)),
        Some(Kind::Loop) => parse_loop_with_label(parser, Some(label_sym)),
        Some(Kind::For) => parse_for_with_label(parser, Some(label_sym), None),
        other => {
            let other_clone = other.cloned();
            let location = parser.current_source_location();
            Err(ParserError::generic_error(
                location,
                format!("`@label:` must be followed by `while`, `loop`, or `for`, found {}", other_clone.describe_token()),
            ))
        }
    }
}

/// LABEL: peek for `@<ident>` after `break` / `continue`. Returns
/// the interned label symbol or `None` for the unlabelled form.
fn parse_optional_loop_label(parser: &mut Parser) -> ParserResult<Option<DefaultSymbol>> {
    if !matches!(parser.peek(), Some(Kind::At)) {
        return Ok(None);
    }
    parser.next(); // consume `@`
    match parser.peek().cloned() {
        Some(Kind::Identifier(s)) => {
            let sym = parser.string_interner.get_or_intern(s);
            parser.next();
            Ok(Some(sym))
        }
        other => {
            let location = parser.current_source_location();
            Err(ParserError::generic_error(
                location,
                format!("expected a loop label after `@`, found {}", other.describe_token()),
            ))
        }
    }
}

fn parse_while_with_label(parser: &mut Parser, label: Option<DefaultSymbol>) -> ParserResult<StmtRef> {
    parser.expect_err(&Kind::While)?;
    // IF-VAL: `while val PAT = EXPR { BODY }` desugars to
    // `while true { match EXPR { PAT => BODY, _ => break @label } }`.
    // The break inherits the outer label so a labelled `while val`
    // still terminates correctly when the pattern fails to match.
    if matches!(parser.peek(), Some(Kind::Val)) {
        return parse_while_val(parser, label);
    }
    parser.push_context(crate::parser::core::ParseContext::Condition);
    let cond = super::expr::parse_logical_expr(parser)?;
    parser.pop_context();
    let cond = parse_invariant_clauses(parser, cond)?;

    let (block, _) = parse_loop_body(parser, label, None)?;
    let location = parser.current_source_location();
    Ok(parser.ast_builder.while_stmt_with_label(label, cond, block, Some(location)))
}

/// SMT §12: `while COND invariant I1 invariant I2 { BODY }`.
///
/// The clauses are checked where the loop decides whether to go round
/// again -- before the first iteration, after every iteration (also one
/// left by `continue`), and on the way out -- so the head becomes
///
/// ```text
/// __invariant(I1) && __invariant(I2) && COND
/// ```
///
/// `__invariant` is `BuiltinFunction::LoopInvariant`: `true`, or a stop
/// when its argument is false, and not evaluated when contracts are
/// off. The backends see an ordinary `&&`.
fn parse_invariant_clauses(parser: &mut Parser, cond: ExprRef) -> ParserResult<ExprRef> {
    let mut checks = Vec::new();
    while matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "invariant") {
        parser.next();
        let at = parser.current_source_location();
        parser.push_context(crate::parser::core::ParseContext::Condition);
        let clause = super::expr::parse_logical_expr(parser);
        parser.pop_context();
        let clause = clause?;
        checks.push(parser.ast_builder.builtin_call_expr(
            BuiltinFunction::LoopInvariant,
            vec![clause],
            Some(at),
        ));
    }
    let mut head = cond;
    for check in checks.into_iter().rev() {
        let at = parser.ast_builder.get_location_pool_mut().get_expr_location(&check).copied();
        head = parser
            .ast_builder
            .add_expr_with_location(Expr::Binary(Operator::LogicalAnd, check, head), at);
    }
    Ok(head)
}

/// A loop's body, parsed with its frame on `loop_stack` so a `break`
/// inside knows what it leaves. Returns the frame as it stands after
/// the body, with the `break`s counted.
fn parse_loop_body(
    parser: &mut Parser,
    label: Option<DefaultSymbol>,
    value: Option<DefaultSymbol>,
) -> ParserResult<(ExprRef, crate::parser::core::LoopFrame)> {
    parser.loop_stack.push(crate::parser::core::LoopFrame {
        label,
        value,
        value_breaks: 0,
        plain_breaks: 0,
        first_plain: None,
    });
    let block = super::expr::parse_block(parser);
    let frame = parser.loop_stack.pop().expect("pushed above");
    Ok((block?, frame))
}

/// A parse error recorded where it points. Returned alone, the block
/// parser re-collects it at the cursor, which is past the statement it
/// is about (the same reason `reject_else_if` records its error).
fn reported(parser: &mut Parser, error: ParserError) -> ParserError {
    parser.report_error(error.clone());
    error
}

/// BREAK-WITH-VALUE: the rest of a `break [@label]`, with an optional
/// value. `break v` out of a `loop` stores `Option::Some(v)` in the
/// loop's hidden `var` (a prelude statement) and then breaks; see
/// [`parse_loop_value`].
///
/// The value must start on the `break`'s own line. The parser sees no
/// newline tokens, so without this `break` followed by a statement on
/// the next line (dead code, but written) would take that statement
/// as its value.
fn parse_break_value(
    parser: &mut Parser,
    label: Option<DefaultSymbol>,
    location: crate::type_checker::SourceLocation,
    next_start: usize,
) -> ParserResult<StmtRef> {
    let same_line = parser
        .input
        .get(location.offset as usize..next_start)
        .is_some_and(|between| !between.contains('\n'));
    let has_value = same_line
        && !matches!(
            parser.peek(),
            None | Some(Kind::NewLine) | Some(Kind::BraceClose) | Some(Kind::Comma) | Some(Kind::EOF)
        );
    let target = match label {
        Some(l) => parser.loop_stack.iter().rposition(|f| f.label == Some(l)),
        None => parser.loop_stack.len().checked_sub(1),
    };
    if !has_value {
        if let Some(i) = target {
            let frame = &mut parser.loop_stack[i];
            frame.plain_breaks += 1;
            frame.first_plain.get_or_insert(location);
        }
        return Ok(parser.ast_builder.break_stmt_with_label(label, Some(location)));
    }
    let Some(i) = target.filter(|i| parser.loop_stack[*i].value.is_some()) else {
        return Err(reported(parser, ParserError::generic_error(
            location,
            "`break` with a value can only leave a `loop`; a `while` or `for` has no value"
                .to_string(),
        )));
    };
    parser.loop_stack[i].value_breaks += 1;
    let var = parser.loop_stack[i].value.expect("filtered above");
    let value = parser.parse_expr_impl()?;
    let option = parser.string_interner.get_or_intern("Option");
    let some = parser.string_interner.get_or_intern("Some");
    let wrapped = parser.ast_builder.add_expr_with_location(
        Expr::AssociatedFunctionCall(option, some, vec![value]),
        Some(location),
    );
    let target = parser.ast_builder.identifier_expr(var, Some(location));
    let store = parser
        .ast_builder
        .add_expr_with_location(Expr::Assign(target, wrapped), Some(location));
    let store_stmt = parser.ast_builder.expression_stmt(store, Some(location));
    parser.pending_prelude_stmts.push(store_stmt);
    Ok(parser.ast_builder.break_stmt_with_label(label, Some(location)))
}

/// BREAK-WITH-VALUE: `[@label:] loop { BODY }`, parsed as a value when
/// any `break` in it carries one, and as the plain `while true` it
/// always was otherwise. `expected_value` is set where the loop stands
/// as an expression (`val x = loop { .. }`), which must have one.
///
/// A value loop desugars to
///
/// ```text
/// {
///     var __loop_value_N = Option::None
///     [@label:] while true { BODY }          # `break v` stores Some(v)
///     match __loop_value_N {
///         Option::Some(__loop_out_N) => __loop_out_N,
///         _ => panic("unreachable: a value loop ended without a value"),
///     }
/// }
/// ```
///
/// The `var` has no annotation because nothing here knows the value's
/// type; the type checker takes it from the first `break <value>` and
/// writes the annotation back (the compiled lanes need it to lay the
/// `Option` out). Every way out of the loop stores a value first, so
/// the `_` arm is never taken. A `return` or a `panic` still leaves it
/// the usual way.
fn parse_loop_value(
    parser: &mut Parser,
    label: Option<DefaultSymbol>,
    expected_value: bool,
) -> ParserResult<Result<ExprRef, StmtRef>> {
    let location = parser.current_source_location();
    parser.expect_err(&Kind::Loop)?;
    let counter = parser.synthetic_counter;
    parser.synthetic_counter += 1;
    let var = parser.string_interner.get_or_intern(format!("__loop_value_{counter}"));
    let (body, frame) = parse_loop_body(parser, label, Some(var))?;
    let true_expr = parser.ast_builder.bool_true_expr(Some(location));
    let lp = parser.ast_builder.while_stmt_with_label(label, true_expr, body, Some(location));

    if frame.value_breaks == 0 {
        if expected_value {
            return Err(reported(parser, ParserError::generic_error(
                location,
                "this `loop` stands where a value is expected, but no `break` in it \
                 carries one: write `break <value>`"
                    .to_string(),
            )));
        }
        return Ok(Err(lp));
    }
    if frame.plain_breaks > 0 {
        return Err(reported(parser, ParserError::generic_error(
            frame.first_plain.unwrap_or(location),
            "this `loop` has a value (another `break` in it carries one), so every \
             `break` out of it needs one: write `break <value>`"
                .to_string(),
        )));
    }

    let out = parser.string_interner.get_or_intern(format!("__loop_out_{counter}"));
    let option = parser.string_interner.get_or_intern("Option");
    let none = parser.string_interner.get_or_intern("None");
    let some = parser.string_interner.get_or_intern("Some");
    let init = parser.ast_builder.add_expr_with_location(
        Expr::QualifiedIdentifier(vec![option, none]),
        Some(location),
    );
    let decl = parser.ast_builder.var_stmt(var, Some(TypeDecl::Unknown), Some(init), Some(location));
    let scrutinee = parser.ast_builder.identifier_expr(var, Some(location));
    let got = parser.ast_builder.identifier_expr(out, Some(location));
    let text = parser
        .string_interner
        .get_or_intern("unreachable: a value loop ended without a value");
    let msg = parser.ast_builder.string_expr(text, Some(location));
    let never = parser.ast_builder.builtin_call_expr(
        crate::ast::BuiltinFunction::Panic,
        vec![msg],
        Some(location),
    );
    let tail = parser.ast_builder.add_expr_with_location(
        Expr::Match(
            scrutinee,
            vec![
                MatchArm {
                    pattern: Pattern::EnumVariant(option, some, vec![Pattern::Name(out)]),
                    guard: None,
                    body: got,
                },
                MatchArm { pattern: Pattern::Wildcard, guard: None, body: never },
            ],
        ),
        Some(location),
    );
    let tail_stmt = parser.ast_builder.expression_stmt(tail, Some(location));
    Ok(Ok(parser.ast_builder.block_expr(vec![decl, lp, tail_stmt], Some(location))))
}

/// `loop` where a value is expected (`val x = loop { .. }`).
pub(crate) fn parse_loop_expr(parser: &mut Parser, label: Option<DefaultSymbol>) -> ParserResult<ExprRef> {
    match parse_loop_value(parser, label, true)? {
        Ok(expr) => Ok(expr),
        Err(_) => unreachable!("an expected value loop is a value or an error"),
    }
}

/// `loop { BODY }` desugars to `while true { BODY }` at parse time.
///
/// BREAK-WITH-VALUE: a `loop` statement whose `break`s carry a value
/// is that value -- `fn f() -> u64 { loop { .. break n } }` -- and
/// becomes an expression statement of the desugared block.
fn parse_loop_with_label(parser: &mut Parser, label: Option<DefaultSymbol>) -> ParserResult<StmtRef> {
    let location = parser.current_source_location();
    match parse_loop_value(parser, label, false)? {
        Ok(expr) => Ok(parser.ast_builder.expression_stmt(expr, Some(location))),
        Err(stmt) => Ok(stmt),
    }
}

/// IF-VAL: parse `while val PAT = EXPR { BODY }` (the leading `while`
/// has already been consumed; the leading `val` is at `parser.peek()`).
/// Desugars to:
///
/// ```text
/// while true {
///     match EXPR {
///         PAT => { BODY; continue },
///         _   => { break },
///     }
///     # `continue` and `break` are intentionally unlabelled — they
///     # always target the synthetic `while true` immediately above.
/// }
/// ```
///
/// The synthetic `while true` propagates `outer_label`, so user-written
/// `break @outer_label` in the body still escapes a labelled
/// `while val` correctly.
fn parse_while_val(parser: &mut Parser, outer_label: Option<DefaultSymbol>) -> ParserResult<StmtRef> {
    let location = parser.current_source_location();
    parser.expect_err(&Kind::Val)?;
    // PATTERN-EXTEND: one arm per alternative, as in `match`.
    let sites = parser.pattern_sites.len();
    let patterns = super::expr::parse_match_pattern(parser)?;
    let bound = parser.pattern_sites.len();
    parser.expect_err(&Kind::Equal)?;
    parser.push_context(crate::parser::core::ParseContext::Condition);
    let scrutinee = super::expr::parse_logical_expr(parser)?;
    parser.pop_context();
    let (user_body, _) = parse_loop_body(parser, outer_label, None)?;
    parser.scope_pattern_bindings(sites, bound);

    // Some(PAT) arm: `{ BODY; continue }`. The trailing `continue`
    // unifies the arm's type with the None-arm's `{ break }` (both
    // diverge to Unit) — same trick used by `desugar_for_in_iterator`.
    let body_stmt = parser
        .ast_builder
        .add_stmt_with_location(Stmt::Expression(user_body), Some(location));
    let continue_stmt = parser.ast_builder.continue_stmt(Some(location));
    let some_arm_body = parser.ast_builder.block_expr(
        vec![body_stmt, continue_stmt],
        Some(location),
    );
    let mut arms: Vec<MatchArm> = patterns
        .into_iter()
        .map(|pattern| MatchArm { pattern, guard: None, body: some_arm_body })
        .collect();

    let break_stmt = parser.ast_builder.break_stmt(Some(location));
    let break_block = parser
        .ast_builder
        .block_expr(vec![break_stmt], Some(location));
    arms.push(MatchArm {
        pattern: Pattern::Wildcard,
        guard: None,
        body: break_block,
    });

    let match_expr = super::expr::match_expr(parser, scrutinee, arms, location);
    let match_stmt = parser
        .ast_builder
        .add_stmt_with_location(Stmt::Expression(match_expr), Some(location));
    let while_body = parser
        .ast_builder
        .block_expr(vec![match_stmt], Some(location));
    let true_expr = parser.ast_builder.bool_true_expr(Some(location));
    Ok(parser
        .ast_builder
        .while_stmt_with_label(outer_label, true_expr, while_body, Some(location)))
}

fn parse_for_with_label(
    parser: &mut Parser,
    label: Option<DefaultSymbol>,
    parallel: Option<crate::type_checker::SourceLocation>,
) -> ParserResult<StmtRef> {
    // The loop is located at its `for`, where its variable is declared
    // (`toy query` / `toy lsp` find the name from here).
    let for_at = parser.current_source_location();
    parser.expect_err(&Kind::For)?;
    let current_token = parser.peek().cloned();
    match current_token {
        Some(Kind::Identifier(s)) => {
            let ident = parser.string_interner.get_or_intern(s);
            parser.next();
            parser.expect_err(&Kind::In)?;
            // Forbid struct literals in the iterable expression so
            // `for x in MyIter { ... }` parses the `{` as the body
            // block, not a `MyIter {}` struct literal — same trick
            // as `if` / `while` conditions.
            parser.push_context(crate::parser::core::ParseContext::Condition);
            let start = super::expr::parse_logical_expr(parser)?;
            parser.pop_context();
            // Three-way fork on the next token:
            //   `to` / `..`  → integer range fast path (Stmt::For)
            //   `{`          → iterator-protocol form (desugar)
            //   else         → error
            match parser.peek() {
                Some(Kind::To) | Some(Kind::DotDot) => {
                    parser.next();
                    // The range's end needs the same struct-literal ban
                    // the start above (and `if` / `while`) gets: without
                    // it `for i in 0u64 to n {` reads `n { ... }` as a
                    // struct literal and dies on a missing `:` inside
                    // the loop body. Every range end in the tree
                    // happened to be a literal or a `.iter()` call, so
                    // the gap went unnoticed until CHECK-NONTERMINATION.
                    parser.push_context(crate::parser::core::ParseContext::Condition);
                    let end = super::expr::parse_logical_expr(parser);
                    parser.pop_context();
                    let end = end?;
                    if matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "invariant") {
                        let location = parser.current_source_location();
                        return Err(reported(parser, ParserError::generic_error(
                            location,
                            "`invariant` is checked where a loop decides whether to go round \
                             again, and a `for` loop has no such place; write the loop as \
                             `while` (`var i = start` ... `while i < end invariant ..`)"
                                .to_string(),
                        )));
                    }
                    let (block, _) = parse_loop_body(parser, label, None)?;
                    let stmt = parser.ast_builder.for_stmt_with_label(label, ident, start, end, block, Some(for_at));
                    if let Some(at) = parallel {
                        parser.parallel_loops.insert(stmt, at);
                    }
                    Ok(stmt)
                }
                Some(Kind::BraceOpen) => {
                    if parallel.is_some() {
                        let location = parser.current_source_location();
                        return Err(ParserError::generic_error(
                            location,
                            "`parallel for` takes a range (`0u64..n`); an iterator has \
                             an order of its own, and splitting it is not the same \
                             question as splitting a range"
                                .to_string(),
                        ));
                    }
                    let (body, _) = parse_loop_body(parser, label, None)?;
                    let location = parser.current_source_location();
                    Ok(desugar_for_in_iterator(parser, label, ident, start, body, location))
                }
                other => {
                    let other_str = other.describe_token();
                    let location = parser.current_source_location();
                    Err(ParserError::generic_error(
                        location,
                        format!("expected `to`, `..`, or `{{` in for header, got {}", other_str),
                    ))
                }
            }
        }
        x => {
            let location = parser.current_source_location();
            Err(ParserError::generic_error(location, format!("expected a loop variable after `for`, found {}", x.describe_token())))
        },
    }
}

/// Desugar `for x in EXPR { body }` into the iterator-protocol shape:
///
/// ```text
/// {
///     var __iter_for_<n> = EXPR
///     while true {
///         match __iter_for_<n>.next() {
///             Option::Some(x) => body,
///             Option::None    => { break },
///         }
///     }
/// }
/// ```
///
/// `EXPR` must produce a value whose type exposes
/// `fn next(&mut self) -> Option<T>` — by convention, an
/// `impl Iterator<T> for ...`. Range expressions (`0..10`) keep
/// the dedicated `Stmt::For` integer fast path; only the bare
/// `for x in EXPR { body }` shape (no `..` / `to`) lands here.
fn desugar_for_in_iterator(
    parser: &mut Parser,
    outer_label: Option<DefaultSymbol>,
    loop_var: DefaultSymbol,
    iter_expr: ExprRef,
    body: ExprRef,
    location: crate::type_checker::SourceLocation,
) -> StmtRef {
    // ITER-PROTOCOL-AOT: when EXPR is already a bare identifier
    // bound by the caller (e.g. `for x in iter { ... }` where the
    // user wrote `var iter = Counter::new(...)` above), skip the
    // synthetic temporary and call `iter.next()` directly. The
    // AOT compiler's let-rhs path doesn't aliasing-copy struct
    // bindings (`var __iter = iter` would fail with "val/var rhs
    // produced no value" since struct values aren't first-class
    // SSA), but `&mut self` writeback still mutates the user's
    // original binding correctly between iterations.
    let option_sym = parser.string_interner.get_or_intern("Option");
    let some_sym = parser.string_interner.get_or_intern("Some");
    let none_sym = parser.string_interner.get_or_intern("None");
    let next_sym = parser.string_interner.get_or_intern("next");

    let iter_expr_kind = parser
        .ast_builder
        .get_expr_pool()
        .get(&iter_expr);
    let bare_identifier = matches!(iter_expr_kind, Some(Expr::Identifier(_)));

    let (prelude_stmts, receiver_expr): (Vec<StmtRef>, ExprRef) = if bare_identifier {
        (Vec::new(), iter_expr)
    } else {
        let counter = parser.synthetic_counter;
        parser.synthetic_counter += 1;
        let iter_name = format!("__iter_for_{counter}");
        let iter_sym = parser.string_interner.get_or_intern(iter_name.as_str());
        let iter_decl = parser.ast_builder.var_stmt(
            iter_sym,
            None,
            Some(iter_expr),
            Some(location),
        );
        let iter_ident = parser
            .ast_builder
            .identifier_expr(iter_sym, Some(location));
        (vec![iter_decl], iter_ident)
    };

    // receiver.next()
    let next_call = parser.ast_builder.method_call_expr(
        receiver_expr,
        next_sym,
        vec![],
        Some(location),
    );

    // Some(x) arm — body is the user's block, wrapped in
    // `{ user_body; continue }` so the arm type unifies with
    // the None-arm's `{ break }` (both Unit). The trailing
    // `continue` is a no-op semantically (the while body has
    // nothing after the match), but its `Unit` return type
    // discards whatever the user's last statement produced.
    //
    // Assignment used to be the motivating case
    // (`for x in iter { sum = sum + x }`), and is not any more —
    // an assignment is `Unit`. The general one remains: a body may
    // end in *any* expression, so `for x in it { x + 1u64 }` still
    // needs its `u64` discarded before the arms are compared.
    let user_body_stmt = parser
        .ast_builder
        .add_stmt_with_location(Stmt::Expression(body), Some(location));
    let continue_stmt = parser.ast_builder.continue_stmt(Some(location));
    let some_arm_body = parser.ast_builder.block_expr(
        vec![user_body_stmt, continue_stmt],
        Some(location),
    );
    let some_arm = MatchArm {
        pattern: Pattern::EnumVariant(option_sym, some_sym, vec![Pattern::Name(loop_var)]),
        guard: None,
        body: some_arm_body,
    };

    // None => { break }
    let break_stmt = parser.ast_builder.break_stmt(Some(location));
    let break_block = parser
        .ast_builder
        .block_expr(vec![break_stmt], Some(location));
    let none_arm = MatchArm {
        pattern: Pattern::EnumVariant(option_sym, none_sym, vec![]),
        guard: None,
        body: break_block,
    };

    // match __iter.next() { Some(x) => body, None => { break } }
    let match_expr =
        super::expr::match_expr(parser, next_call, vec![some_arm, none_arm], location);

    // while true { <match-stmt> }
    let true_expr = parser.ast_builder.bool_true_expr(Some(location));
    let match_stmt = parser.ast_builder.add_stmt_with_location(
        Stmt::Expression(match_expr),
        Some(location),
    );
    let while_body = parser
        .ast_builder
        .block_expr(vec![match_stmt], Some(location));
    // LABEL: propagate `@outer:` from `@outer: for x in iter { ... }` to
    // the synthetic `while true { match ... }` so user-written
    // `break @outer` inside the body resolves to this loop.
    let while_stmt = parser
        .ast_builder
        .while_stmt_with_label(outer_label, true_expr, while_body, Some(location));

    // Outer block: { [optional var __iter = ...;] while ... { ... } }
    let mut outer_stmts = prelude_stmts;
    outer_stmts.push(while_stmt);
    let outer_block = parser
        .ast_builder
        .block_expr(outer_stmts, Some(location));
    parser
        .ast_builder
        .add_stmt_with_location(Stmt::Expression(outer_block), Some(location))
}

pub fn parse_var_def(parser: &mut Parser) -> ParserResult<StmtRef> {
    // Capture the position of the `val` / `var` keyword before anything
    // is consumed. Reading it after the rhs has been parsed (which is
    // what this used to do) leaves the cursor on the *next* statement,
    // so every diagnostic anchored to a binding pointed one statement
    // too far down the file.
    let decl_location = parser.current_source_location();
    let is_val = match parser.peek() {
        Some(Kind::Val) => true,
        Some(Kind::Var) => false,
        _ => {
            return Err(ParserError::generic_error(decl_location, "parse_var_def: expected val or var".to_string()))
        },
    };
    parser.next();

    // Tuple destructuring: `val (a, b, ...) = expr` desugars into a
    // hidden temporary that holds the rhs plus per-name bindings to
    // `tmp.0`, `tmp.1`, … . `var (a, b) = …` works the same way; the
    // resulting bindings inherit the val/var flavor of the outer form.
    if matches!(parser.peek(), Some(Kind::ParenOpen)) {
        return parse_tuple_destructuring(parser, is_val);
    }
    // STRUCT-SUGAR-GAP: `val P { x, y: b, .. } = expr` -- a binding
    // is never followed by `{`, so a name and a brace are a pattern.
    if matches!(parser.peek(), Some(Kind::Identifier(_)))
        && matches!(parser.peek_n(1), Some(Kind::BraceOpen))
    {
        return parse_tuple_destructuring(parser, is_val);
    }

    let current_token = parser.peek().cloned();
    let ident: DefaultSymbol = match current_token {
        Some(Kind::Identifier(s)) => {
            let sym = parser.string_interner.get_or_intern(s);
            parser.next();
            sym
        }
        Some(ref kind) if kind.is_keyword() => {
            let location = parser.current_source_location();
            let message = kind
                .as_name_error("the name of a binding")
                .unwrap_or_else(|| "a keyword cannot be the name of a binding".to_string());
            return Err(ParserError::generic_error(location, message))
        }
        x => {
            let location = parser.current_source_location();
            return Err(ParserError::generic_error(location, format!("expected a name after `val` / `var`, found {}", x.describe_token())))
        },
    };

    let ty: TypeDecl = match parser.peek() {
        Some(Kind::Colon) => {
            parser.next();
            // LLM-LOOP P7 type hole: `val x: _ = expr` asks what the
            // initializer's type is. Recognised here rather than in
            // `parse_type_declaration` so the hole is confined to the
            // one position where the checker knows how to answer it —
            // a `_` in a parameter or field type would otherwise parse
            // and then mean nothing. `_` reaches the parser as a plain
            // identifier (the lexer has no distinct token for it), the
            // same way match wildcards do.
            if matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "_") {
                parser.next();
                TypeDecl::Hole
            } else {
                parser.parse_type_declaration()?
            }
        }
        _ => TypeDecl::Unknown,
    };

    let rhs = match parser.peek() {
        Some(Kind::Equal) => {
            parser.next();
            let errors_before = parser.errors.len();
            let expr = super::expr::parse_range_expr(parser);
            if expr.is_err() {
                return Err(expr.err().unwrap());
            }
            let expr = expr?;
            parser.retarget_float_suffix(errors_before, &ty, expr);
            Some(type_any(parser, expr, &ty)?)
        }
        Some(Kind::NewLine) => None,
        _ => {
            let location = parser.current_source_location();
            return Err(ParserError::generic_error(location, format!("expected `=` and an initializer, found {}", parser.peek().describe_token())))
        },
    };
    if is_val {
        Ok(parser.ast_builder.val_stmt(ident, Some(ty), rhs.unwrap(), Some(decl_location)))
    } else {
        Ok(parser.ast_builder.var_stmt(ident, Some(ty), rhs, Some(decl_location)))
    }
}

/// SMT §13.1: `val x: T = any()` in a `verify` block. The placeholder
/// `any()` becomes `__verify_any_<T>()` (`core/std/testing.t`), which
/// `toy test` runs as a draw and `toy verify` reads as a free value.
fn type_any(parser: &mut Parser, expr: ExprRef, ty: &TypeDecl) -> ParserResult<ExprRef> {
    let Some(i) = parser.untyped_any.iter().position(|(e, _)| *e == expr) else {
        return Ok(expr);
    };
    let (_, location) = parser.untyped_any.remove(i);
    let suffix = match ty {
        TypeDecl::UInt64 => "u64",
        TypeDecl::UInt32 => "u32",
        TypeDecl::UInt16 => "u16",
        TypeDecl::UInt8 => "u8",
        TypeDecl::Int64 => "i64",
        TypeDecl::Int32 => "i32",
        TypeDecl::Int16 => "i16",
        TypeDecl::Int8 => "i8",
        TypeDecl::Bool => "bool",
        other => {
            return Err(reported(parser, ParserError::generic_error(
                location,
                format!(
                    "`any()` makes integers and `bool` (u8..u64, i8..i64, bool), not `{other:?}`; \
                     build other values from those"
                ),
            )));
        }
    };
    let name = parser.string_interner.get_or_intern(format!("{}{suffix}", crate::ast::VERIFY_ANY_PREFIX));
    Ok(parser.ast_builder.call_expr(name, vec![], Some(location)))
}

/// Internal tree shape used while desugaring `val (...) = expr`.
/// A leaf binds the matched element to `name`; an inner node further
/// destructures through another tuple pattern.
enum DestructPat {
    Name(DefaultSymbol),
    Tuple(Vec<DestructPat>),
    /// STRUCT-SUGAR-GAP: `P { field: sub, .. }`. The bool is the `..`.
    Struct(DefaultSymbol, Vec<(DefaultSymbol, DestructPat)>, bool),
}

/// One sub-pattern: a tuple, a struct, or a name.
fn parse_destruct_sub(parser: &mut Parser, context: &str) -> ParserResult<DestructPat> {
    match parser.peek().cloned() {
        Some(Kind::ParenOpen) => parse_destruct_tuple(parser),
        Some(Kind::Identifier(_)) if matches!(parser.peek_n(1), Some(Kind::BraceOpen)) => {
            parse_destruct_struct(parser)
        }
        Some(Kind::Identifier(s)) => {
            parser.next();
            Ok(DestructPat::Name(parser.string_interner.get_or_intern(s.as_str())))
        }
        other => {
            let loc = parser.current_source_location();
            Err(ParserError::generic_error(
                loc,
                format!("expected identifier, `(` or `Name {{` in {context}, found {}", other.describe_token()),
            ))
        }
    }
}

/// Parse `P { x, y: sub, .. }`; the name must be at `parser.peek()`.
/// `{ x }` binds field `x` to `x`, as in a struct pattern.
fn parse_destruct_struct(parser: &mut Parser) -> ParserResult<DestructPat> {
    let name = match parser.peek().cloned() {
        Some(Kind::Identifier(s)) => parser.string_interner.get_or_intern(s.as_str()),
        _ => unreachable!("parse_destruct_struct is entered at a name"),
    };
    parser.next();
    parser.expect_err(&Kind::BraceOpen)?;
    let mut fields: Vec<(DefaultSymbol, DestructPat)> = Vec::new();
    let mut has_rest = false;
    loop {
        parser.skip_newlines();
        match parser.peek().cloned() {
            Some(Kind::BraceClose) => break,
            Some(Kind::DotDot) => {
                parser.next();
                has_rest = true;
                parser.skip_newlines();
                if !matches!(parser.peek(), Some(Kind::BraceClose)) {
                    let loc = parser.current_source_location();
                    return Err(ParserError::generic_error(
                        loc,
                        "`..` must be the last item in a struct pattern".to_string(),
                    ));
                }
                break;
            }
            Some(Kind::Identifier(s)) => {
                let field = parser.string_interner.get_or_intern(s.as_str());
                parser.next();
                let sub = if matches!(parser.peek(), Some(Kind::Colon)) {
                    parser.next();
                    parse_destruct_sub(parser, "struct pattern")?
                } else {
                    DestructPat::Name(field)
                };
                fields.push((field, sub));
            }
            other => {
                let loc = parser.current_source_location();
                return Err(ParserError::generic_error(
                    loc,
                    format!("expected a field name in struct pattern, found {}", other.describe_token()),
                ));
            }
        }
        parser.skip_newlines();
        match parser.peek() {
            Some(Kind::Comma) => {
                parser.next();
            }
            Some(Kind::BraceClose) => break,
            other => {
                let other = other.cloned();
                let loc = parser.current_source_location();
                return Err(ParserError::generic_error(
                    loc,
                    format!("expected `,` or `}}` in struct pattern, found {}", other.describe_token()),
                ));
            }
        }
    }
    parser.expect_err(&Kind::BraceClose)?;
    Ok(DestructPat::Struct(name, fields, has_rest))
}

/// The pattern `pat` checks against, with every binding a `_`: a
/// struct pattern is checked like a `match` arm's (the struct's name,
/// every field named unless `..`), which the field reads alone would
/// not do.
fn destruct_check_pattern(pat: &DestructPat) -> Pattern {
    match pat {
        DestructPat::Name(_) => Pattern::Wildcard,
        DestructPat::Tuple(subs) => Pattern::Tuple(subs.iter().map(destruct_check_pattern).collect()),
        DestructPat::Struct(name, fields, has_rest) => Pattern::Struct(
            *name,
            fields.iter().map(|(f, sub)| (*f, destruct_check_pattern(sub))).collect(),
            *has_rest,
        ),
    }
}

fn contains_struct(pat: &DestructPat) -> bool {
    match pat {
        DestructPat::Name(_) => false,
        DestructPat::Tuple(subs) => subs.iter().any(contains_struct),
        DestructPat::Struct(..) => true,
    }
}

/// Parse a `(p, q, ...)` tuple sub-pattern, recursively. The leading
/// `(` must already be visible at `parser.peek()`.
fn parse_destruct_tuple(parser: &mut Parser) -> ParserResult<DestructPat> {
    parser.expect_err(&Kind::ParenOpen)?;
    let mut subs: Vec<DestructPat> = Vec::new();
    loop {
        let sub = parse_destruct_sub(parser, "tuple pattern")?;
        subs.push(sub);
        match parser.peek().cloned() {
            Some(Kind::Comma) => {
                parser.next();
            }
            Some(Kind::ParenClose) => break,
            other => {
                let loc = parser.current_source_location();
                return Err(ParserError::generic_error(
                    loc,
                    format!("expected `,` or `)` in tuple pattern, found {}", other.describe_token()),
                ));
            }
        }
    }
    parser.expect_err(&Kind::ParenClose)?;
    if subs.len() < 2 {
        let loc = parser.current_source_location();
        return Err(ParserError::generic_error(
            loc,
            "tuple destructuring requires at least two sub-patterns".to_string(),
        ));
    }
    Ok(DestructPat::Tuple(subs))
}

/// Walk the parsed pattern and emit the desugared `val` / `var`
/// statements in source-order into `out`. `rhs_expr` is the expression
/// to bind at this level: at the top call it is the user-written rhs;
/// at recursive calls it is `__tuple_tmp_N.i`. Synthesized tmp
/// bindings are always `val` (they are internal).
fn emit_destructure(
    parser: &mut Parser,
    pat: &DestructPat,
    rhs_expr: ExprRef,
    is_val: bool,
    location: &crate::type_checker::SourceLocation,
    out: &mut Vec<StmtRef>,
) {
    match pat {
        DestructPat::Name(sym) => {
            let stmt = if is_val {
                parser.ast_builder.val_stmt(*sym, Some(TypeDecl::Unknown), rhs_expr, Some(*location))
            } else {
                parser.ast_builder.var_stmt(*sym, Some(TypeDecl::Unknown), Some(rhs_expr), Some(*location))
            };
            out.push(stmt);
        }
        DestructPat::Struct(_, fields, _) => {
            let counter = parser.synthetic_counter;
            parser.synthetic_counter += 1;
            let tmp_sym = parser.string_interner.get_or_intern(format!("__struct_tmp_{counter}"));
            let tmp_stmt = parser
                .ast_builder
                .val_stmt(tmp_sym, Some(TypeDecl::Unknown), rhs_expr, Some(*location));
            out.push(tmp_stmt);
            for (field, sub) in fields {
                let tmp_id = parser.ast_builder.identifier_expr(tmp_sym, Some(*location));
                let access = parser.ast_builder.field_access_expr(tmp_id, *field, Some(*location));
                emit_destructure(parser, sub, access, is_val, location, out);
            }
        }
        DestructPat::Tuple(subs) => {
            let counter = parser.synthetic_counter;
            parser.synthetic_counter += 1;
            let tmp_name = format!("__tuple_tmp_{counter}");
            let tmp_sym = parser.string_interner.get_or_intern(tmp_name.as_str());
            let tmp_stmt = parser
                .ast_builder
                .val_stmt(tmp_sym, Some(TypeDecl::Unknown), rhs_expr, Some(*location));
            out.push(tmp_stmt);
            for (i, sub) in subs.iter().enumerate() {
                let tmp_id = parser.ast_builder.identifier_expr(tmp_sym, Some(*location));
                let access = parser
                    .ast_builder
                    .tuple_access_expr(tmp_id, i, Some(*location));
                emit_destructure(parser, sub, access, is_val, location, out);
            }
        }
    }
}

fn out_val(
    parser: &mut Parser,
    name: DefaultSymbol,
    rhs: ExprRef,
    location: &crate::type_checker::SourceLocation,
    out: &mut Vec<StmtRef>,
) {
    out.push(parser.ast_builder.val_stmt(name, Some(TypeDecl::Unknown), rhs, Some(*location)));
}

/// Lower `val (a, b, ...) = expr` (or `var (...) = ...`) into a series
/// of plain `Val` / `Var` statements. Sub-patterns may themselves be
/// tuple patterns, so `val ((a, b), c) = expr` decomposes through an
/// extra synthetic temporary. The final per-name statement is returned
/// to `parse_block_impl` while the others land in
/// `pending_prelude_stmts` so they appear ahead of the primary one in
/// the resulting block.
fn parse_tuple_destructuring(parser: &mut Parser, is_val: bool) -> ParserResult<StmtRef> {
    let location = parser.current_source_location();
    let pat = if matches!(parser.peek(), Some(Kind::ParenOpen)) {
        parse_destruct_tuple(parser)?
    } else {
        parse_destruct_struct(parser)?
    };

    // Optional whole-tuple type annotation, e.g. `val (a, b): (i64, i64) = ...`.
    // We currently parse-and-discard it; the rhs's element types
    // determine each binding's inferred type.
    if matches!(parser.peek(), Some(Kind::Colon)) {
        parser.next();
        let _ = parser.parse_type_declaration()?;
    }

    parser.expect_err(&Kind::Equal)?;
    let rhs = super::expr::parse_range_expr(parser)?;

    let mut stmts: Vec<StmtRef> = Vec::new();
    if contains_struct(&pat) {
        // STRUCT-SUGAR-GAP: bind the value once and check it against
        // the pattern with a one-arm `match`, so a wrong struct name or
        // a missing field without `..` is the same error a `match` arm
        // gives. The field reads below then go through the binding.
        let counter = parser.synthetic_counter;
        parser.synthetic_counter += 1;
        let whole = parser.string_interner.get_or_intern(format!("__destruct_{counter}"));
        out_val(parser, whole, rhs, &location, &mut stmts);
        let scrutinee = parser.ast_builder.identifier_expr(whole, Some(location));
        let unit = parser.ast_builder.tuple_literal_expr(vec![], Some(location));
        let check = parser.ast_builder.add_expr_with_location(
            Expr::Match(
                scrutinee,
                vec![MatchArm { pattern: destruct_check_pattern(&pat), guard: None, body: unit }],
            ),
            Some(location),
        );
        stmts.push(parser.ast_builder.expression_stmt(check, Some(location)));
        let reread = parser.ast_builder.identifier_expr(whole, Some(location));
        emit_destructure(parser, &pat, reread, is_val, &location, &mut stmts);
    } else {
        emit_destructure(parser, &pat, rhs, is_val, &location, &mut stmts);
    }

    // The last emitted statement (the rightmost leaf binding) is the
    // primary; everything else is prelude.
    let primary = stmts
        .pop()
        .expect("destructure emitted at least one statement");
    for stmt in stmts {
        parser.pending_prelude_stmts.push(stmt);
    }
    Ok(primary)
}

/// Parse the payload of a tuple struct: `(T1, T2, ...)` after the struct
/// name. Fields come back named `"0"`, `"1"`, ... so the rest of the
/// compiler sees a plain struct (see `StructField::is_positional`).
///
/// The names are interned here because the type checker holds an
/// immutable interner and needs to look them up when it rewrites
/// `m.0` into a field access.
pub fn parse_tuple_struct_fields(
    parser: &mut Parser,
    generic_params: &[string_interner::DefaultSymbol],
) -> ParserResult<Vec<StructField>> {
    parser.expect_err(&Kind::ParenOpen)?;
    let generic_context: rustc_hash::FxHashSet<string_interner::DefaultSymbol> =
        generic_params.iter().cloned().collect();
    let mut fields: Vec<StructField> = Vec::new();
    loop {
        parser.skip_newlines();
        if parser.peek() == Some(&Kind::ParenClose) {
            break;
        }
        // `pub` on a positional field mirrors the named-field form; field
        // visibility is recorded but not currently enforced.
        let visibility = match parser.peek() {
            Some(Kind::Public) => {
                parser.next();
                Visibility::Public
            }
            _ => Visibility::Private,
        };
        let field_type = parser.parse_type_declaration_with_generic_context(&generic_context)?;
        let name = fields.len().to_string();
        parser.string_interner.get_or_intern(name.as_str());
        fields.push(StructField { name, type_decl: field_type, visibility });
        parser.skip_newlines();
        if parser.peek() == Some(&Kind::Comma) {
            parser.next();
        } else {
            break;
        }
    }
    parser.expect_err(&Kind::ParenClose)?;
    if fields.is_empty() {
        let location = parser.current_source_location();
        return Err(ParserError::generic_error(
            location,
            "a tuple struct needs at least one field; write `struct Name {}` for an empty struct"
                .to_string(),
        ));
    }
    Ok(fields)
}

pub fn parse_struct_fields_with_generic_context(parser: &mut Parser, mut fields: Vec<StructField>, generic_params: &[string_interner::DefaultSymbol]) -> ParserResult<Vec<StructField>> {
    // Limit maximum number of fields to prevent infinite loops
    const MAX_FIELDS: usize = 1000;
    
    loop {
        parser.skip_newlines();
        
        // Check for end of fields or too many fields
        if parser.peek() == Some(&Kind::BraceClose) || fields.len() >= MAX_FIELDS {
            if fields.len() >= MAX_FIELDS {
                parser.collect_error(&format!("too many struct fields (max: {})", MAX_FIELDS));
            }
            return Ok(fields);
        }

        let visibility = match parser.peek() {
            Some(Kind::Public) => {
                parser.next();
                Visibility::Public
            }
            _ => Visibility::Private,
        };

        let field_name = match parser.peek().cloned() {
            Some(Kind::Identifier(s)) => {
                let name = s.to_string();
                parser.next();
                name
            }
            other => {
                let location = parser.current_source_location();
                let message = other
                    .and_then(|k| k.as_name_error("a field name"))
                    .unwrap_or_else(|| "expected field name".to_string());
                return Err(ParserError::generic_error(location, message))
            },
        };

        parser.expect_err(&Kind::Colon)?;
        
        // Use generic context-aware type parsing
        let generic_context: rustc_hash::FxHashSet<string_interner::DefaultSymbol> = generic_params.iter().cloned().collect();
        let field_type = match parser.parse_type_declaration_with_generic_context(&generic_context) {
            Ok(ty) => ty,
            Err(e) => {
                parser.collect_error(&format!("expected type after ':' in struct field: {}", e));
                return Ok(fields);
            }
        };

        fields.push(StructField {
            name: field_name,
            type_decl: field_type,
            visibility,
        });

        parser.skip_newlines();
        match parser.peek() {
            Some(Kind::Comma) => {
                parser.next();
                parser.skip_newlines();
                // Continue loop to parse next field
                if parser.peek() == Some(&Kind::BraceClose) {
                    return Ok(fields);
                }
            }
            Some(Kind::BraceClose) => {
                return Ok(fields);
            }
            _ => {
                let current_token = parser.peek().cloned();
                parser.collect_error(&format!("expected `,` or `}}` after struct field, found {}", current_token.describe_token()));
                return Ok(fields);
            }
        }
    }
}

/// ITER-PROTOCOL-TRAIT: parses trait method signatures with the
/// trait's generic parameters in scope so type identifiers like
/// `T` inside method signatures are recognised as generics rather
/// than struct/enum names.
pub fn parse_trait_method_signatures_with_generics(
    parser: &mut Parser,
    trait_generic_params: &[string_interner::DefaultSymbol],
) -> ParserResult<Vec<TraitMethodSignature>> {
    const MAX_METHODS: usize = 500;
    let mut methods: Vec<TraitMethodSignature> = Vec::new();

    loop {
        parser.skip_newlines();

        if parser.peek() == Some(&Kind::BraceClose) || methods.len() >= MAX_METHODS {
            if methods.len() >= MAX_METHODS {
                parser.collect_error(&format!("too many trait methods (max: {})", MAX_METHODS));
            }
            return Ok(methods);
        }

        let (never_allocates, is_unsafe) = parse_method_modifiers(parser);

        // STDLIB-TRAIT-BASE B0: an associated type is not supported.
        // The generic error below fires on the token *after* `type`,
        // reporting `BraceClose` for a line that plainly says
        // `type Item` -- name the construct instead.
        if matches!(parser.peek(), Some(Kind::Type)) {
            let location = parser.current_source_location();
            return Err(ParserError::generic_error(
                location,
                "associated types (`type Item`) are not supported; give the trait a type parameter instead (`trait Container<Item> { ... }`)"
                    .to_string(),
            ));
        }

        match parser.peek() {
            Some(Kind::Function) => {
                let fn_start_pos = parser.peek_position_n(0).unwrap().start;
                parser.next();
                let method_name = match parser.peek() {
                    Some(Kind::Identifier(s)) => {
                        let s = s.to_string();
                        parser.next();
                        parser.string_interner.get_or_intern(s)
                    }
                    _ => {
                        let location = parser.current_source_location();
                        return Err(ParserError::generic_error(location, "expected method name in trait body".to_string()));
                    }
                };
                // A method's own type parameters (`fn fold<Acc>(..)`),
                // parsed the way an impl method's are. They used to be
                // skipped, which left `Acc` a bare identifier the
                // compiled lanes could not lower once a default body
                // using it was inherited (STDLIB-ITER-TERMINAL).
                let (method_only_params, method_only_bounds) = if parser.peek() == Some(&Kind::LT) {
                    parser.parse_generic_params()?
                } else {
                    (Vec::new(), rustc_hash::FxHashMap::default())
                };
                let mut combined_generic_params: Vec<string_interner::DefaultSymbol> =
                    trait_generic_params.to_vec();
                combined_generic_params.extend(method_only_params.iter().copied());
                parser.expect_err(&Kind::ParenOpen)?;
                let (params, has_self, self_is_mut) = parse_method_param_list_with_generic_context(parser, vec![], &combined_generic_params)?;
                parser.expect_err(&Kind::ParenClose)?;

                let mut ret_ty: Option<TypeDecl> = None;
                if let Some(Kind::Arrow) = parser.peek() {
                    parser.expect_err(&Kind::Arrow)?;
                    // ITER-PROTOCOL-TRAIT: pass the trait's generic
                    // params so `Option<T>` resolves `T` as a generic
                    // marker, not as an undeclared type name.
                    let gen_set: rustc_hash::FxHashSet<string_interner::DefaultSymbol> =
                        combined_generic_params.iter().copied().collect();
                    ret_ty = Some(parser.parse_type_declaration_with_generic_context(&gen_set)?);
                }

                let clauses = parser.parse_contract_clauses()?;

                // A1: optional default body — `fn name(...) -> T { ... }`
                // declares a default implementation that impl blocks inherit
                // when they omit the method. Distinguish from signature-only
                // by peeking for `{` after the contracts. Newlines between
                // the signature and the body are tolerated.
                parser.skip_newlines();
                let body = if parser.peek() == Some(&Kind::BraceOpen) {
                    let body_location = parser.current_source_location();
                    let block = super::expr::parse_block(parser)?;
                    Some(parser.ast_builder.expression_stmt(block, Some(body_location)))
                } else {
                    None
                };

                let fn_end_pos = parser.peek_position_n(0).unwrap_or(&std::ops::Range { start: 0, end: 0 }).end;

                methods.push(TraitMethodSignature {
                    // The parser reads one file; integration says
                    // which module it was.
                    module_path: None,
                    node: Node::new(fn_start_pos, fn_end_pos),
                    name: method_name,
                    generic_params: method_only_params,
                    generic_bounds: method_only_bounds,
                    parameter: params,
                    return_type: ret_ty,
                    requires: clauses.requires,
                    ensures: clauses.ensures,
                    ensures_kinds: clauses.ensures_kinds,
                    never_allocates,
                    is_unsafe,
                    old_exprs: clauses.old_exprs,
                    has_self_param: has_self,
                    self_is_mut,
                    body,
                });
                parser.skip_newlines();
            }
            _ => return Ok(methods),
        }
    }
}

pub fn parse_impl_methods_with_generic_context(
    parser: &mut Parser,
    mut methods: Vec<Rc<MethodFunction>>,
    generic_params: &[string_interner::DefaultSymbol],
    generic_bounds: &rustc_hash::FxHashMap<string_interner::DefaultSymbol, TypeDecl>,
) -> ParserResult<Vec<Rc<MethodFunction>>> {
    // Limit maximum number of methods to prevent infinite loops
    const MAX_METHODS: usize = 500;
    
    loop {
        parser.skip_newlines();
        
        // Check for end of methods or too many methods
        if parser.peek() == Some(&Kind::BraceClose) || methods.len() >= MAX_METHODS {
            if methods.len() >= MAX_METHODS {
                parser.collect_error(&format!("too many impl methods (max: {})", MAX_METHODS));
            }
            return Ok(methods);
        }

        // Check for visibility modifier first
        let visibility = if matches!(parser.peek(), Some(Kind::Public)) {
            parser.next(); // consume 'pub'
            crate::ast::Visibility::Public
        } else {
            crate::ast::Visibility::Private
        };

        let (never_allocates, is_unsafe) = parse_method_modifiers(parser);

        match parser.peek() {
            Some(Kind::Function) => {
                let fn_start_pos = parser.peek_position_n(0).unwrap().start;
                let location = parser.current_source_location();
                parser.next();
                match parser.peek() {
                    Some(Kind::Identifier(s)) => {
                        let s = s.to_string();
                        parser.next();
                        let method_name = parser.string_interner.get_or_intern(s);

                        // Parse optional method generic parameters: fn name<T, U>.
                        // Independent from the impl block's generic params; the
                        // two are merged into `combined_generic_params` below
                        // so the type-checker / monomorphisation pass sees the
                        // full set when binding bodies.
                        let (method_only_params, method_only_bounds) = if parser.peek()
                            == Some(&Kind::LT)
                        {
                            parser.parse_generic_params()?
                        } else {
                            (Vec::new(), rustc_hash::FxHashMap::default())
                        };

                        // Parameter / return-type parsing must see both the
                        // impl-level params AND the method-only params as
                        // generics, otherwise method-only `U` parses as a
                        // bare Identifier and downstream type-checking can't
                        // tell it from a struct name.
                        let mut combined_generic_params: Vec<string_interner::DefaultSymbol> =
                            generic_params.to_vec();
                        combined_generic_params.extend(method_only_params.iter().copied());

                        parser.expect_err(&Kind::ParenOpen)?;
                        let (params, has_self, self_is_mut) = parse_method_param_list_with_generic_context(
                            parser,
                            vec![],
                            &combined_generic_params,
                        )?;
                        parser.expect_err(&Kind::ParenClose)?;

                        let mut ret_ty: Option<TypeDecl> = None;
                        if let Some(Kind::Arrow) = parser.peek() {
                            parser.expect_err(&Kind::Arrow)?;
                            let generic_context: rustc_hash::FxHashSet<string_interner::DefaultSymbol> =
                                combined_generic_params.iter().cloned().collect();
                            ret_ty = Some(parser.parse_type_declaration_with_generic_context(&generic_context)?);
                        }

                        let clauses = parser.parse_contract_clauses()?;
                        // DEBUG-OBS D5: a method names itself the way a
                        // backtrace frame does.
                        let method_str = parser
                            .string_interner
                            .resolve(method_name)
                            .unwrap_or("<method>")
                            .to_string();
                        let qualified = match &parser.current_impl_target {
                            Some(target) => format!("{target}::{method_str}"),
                            None => method_str,
                        };
                        let outer_function = parser.current_function.replace(qualified);
                        let outer_free = std::mem::replace(&mut parser.current_function_is_free, false);
                        let block = super::expr::parse_block(parser)?;
                        parser.current_function = outer_function;
                        parser.current_function_is_free = outer_free;
                        let fn_end_pos = parser.peek_position_n(0).unwrap_or(&std::ops::Range {start: 0, end: 0}).end;

                        // Method-level bounds layer on top of the impl-level
                        // bounds; method bounds win on conflict.
                        let mut merged_bounds = generic_bounds.clone();
                        for (k, v) in &method_only_bounds {
                            merged_bounds.insert(*k, v.clone());
                        }

                        methods.push(Rc::new(MethodFunction {
                            node: Node::new(fn_start_pos, fn_end_pos),
                            name: method_name,
                            generic_params: combined_generic_params,
                            generic_bounds: merged_bounds,
                            parameter: params,
                            return_type: ret_ty,
                            requires: clauses.requires,
                            ensures: clauses.ensures,
                            ensures_kinds: clauses.ensures_kinds,
                            never_allocates,
                            is_unsafe,
                            old_exprs: clauses.old_exprs,
                            code: parser.ast_builder.expression_stmt(block, Some(location)),
                            has_self_param: has_self,
                            self_is_mut,
                            visibility,
                            module_path: None,
                        }));
                        
                        parser.skip_newlines();
                        // Continue loop to parse next method
                    }
                    _ => {
                        let location = parser.current_source_location();
                        return Err(ParserError::generic_error(location, "expected method name after fn".to_string()));
                    }
                }
            }
            _ => {
                // Not a function, we're done
                return Ok(methods);
            }
        }
    }
}

/// Parse a method parameter list. Returns
/// `(parameters, has_self, self_is_mut)` where `self_is_mut` is
/// only meaningful when `has_self == true`.
///
/// Receiver forms accepted (Stage 1 of `&` references):
///   - `self`           → `(has_self=true,  self_is_mut=false)`
///   - `&self`          → `(has_self=true,  self_is_mut=false)`  (today's behavior; `&` informational only)
///   - `&mut self`      → `(has_self=true,  self_is_mut=true)`   (NEW — drives the AOT Self-out-parameter writeback)
pub fn parse_method_param_list_with_generic_context(parser: &mut Parser, args: Vec<Parameter>, generic_params: &[string_interner::DefaultSymbol]) -> ParserResult<(Vec<Parameter>, bool, bool)> {
    let mut has_self = false;
    let mut self_is_mut = false;

    if let Some(Kind::ParenClose) = parser.peek() { return Ok((args, has_self, self_is_mut)) }

    if let Some(Kind::And) = parser.peek() {
        // `& [mut] self [, ...]`: peek for an optional `mut` between
        // the `&` and the `self` identifier. The `mut` token was
        // reserved in `frontend/src/lexer.l` specifically for this
        // form; rejecting `& mut foo` (where `foo != self`) keeps
        // the surface unambiguous.
        let (mut_offset, self_offset) = if matches!(parser.peek_n(1), Some(Kind::Mut)) {
            (Some(1usize), 2usize)
        } else {
            (None, 1usize)
        };
        if let Some(Kind::Identifier(name)) = parser.peek_n(self_offset)
            && name == "self" {
                parser.next(); // consume `&`
                if mut_offset.is_some() {
                    parser.next(); // consume `mut`
                    self_is_mut = true;
                }
                parser.next(); // consume `self`
                has_self = true;

                match parser.peek() {
                    Some(Kind::Comma) => {
                        parser.next();
                        let (rest_params, _) = parse_param_def_list_impl_with_generic_context(parser, args, generic_params)?;
                        return Ok((rest_params, has_self, self_is_mut));
                    }
                    Some(Kind::ParenClose) => return Ok((args, has_self, self_is_mut)),
                    _ => {
                        let location = parser.current_source_location();
                        let receiver = if self_is_mut { "&mut self" } else { "&self" };
                        return Err(ParserError::generic_error(location, format!("expected comma or closing paren after {receiver}")))
                    },
                }
            }
    }

    let (params, _) = parse_param_def_list_impl_with_generic_context(parser, args, generic_params)?;
    Ok((params, has_self, self_is_mut))
}

pub fn parse_param_def_list_impl_with_generic_context(parser: &mut Parser, mut args: Vec<Parameter>, generic_params: &[string_interner::DefaultSymbol]) -> ParserResult<(Vec<Parameter>, bool)> {
    // Limit maximum number of parameters to prevent infinite loops
    const MAX_PARAMS: usize = 255;
    
    loop {
        if parser.peek() == Some(&Kind::ParenClose) || args.len() >= MAX_PARAMS {
            if args.len() >= MAX_PARAMS {
                parser.collect_error(&format!("too many parameters (max: {})", MAX_PARAMS));
            }
            return Ok((args, false));
        }

        let def = parser.parse_param_def_with_generic_context(generic_params);
        if def.is_err() {
            return Ok((args, false));
        }
        args.push(def?);

        match parser.peek() {
            Some(Kind::Comma) => {
                parser.next();
                // Continue loop to parse next parameter
            }
            _ => {
                return Ok((args, false));
            }
        }
    }
}
/// NEVER-ALLOCATES + POINTER P6 `unsafe`: the method-form modifier
/// loop. Same contextual rule as the free-function form — only a
/// modifier immediately before `fn` (in either order) counts, so a
/// method named `never_allocates` / `unsafe` is unaffected.
fn parse_method_modifiers(
    parser: &mut Parser,
) -> (bool, bool) {
    let mut never_allocates = false;
    let mut is_unsafe = false;
    // NEVER-ALLOCATES-METHOD-STACK: the run of modifiers ends at
    // `fn`, and each one may be followed by another. This used to ask
    // whether `fn` came *immediately* after the word it was looking
    // at, so `never_allocates unsafe fn` did not parse in an `impl`
    // block while `unsafe fn` and `never_allocates fn` both did — and
    // the free-function parser accepted all three. Which is why the
    // read-only half of `Vec` (nearly all of it `unsafe fn`) could
    // not also promise not to allocate.
    if !leads_to_fn(parser) {
        return (never_allocates, is_unsafe);
    }
    loop {
        let is_never_allocates =
            matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "never_allocates");
        let is_unsafe_mod =
            matches!(parser.peek(), Some(Kind::Identifier(s)) if s == "unsafe");
        if is_never_allocates && !never_allocates {
            parser.next();
            never_allocates = true;
        } else if is_unsafe_mod && !is_unsafe {
            parser.next();
            is_unsafe = true;
        } else {
            break;
        }
    }
    (never_allocates, is_unsafe)
}

/// Whether what follows is a run of method modifiers ending in `fn`.
///
/// Looked at as a whole before any of it is consumed, so a stray
/// identifier that happens to be called `unsafe` is not eaten by a
/// parser that has already committed to a modifier.
fn leads_to_fn(parser: &mut Parser) -> bool {
    let mut at = 0usize;
    loop {
        match parser.peek_n(at) {
            Some(Kind::Function) => return at > 0,
            Some(Kind::Identifier(s)) if s == "never_allocates" || s == "unsafe" => at += 1,
            _ => return false,
        }
    }
}
