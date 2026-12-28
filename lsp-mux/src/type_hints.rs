use crate::index::{lex, LexKind, LexToken};
use serde_json::{json, Value};
use std::collections::HashSet;

const MAX_BINDINGS: usize = 24;
const MAX_TYPE_CHARS: usize = 64;

const STATEMENT_KEYWORDS: &[&str] = &[
    "and",
    "as",
    "bench",
    "const",
    "else",
    "error",
    "expect",
    "fail",
    "fn",
    "if",
    "is",
    "let",
    "opaque",
    "or",
    "pub",
    "test",
    "todo",
    "trace",
    "type",
    "use",
    "validator",
    "via",
    "when",
];

const TYPE_STOP_KEYWORDS: &[&str] = &[
    "bench",
    "const",
    "else",
    "error",
    "expect",
    "fail",
    "if",
    "let",
    "pub",
    "test",
    "todo",
    "trace",
    "type",
    "use",
    "validator",
    "when",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntypedBinding {
    pub name: String,
    pub line: u32,
    pub name_start_col: u32,
    pub name_end_col: u32,
}

enum BindingHeader {
    Untyped { pat_start: usize, eq_idx: usize },
    Typed { eq_idx: usize },
}

/// Find untyped `let` / `expect` bindings inside `[start_line, end_line]` (0-indexed inclusive).
/// Capped at 24 bindings per call so large files never flood `aiken lsp`.
pub fn find_untyped_bindings(src: &str, start_line: u32, end_line: u32) -> Vec<UntypedBinding> {
    if start_line > end_line {
        return Vec::new();
    }

    let tokens: Vec<LexToken> = lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect();

    if tokens.is_empty() {
        return Vec::new();
    }

    let mut bindings = Vec::new();
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].line > end_line {
            break;
        }

        if tokens[i].kind == LexKind::Ident
            && matches!(tokens[i].text.as_str(), "let" | "expect")
            && (i == 0 || tokens[i - 1].kind != LexKind::Dot)
        {
            match parse_binding_header(&tokens, i + 1) {
                Some(BindingHeader::Untyped { pat_start, eq_idx }) => {
                    extract_pattern_bindings(
                        &tokens[pat_start..eq_idx],
                        start_line,
                        end_line,
                        &mut seen,
                        &mut bindings,
                    );
                    if bindings.len() >= MAX_BINDINGS {
                        break;
                    }
                    i = eq_idx + 1;
                    continue;
                }
                Some(BindingHeader::Typed { eq_idx }) => {
                    i = eq_idx + 1;
                    continue;
                }
                None => {}
            }
        }

        i += 1;
    }

    bindings
}

/// Parse the inferred Aiken type from an `aiken lsp` `textDocument/hover` result JSON.
/// Returns `None` if empty, `"?"`, or not a valid type block.
pub fn parse_hover_type(hover_result: &Value) -> Option<String> {
    let contents = hover_result.get("contents")?;

    match contents {
        Value::String(s) => parse_markdown_type(s, false),
        Value::Object(obj) => {
            let value = obj.get("value").and_then(Value::as_str)?;
            let is_code_block = obj.get("language").is_some();
            parse_markdown_type(value, is_code_block)
        }
        Value::Array(items) => {
            for item in items {
                let parsed = match item {
                    Value::String(s) => parse_markdown_type(s, false),
                    Value::Object(obj) => obj.get("value").and_then(Value::as_str).and_then(|v| {
                        let is_code_block = obj.get("language").is_some();
                        parse_markdown_type(v, is_code_block)
                    }),
                    _ => None,
                };
                if parsed.is_some() {
                    return parsed;
                }
            }
            None
        }
        _ => None,
    }
}

/// Build an LSP `InlayHint` (`kind: 1` = Type) placed right after the binding identifier.
pub fn build_type_inlay_hint(binding: &UntypedBinding, inferred_type: &str) -> Value {
    json!({
        "position": {
            "line": binding.line,
            "character": binding.name_end_col,
        },
        "label": format!(": {inferred_type}"),
        "kind": 1,
        "paddingLeft": false,
        "paddingRight": false,
    })
}

fn is_assign_eq(tokens: &[LexToken], idx: usize) -> bool {
    if idx >= tokens.len() || tokens[idx].kind != LexKind::Eq {
        return false;
    }
    if idx > 0 && tokens[idx - 1].byte_end == tokens[idx].byte_start {
        if matches!(tokens[idx - 1].text.as_str(), "=" | "!" | "<" | ">") {
            return false;
        }
    }
    if idx + 1 < tokens.len()
        && tokens[idx + 1].kind == LexKind::Eq
        && tokens[idx].byte_end == tokens[idx + 1].byte_start
    {
        return false;
    }
    true
}

fn find_matching_delim(
    tokens: &[LexToken],
    open_idx: usize,
    open: LexKind,
    close: LexKind,
) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.kind == open {
            depth += 1;
        } else if tok.kind == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

fn starts_with_uppercase(text: &str) -> bool {
    text.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_uppercase())
}

/// Recognize `<pattern> [: <type>] =` starting at `start_idx` (the token right after `let`/`expect`).
/// Returns `None` for unary `expect <expr>` statements that do not bind a pattern with `=`.
fn parse_binding_header(tokens: &[LexToken], start_idx: usize) -> Option<BindingHeader> {
    let mut j = start_idx;
    if j >= tokens.len() {
        return None;
    }

    match tokens[j].kind {
        LexKind::LParen => {
            j = find_matching_delim(tokens, j, LexKind::LParen, LexKind::RParen)? + 1;
        }
        LexKind::LBracket => {
            j = find_matching_delim(tokens, j, LexKind::LBracket, LexKind::RBracket)? + 1;
        }
        LexKind::String => {
            j += 1;
        }
        LexKind::Ident => {
            if STATEMENT_KEYWORDS.contains(&tokens[j].text.as_str()) {
                return None;
            }
            let mut last_ident_idx = j;
            j += 1;
            // Handle qualified constructor paths like `option.Some(...)` or `a.b.Datum { ... }`.
            while j + 1 < tokens.len()
                && tokens[j].kind == LexKind::Dot
                && tokens[j + 1].kind == LexKind::Ident
            {
                last_ident_idx = j + 1;
                j += 2;
            }
            if starts_with_uppercase(&tokens[last_ident_idx].text) && j < tokens.len() {
                if tokens[j].kind == LexKind::LParen {
                    j = find_matching_delim(tokens, j, LexKind::LParen, LexKind::RParen)? + 1;
                } else if tokens[j].kind == LexKind::LBrace {
                    j = find_matching_delim(tokens, j, LexKind::LBrace, LexKind::RBrace)? + 1;
                }
            }
        }
        LexKind::Other => {
            if tokens[j].text == "#" && j + 1 < tokens.len() {
                match tokens[j + 1].kind {
                    LexKind::String => j += 2,
                    LexKind::LBracket => {
                        j = find_matching_delim(
                            tokens,
                            j + 1,
                            LexKind::LBracket,
                            LexKind::RBracket,
                        )? + 1;
                    }
                    _ => return None,
                }
            } else if tokens[j].text == "-"
                && j + 1 < tokens.len()
                && tokens[j + 1].kind == LexKind::Other
                && is_ascii_digits(&tokens[j + 1].text)
            {
                j += 1;
                while j < tokens.len()
                    && tokens[j].kind == LexKind::Other
                    && is_ascii_digits(&tokens[j].text)
                {
                    j += 1;
                }
            } else if is_ascii_digits(&tokens[j].text) {
                while j < tokens.len()
                    && tokens[j].kind == LexKind::Other
                    && is_ascii_digits(&tokens[j].text)
                {
                    j += 1;
                }
            } else {
                return None;
            }
        }
        _ => return None,
    }

    // Optional `as <alias>` at top-level of pattern.
    while j + 1 < tokens.len()
        && tokens[j].kind == LexKind::Ident
        && tokens[j].text == "as"
        && tokens[j + 1].kind == LexKind::Ident
        && !STATEMENT_KEYWORDS.contains(&tokens[j + 1].text.as_str())
    {
        j += 2;
    }

    if j >= tokens.len() {
        return None;
    }

    if is_assign_eq(tokens, j) {
        return Some(BindingHeader::Untyped {
            pat_start: start_idx,
            eq_idx: j,
        });
    }

    if tokens[j].kind == LexKind::Colon {
        let eq_idx = scan_type_annotation_to_eq(tokens, j + 1)?;
        return Some(BindingHeader::Typed { eq_idx });
    }

    None
}

/// Scan a top-level `: Type` annotation until a standalone `=` at delimiter depth 0.
fn scan_type_annotation_to_eq(tokens: &[LexToken], start_idx: usize) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;

    for (idx, tok) in tokens.iter().enumerate().skip(start_idx) {
        match tok.kind {
            LexKind::LParen => paren += 1,
            LexKind::RParen => {
                if paren == 0 {
                    return None;
                }
                paren -= 1;
            }
            LexKind::LBracket => bracket += 1,
            LexKind::RBracket => {
                if bracket == 0 {
                    return None;
                }
                bracket -= 1;
            }
            LexKind::LBrace => brace += 1,
            LexKind::RBrace => {
                if brace == 0 {
                    return None;
                }
                brace -= 1;
            }
            LexKind::LAngle => angle += 1,
            LexKind::RAngle => {
                if angle == 0 {
                    return None;
                }
                angle -= 1;
            }
            LexKind::Eq if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                if is_assign_eq(tokens, idx) {
                    return Some(idx);
                }
                return None;
            }
            LexKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && angle == 0
                    && TYPE_STOP_KEYWORDS.contains(&tok.text.as_str()) =>
            {
                return None;
            }
            _ => {}
        }
    }

    None
}

/// Extract bound variable identifiers from a pattern slice (between `let`/`expect` and `=`).
fn extract_pattern_bindings(
    pat_tokens: &[LexToken],
    start_line: u32,
    end_line: u32,
    seen: &mut HashSet<(u32, u32)>,
    out: &mut Vec<UntypedBinding>,
) {
    for (idx, tok) in pat_tokens.iter().enumerate() {
        if out.len() >= MAX_BINDINGS {
            break;
        }
        if tok.kind != LexKind::Ident {
            continue;
        }
        // Skip keywords (including `as`; the alias identifier after `as` is still captured).
        if STATEMENT_KEYWORDS.contains(&tok.text.as_str()) {
            continue;
        }
        // Skip discard identifiers (`_`, `_unused`).
        if tok.text.starts_with('_') {
            continue;
        }
        // Skip uppercase constructors (`Some`, `Datum`, `True`, etc.).
        if starts_with_uppercase(&tok.text) {
            continue;
        }
        // Skip record/labeled field labels (`field: alias`) and module qualifiers (`mod.Ctor`).
        if let Some(next) = pat_tokens.get(idx + 1) {
            if matches!(next.kind, LexKind::Colon | LexKind::Dot) {
                continue;
            }
        }

        if tok.line < start_line || tok.line > end_line {
            continue;
        }

        if seen.insert((tok.line, tok.col_start)) {
            out.push(UntypedBinding {
                name: tok.text.clone(),
                line: tok.line,
                name_start_col: tok.col_start,
                name_end_col: tok.col_end,
            });
        }
    }
}

fn parse_markdown_type(raw: &str, is_code_block: bool) -> Option<String> {
    let extracted = if is_code_block {
        raw.to_string()
    } else {
        extract_code_block(raw)
    };

    let compacted = compact_type(&extracted);
    if compacted.is_empty()
        || compacted == "?"
        || compacted.starts_with("pub ")
        || compacted.starts_with("fn ")
        || compacted.starts_with("type ")
        || compacted.starts_with("const ")
        || compacted.starts_with("validator ")
    {
        return None;
    }

    Some(truncate_type(&compacted, MAX_TYPE_CHARS))
}

fn extract_code_block(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();

    let open_idx = lines
        .iter()
        .position(|line| line.trim_start().starts_with("```"));

    if let Some(start) = open_idx {
        let mut body = Vec::new();
        for line in &lines[start + 1..] {
            if line.trim_start().starts_with("```") {
                break;
            }
            body.push(*line);
        }
        return body.join("\n");
    }

    lines
        .into_iter()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

fn compact_type(raw: &str) -> String {
    let mut s = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    s = normalize_arrows(&s);

    loop {
        let prev = s.clone();
        s = s
            .replace(" <", "<")
            .replace("< ", "<")
            .replace(" >", ">")
            .replace("( ", "(")
            .replace(" )", ")")
            .replace("[ ", "[")
            .replace(" ]", "]")
            .replace(" ,", ",")
            .replace(",>", ">")
            .replace(",)", ")")
            .replace(",]", "]");
        if s == prev {
            break;
        }
    }

    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        out.push(ch);
        if ch == ',' {
            if let Some(&next) = chars.peek() {
                if next != ' ' {
                    out.push(' ');
                }
            }
        }
    }

    normalize_arrows(&out).trim().to_string()
}

fn normalize_arrows(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let bytes = s.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'>' {
            while out.ends_with(' ') {
                out.pop();
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("->");
            i += 2;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i < bytes.len() {
                out.push(' ');
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

fn truncate_type(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = s.chars().take(keep).collect();
    format!("{}…", prefix.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_let_and_expect_bindings() {
        let src = r#"fn compute(opt: Option<Int>) {
  let total = helper(1)
  expect value = opt
  total + value
}
"#;
        let bindings = find_untyped_bindings(src, 0, 10);
        assert_eq!(
            bindings,
            vec![
                UntypedBinding {
                    name: "total".to_string(),
                    line: 1,
                    name_start_col: 6,
                    name_end_col: 11,
                },
                UntypedBinding {
                    name: "value".to_string(),
                    line: 2,
                    name_start_col: 9,
                    name_end_col: 14,
                },
            ]
        );
    }

    #[test]
    fn skips_explicitly_typed_bindings() {
        let src = r#"fn typed(pair: (Int, Bool), f: fn(Int) -> Bool, d: Datum) {
  let x: Int = 42
  expect (a, b): (Int, Bool) = pair
  expect Datum { owner, amount: amt }: Datum = d
  let g: fn(Int) -> Bool = f
  let wrapped: Option<List<Int>> = None
  let inferred = x
  inferred
}
"#;
        let bindings = find_untyped_bindings(src, 0, 20);
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].name, "inferred");
        assert_eq!(bindings[0].line, 6);
    }

    #[test]
    fn skips_unary_expect_expressions_without_swallowing_next_let() {
        let src = r#"fn checks(a: Int, b: Int, xs: List<Int>, flag: Bool) {
  expect a == b
  expect a != b
  expect a <= b
  expect a >= b
  expect list.has(xs, 1)
  expect flag
  expect and {
    a > 0,
    b > 0,
  }
  expect {
    let nested = a + b
    nested > 0
  }
  let after = a + 1
  after
}
"#;
        let bindings = find_untyped_bindings(src, 0, 30);
        let names: Vec<&str> = bindings.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["nested", "after"]);
    }

    #[test]
    fn destructuring_tuples_lists_constructors_records_and_as_aliases() {
        let src = r#"fn unpack(pair, opt, xs, d) {
  let (a, b) = pair
  expect Some(datum) = opt
  expect option.Some(qualified_val) = opt
  let [head, ..tail] = xs
  expect Datum { owner, amount: amt } = d
  expect Datum { nested: Inner { x, y: z }, .. } as whole = d
  let (left, _) as tup = pair
  let _discard = 1
  let _ = 2
  (a, b, datum, qualified_val, head, tail, owner, amt, x, z, whole, left, tup)
}
"#;
        let bindings = find_untyped_bindings(src, 0, 30);
        let names: Vec<&str> = bindings.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "a",
                "b",
                "datum",
                "qualified_val",
                "head",
                "tail",
                "owner",
                "amt",
                "x",
                "z",
                "whole",
                "left",
                "tup",
            ]
        );
    }

    #[test]
    fn ignores_comments_and_strings() {
        let src = r#"fn f() {
  // let commented = 1
  /// expect doc_commented = 2
  let real = "let inside_string = 3"
  real
}
"#;
        let bindings = find_untyped_bindings(src, 0, 10);
        let names: Vec<&str> = bindings.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
    }

    #[test]
    fn range_filtering_and_24_binding_cap() {
        let mut src = String::from("fn many() {\n");
        for i in 0..40 {
            src.push_str(&format!("  let v{i} = {i}\n"));
        }
        src.push_str("  v0\n}\n");

        // Lines 5..=8 correspond to v4, v5, v6, v7 (since line 0 is `fn many() {`).
        let ranged = find_untyped_bindings(&src, 5, 8);
        let ranged_names: Vec<&str> = ranged.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(ranged_names, vec!["v4", "v5", "v6", "v7"]);

        // Full file should cap at 24 bindings.
        let capped = find_untyped_bindings(&src, 0, 100);
        assert_eq!(capped.len(), 24);
        assert_eq!(capped.first().unwrap().name, "v0");
        assert_eq!(capped.last().unwrap().name, "v23");
    }

    #[test]
    fn nested_let_inside_typed_let_rhs_is_still_found() {
        let src = r#"fn f() {
  let outer: Int = {
    let inner = 42
    inner + 1
  }
  outer
}
"#;
        let bindings = find_untyped_bindings(src, 0, 10);
        let names: Vec<&str> = bindings.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["inner"]);
    }

    #[test]
    fn parse_hover_type_handles_strings_markup_and_arrays() {
        // Plain JSON string (what `aiken lsp` emits)
        let hover_str = json!({
            "contents": "```aiken\nInt\n```\nSome documentation here"
        });
        assert_eq!(parse_hover_type(&hover_str).as_deref(), Some("Int"));

        // MarkupContent object
        let hover_markup = json!({
            "contents": {
                "kind": "markdown",
                "value": "```aiken\nOption<\n  ByteArray,\n>\n```"
            }
        });
        assert_eq!(
            parse_hover_type(&hover_markup).as_deref(),
            Some("Option<ByteArray>")
        );

        // Array of marked strings (with language object)
        let hover_arr = json!({
            "contents": [
                { "language": "aiken", "value": "List<\n  Pair<ByteArray, Int>,\n>" },
                "Documentation paragraph"
            ]
        });
        assert_eq!(
            parse_hover_type(&hover_arr).as_deref(),
            Some("List<Pair<ByteArray, Int>>")
        );

        // Generic ``` fence without language tag
        let hover_generic_fence = json!({
            "contents": "```\nBool\n```\n```aiken\nlet example = 1\n```"
        });
        assert_eq!(parse_hover_type(&hover_generic_fence).as_deref(), Some("Bool"));

        // Fallback when no fence is present
        let hover_plain = json!({
            "contents": "ByteArray\nsecond line ignored"
        });
        assert_eq!(parse_hover_type(&hover_plain).as_deref(), Some("ByteArray"));
    }

    #[test]
    fn parse_hover_type_multiline_fn_types_and_rejections() {
        // Function type `fn(...) -> ...` IS a valid type.
        let hover_fn_type = json!({
            "contents": "```aiken\nfn(\n  Int,\n  ByteArray,\n) -> Bool\n```"
        });
        assert_eq!(
            parse_hover_type(&hover_fn_type).as_deref(),
            Some("fn(Int, ByteArray) -> Bool")
        );

        // Declaration signatures must be rejected.
        for decl in [
            "```aiken\npub fn helper(x: Int) -> Bool\n```",
            "```aiken\nfn helper(x: Int) -> Bool\n```",
            "```aiken\ntype Datum {\n  owner: ByteArray\n}\n```",
            "```aiken\nconst max_size: Int = 100\n```",
            "```aiken\nvalidator spend {\n  spend() { True }\n}\n```",
            "```aiken\n?\n```",
            "```aiken\n\n```",
            "",
        ] {
            let hover = json!({ "contents": decl });
            assert_eq!(parse_hover_type(&hover), None, "expected None for: {decl}");
        }

        assert_eq!(parse_hover_type(&json!(null)), None);
        assert_eq!(parse_hover_type(&json!({})), None);
    }

    #[test]
    fn parse_hover_type_truncates_gracefully_at_64_chars() {
        let long_type = "Pair<VeryLongModuleTypeNameAlpha, VeryLongModuleTypeNameBeta<ByteArray>>";
        assert!(long_type.chars().count() > 64);

        let hover = json!({
            "contents": format!("```aiken\n{long_type}\n```")
        });
        let parsed = parse_hover_type(&hover).expect("should parse long type");
        assert!(parsed.ends_with('…'));
        assert!(parsed.chars().count() <= 64);

        // Multi-byte UTF-8 safety
        let unicode_long = format!("Type<{}>", "é".repeat(80));
        let hover_utf8 = json!({
            "contents": format!("```aiken\n{unicode_long}\n```")
        });
        let parsed_utf8 = parse_hover_type(&hover_utf8).expect("should parse utf8 type");
        assert!(parsed_utf8.ends_with('…'));
        assert!(parsed_utf8.chars().count() <= 64);
    }

    #[test]
    fn build_type_inlay_hint_matches_lsp_format() {
        let binding = UntypedBinding {
            name: "total".to_string(),
            line: 4,
            name_start_col: 6,
            name_end_col: 11,
        };
        let hint = build_type_inlay_hint(&binding, "Int");
        assert_eq!(
            hint,
            json!({
                "position": { "line": 4, "character": 11 },
                "label": ": Int",
                "kind": 1,
                "paddingLeft": false,
                "paddingRight": false
            })
        );
    }
}
