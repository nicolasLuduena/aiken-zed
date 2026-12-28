use crate::index::{
    lex, parse_imports, parse_items, read_file_or_buffer, resolve_module_file, FunctionParam,
    ImportInfo, ItemInfo, ItemKind, LexKind, LexToken,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const AIKEN_KEYWORDS: &[&str] = &[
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

/// Compute LSP `InlayHint` parameter hints for function calls overlapping `[start_line, end_line]`.
pub fn inlay_hints(
    src: &str,
    start_line: u32,
    end_line: u32,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    let tokens: Vec<LexToken> = lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect();

    if tokens.is_empty() {
        return Value::Array(Vec::new());
    }

    let local_items = parse_items(src);
    let imports = parse_imports(src);

    // Collect declaration positions and type-definition line/col spans to skip.
    let mut decl_name_positions: HashSet<(u32, u32)> = HashSet::new();
    let mut type_def_ranges: Vec<((u32, u32), (u32, u32))> = Vec::new();
    collect_decl_skips(&local_items, &mut decl_name_positions, &mut type_def_ranges);

    // Cache parsed items for imported modules within this request.
    let mut module_cache: HashMap<String, Option<Vec<ItemInfo>>> = HashMap::new();

    let mut hints = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind != LexKind::LParen {
            i += 1;
            continue;
        }

        // Must be immediately preceded by a callee identifier.
        if i == 0 || tokens[i - 1].kind != LexKind::Ident {
            i += 1;
            continue;
        }

        let callee_tok = &tokens[i - 1];
        if AIKEN_KEYWORDS.contains(&callee_tok.text.as_str()) {
            i += 1;
            continue;
        }

        // Skip anything inside type definitions (`type Foo { Bar(a: Int) }`).
        if is_in_ranges((callee_tok.line, callee_tok.col_start), &type_def_ranges) {
            i += 1;
            continue;
        }

        // Skip function/test/bench/validator/handler definition headers.
        if decl_name_positions.contains(&(callee_tok.line, callee_tok.col_start)) {
            i += 1;
            continue;
        }

        // Determine if qualified (`alias.func(...)`) or unqualified (`func(...)`).
        let (qualifier, call_start_idx) = if i >= 3
            && tokens[i - 2].kind == LexKind::Dot
            && tokens[i - 3].kind == LexKind::Ident
            && (i < 4 || tokens[i - 4].kind != LexKind::Dot)
        {
            (Some(tokens[i - 3].text.as_str()), i - 3)
        } else if i >= 2 && tokens[i - 2].kind == LexKind::Dot {
            // Chained member call like `foo().bar(...)` - cannot resolve module qualifier.
            i += 1;
            continue;
        } else {
            (None, i - 1)
        };

        // Skip definitions, decorators, or `let`/`expect` destructuring patterns.
        if call_start_idx > 0 {
            let prev = &tokens[call_start_idx - 1];
            if prev.kind == LexKind::Ident
                && matches!(
                    prev.text.as_str(),
                    "fn" | "test" | "bench" | "validator" | "type" | "let" | "expect"
                )
            {
                i += 1;
                continue;
            }
            if prev.kind == LexKind::Other && prev.text == "@" {
                i += 1;
                continue;
            }
        }

        let close_paren = find_matching_paren(&tokens, i);
        if close_paren <= i {
            i += 1;
            continue;
        }

        // Skip `when` pattern arms like `Variant(a, b) -> ...` and destructuring assignments `Foo(a) = ...`.
        if is_pattern_context(&tokens, close_paren) {
            i += 1;
            continue;
        }

        // Quick range overlap check for the call's argument list.
        let open_line = tokens[i].line;
        let close_line = tokens[close_paren].line;
        if close_line < start_line || open_line > end_line {
            i += 1;
            continue;
        }

        let args = split_call_args(&tokens, i + 1, close_paren);
        if args.is_empty() {
            i += 1;
            continue;
        }

        // Resolve callee parameters.
        let Some(params) = resolve_callee_params(
            qualifier,
            &callee_tok.text,
            &local_items,
            &imports,
            project_root,
            open_buffers,
            &mut module_cache,
        ) else {
            i += 1;
            continue;
        };

        if params.is_empty() {
            i += 1;
            continue;
        }

        // Account for pipeline operator `|>`: arg 0 maps to params[1] unless an explicit `_` capture is present.
        let is_piped = is_preceded_by_pipe(&tokens, call_start_idx);
        let has_capture_hole = args
            .iter()
            .any(|arg| arg.len() == 1 && arg[0].kind == LexKind::Ident && arg[0].text == "_");
        let param_offset = if is_piped && !has_capture_hole { 1 } else { 0 };

        for (arg_idx, arg_tokens) in args.iter().enumerate() {
            if arg_tokens.is_empty() {
                continue;
            }

            let arg_first = &arg_tokens[0];
            if arg_first.line < start_line || arg_first.line > end_line {
                continue;
            }

            // Skip already-labeled arguments (`name: expr` or `name:`).
            if arg_tokens.len() >= 2
                && arg_tokens[0].kind == LexKind::Ident
                && arg_tokens[1].kind == LexKind::Colon
            {
                continue;
            }

            // Skip capture placeholder `_`.
            if arg_tokens.len() == 1
                && arg_tokens[0].kind == LexKind::Ident
                && arg_tokens[0].text == "_"
            {
                continue;
            }

            let Some(param) = params.get(arg_idx + param_offset) else {
                continue;
            };

            if !is_plain_param_name(&param.name) {
                continue;
            }

            if is_redundant_arg(arg_tokens, &param.name) {
                continue;
            }

            hints.push(json!({
                "position": {
                    "line": arg_first.line,
                    "character": arg_first.col_start,
                },
                "label": format!("{}:", param.name),
                "kind": 2,
                "paddingRight": true,
            }));
        }

        i += 1;
    }

    Value::Array(hints)
}

fn collect_decl_skips(
    items: &[ItemInfo],
    decl_positions: &mut HashSet<(u32, u32)>,
    type_ranges: &mut Vec<((u32, u32), (u32, u32))>,
) {
    for item in items {
        match item.kind {
            ItemKind::Struct | ItemKind::Enum | ItemKind::TypeAlias => {
                type_ranges.push((
                    (item.range.start.line, item.range.start.character),
                    (item.range.end.line, item.range.end.character),
                ));
            }
            ItemKind::Function
            | ItemKind::Test
            | ItemKind::Bench
            | ItemKind::Validator
            | ItemKind::ValidatorHandler => {
                decl_positions.insert((
                    item.selection_range.start.line,
                    item.selection_range.start.character,
                ));
            }
            _ => {}
        }
        collect_decl_skips(&item.children, decl_positions, type_ranges);
    }
}

fn is_in_ranges(pos: (u32, u32), ranges: &[((u32, u32), (u32, u32))]) -> bool {
    ranges.iter().any(|&(start, end)| pos >= start && pos <= end)
}

fn find_matching_paren(tokens: &[LexToken], open_idx: usize) -> usize {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            LexKind::LParen => depth += 1,
            LexKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return idx;
                }
            }
            _ => {}
        }
    }
    open_idx
}

fn is_pattern_context(tokens: &[LexToken], close_paren: usize) -> bool {
    let Some(next) = tokens.get(close_paren + 1) else {
        return false;
    };
    if next.kind == LexKind::Arrow {
        return true;
    }
    // Single `=` (assignment/pattern binding), NOT `==`.
    if next.kind == LexKind::Eq {
        let is_double_eq = tokens
            .get(close_paren + 2)
            .map(|t| t.kind == LexKind::Eq && next.byte_end == t.byte_start)
            .unwrap_or(false);
        if !is_double_eq {
            return true;
        }
    }
    false
}

fn is_preceded_by_pipe(tokens: &[LexToken], call_start_idx: usize) -> bool {
    if call_start_idx < 2 {
        return false;
    }
    let pipe = &tokens[call_start_idx - 2];
    let gt = &tokens[call_start_idx - 1];
    pipe.kind == LexKind::Other
        && pipe.text == "|"
        && gt.kind == LexKind::RAngle
        && pipe.byte_end == gt.byte_start
}

fn split_call_args<'a>(
    tokens: &'a [LexToken],
    start: usize,
    end: usize,
) -> Vec<&'a [LexToken]> {
    if start >= end {
        return Vec::new();
    }
    let mut args = Vec::new();
    let mut depth_paren = 0usize;
    let mut depth_brace = 0usize;
    let mut depth_bracket = 0usize;
    let mut arg_start = start;

    for idx in start..end {
        match tokens[idx].kind {
            LexKind::LParen => depth_paren += 1,
            LexKind::RParen => depth_paren = depth_paren.saturating_sub(1),
            LexKind::LBrace => depth_brace += 1,
            LexKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            LexKind::LBracket => depth_bracket += 1,
            LexKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            LexKind::Comma if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                if arg_start < idx {
                    args.push(&tokens[arg_start..idx]);
                }
                arg_start = idx + 1;
            }
            _ => {}
        }
    }

    if arg_start < end {
        args.push(&tokens[arg_start..end]);
    }
    args
}

fn is_plain_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Returns true if the argument expression is simply `param_name` or a member access ending in `.param_name`.
fn is_redundant_arg(arg_tokens: &[LexToken], param_name: &str) -> bool {
    // Exact identifier match: `foo(amount)`
    if arg_tokens.len() == 1
        && arg_tokens[0].kind == LexKind::Ident
        && arg_tokens[0].text == param_name
    {
        return true;
    }

    // Member access chain ending in `.param_name` (e.g. `datum.amount`, `self.tx.amount`).
    let len = arg_tokens.len();
    if len >= 3
        && arg_tokens[len - 1].kind == LexKind::Ident
        && arg_tokens[len - 1].text == param_name
        && arg_tokens[len - 2].kind == LexKind::Dot
    {
        // Ensure there are no top-level binary operators (e.g. `base + datum.amount` is NOT redundant).
        let mut depth = 0usize;
        for tok in &arg_tokens[..len - 2] {
            match tok.kind {
                LexKind::LParen | LexKind::LBracket | LexKind::LBrace => depth += 1,
                LexKind::RParen | LexKind::RBracket | LexKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                LexKind::Ident | LexKind::Dot if depth == 0 => {}
                _ if depth > 0 => {}
                _ => return false,
            }
        }
        return true;
    }

    false
}

fn load_module_items<'a>(
    mod_path: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
    cache: &'a mut HashMap<String, Option<Vec<ItemInfo>>>,
) -> Option<&'a [ItemInfo]> {
    if !cache.contains_key(mod_path) {
        let parsed = project_root
            .and_then(|root| resolve_module_file(mod_path, root))
            .and_then(|file| read_file_or_buffer(&file, open_buffers))
            .map(|src| parse_items(&src));
        cache.insert(mod_path.to_string(), parsed);
    }
    cache.get(mod_path).and_then(|opt| opt.as_deref())
}

fn resolve_callee_params(
    qualifier: Option<&str>,
    name: &str,
    local_items: &[ItemInfo],
    imports: &[ImportInfo],
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
    module_cache: &mut HashMap<String, Option<Vec<ItemInfo>>>,
) -> Option<Vec<FunctionParam>> {
    if let Some(alias) = qualifier {
        for imp in imports {
            if imp.effective_alias == alias {
                if let Some(mod_items) =
                    load_module_items(&imp.module_path, project_root, open_buffers, module_cache)
                {
                    if let Some(params) = find_callable_params(mod_items, name) {
                        return Some(params);
                    }
                }
            }
        }
        return None;
    }

    // Unqualified: check same-file items first.
    if let Some(params) = find_callable_params(local_items, name) {
        return Some(params);
    }

    // Check unqualified imports (including `as` aliases).
    for imp in imports {
        for unq in &imp.unqualified {
            let local_name = unq.alias.as_deref().unwrap_or(unq.name.as_str());
            if local_name == name {
                if let Some(mod_items) =
                    load_module_items(&imp.module_path, project_root, open_buffers, module_cache)
                {
                    if let Some(params) = find_callable_params(mod_items, &unq.name) {
                        return Some(params);
                    }
                }
            }
        }
    }

    None
}

fn find_callable_params(items: &[ItemInfo], name: &str) -> Option<Vec<FunctionParam>> {
    for item in items {
        match item.kind {
            ItemKind::Function if item.name == name => {
                return Some(item.params.clone());
            }
            ItemKind::EnumVariant if item.name == name && !item.params.is_empty() => {
                return Some(item.params.clone());
            }
            ItemKind::Struct if item.name == name && !item.children.is_empty() => {
                let fields: Vec<FunctionParam> = item
                    .children
                    .iter()
                    .filter(|c| c.kind == ItemKind::Field)
                    .map(|f| FunctionParam {
                        name: f.name.clone(),
                        ty: f.return_type.clone(),
                        raw: f.signature.clone(),
                    })
                    .collect();
                if !fields.is_empty() {
                    return Some(fields);
                }
            }
            _ => {}
        }
        if let Some(child_params) = find_callable_params(&item.children, name) {
            return Some(child_params);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_project(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("aiken_inlay_test_{tag}_{nanos}"));
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(dir.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
        dir
    }

    #[test]
    fn emits_positional_parameter_hints() {
        let src = r#"pub fn transfer(owner: ByteArray, amount: Int, fee: Int) -> Bool {
  amount > fee
}

pub fn run() -> Bool {
  transfer(#"abcd", 100, 5)
}
"#;
        let hints = inlay_hints(src, 0, 10, None, &HashMap::new());
        let arr = hints.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["label"], "owner:");
        assert_eq!(arr[0]["position"]["line"], 5);
        assert_eq!(arr[0]["position"]["character"], 11);
        assert_eq!(arr[0]["kind"], 2);
        assert_eq!(arr[0]["paddingRight"], true);
        assert_eq!(arr[1]["label"], "amount:");
        assert_eq!(arr[2]["label"], "fee:");
    }

    #[test]
    fn skips_labeled_redundant_underscore_and_pattern_args() {
        let src = r#"pub type Datum {
  owner: ByteArray,
  amount: Int,
}

pub fn check(_ctx: Data, owner: ByteArray, amount: Int, fee: Int) -> Bool {
  amount > fee
}

pub fn unpack(Datum { owner, amount }: Datum, extra: Int) -> Int {
  amount + extra
}

pub fn run(ctx: Data, owner: ByteArray, datum: Datum) -> Bool {
  let _ = unpack(datum, 42)
  check(ctx, owner, datum.amount, fee: 5)
}
"#;
        let hints = inlay_hints(src, 0, 30, None, &HashMap::new());
        let arr = hints.as_array().unwrap();
        // `unpack(datum, 42)` -> skips pattern param `Datum`, emits `extra:` for `42`.
        // `check(ctx, owner, datum.amount, fee: 5)` ->
        //   - `_ctx` skipped (starts with `_`)
        //   - `owner` skipped (exact identifier match)
        //   - `datum.amount` skipped (ends with `.amount`)
        //   - `fee: 5` skipped (already labeled)
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["label"], "extra:");
        assert_eq!(arr[0]["position"]["line"], 14);
    }

    #[test]
    fn shifts_arguments_after_pipeline_operator() {
        let src = r#"pub fn foldl(items: List<Int>, zero: Int, combine: fn(Int, Int) -> Int) -> Int {
  zero
}

pub fn total(xs: List<Int>) -> Int {
  xs
    |> foldl(0, fn(x, acc) { x + acc })
}
"#;
        let hints = inlay_hints(src, 0, 20, None, &HashMap::new());
        let arr = hints.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["label"], "zero:");
        assert_eq!(arr[0]["position"]["line"], 6);
        assert_eq!(arr[1]["label"], "combine:");
        assert_eq!(arr[1]["position"]["line"], 6);
    }

    #[test]
    fn skips_comments_strings_and_definitions_and_respects_range() {
        let src = r#"pub fn add(left: Int, right: Int) -> Int {
  // add(1, 2)
  let _msg = "add(3, 4)"
  left + right
}

test test_add() {
  let a = add(1, 2)
  let b = add(3, 4)
  a + b == 10
}
"#;
        // Request only line 8 (`let b = add(3, 4)`).
        let hints = inlay_hints(src, 8, 8, None, &HashMap::new());
        let arr = hints.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["label"], "left:");
        assert_eq!(arr[0]["position"]["line"], 8);
        assert_eq!(arr[1]["label"], "right:");
        assert_eq!(arr[1]["position"]["line"], 8);
    }

    #[test]
    fn resolves_qualified_and_unqualified_imported_calls() {
        let root = make_temp_project("imports");
        fs::create_dir_all(root.join("lib/math")).unwrap();
        fs::write(
            root.join("lib/math/ops.ak"),
            "pub fn scale(factor: Int, value: Int) -> Int {\n  factor * value\n}\n",
        )
        .unwrap();

        let src = r#"use math/ops as m
use math/ops.{scale as mul_by}

pub fn run() -> Int {
  let a = m.scale(2, 10)
  let b = mul_by(3, 20)
  let c = 5 |> m.scale(7)
  a + b + c
}
"#;
        let hints = inlay_hints(src, 0, 20, Some(&root), &HashMap::new());
        let arr = hints.as_array().unwrap();
        let labels: Vec<&str> = arr.iter().map(|h| h["label"].as_str().unwrap()).collect();
        assert_eq!(labels, vec!["factor:", "value:", "factor:", "value:", "value:"]);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn handles_validator_headers_and_comparison_operators() {
        let src = r#"pub fn between(low: Int, high: Int) -> Bool {
  low < high
}

validator lock(min_val: Int) {
  spend(_d: Option<Data>, _r: Data, _o: Data, _tx: Data) {
    between(1 < 2, 3 > 1)
  }

  else(_) {
    fail
  }
}
"#;
        let hints = inlay_hints(src, 0, 20, None, &HashMap::new());
        let arr = hints.as_array().unwrap();
        let labels: Vec<&str> = arr.iter().map(|h| h["label"].as_str().unwrap()).collect();
        assert_eq!(labels, vec!["low:", "high:"]);
        assert_eq!(arr[0]["position"]["line"], 6);
    }
}
