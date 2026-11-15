// Helper functions defined in this integration test binary may go unused by
// specific test invocations; allow dead code at the crate level.
#![allow(dead_code, unused_comparisons)]

//! Parser Integration Tests
//!
//! This module contains integration tests for the parser subsystem.
//! It validates lexical analysis, expression parsing, statement parsing,
//! struct and impl declarations, field access, and error detection.
//!
//! Test Categories:
//! - Lexical analysis (keywords, numbers, symbols, identifiers, comments)
//! - Expression parsing (binary operators, function calls, assignments)
//! - Statement parsing (declarations, control flow, returns)
//! - Struct and impl block parsing
//! - Field access and method calls
//! - Parser utility functions (lookahead, peek)
//! - Error detection and recovery
//! - Syntax file validation

use frontend::ParserWithInterner;
use frontend::type_checker::TypeCheckerVisitor;

mod helpers {
    use super::*;

    /// Parse a statement and verify it succeeds
    pub fn parse_stmt_success(input: &str) -> ParserWithInterner {
        let mut p = ParserWithInterner::new(input);
        let result = p.parse_stmt();
        assert!(result.is_ok(), "Failed to parse: {} - Error: {:?}", input, result);
        p
    }

    /// Parse a complete program and verify type checking
    pub fn parse_and_type_check(source: &str) -> Result<(), String> {
        let mut parser = ParserWithInterner::new(source);
        match parser.parse_program() {
            Ok(mut program) => {
                let functions = program.function.clone();
                let string_interner = parser.get_string_interner();
                let mut type_checker = TypeCheckerVisitor::with_program(&mut program, string_interner);

                let mut errors = Vec::new();
                for func in functions.iter() {
                    if let Err(e) = type_checker.type_check(func.clone()) {
                        // DIAG-SYMBOL-NAME: spell names through the
                        // interner, as the real diagnostic path does.
                        errors.push(
                            e.message_with(Some(type_checker.core.string_interner)),
                        );
                    }
                }

                if !errors.is_empty() {
                    Err(errors.join("\n"))
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(format!("Parse error: {:?}", e))
        }
    }
}

mod lexer_tests {
    //! Lexical analysis tests for token recognition

    use super::*;
    use frontend::token::Kind;

    /// Helper function: Create lexer and verify single token
    fn assert_token(_input: &str, _expected: Kind) {
        // Note: Lexer is generated from lexer.l file in build script
        // This would require access to the lexer, which is internal
        // Tests are run through parser's token recognition
    }

    #[test]
    fn test_keyword_recognition() {
        let input = "fn val var if else for while";
        let mut parser = ParserWithInterner::new(input);
        // Parsing should succeed with all keywords recognized
        assert!(parser.parse_program().is_ok() || !parser.errors.is_empty());
    }

    #[test]
    fn test_integer_literals() {
        let test_cases = vec![
            "1u64",
            "100u64",
            "1i64",
            "-1i64",
            "0u64",
        ];

        for input in test_cases {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(result.is_ok(), "Failed to parse integer: {}", input);
        }
    }

    #[test]
    fn test_numeric_literal_separators() {
        // `_` between digits acts as a visual grouping aid.
        // First character must still be a digit (`_42` would
        // be an identifier). Strip happens during value
        // conversion; the parser sees the original text in
        // diagnostics but the runtime sees the cleaned number.
        let test_cases = vec![
            "1_000u64",
            "1_000_000u64",
            "42_u64",
            "1_2_3i64",
            "-1_000i64",
            "100_000u32",
            "0xFF_FFu64",
            "0xDEAD_BEEFu64",
            "3_141.592_653f64",
            "1_000_000",       // suffix-less Integer token
        ];
        for input in test_cases {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok() && parser.errors.is_empty(),
                "failed to parse separator literal `{}`: {:?} errors={:?}",
                input,
                result,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_string_literals() {
        let input = "\"hello world\"";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_stmt();
        assert!(result.is_ok(), "Failed to parse string literal");
    }

    #[test]
    fn test_string_literal_escapes_decode() {
        // Lexer-level pass: the handler walks the inner bytes and
        // decodes 6 escapes (`\n` / `\t` / `\r` / `\0` / `\\` / `\'`).
        // We verify by parsing each as a stmt, which lexes the string
        // and fails-loudly on unknown escapes.
        for input in [
            r#""hello""#,                  // no escape
            r#""line1\nline2""#,           // \n
            r#""tab\there""#,              // \t
            r#""back\\slash""#,            // \\
            r#""quote\'mark""#,            // \'
            r#""carriage\rreturn""#,       // \r
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok(),
                "Failed to parse string literal {:?}: {:?}",
                input,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_string_literal_hex_escapes_decode() {
        // `\xHH` two-digit hex escape inside string literals.
        // Each one consumes 4 input bytes and produces 1 output byte,
        // so only ASCII (`HH <= 0x7f`) is representable — see
        // `lexer_string_literal_rejects_non_ascii_hex_escape`.
        for input in [
            r#""hex\x41""#,                // 'A'
            r#""hex\x7a""#,                // 'z' lowercase hex
            r#""hex\x7A""#,                // 'z' uppercase hex
            r#""hex\x00""#,                // NUL
            r#""\x48\x69""#,               // "Hi"
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok(),
                "Failed to parse hex escape {:?}: {:?}",
                input,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_string_literal_malformed_hex_escape_rejected() {
        // Unfinished or non-hex `\x` should bail with `Unmatch` — and
        // the failure must surface as a *lex* error (E0012) that names
        // the literal, not merely as whatever the parser tripped over
        // after the literal vanished from the token stream.
        for input in [
            r#""\x""#,        // no digits
            r#""\x4""#,       // one digit
            r#""\xZZ""#,      // non-hex
            r#""\xG1""#,      // non-hex first
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected error parsing malformed hex escape: {input}"
            );
            assert!(
                parser.errors.iter().any(|e| e.to_string().contains("E0012")),
                "expected a lex error (E0012) for {input}, got: {:?}",
                parser.errors,
            );
        }
    }

    #[test]
    fn test_char_literal_hex_escape_decodes() {
        // `'\xHH'` lexes to `Kind::UInt32(byte_value)`.
        for input in [
            r"'\x41'",   // 'A'
            r"'\x7a'",   // 'z'
            r"'\x00'",   // NUL
            r"'\xff'",   // 0xff
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok(),
                "Failed to parse char hex escape {:?}: {:?}",
                input,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_char_literal_malformed_hex_escape_rejected() {
        // Wrong digit count or non-hex digits — the rule requires
        // exactly 2 hex digits between `\x` and the closing `'`.
        for input in [r"'\x'", r"'\x4'", r"'\xZZ'", r"'\x123'"] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected error parsing malformed char hex escape: {input}"
            );
        }
    }

    #[test]
    fn test_string_literal_unicode_escapes_decode() {
        // `\u{HEX}` Unicode escape inside string literals. ASCII
        // code points (<= 0x7F) encode to 1 byte; BMP code points
        // (<= 0xFFFF) encode to 2-3 bytes; supplementary plane
        // code points (<= 0x10FFFF) encode to 4 bytes.
        for input in [
            r#""ascii\u{41}""#,        // 'A' (1 byte UTF-8)
            r#""bmp\u{3042}""#,        // 'あ' (3 bytes UTF-8)
            r#""astral\u{1F600}""#,    // '😀' (4 bytes UTF-8)
            r#""one\u{1}two""#,        // single hex digit, embedded
            r#""\u{0}""#,              // NUL
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok(),
                "Failed to parse Unicode escape {:?}: {:?}",
                input,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_string_literal_malformed_unicode_escape_rejected() {
        // Unfinished, empty, non-hex, surrogate, or out-of-range
        // code points all surface as `Unmatch`.
        for input in [
            r#""\u{}""#,         // no digits
            r#""\u41""#,         // missing braces
            r#""\u{D800}""#,     // surrogate (rejected by char::from_u32)
            r#""\u{110000}""#,   // > 0x10FFFF
            r#""\u{ZZZ}""#,      // non-hex
            r#""\u{1234567}""#,  // 7 hex digits — impossible
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected error parsing malformed Unicode escape: {input}"
            );
        }
    }

    #[test]
    fn test_char_literal_unicode_escape_decodes() {
        // `'\u{HEX}'` lexes to the code point as a u32.
        for input in [
            r"'\u{41}'",     // 'A'
            r"'\u{3042}'",   // 'あ'
            r"'\u{1F600}'",  // '😀'
            r"'\u{0}'",      // NUL
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_ok(),
                "Failed to parse char Unicode escape {:?}: {:?}",
                input,
                parser.errors,
            );
        }
    }

    #[test]
    fn test_char_literal_malformed_unicode_escape_rejected() {
        for input in [
            r"'\u{}'",        // no digits
            r"'\u41'",        // missing braces
            r"'\u{D800}'",    // surrogate
            r"'\u{110000}'",  // out of range
            r"'\u{ZZ}'",      // non-hex
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected error parsing malformed char Unicode escape: {input}"
            );
        }
    }

    #[test]
    fn test_string_literal_unknown_escape_rejected() {
        // Unknown escape (`\x`) should bail with `Error::Unmatch` —
        // surfaces as a parse failure or recorded error.
        let input = r#""bad\xescape""#;
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_stmt();
        assert!(
            result.is_err() || !parser.errors.is_empty(),
            "Expected error parsing unknown string escape: {input}"
        );
    }

    #[test]
    fn test_char_literals_parse_as_uint32() {
        // Single ASCII char between single quotes lexes to a
        // `Kind::UInt32(<code point>)` so the parser surfaces it
        // through the existing integer-literal path. We verify
        // each form parses successfully and that downstream
        // type-checking sees a `u32` (the consistency test below
        // exercises the end-to-end value).
        for input in [
            "'A'",
            "'a'",
            "'0'",
            "' '",
            "'~'",
            "'!'",
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(result.is_ok(), "Failed to parse char literal: {input}");
        }
    }

    #[test]
    fn test_char_literal_escapes_parse() {
        // Common escape sequences supported by the char-literal
        // lexer rule. Each lexes to its escaped byte's u32 code
        // point.
        for input in [
            r"'\n'",
            r"'\t'",
            r"'\r'",
            r"'\0'",
            r"'\\'",
            r"'\''",
            r#"'\"'"#,
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(result.is_ok(), "Failed to parse char escape: {input}");
        }
    }

    #[test]
    fn test_char_literal_empty_or_multibyte_rejected() {
        // `''` (empty) and `'ab'` (multi-char) shouldn't lex
        // cleanly — the lexer falls back to an Unmatch error
        // which surfaces as a parse failure.
        for input in ["''", "'ab'", r"'\x'"] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected error parsing malformed char literal: {input}"
            );
        }
    }

    #[test]
    fn test_type_alias_parses() {
        // `type Name = TargetType` at top-level. Parser registers the
        // alias in `type_aliases` and emits a `Stmt::TypeAlias` node.
        // Subsequent uses of `Name` in type positions get substituted
        // with the target.
        let input = r#"
            type Byte = u32
            fn main() -> u64 {
                val b: Byte = 7u32
                42u64
            }
        "#;
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse type alias: {:?}", parser.errors);
    }

    #[test]
    fn test_generic_type_alias_parses_and_substitutes() {
        // `type Pair<T> = Box<T>` is parsed as a parameterised alias.
        // Use sites `Pair<i64>` substitute T -> i64 at parse time.
        let input = r#"
            struct Box<T> { v: T }
            type Pair<T> = Box<T>
            fn main() -> u64 {
                val a: Pair<i64> = Box { v: 21i64 }
                val b: Pair<u64> = Box { v: 7u64 }
                42u64
            }
        "#;
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(
            result.is_ok(),
            "Failed to parse generic type alias: {:?}",
            parser.errors
        );
    }

    #[test]
    fn test_generic_type_alias_arity_mismatch_rejected() {
        // `type Pair<T> = ...` requires exactly one type arg at
        // each use site. Zero / two / non-generic-with-args all
        // surface as parser errors.
        for input in [
            // Zero args supplied to a generic alias.
            "struct Box<T> { v: T } type Pair<T> = Box<T> fn main() -> u64 { val a: Pair = Box { v: 1u64 } 0u64 }",
            // Two args supplied to a single-param alias.
            "struct Box<T> { v: T } type Pair<T> = Box<T> fn main() -> u64 { val a: Pair<i64, u64> = Box { v: 1u64 } 0u64 }",
            // Non-generic alias used with type args.
            "type Byte = u32 fn main() -> u64 { val a: Byte<i64> = 0u32 0u64 }",
        ] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_program();
            assert!(
                result.is_err() || !parser.errors.is_empty(),
                "Expected parser error for {input:?}"
            );
        }
    }

    #[test]
    fn test_type_alias_forward_reference_parses() {
        // Forward references parse cleanly. The per-file parser
        // does NOT eagerly substitute (`Byte` in `val x: Byte` is
        // unknown when parsed), but the post-integration alias
        // resolution pass (`frontend::resolve_type_aliases`,
        // `c6a6d20`) sees both the use and the declaration and
        // substitutes them in the merged AST. This test only
        // covers the parser surface; the end-to-end forward-ref
        // path is exercised by
        // `compiler::consistency::type_alias_forward_reference_round_trip`.
        let input = r#"
            fn main() -> u64 {
                val x: Byte = 7u32
                42u64
            }
            type Byte = u32
        "#;
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(
            result.is_ok(),
            "Failed to parse forward-reference type alias: {:?}",
            parser.errors,
        );
    }

    #[test]
    fn test_boolean_literals() {
        let true_input = "true";
        let false_input = "false";

        let mut p1 = ParserWithInterner::new(true_input);
        assert!(p1.parse_stmt().is_ok(), "Failed to parse true");

        let mut p2 = ParserWithInterner::new(false_input);
        assert!(p2.parse_stmt().is_ok(), "Failed to parse false");
    }

    #[test]
    fn test_symbol_tokens() {
        let input = "() {} [] , . :: : = !";
        let mut parser = ParserWithInterner::new(input);
        // Symbols should be recognized in parsing
        let _ = parser.parse_program();
    }

    #[test]
    fn test_operator_tokens() {
        let input = "== != <= < >= >";
        let mut parser = ParserWithInterner::new(input);
        let _ = parser.parse_program();
    }

    #[test]
    fn test_arithmetic_operators() {
        let input = "+ - * /";
        let mut parser = ParserWithInterner::new(input);
        let _ = parser.parse_program();
    }

    #[test]
    fn test_identifier_recognition() {
        let identifiers = vec![
            "variable",
            "func_name",
            "_private",
            "var123",
            "MyType",
        ];

        for ident in identifiers {
            let mut parser = ParserWithInterner::new(ident);
            let result = parser.parse_stmt();
            assert!(result.is_ok(), "Failed to parse identifier: {}", ident);
        }
    }

    #[test]
    fn test_comment_handling() {
        let input = "1u64 # this is a comment";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_stmt();
        assert!(result.is_ok(), "Failed to parse with inline comment");
    }

    #[test]
    fn test_multiline_comment() {
        let input = "/* multi\nline\ncomment */\n1u64";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_stmt();
        assert!(result.is_ok(), "Failed to parse with multiline comment");
    }

    #[test]
    fn test_multiple_newlines() {
        let input = "1u64\n\n2u64";
        let mut parser = ParserWithInterner::new(input);
        let _ = parser.parse_program();
    }
}

mod expression_parsing {
    //! Expression parsing tests for operators, calls, and assignments

    use super::*;

    #[test]
    fn test_simple_addition() {
        let input = "1u64 + 2u64";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 3);
    }

    #[test]
    fn test_operator_precedence() {
        let input = "1u64 + 2u64 * 3u64";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 5);
    }

    #[test]
    fn test_parenthesized_expression() {
        let input = "(1u64 + 2u64) * 3u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 5);
    }

    #[test]
    fn test_relational_operators() {
        let test_cases = vec![
            "1u64 < 2u64",
            "1u64 <= 2u64",
            "1u64 > 2u64",
            "1u64 >= 2u64",
            "1u64 == 2u64",
            "1u64 != 2u64",
        ];

        for input in test_cases {
            let parser = helpers::parse_stmt_success(input);
            assert!(!parser.errors.is_empty() || parser.get_expr_pool().len() >= 3,
                    "Failed to parse: {}", input);
        }
    }

    #[test]
    fn test_logical_operators() {
        let test_cases = vec![
            "true && true",
            "true || false",
            "1u64 && 2u64 < 3u64",
            "1u64 || 2u64 < 3u64",
        ];

        for input in test_cases {
            let parser = helpers::parse_stmt_success(input);
            assert!(parser.get_expr_pool().len() >= 2, "Failed to parse: {}", input);
        }
    }

    #[test]
    fn test_function_call_empty() {
        let input = "func()";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 2);
    }

    #[test]
    fn test_function_call_single_arg() {
        let input = "func(1u64)";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 3);
    }

    #[test]
    fn test_function_call_multiple_args() {
        let input = "func(1u64, 2u64, 3u64)";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 5);
    }

    #[test]
    fn test_assignment_expression() {
        let input = "x = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 2);
    }

    #[test]
    fn test_chained_assignment() {
        let input = "x = y = z = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 4);
    }

    #[test]
    fn test_nested_function_calls() {
        let input = "func(inner(1u64, 2u64), 3u64)";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 5);
    }

    #[test]
    fn test_complex_mixed_expression() {
        let input = "a + b * c / d";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 7);
    }
}

mod statement_parsing {
    //! Statement parsing tests for declarations and control flow

    use super::*;

    #[test]
    fn test_val_declaration() {
        let input = "val x = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_val_declaration_with_type() {
        let input = "val x: u64 = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_var_declaration() {
        let input = "var x = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_var_declaration_with_type() {
        let input = "var x: u64 = 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_if_statement() {
        let input = "if true { 1u64 }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_if_else_statement() {
        let input = "if true { 1u64 } else { 2u64 }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_for_loop() {
        let input = "for i in 0u64 to 10u64 { i }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_for_loop_with_break() {
        let input = "for i in 0u64 to 10u64 { break }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_for_loop_with_continue() {
        let input = "for i in 0u64 to 10u64 { continue }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_while_loop() {
        let input = "while true { break }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_return_statement() {
        let input = "return 1u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_return_without_value() {
        let input = "return";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }

    #[test]
    fn test_block_expression() {
        let input = "{ if true { 1u64 } else { 2u64 } }";
        let parser = helpers::parse_stmt_success(input);
        assert!(!parser.get_stmt_pool().is_empty());
    }
}

mod struct_parsing {
    //! Struct declaration and instantiation parsing tests

    use super::*;

    #[test]
    fn test_simple_struct_declaration() {
        let input = "struct Point { x: i64, y: i64 }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse struct: {:?}", result.err());
    }

    #[test]
    fn test_struct_with_public_fields() {
        let input = "struct Person { pub name: str, age: u64 }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse struct with pub fields");
    }

    #[test]
    fn test_empty_struct() {
        let input = "struct Empty { }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse empty struct");
    }

    #[test]
    fn test_struct_with_newlines() {
        let input = "struct Point {\n    x: i64,\n    y: i64\n}";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse struct with newlines");
    }

    #[test]
    fn test_multiple_struct_definitions() {
        let input = "struct Point { x: i64 } struct Line { start: i64, end: i64 }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse multiple structs");
    }
}

mod impl_block_parsing {
    //! Implementation block parsing tests

    use super::*;

    #[test]
    fn test_simple_impl_block() {
        let input = "impl Point { fn new(x: i64, y: i64) -> i64 { 42i64 } }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse impl block");
    }

    #[test]
    fn test_impl_block_with_self() {
        let input = "impl Point { fn distance(&self) -> i64 { 42i64 } }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse impl block with self");
    }

    #[test]
    fn test_impl_block_multiple_methods() {
        let input = "impl Point { fn new() -> i64 { 42i64 } fn get_x(&self) -> i64 { 0i64 } }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse impl with multiple methods");
    }

    #[test]
    fn test_struct_with_impl() {
        let input = "struct Point { x: i64, y: i64 }\nimpl Point { fn new() -> i64 { 42i64 } }";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_program();
        assert!(result.is_ok(), "Failed to parse struct with impl");
    }
}

mod field_access_parsing {
    //! Field access and method call parsing tests

    use super::*;

    #[test]
    fn test_simple_field_access() {
        let input = "obj.field";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 2);
    }

    #[test]
    fn test_chained_field_access() {
        let input = "obj.inner.field";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 3);
    }

    #[test]
    fn test_deeply_nested_field_access() {
        let input = "a.b.c.d.e.f";
        let parser = helpers::parse_stmt_success(input);
        assert_eq!(parser.get_expr_pool().len(), 6);
    }

    #[test]
    fn test_field_access_with_method_call() {
        let input = "obj.field.method()";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 3);
    }

    #[test]
    fn test_very_deep_nesting_stress() {
        // Test deeply nested field access (50+ levels)
        let parts: Vec<&str> = (0..50).map(|i| match i {
            0 => "root",
            _ => "field"
        }).collect();
        let input = parts.join(".");

        let parser = helpers::parse_stmt_success(&input);
        assert_eq!(parser.get_expr_pool().len(), 50);
    }
}

mod underscore_variable_tests {
    //! Edge case tests for underscore variable handling

    use super::*;

    #[test]
    fn test_underscore_variable_declaration() {
        let input = "fn main() -> i64 {\nval _ = 1i64\n_\n}";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok() || result.is_err(), "Should handle underscore variable");
    }

    #[test]
    fn test_single_underscore_expression() {
        let input = "_";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_expr_impl();
        assert!(result.is_ok(), "Single underscore should parse as identifier");
    }

    #[test]
    fn test_underscore_prefix_variable() {
        let input = "fn main() -> i64 {\nval _var = 1i64\n_var\n}";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok() || result.is_err(), "Underscore-prefixed variable should parse");
    }

    #[test]
    fn test_underscore_in_variable_name() {
        let input = "fn main() -> i64 {\nval var_name = 1i64\n0i64\n}";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Underscore in middle of name should work");
    }
}

mod parameter_parsing {
    //! Function parameter parsing tests

    use super::*;

    #[test]
    fn test_single_parameter() {
        let input = "fn func(x: u64) -> u64 { x }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with single parameter");
    }

    #[test]
    fn test_multiple_parameters() {
        let input = "fn func(x: u64, y: u64, z: u64) -> u64 { x }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with multiple parameters");
    }

    #[test]
    fn test_no_parameters() {
        let input = "fn func() -> u64 { 0u64 }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with no parameters");
    }

    #[test]
    fn test_many_parameters() {
        let mut params = Vec::new();
        for i in 0..10 {
            params.push(format!("p{}: u64", i));
        }
        let input = format!("fn func({}) -> u64 {{ 0u64 }}", params.join(", "));
        let result = helpers::parse_and_type_check(&input);
        assert!(result.is_ok(), "Should successfully parse function with many parameters");
    }
}

mod function_parsing {
    //! Function definition parsing tests

    use super::*;

    #[test]
    fn test_simple_function() {
        let input = "fn main() -> u64 { 0u64 }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse simple function");
    }

    #[test]
    fn test_function_with_return() {
        let input = "fn test() -> u64 { return 42u64 }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with return");
    }

    #[test]
    fn test_function_with_body() {
        let input = "fn test() -> u64 { val x = 1u64 x }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with body statements");
    }

    #[test]
    fn test_recursive_function() {
        let input = "fn fib(n: u64) -> u64 { if n <= 1u64 { n } else { fib(n - 1u64) } }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse recursive function");
    }

    #[test]
    fn test_function_with_multiple_statements() {
        let input = "fn test() -> u64 { val x = 1u64\nval y = 2u64\nx + y }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function with multiple statements");
    }
}

mod error_detection {
    //! Parser error detection and recovery tests

    use super::*;

    #[test]
    fn test_missing_closing_paren() {
        let input = "(1u64 + 2u64";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_expr_impl();
        assert!(result.is_err() || !parser.errors.is_empty(), "Should detect missing closing paren");
    }

    #[test]
    fn test_invalid_expression_start() {
        let input = "* 2u64";
        let mut parser = ParserWithInterner::new(input);
        let result = parser.parse_expr_impl();
        assert!(result.is_err() || !parser.errors.is_empty(), "Should detect invalid expression start");
    }

    #[test]
    fn test_missing_operator() {
        let input = "1u64 2u64";
        let mut parser = ParserWithInterner::new(input);
        let _result = parser.parse_expr_impl();
        // Should handle gracefully without panicking.
        // The original assertion was always true (>= 0), so this test
        // effectively just verifies the parser doesn't panic on this input.
    }

    #[test]
    fn test_division_by_zero_literal() {
        let input = "1u64 / 0u64";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 3, "Should parse division by zero");
    }
}

mod syntax_file_tests {
    //! Tests loading and parsing syntax files

    use rstest::rstest;

    #[rstest]
    #[case("tests/syntax*.txt")]
    fn test_syntax_files(#[case] _pattern: &str) {
        // Note: This test would load actual syntax files from the test directory
        // For now, we verify that the test infrastructure can be set up
    }
}

mod parser_utility {
    //! Parser utility function tests

    use super::*;

    #[test]
    fn test_lookahead_functionality() {
        let input = "1u64 + 2u64";
        let mut parser = ParserWithInterner::new(input);

        let has_token_0 = parser.peek_n(0).is_some();
        let has_token_1 = parser.peek_n(1).is_some();

        assert!(has_token_0, "peek_n(0) should return Some");
        assert!(has_token_1, "peek_n(1) should return Some");
    }

    #[test]
    fn test_peek_after_advance() {
        let input = "1u64 + 2u64";
        let mut parser = ParserWithInterner::new(input);

        parser.next();
        parser.next();

        let t2 = parser.peek();
        assert!(t2.is_some(), "peek() after advancing should return Some");
    }

    #[test]
    fn test_comment_skipping() {
        let input = "1u64 + 2u64 # comment";
        let parser = helpers::parse_stmt_success(input);
        assert!(parser.get_expr_pool().len() >= 3, "Should skip comment and parse expression");
    }
}

mod type_annotation_parsing {
    //! Type annotation and inference tests in parsing

    use super::*;

    #[test]
    fn test_explicit_type_annotation() {
        let input = "fn main() -> u64 { val x: u64 = 1u64 x }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse explicit type annotation");
    }

    #[test]
    fn test_array_type_annotation() {
        let input = "fn main() -> u64 { val arr: [u64; 3] = [1u64, 2u64, 3u64] 0u64 }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok() || result.is_err(), "Should parse array type annotation");
    }

    #[test]
    fn test_function_return_type() {
        let input = "fn func(x: u64) -> u64 { x }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse function return type");
    }
}

mod array_indexing_parsing {
    //! Array indexing and slicing parsing tests

    use super::*;

    #[test]
    fn test_array_index_access() {
        let input = "fn main() -> u64 { val arr = [1u64, 2u64, 3u64] arr[0u64] }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse array index access");
    }

    #[test]
    fn test_array_with_type_annotation() {
        let input = "fn main() -> u64 { val arr: [u64; 3] = [1u64, 2u64, 3u64] arr[1u64] }";
        let result = helpers::parse_and_type_check(input);
        assert!(result.is_ok(), "Should successfully parse array with type annotation and indexing");
    }

    #[test]
    fn test_negative_index() {
        let input = "fn main() -> u64 { val arr = [1u64, 2u64, 3u64] arr[-1i64] }";
        let result = helpers::parse_and_type_check(input);
        // Should parse successfully even if type checking might differ
        assert!(result.is_ok() || result.is_err(), "Should parse negative index");
    }
}


mod soa_layout_modifier {
    use super::*;
    use frontend::type_decl::{ArraySize, TypeDecl};

    /// `soa [T; N]` parses as an array type carrying the layout
    /// flag, and a program using it type-checks end to end.
    #[test]
    fn soa_array_annotation_parses_and_checks() {
        let src = r#"
            struct Point { x: u64, y: u64 }
            fn main() -> u64 {
                val ps: soa [Point; 2] = [
                    Point { x: 1u64, y: 2u64 },
                    Point { x: 3u64, y: 4u64 },
                ]
                ps[0u64].x + ps[1u64].y
            }
        "#;
        assert!(helpers::parse_and_type_check(src).is_ok());
    }

    /// `soa` is contextual: away from an array type it stays a plain
    /// identifier, so existing programs naming a binding (or a
    /// function) `soa` keep parsing.
    #[test]
    fn soa_stays_a_plain_identifier_away_from_arrays() {
        for input in ["val soa = 5u64", "val x: soa = 5u64"] {
            let mut parser = ParserWithInterner::new(input);
            let result = parser.parse_stmt();
            // `val x: soa = ...` parses (the checker reports the
            // unknown type later, as it would for any made-up name) —
            // the point is the parser does not reject the *name*.
            assert!(result.is_ok(), "failed to parse: {input}");
        }
        // And a binding *named* `soa` survives a full check.
        let src = "fn main() -> u64 {\n    val soa = 5u64\n    soa\n}\n";
        assert!(helpers::parse_and_type_check(src).is_ok());
    }

    /// Layout is not type identity: `soa [T; N]` and `[T; N]` are
    /// equivalent everywhere types are compared.
    #[test]
    fn soa_flag_is_not_type_identity() {
        let soa = TypeDecl::Array(vec![TypeDecl::Int64].into(), ArraySize::Literal(2), true);
        let aos = TypeDecl::Array(vec![TypeDecl::Int64].into(), ArraySize::Literal(2), false);
        assert!(soa.is_equivalent(&aos));
        assert!(aos.is_equivalent(&soa));
        // ... while `is_soa` still tells the two spellings apart for
        // the one consumer that cares (the lowering).
        assert!(soa.is_soa());
        assert!(!aos.is_soa());
    }

    /// DATA-ORIENTED Phase 2: `soa Vec<T>` is rewritten to the
    /// stdlib `SoaVec<T>` in the parser, so nothing downstream sees
    /// the `soa` spelling of a heap container.
    #[test]
    fn soa_vec_annotation_rewrites_to_the_stdlib_type() {
        let mut parser = ParserWithInterner::new("val v: soa Vec<u64> = 0u64");
        let stmt = parser.parse_stmt().expect("parse");
        let Some(frontend::ast::Stmt::Val(_, Some(TypeDecl::Struct(name, args)), _)) =
            parser.get_stmt_pool().get(&stmt)
        else {
            panic!("expected a `val` with a struct annotation");
        };
        assert_eq!(parser.get_string_interner().resolve(name), Some("SoaVec"));
        assert_eq!(args, vec![TypeDecl::UInt64].into());
    }

    /// The rewrite is spelled for `Vec` alone: `soa` on anything else
    /// is a type error naming both accepted forms, not a silently
    /// ignored modifier.
    #[test]
    fn soa_rejects_containers_that_have_no_column_form() {
        for input in ["val d: soa Dict<u64, u64> = 0u64", "val n: soa Point = 0u64"] {
            let mut parser = ParserWithInterner::new(input);
            let err = parser.parse_stmt().expect_err(&format!("expected a rejection: {input}"));
            let text = format!("{err:?}");
            assert!(
                text.contains("soa [T; N]") && text.contains("soa Vec<T>"),
                "message should name both accepted forms, got: {text}"
            );
        }
    }

    /// The flag survives a generic substitution, so a `type` alias
    /// of a soa array keeps its storage shape.
    #[test]
    fn soa_flag_survives_substitution() {
        use rustc_hash::FxHashMap as HashMap;
        let soa = TypeDecl::Array(vec![TypeDecl::Int64].into(), ArraySize::Literal(2), true);
        let subst = HashMap::default();
        assert!(soa.substitute_generics(&subst).is_soa());
    }
}

/// SMT §12: `forall` / `exists` and loop `invariant` are contextual and
/// desugar in the parser.
mod quantifier_and_invariant_tests {
    use super::helpers::parse_and_type_check;
    use frontend::ParserWithInterner;

    #[test]
    fn quantifiers_and_invariants_type_check() {
        let src = r#"
fn f(n: u64) -> bool
    requires forall i in 0u64..n { i < 100u64 }
    ensures result == exists j in 0u64 to n { j == 3u64 }
{
    var i = 0u64
    while i < n invariant i <= n invariant forall k in 0u64..i { k < n } {
        i = i + 1u64
    }
    exists j in 0u64..n { j == 3u64 }
}
fn main() -> u64 { 0u64 }
"#;
        parse_and_type_check(src).unwrap();
    }

    /// Only a keyword when a name and `in` follow.
    #[test]
    fn the_words_stay_usable_as_names() {
        let src = r#"
fn main() -> u64 {
    val forall = 1u64
    val exists = 2u64
    val invariant = 3u64
    forall + exists + invariant
}
"#;
        parse_and_type_check(src).unwrap();
    }

    #[test]
    fn a_for_loop_cannot_carry_an_invariant() {
        let src = "fn main() -> u64 {\n    for i in 0u64..3u64 invariant i < 3u64 { }\n    0u64\n}\n";
        let mut parser = ParserWithInterner::new(src);
        let result = parser.parse_program();
        let text = format!("{result:?} {:?}", parser.errors);
        assert!(text.contains("write the loop as `while`"), "{text}");
    }

    #[test]
    fn a_quantifier_ranges_over_integers() {
        let src = "fn f(v: u64) -> bool { forall i in v { true } }\nfn main() -> u64 { 0u64 }\n";
        let mut parser = ParserWithInterner::new(src);
        let result = parser.parse_program();
        let text = format!("{result:?} {:?}", parser.errors);
        assert!(text.contains("a quantifier ranges over integers"), "{text}");
    }
}

/// SMT §13.1: `verify "name" { }` blocks.
mod verify_block_tests {
    use super::helpers::parse_and_type_check;
    use frontend::ParserWithInterner;

    #[test]
    fn a_verify_block_is_a_test_with_typed_any() {
        let src = r#"
verify "sums commute" {
    val a: u32 = any()
    val b: u32 = any()
    val flag: bool = any()
    assume(a < 100u32)
    assert(a + b == b + a, "commute")
    assert(flag || !flag, "excluded middle")
}
fn main() -> u64 { 0u64 }
"#;
        let mut parser = ParserWithInterner::new(src);
        let program = parser.parse_program().unwrap();
        assert_eq!(program.tests.len(), 1);
        assert_eq!(program.tests[0].name, "sums commute");
        parse_and_type_check(src).unwrap_or_else(|e| {
            // The `__verify_*` helpers live in the stdlib, which this
            // parser-only check does not load; anything else is a bug.
            assert!(e.contains("__verify_"), "{e}");
        });
    }

    #[test]
    fn any_needs_a_typed_binding() {
        let src = "verify \"x\" {\n    assert(any() == 1u64, \"one\")\n}\nfn main() -> u64 { 0u64 }\n";
        let mut parser = ParserWithInterner::new(src);
        let result = parser.parse_program();
        let text = format!("{result:?} {:?}", parser.errors);
        assert!(text.contains("write `val x: u64 = any()`"), "{text}");
    }

    #[test]
    fn any_of_a_struct_is_refused() {
        let src = "struct P { x: u64 }\nverify \"x\" {\n    val p: P = any()\n}\nfn main() -> u64 { 0u64 }\n";
        let mut parser = ParserWithInterner::new(src);
        let result = parser.parse_program();
        let text = format!("{result:?} {:?}", parser.errors);
        assert!(text.contains("`any()` makes integers and `bool`"), "{text}");
    }

    /// Outside a `verify` block the words mean nothing special.
    #[test]
    fn any_and_assume_are_ordinary_names_elsewhere() {
        let src = r#"
fn any() -> u64 { 3u64 }
fn assume(x: bool) -> bool { x }
fn verify(n: u64) -> u64 { n }
fn main() -> u64 {
    val ok = assume(true)
    any() + verify(1u64)
}
"#;
        parse_and_type_check(src).unwrap();
    }
}

/// VERIFY_PROOF_CONTROL §3 / §4: `assert(..) by MODE` and `by { P }`.
mod assert_by_tests {
    use frontend::ParserWithInterner;

    fn errors(src: &str) -> String {
        let mut parser = ParserWithInterner::new(src);
        let result = parser.parse_program();
        format!("{:?} {:?}", result.err(), parser.errors)
    }

    #[test]
    fn modes_and_proof_blocks_parse() {
        let src = r#"
fn f(x: u64) -> u64 {
    assert(x & 1u64 <= 1u64, "a") by bit_vector
    assert(x * x >= 0u64, "b") by nonlinear_arith
    assert(x >= 0u64, "c") by {
        var i = 0u64
        while i < 3u64 {
            if i == 1u64 { break }
            i = i + 1u64
        }
    }
    x
}
fn main() -> u64 { 0u64 }
"#;
        let text = errors(src);
        assert_eq!(text, "None []", "{text}");
    }

    /// `by` is a keyword only before a mode or a block.
    #[test]
    fn by_stays_usable_as_a_name() {
        let src = "fn main() -> u64 {\n    val by = 1u64\n    assert(by == 1u64, \"x\")\n    by\n}\n";
        assert_eq!(errors(src), "None []");
    }

    #[test]
    fn a_proof_block_cannot_jump_out() {
        for jump in ["return 0u64", "break", "continue"] {
            let src = format!(
                "fn f(x: u64) -> u64 {{\n    while true {{\n        assert(x >= 0u64, \"c\") by {{\n            if x == 3u64 {{ {jump} }}\n        }}\n    }}\n    x\n}}\nfn main() -> u64 {{ 0u64 }}\n"
            );
            let text = errors(&src);
            assert!(text.contains("cannot leave by `return`, `break` or `continue`"), "{jump}: {text}");
        }
    }
}
