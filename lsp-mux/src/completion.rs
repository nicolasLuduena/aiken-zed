use crate::index::{
    byte_to_utf16_col, find_item_by_name, is_in_comment_or_string, is_word_byte, lex,
    list_importable_modules, parse_imports, parse_items, read_file_or_buffer, resolve_module_file,
    utf16_to_byte_col, ItemInfo, ItemKind, LexKind, LexToken,
};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

// LSP 3.17 CompletionItemKind numeric values
const KIND_METHOD: u32 = 2;
const KIND_FUNCTION: u32 = 3;
const KIND_FIELD: u32 = 5;
const KIND_VARIABLE: u32 = 6;
const KIND_CLASS: u32 = 7;
const KIND_INTERFACE: u32 = 8;
const KIND_MODULE: u32 = 9;
const KIND_ENUM: u32 = 13;
const KIND_KEYWORD: u32 = 14;
const KIND_ENUM_MEMBER: u32 = 20;
const KIND_CONSTANT: u32 = 21;
const KIND_STRUCT: u32 = 22;

const AIKEN_KEYWORDS: &[(&str, &str)] = &[
    ("use", "keyword"),
    ("pub", "keyword"),
    ("opaque", "keyword"),
    ("type", "keyword"),
    ("fn", "keyword"),
    ("validator", "keyword"),
    ("test", "keyword"),
    ("bench", "keyword"),
    ("const", "keyword"),
    ("let", "keyword"),
    ("expect", "keyword"),
    ("when", "keyword"),
    ("is", "keyword"),
    ("if", "keyword"),
    ("else", "keyword"),
    ("trace", "keyword"),
    ("fail", "keyword"),
    ("error", "keyword"),
    ("todo", "keyword"),
    ("as", "keyword"),
    ("via", "keyword"),
    ("and", "keyword"),
    ("or", "keyword"),
    ("True", "builtin"),
    ("False", "builtin"),
    ("Void", "builtin"),
    ("Int", "builtin type"),
    ("Bool", "builtin type"),
    ("ByteArray", "builtin type"),
    ("String", "builtin type"),
    ("Data", "builtin type"),
    ("List", "builtin type"),
    ("Option", "builtin type"),
    ("Pair", "builtin type"),
];

pub fn completions(
    src: &str,
    line: u32,
    character: u32,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    if is_in_comment_or_string(src, line, character) {
        return json!([]);
    }

    let Some((line_start, line_str)) = line_slice(src, line) else {
        return json!([]);
    };
    let byte_col = utf16_to_byte_col(line_str, character);
    let cursor_byte = line_start + byte_col;
    let before_cursor = &line_str[..byte_col];
    let after_cursor = &line_str[byte_col..];

    // Context 1: Import module paths (`use <prefix>` before `.{` or ` as `)
    if let Some((path_start_byte, partial_path)) = parse_use_module_path_context(before_cursor) {
        return complete_module_paths(
            line,
            line_str,
            path_start_byte,
            byte_col,
            partial_path,
            after_cursor,
            project_root,
        );
    }

    let tokens = code_tokens(src);

    // Context 2: Unqualified import items inside `use mod/path.{ ... }` (single-line or multi-line)
    if let Some(ctx) = detect_unqualified_import_context(&tokens, cursor_byte, before_cursor) {
        if ctx.after_as {
            return json!([]);
        }
        return complete_module_exports(
            &ctx.module_path,
            &ctx.prefix,
            project_root,
            open_buffers,
        );
    }

    // Avoid offering unrelated completions on other positions of a `use` line
    // (e.g., `use mod/path.` before `{`, or `use mod/path as <new_alias>`).
    if is_use_statement_line(before_cursor) {
        return json!([]);
    }

    // Context 3: Qualified member access (`<qualifier>.<prefix>`)
    if let Some((qualifier, prefix)) = extract_qualified_access(before_cursor) {
        let imports = parse_imports(src);
        let matching_imports: Vec<_> = imports
            .iter()
            .filter(|imp| imp.effective_alias == qualifier)
            .collect();

        if !matching_imports.is_empty() {
            let mut results = Vec::new();
            let mut seen = HashSet::new();
            if let Some(root) = project_root {
                for imp in matching_imports {
                    if let Some(mod_items) = load_module_items(&imp.module_path, root, open_buffers)
                    {
                        collect_public_exports(&mod_items, prefix, &mut results, &mut seen);
                    }
                }
            }
            return Value::Array(results);
        }

        // Not a module alias — don't pollute member access with keywords/globals.
        return json!([]);
    }

    // Context 4: General in-scope completions
    complete_general(src, &tokens, line, character, cursor_byte, before_cursor, project_root, open_buffers)
}

fn line_slice(src: &str, target_line: u32) -> Option<(usize, &str)> {
    let start = if target_line == 0 {
        0
    } else {
        let mut cur_line = 0u32;
        let mut found = None;
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                cur_line += 1;
                if cur_line == target_line {
                    found = Some(idx + 1);
                    break;
                }
            }
        }
        found?
    };

    let rest = &src[start..];
    let raw_len = rest.find('\n').unwrap_or(rest.len());
    let line_str = rest[..raw_len]
        .strip_suffix('\r')
        .unwrap_or(&rest[..raw_len]);
    Some((start, line_str))
}

fn code_tokens(src: &str) -> Vec<LexToken> {
    lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect()
}

fn is_use_statement_line(before_cursor: &str) -> bool {
    let trimmed = before_cursor.trim_start();
    trimmed
        .strip_prefix("use")
        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'))
}

/// Detects `use <partial_path>` where `<partial_path>` contains only module path bytes
/// (`[a-zA-Z0-9_/]`), before `.{` or ` as `. Returns `(path_start_byte, partial_path)`.
fn parse_use_module_path_context(before_cursor: &str) -> Option<(usize, &str)> {
    let trimmed = before_cursor.trim_start();
    let leading_ws = before_cursor.len() - trimmed.len();
    let after_use = trimmed.strip_prefix("use")?;
    let trimmed_after_use = after_use.trim_start();
    let ws_after_use = after_use.len() - trimmed_after_use.len();
    if ws_after_use == 0 {
        return None;
    }

    let path_start_byte = leading_ws + 3 + ws_after_use;
    let partial_path = &before_cursor[path_start_byte..];
    if partial_path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
    {
        Some((path_start_byte, partial_path))
    } else {
        None
    }
}

fn complete_module_paths(
    line: u32,
    line_str: &str,
    path_start_byte: usize,
    cursor_byte_col: usize,
    partial_path: &str,
    after_cursor: &str,
    project_root: Option<&Path>,
) -> Value {
    let Some(root) = project_root else {
        return json!([]);
    };

    // Extend replacement end across any remaining module path chars after cursor so
    // editing mid-path replaces cleanly without duplicating segments.
    let trailing_path_bytes = after_cursor
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        .count();
    let start_utf16 = byte_to_utf16_col(line_str, path_start_byte);
    let end_utf16 = byte_to_utf16_col(line_str, cursor_byte_col + trailing_path_bytes);

    let modules = list_importable_modules(root);
    let mut results = Vec::new();
    for (mod_path, _) in modules {
        if matches_prefix(&mod_path, partial_path) {
            results.push(json!({
                "label": mod_path,
                "kind": KIND_MODULE,
                "detail": "module",
                "textEdit": {
                    "range": {
                        "start": { "line": line, "character": start_utf16 },
                        "end": { "line": line, "character": end_utf16 }
                    },
                    "newText": mod_path
                }
            }));
        }
    }
    Value::Array(results)
}

struct UnqualifiedImportContext {
    module_path: String,
    prefix: String,
    after_as: bool,
}

fn detect_unqualified_import_context(
    tokens: &[LexToken],
    cursor_byte: usize,
    before_cursor: &str,
) -> Option<UnqualifiedImportContext> {
    // Consider all code tokens starting strictly before the cursor.
    let before_count = tokens.partition_point(|t| t.byte_start < cursor_byte);
    let before_toks = &tokens[..before_count];
    if before_toks.is_empty() {
        return None;
    }

    // Walk backwards to find the nearest unmatched `{`.
    let mut depth = 0usize;
    let mut open_brace_idx = None;
    for idx in (0..before_toks.len()).rev() {
        match before_toks[idx].kind {
            LexKind::RBrace => depth += 1,
            LexKind::LBrace => {
                if depth > 0 {
                    depth -= 1;
                } else {
                    open_brace_idx = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }

    let open_idx = open_brace_idx?;

    // Guard against unclosed `use foo.{` leaking into subsequent top-level declarations.
    for tok in &before_toks[open_idx + 1..] {
        if tok.kind == LexKind::Ident
            && matches!(
                tok.text.as_str(),
                "fn" | "pub" | "type" | "validator" | "const" | "test" | "bench" | "use"
            )
        {
            return None;
        }
    }

    // Must be preceded by `.` and `use <mod/path>`.
    if open_idx < 3 || before_toks[open_idx - 1].kind != LexKind::Dot {
        return None;
    }

    // Collect `seg1 / seg2 / seg3` backwards from `open_idx - 2`.
    let mut k = open_idx - 2;
    if before_toks[k].kind != LexKind::Ident {
        return None;
    }
    let mut parts = vec![before_toks[k].text.as_str()];
    while k >= 2
        && before_toks[k - 1].kind == LexKind::Slash
        && before_toks[k - 2].kind == LexKind::Ident
    {
        k -= 2;
        parts.push(before_toks[k].text.as_str());
    }

    if k == 0 || before_toks[k - 1].kind != LexKind::Ident || before_toks[k - 1].text != "use" {
        return None;
    }

    parts.reverse();
    let module_path = parts.join("/");
    let prefix = extract_ident_prefix(before_cursor).to_string();

    // Check if the token immediately preceding the current prefix is `as` (typing a local alias).
    let prefix_start_byte = cursor_byte - prefix.len();
    let prev_before_prefix = before_toks
        .iter()
        .rev()
        .find(|t| t.byte_end <= prefix_start_byte);
    let after_as = prev_before_prefix
        .is_some_and(|t| t.kind == LexKind::Ident && t.text == "as");

    Some(UnqualifiedImportContext {
        module_path,
        prefix,
        after_as,
    })
}

fn extract_qualified_access(before_cursor: &str) -> Option<(&str, &str)> {
    let bytes = before_cursor.as_bytes();
    let mut prefix_start = bytes.len();
    while prefix_start > 0 && is_word_byte(bytes[prefix_start - 1]) {
        prefix_start -= 1;
    }
    let prefix = &before_cursor[prefix_start..];

    if prefix_start == 0 || bytes[prefix_start - 1] != b'.' {
        return None;
    }
    let dot_idx = prefix_start - 1;
    if dot_idx == 0 || bytes[dot_idx - 1] == b'.' {
        return None;
    }

    let mut qual_start = dot_idx;
    while qual_start > 0 && is_word_byte(bytes[qual_start - 1]) {
        qual_start -= 1;
    }
    if qual_start == dot_idx {
        return None;
    }
    // Reject chained field access like `a.b.c`
    if qual_start > 0 && bytes[qual_start - 1] == b'.' {
        return None;
    }

    let qualifier = &before_cursor[qual_start..dot_idx];
    let first = qualifier.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }

    Some((qualifier, prefix))
}

fn extract_ident_prefix(before_cursor: &str) -> &str {
    let bytes = before_cursor.as_bytes();
    let mut start = bytes.len();
    while start > 0 && is_word_byte(bytes[start - 1]) {
        start -= 1;
    }
    &before_cursor[start..]
}

fn matches_prefix(candidate: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if candidate.len() < prefix.len() {
        return false;
    }
    candidate
        .as_bytes()
        .iter()
        .zip(prefix.as_bytes().iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn load_module_items(
    module_path: &str,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<Vec<ItemInfo>> {
    let path = resolve_module_file(module_path, project_root)?;
    let mod_src = read_file_or_buffer(&path, open_buffers)?;
    Some(parse_items(&mod_src))
}

fn complete_module_exports(
    module_path: &str,
    prefix: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    let Some(root) = project_root else {
        return json!([]);
    };
    let Some(items) = load_module_items(module_path, root, open_buffers) else {
        return json!([]);
    };

    let mut results = Vec::new();
    let mut seen = HashSet::new();
    collect_public_exports(&items, prefix, &mut results, &mut seen);
    Value::Array(results)
}

fn collect_public_exports(
    items: &[ItemInfo],
    prefix: &str,
    out: &mut Vec<Value>,
    seen: &mut HashSet<(String, u32)>,
) {
    for item in items {
        if !item.is_pub {
            continue;
        }
        match item.kind {
            ItemKind::Function
            | ItemKind::Constant
            | ItemKind::Struct
            | ItemKind::Enum
            | ItemKind::TypeAlias => {
                if matches_prefix(&item.name, prefix) {
                    push_item_completion(item, out, seen);
                }
                if item.kind == ItemKind::Enum && !item.is_opaque {
                    for child in &item.children {
                        if child.kind == ItemKind::EnumVariant
                            && child.is_pub
                            && matches_prefix(&child.name, prefix)
                        {
                            push_item_completion(child, out, seen);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_general(
    src: &str,
    tokens: &[LexToken],
    line: u32,
    character: u32,
    cursor_byte: usize,
    before_cursor: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    let prefix = extract_ident_prefix(before_cursor);
    let mut results = Vec::new();
    let mut seen: HashSet<(String, u32)> = HashSet::new();

    let items = parse_items(src);
    let imports = parse_imports(src);

    // 1. Local variables and parameters declared earlier in the enclosing function/validator.
    let locals = collect_local_variables(src, tokens, &items, line, character, cursor_byte);
    for local in locals {
        if matches_prefix(&local.name, prefix) && seen.insert((local.name.clone(), KIND_VARIABLE)) {
            let mut obj = json!({
                "label": local.name,
                "kind": KIND_VARIABLE,
            });
            if let Some(ty) = local.ty {
                obj["detail"] = json!(ty);
            }
            results.push(obj);
        }
    }

    // 2. Same-file items (including enum variants, and validator handlers if inside a validator).
    for item in &items {
        if matches_prefix(&item.name, prefix) {
            push_item_completion(item, &mut results, &mut seen);
        }
        if item.kind == ItemKind::Enum {
            for child in &item.children {
                if child.kind == ItemKind::EnumVariant && matches_prefix(&child.name, prefix) {
                    push_item_completion(child, &mut results, &mut seen);
                }
            }
        }
        if item.kind == ItemKind::Validator && item_encloses(src, item, line, character) {
            for child in &item.children {
                if matches!(
                    child.kind,
                    ItemKind::ValidatorHandler | ItemKind::Function
                ) && matches_prefix(&child.name, prefix)
                {
                    push_item_completion(child, &mut results, &mut seen);
                }
            }
        }
    }

    // 3. Unqualified imported symbols (resolving signatures & docs from their source modules).
    let mut module_cache: HashMap<String, Option<Vec<ItemInfo>>> = HashMap::new();
    for imp in &imports {
        if imp.unqualified.is_empty() {
            continue;
        }
        let mod_items = if let Some(root) = project_root {
            module_cache
                .entry(imp.module_path.clone())
                .or_insert_with(|| load_module_items(&imp.module_path, root, open_buffers))
                .as_deref()
        } else {
            None
        };

        for unq in &imp.unqualified {
            let local_name = unq.alias.as_deref().unwrap_or(&unq.name);
            if !matches_prefix(local_name, prefix) {
                continue;
            }
            if let Some(found) = mod_items.and_then(|list| find_item_by_name(list, &unq.name)) {
                let kind = item_kind_to_lsp(found.kind);
                if seen.insert((local_name.to_string(), kind)) {
                    let mut obj = json!({
                        "label": local_name,
                        "kind": kind,
                        "detail": compact_signature(found),
                    });
                    if let Some(doc) = found.doc.as_deref().filter(|d| !d.is_empty()) {
                        obj["documentation"] = json!({
                            "kind": "markdown",
                            "value": doc,
                        });
                    }
                    results.push(obj);
                }
            } else {
                let fallback_kind = if unq
                    .name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                {
                    KIND_STRUCT
                } else {
                    KIND_FUNCTION
                };
                if seen.insert((local_name.to_string(), fallback_kind)) {
                    results.push(json!({
                        "label": local_name,
                        "kind": fallback_kind,
                        "detail": format!("imported from {}", imp.module_path),
                    }));
                }
            }
        }
    }

    // 4. Imported module aliases (`effective_alias`) with kind 9 (Module).
    for imp in &imports {
        if !imp.effective_alias.is_empty()
            && matches_prefix(&imp.effective_alias, prefix)
            && seen.insert((imp.effective_alias.clone(), KIND_MODULE))
        {
            results.push(json!({
                "label": imp.effective_alias,
                "kind": KIND_MODULE,
                "detail": format!("module {}", imp.module_path),
            }));
        }
    }

    // 5. Aiken v1.1+ keywords and built-in types/values.
    for &(kw, detail) in AIKEN_KEYWORDS {
        if matches_prefix(kw, prefix) && seen.insert((kw.to_string(), KIND_KEYWORD)) {
            results.push(json!({
                "label": kw,
                "kind": KIND_KEYWORD,
                "detail": detail,
            }));
        }
    }

    Value::Array(results)
}

fn item_kind_to_lsp(kind: ItemKind) -> u32 {
    match kind {
        ItemKind::Function | ItemKind::Test | ItemKind::Bench => KIND_FUNCTION,
        ItemKind::Constant => KIND_CONSTANT,
        ItemKind::Struct => KIND_STRUCT,
        ItemKind::Enum => KIND_ENUM,
        ItemKind::TypeAlias => KIND_INTERFACE,
        ItemKind::Validator => KIND_CLASS,
        ItemKind::ValidatorHandler => KIND_METHOD,
        ItemKind::Field => KIND_FIELD,
        ItemKind::EnumVariant => KIND_ENUM_MEMBER,
    }
}

fn compact_signature(item: &ItemInfo) -> String {
    let sig = item.signature.trim();
    if !sig.contains('\n') {
        return sig.to_string();
    }
    let single_line: String = sig.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.len() <= 120 {
        single_line
    } else if let Some(brace_pos) = single_line.find('{') {
        format!("{} {{ ... }}", single_line[..brace_pos].trim_end())
    } else {
        single_line
    }
}

fn push_item_completion(
    item: &ItemInfo,
    out: &mut Vec<Value>,
    seen: &mut HashSet<(String, u32)>,
) {
    let kind = item_kind_to_lsp(item.kind);
    if !seen.insert((item.name.clone(), kind)) {
        return;
    }
    let mut obj = json!({
        "label": item.name,
        "kind": kind,
        "detail": compact_signature(item),
    });
    if let Some(doc) = item.doc.as_deref().filter(|d| !d.is_empty()) {
        obj["documentation"] = json!({
            "kind": "markdown",
            "value": doc,
        });
    }
    out.push(obj);
}

#[derive(Debug, Clone)]
struct LocalVar {
    name: String,
    ty: Option<String>,
}

fn pos_ge(line: u32, col: u32, pos: Position) -> bool {
    line > pos.line || (line == pos.line && col >= pos.character)
}

fn pos_le(line: u32, col: u32, pos: Position) -> bool {
    line < pos.line || (line == pos.line && col <= pos.character)
}

fn range_is_closed_brace(src: &str, range: Range) -> bool {
    let Some((_, line_str)) = line_slice(src, range.end.line) else {
        return false;
    };
    let end_byte = utf16_to_byte_col(line_str, range.end.character);
    end_byte > 0 && line_str.as_bytes().get(end_byte - 1) == Some(&b'}')
}

fn item_encloses(src: &str, item: &ItemInfo, line: u32, character: u32) -> bool {
    if !pos_ge(line, character, item.range.start) {
        return false;
    }
    if pos_le(line, character, item.range.end) {
        return true;
    }
    // If the block is currently unclosed while the user is typing, treat it as extending to EOF.
    !range_is_closed_brace(src, item.range)
}

fn collect_local_variables(
    src: &str,
    tokens: &[LexToken],
    items: &[ItemInfo],
    line: u32,
    character: u32,
    cursor_byte: usize,
) -> Vec<LocalVar> {
    let mut root_scope: Vec<LocalVar> = Vec::new();
    let mut enclosing_fn: Option<&ItemInfo> = None;

    for item in items {
        if !item_encloses(src, item, line, character) {
            continue;
        }
        match item.kind {
            ItemKind::Function | ItemKind::Test | ItemKind::Bench => {
                enclosing_fn = Some(item);
                break;
            }
            ItemKind::Validator => {
                for param in &item.params {
                    if is_usable_local_name(&param.name) {
                        root_scope.push(LocalVar {
                            name: param.name.clone(),
                            ty: param.ty.clone(),
                        });
                    }
                }
                for child in &item.children {
                    if matches!(
                        child.kind,
                        ItemKind::ValidatorHandler | ItemKind::Function
                    ) && item_encloses(src, child, line, character)
                    {
                        enclosing_fn = Some(child);
                        break;
                    }
                }
                break;
            }
            _ => {}
        }
    }

    let Some(func) = enclosing_fn else {
        return root_scope;
    };

    for param in &func.params {
        if is_usable_local_name(&param.name) {
            root_scope.push(LocalVar {
                name: param.name.clone(),
                ty: param.ty.clone(),
            });
        }
    }

    // Locate the opening `{` of `func`'s body.
    let Some(body_open_idx) = find_body_open_brace(tokens, func.range.start) else {
        return root_scope;
    };
    if tokens[body_open_idx].byte_end > cursor_byte {
        return root_scope;
    }

    let mut scopes: Vec<Vec<LocalVar>> = vec![root_scope];
    let mut pending_closure_params: Option<Vec<LocalVar>> = None;
    let mut i = body_open_idx + 1;

    while i < tokens.len() && tokens[i].byte_start < cursor_byte {
        let tok = &tokens[i];
        match tok.kind {
            LexKind::LBrace => {
                scopes.push(pending_closure_params.take().unwrap_or_default());
                i += 1;
            }
            LexKind::RBrace => {
                pending_closure_params = None;
                if scopes.len() > 1 {
                    scopes.pop();
                }
                i += 1;
            }
            LexKind::Ident if tok.text == "fn" => {
                // Anonymous function `fn(a, b) { ... }`
                if i + 1 < tokens.len() && tokens[i + 1].kind == LexKind::LParen {
                    let close_p = find_matching_paren(tokens, i + 1);
                    if tokens[close_p].byte_end <= cursor_byte {
                        let params = extract_closure_params(src, &tokens[i + 2..close_p]);
                        pending_closure_params = Some(params);
                        i = close_p + 1;
                        continue;
                    }
                }
                i += 1;
            }
            LexKind::Ident if tok.text == "let" || tok.text == "expect" => {
                if let Some(eq_idx) = find_binding_eq(tokens, i + 1, cursor_byte) {
                    // Only expose bindings from statements before the cursor line so we don't
                    // suggest `x` while the user is still typing `let x = <cursor>`.
                    if tokens[eq_idx].line < line {
                        let bound = extract_pattern_vars(src, &tokens[i + 1..eq_idx]);
                        if let Some(scope) = scopes.last_mut() {
                            scope.extend(bound);
                        }
                    }
                    i = eq_idx + 1;
                    continue;
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    // Return innermost scopes first so inner bindings shadow outer ones.
    let mut out = Vec::new();
    for scope in scopes.into_iter().rev() {
        out.extend(scope.into_iter().rev());
    }
    out
}

fn find_body_open_brace(tokens: &[LexToken], fn_start: Position) -> Option<usize> {
    let mut idx = tokens.iter().position(|t| {
        t.line > fn_start.line || (t.line == fn_start.line && t.col_start >= fn_start.character)
    })?;

    let limit = (idx + 80).min(tokens.len());
    while idx < limit {
        match tokens[idx].kind {
            LexKind::LParen => {
                idx = find_matching_paren(tokens, idx) + 1;
            }
            LexKind::LBrace => return Some(idx),
            _ => idx += 1,
        }
    }
    None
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
    tokens.len().saturating_sub(1)
}

/// Find the standalone assignment `=` of a `let` or `expect` binding, avoiding `==`, `!=`, `<=`, `>=`
/// and bailing out on boolean `expect <expr>` assertions that have no `=`.
fn find_binding_eq(tokens: &[LexToken], start_idx: usize, cursor_byte: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start_idx;
    while i < tokens.len() && tokens[i].byte_start < cursor_byte {
        let tok = &tokens[i];
        match tok.kind {
            LexKind::LParen | LexKind::LBrace | LexKind::LBracket | LexKind::LAngle => {
                depth += 1;
            }
            LexKind::RParen | LexKind::RBrace | LexKind::RBracket | LexKind::RAngle => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            LexKind::Eq if depth == 0 => {
                let prev_adj = i > 0 && tokens[i - 1].byte_end == tok.byte_start;
                let prev_is_op = prev_adj
                    && (matches!(
                        tokens[i - 1].kind,
                        LexKind::Eq | LexKind::LAngle | LexKind::RAngle
                    ) || tokens[i - 1].text == "!");
                let next_is_eq = i + 1 < tokens.len()
                    && tokens[i + 1].kind == LexKind::Eq
                    && tok.byte_end == tokens[i + 1].byte_start;
                if !prev_is_op && !next_is_eq {
                    return Some(i);
                }
            }
            LexKind::Ident
                if depth == 0
                    && matches!(
                        tok.text.as_str(),
                        "let" | "expect" | "if" | "else" | "when" | "trace" | "fail" | "todo"
                    ) =>
            {
                return None;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_pattern_vars(src: &str, pat_tokens: &[LexToken]) -> Vec<LocalVar> {
    let mut vars: Vec<LocalVar> = Vec::new();
    let mut brace_depth = 0usize;
    let mut paren_or_bracket_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut i = 0;

    while i < pat_tokens.len() {
        let tok = &pat_tokens[i];
        match tok.kind {
            LexKind::LBrace => {
                brace_depth += 1;
                i += 1;
            }
            LexKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            LexKind::LParen | LexKind::LBracket => {
                paren_or_bracket_depth += 1;
                i += 1;
            }
            LexKind::RParen | LexKind::RBracket => {
                paren_or_bracket_depth = paren_or_bracket_depth.saturating_sub(1);
                i += 1;
            }
            LexKind::LAngle => {
                angle_depth += 1;
                i += 1;
            }
            LexKind::RAngle => {
                angle_depth = angle_depth.saturating_sub(1);
                i += 1;
            }
            LexKind::Colon if brace_depth == 0 && paren_or_bracket_depth == 0 && angle_depth == 0 => {
                // Top-level type annotation: `let x: Type = ...`
                if vars.len() == 1 && i + 1 < pat_tokens.len() {
                    let ty_start = pat_tokens[i + 1].byte_start;
                    let ty_end = pat_tokens.last().unwrap().byte_end;
                    let ty = src[ty_start..ty_end]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !ty.is_empty() {
                        vars[0].ty = Some(ty);
                    }
                }
                break;
            }
            LexKind::Ident if angle_depth == 0 => {
                let name = tok.text.as_str();
                if is_usable_local_name(name) && !is_pattern_keyword(name) {
                    // Inside `{ ... }` record destructuring, `field: subpat` means `field` is
                    // the record field name rather than a newly bound variable.
                    let is_record_field_label = brace_depth > 0
                        && i + 1 < pat_tokens.len()
                        && pat_tokens[i + 1].kind == LexKind::Colon;
                    if !is_record_field_label {
                        vars.push(LocalVar {
                            name: name.to_string(),
                            ty: None,
                        });
                    }
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    vars
}

fn extract_closure_params(src: &str, param_tokens: &[LexToken]) -> Vec<LocalVar> {
    let mut vars = Vec::new();
    let mut i = 0;
    while i < param_tokens.len() {
        if param_tokens[i].kind == LexKind::Ident {
            let name = param_tokens[i].text.as_str();
            let mut ty = None;
            let mut next = i + 1;
            if next < param_tokens.len() && param_tokens[next].kind == LexKind::Colon {
                let ty_start = param_tokens.get(next + 1).map(|t| t.byte_start);
                let mut depth = 0usize;
                next += 1;
                while next < param_tokens.len() {
                    match param_tokens[next].kind {
                        LexKind::LParen | LexKind::LAngle | LexKind::LBrace | LexKind::LBracket => {
                            depth += 1;
                        }
                        LexKind::RParen | LexKind::RAngle | LexKind::RBrace | LexKind::RBracket => {
                            depth = depth.saturating_sub(1);
                        }
                        LexKind::Comma if depth == 0 => break,
                        _ => {}
                    }
                    next += 1;
                }
                if let Some(ts) = ty_start {
                    if next > i + 2 {
                        let te = param_tokens[next - 1].byte_end;
                        let s = src[ts..te]
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !s.is_empty() {
                            ty = Some(s);
                        }
                    }
                }
            }
            if is_usable_local_name(name) && !is_pattern_keyword(name) {
                vars.push(LocalVar {
                    name: name.to_string(),
                    ty,
                });
            }
            i = next;
        } else {
            i += 1;
        }
    }
    vars
}

fn is_usable_local_name(name: &str) -> bool {
    if name.is_empty() || name == "_" {
        return false;
    }
    // Lowercase identifiers (or `_prefixed` unused params are not typically referenced,
    // wait: allow lowercase start; exclude uppercase constructors/types).
    name.as_bytes()[0].is_ascii_lowercase()
}

fn is_pattern_keyword(name: &str) -> bool {
    matches!(
        name,
        "as" | "is"
            | "if"
            | "else"
            | "let"
            | "expect"
            | "when"
            | "and"
            | "or"
            | "todo"
            | "fail"
            | "error"
            | "trace"
            | "via"
            | "fn"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::path_to_uri;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempProject {
        root: PathBuf,
    }

    impl TempProject {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "aiken_completion_test_{tag}_{}_{}",
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
            path
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn labels(val: &Value) -> Vec<String> {
        val.as_array()
            .expect("expected JSON array")
            .iter()
            .filter_map(|item| item.get("label").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    fn find_item<'a>(val: &'a Value, label: &str) -> Option<&'a Value> {
        val.as_array()?
            .iter()
            .find(|item| item.get("label").and_then(Value::as_str) == Some(label))
    }

    #[test]
    fn context1_import_module_paths_with_text_edit() {
        let proj = TempProject::new("ctx1");
        proj.write("build/packages/stdlib/lib/aiken/collection/list.ak", "pub fn map(x) { x }\n");
        proj.write("build/packages/stdlib/lib/aiken/collection/dict.ak", "pub fn empty() { [] }\n");
        proj.write("build/packages/stdlib/lib/cardano/transaction.ak", "pub type Transaction { id: ByteArray }\n");
        proj.write("lib/my_app/utils.ak", "pub fn helper() -> Int { 1 }\n");

        let src = "use aiken/co";
        let res = completions(src, 0, src.len() as u32, Some(&proj.root), &HashMap::new());
        let got = labels(&res);
        assert_eq!(got, vec!["aiken/collection/dict", "aiken/collection/list"]);

        let list_item = find_item(&res, "aiken/collection/list").unwrap();
        assert_eq!(list_item["kind"], json!(KIND_MODULE));
        assert_eq!(list_item["textEdit"]["newText"], json!("aiken/collection/list"));
        assert_eq!(list_item["textEdit"]["range"]["start"]["line"], json!(0));
        assert_eq!(list_item["textEdit"]["range"]["start"]["character"], json!(4));
        assert_eq!(list_item["textEdit"]["range"]["end"]["character"], json!(12));

        // Also works on `use cardano/tr`
        let src2 = "use cardano/tr";
        let res2 = completions(src2, 0, src2.len() as u32, Some(&proj.root), &HashMap::new());
        assert_eq!(labels(&res2), vec!["cardano/transaction"]);

        // Empty prefix right after `use ` lists all modules
        let src3 = "use ";
        let res3 = completions(src3, 0, 4, Some(&proj.root), &HashMap::new());
        let got3 = labels(&res3);
        assert!(got3.contains(&"aiken/collection/list".to_string()));
        assert!(got3.contains(&"cardano/transaction".to_string()));
        assert!(got3.contains(&"my_app/utils".to_string()));
    }

    #[test]
    fn context2_unqualified_import_single_and_multiline() {
        let proj = TempProject::new("ctx2");
        proj.write(
            "build/packages/stdlib/lib/cardano/transaction.ak",
            r#"
/// Represents a Cardano transaction.
pub type Transaction {
  id: ByteArray,
}

/// An input to a transaction.
pub type Input {
  output_reference: ByteArray,
}

pub type Redeemer {
  /// Spend variant doc
  Spend
  Mint
}

pub opaque type Secret {
  Hidden
}

/// Public constant
pub const max_inputs: Int = 100

fn private_helper() -> Int {
  1
}
"#,
        );

        // Single-line `use cardano/transaction.{ Tr|`
        let src1 = "use cardano/transaction.{ Tr }";
        let res1 = completions(src1, 0, 28, Some(&proj.root), &HashMap::new());
        assert_eq!(labels(&res1), vec!["Transaction"]);
        let tx_item = find_item(&res1, "Transaction").unwrap();
        assert_eq!(tx_item["kind"], json!(KIND_STRUCT));
        assert_eq!(
            tx_item["documentation"]["kind"],
            json!("markdown")
        );
        assert_eq!(
            tx_item["documentation"]["value"],
            json!("Represents a Cardano transaction.")
        );

        // Multi-line `use cardano/transaction.{\n  Input,\n  \n}`
        let src2 = "use cardano/transaction.{\n  Input,\n  \n}\n";
        let res2 = completions(src2, 2, 2, Some(&proj.root), &HashMap::new());
        let got2 = labels(&res2);
        assert!(got2.contains(&"Transaction".to_string()));
        assert!(got2.contains(&"Input".to_string()));
        assert!(got2.contains(&"Redeemer".to_string()));
        assert!(got2.contains(&"Spend".to_string()));
        assert!(got2.contains(&"Mint".to_string()));
        assert!(got2.contains(&"Secret".to_string()));
        assert!(got2.contains(&"max_inputs".to_string()));
        // Non-pub items and opaque enum variants must NOT be suggested
        assert!(!got2.contains(&"private_helper".to_string()));
        assert!(!got2.contains(&"Hidden".to_string()));

        let spend_item = find_item(&res2, "Spend").unwrap();
        assert_eq!(spend_item["kind"], json!(KIND_ENUM_MEMBER));
        assert_eq!(spend_item["documentation"]["value"], json!("Spend variant doc"));

        // Typing alias after `as` inside `.{ ... }` returns empty
        let src3 = "use cardano/transaction.{ Input as ";
        let res3 = completions(src3, 0, src3.len() as u32, Some(&proj.root), &HashMap::new());
        assert_eq!(labels(&res3), Vec::<String>::new());
    }

    #[test]
    fn context3_qualified_member_access_with_alias() {
        let proj = TempProject::new("ctx3");
        proj.write(
            "build/packages/stdlib/lib/aiken/collection/list.ak",
            r#"
/// Apply a function to every element of a list.
pub fn map(self: List<a>, f: fn(a) -> b) -> List<b> {
  []
}

/// Keep elements matching predicate.
pub fn filter(self: List<a>, predicate: fn(a) -> Bool) -> List<a> {
  []
}

pub const empty_list: List<Int> = []

fn internal_only() -> Int {
  0
}
"#,
        );

        let src = r#"use aiken/collection/list as l

pub fn demo(xs: List<Int>) {
  l.ma
}
"#;
        let res = completions(src, 3, 6, Some(&proj.root), &HashMap::new());
        assert_eq!(labels(&res), vec!["map"]);
        let map_item = find_item(&res, "map").unwrap();
        assert_eq!(map_item["kind"], json!(KIND_FUNCTION));
        assert!(map_item["detail"]
            .as_str()
            .unwrap()
            .contains("map(self: List<a>, f: fn(a) -> b) -> List<b>"));
        assert_eq!(
            map_item["documentation"]["value"],
            json!("Apply a function to every element of a list.")
        );

        // Trailing dot with empty prefix suggests all pub items
        let src_dot = "use aiken/collection/list\n\nfn demo() {\n  list.\n}\n";
        let res_dot = completions(src_dot, 3, 7, Some(&proj.root), &HashMap::new());
        let got_dot = labels(&res_dot);
        assert!(got_dot.contains(&"map".to_string()));
        assert!(got_dot.contains(&"filter".to_string()));
        assert!(got_dot.contains(&"empty_list".to_string()));
        assert!(!got_dot.contains(&"internal_only".to_string()));
    }

    #[test]
    fn context3_reads_unsaved_open_buffer_for_module() {
        let proj = TempProject::new("ctx3_buf");
        let mod_path = proj.write("lib/math.ak", "pub fn old_fn() -> Int { 1 }\n");
        let uri = path_to_uri(&mod_path).unwrap();

        let mut open_buffers = HashMap::new();
        open_buffers.insert(
            uri,
            "/// Brand new function\npub fn new_fn(x: Int) -> Int { x }\n".to_string(),
        );

        let src = "use math\n\nfn f() {\n  math.\n}\n";
        let res = completions(src, 3, 7, Some(&proj.root), &open_buffers);
        let got = labels(&res);
        assert!(got.contains(&"new_fn".to_string()));
        assert!(!got.contains(&"old_fn".to_string()));
    }

    #[test]
    fn context4_general_in_scope_locals_items_imports_aliases_and_keywords() {
        let proj = TempProject::new("ctx4");
        proj.write(
            "build/packages/stdlib/lib/aiken/collection/list.ak",
            "/// Count elements.\npub fn length(self: List<a>) -> Int { 0 }\n",
        );

        let src = r#"use aiken/collection/list.{ length }
use aiken/collection/list as lst

pub type Action {
  Approve
  Reject
}

pub const min_amount: Int = 10

fn helper_fn(a: Int) -> Int {
  a + 1
}

validator my_val(owner_pkh: ByteArray) {
  spend(datum: Option<Int>, redeemer: Action, _utxo: Data, self: Data) {
    expect Some(datum_val) = datum
    let local_total: Int = datum_val + min_amount
    expect local_total > 0
    
  }
}
"#;
        // Cursor on blank line 19 inside `spend` handler
        let res = completions(src, 19, 4, Some(&proj.root), &HashMap::new());
        let got = labels(&res);

        // Local variables & parameters (validator param + handler params + expect/let bindings)
        assert!(got.contains(&"owner_pkh".to_string()));
        assert!(got.contains(&"datum".to_string()));
        assert!(got.contains(&"redeemer".to_string()));
        assert!(got.contains(&"self".to_string()));
        assert!(got.contains(&"datum_val".to_string()));
        assert!(got.contains(&"local_total".to_string()));
        assert!(!got.contains(&"_utxo".to_string()));

        let local_item = find_item(&res, "local_total").unwrap();
        assert_eq!(local_item["kind"], json!(KIND_VARIABLE));
        assert_eq!(local_item["detail"], json!("Int"));

        // Same-file items + enum variants + validator handler
        assert!(got.contains(&"Action".to_string()));
        assert!(got.contains(&"Approve".to_string()));
        assert!(got.contains(&"Reject".to_string()));
        assert!(got.contains(&"min_amount".to_string()));
        assert!(got.contains(&"helper_fn".to_string()));
        assert!(got.contains(&"spend".to_string()));

        // Unqualified imported symbol resolved with doc
        let len_item = find_item(&res, "length").unwrap();
        assert_eq!(len_item["kind"], json!(KIND_FUNCTION));
        assert_eq!(len_item["documentation"]["value"], json!("Count elements."));

        // Module alias with kind 9
        let alias_item = find_item(&res, "lst").unwrap();
        assert_eq!(alias_item["kind"], json!(KIND_MODULE));

        // Keywords & builtins
        assert!(got.contains(&"expect".to_string()));
        assert!(got.contains(&"when".to_string()));
        assert!(got.contains(&"ByteArray".to_string()));
        assert!(got.contains(&"True".to_string()));

        // Deduplication check: no duplicate `(label, kind)` pairs
        let pairs: Vec<(String, u64)> = res
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["label"].as_str().unwrap().to_string(),
                    v["kind"].as_u64().unwrap(),
                )
            })
            .collect();
        let unique: HashSet<_> = pairs.iter().cloned().collect();
        assert_eq!(pairs.len(), unique.len());
    }

    #[test]
    fn no_completions_inside_comments_or_strings() {
        let src = r#"// use aiken/
/// doc comment list.
fn foo() {
  let msg = "hello world"
  msg
}
"#;
        // Inside line comment
        assert_eq!(completions(src, 0, 10, None, &HashMap::new()), json!([]));
        // Inside doc comment
        assert_eq!(completions(src, 1, 18, None, &HashMap::new()), json!([]));
        // Inside string literal
        assert_eq!(completions(src, 3, 16, None, &HashMap::new()), json!([]));
    }

    #[test]
    fn destructured_let_and_scoped_blocks() {
        let src = r#"fn compute(tx: Data) -> Int {
  let Transaction { inputs, outputs: outs, .. } = tx
  if True {
    let inner_only = 1
    inner_only
  } else {
    let active_var = 2
    
  }
}
"#;
        let res = completions(src, 7, 4, None, &HashMap::new());
        let got = labels(&res);
        assert!(got.contains(&"inputs".to_string()));
        assert!(got.contains(&"outs".to_string()));
        assert!(!got.contains(&"outputs".to_string()));
        assert!(got.contains(&"active_var".to_string()));
        assert!(!got.contains(&"inner_only".to_string()));
    }

    #[test]
    fn edge_cases_unclosed_multiline_use_aliased_unqualified_and_validator_scope() {
        let proj = TempProject::new("edge");
        proj.write(
            "build/packages/stdlib/lib/cardano/transaction.ak",
            "/// Transaction record.\npub type Transaction {\n  id: ByteArray,\n}\npub type Input {\n  idx: Int,\n}\n",
        );

        // Unclosed multi-line `use` block while user is still typing
        let unclosed_use = "use cardano/transaction.{\n  Input,\n  Tr";
        let res_unclosed = completions(unclosed_use, 2, 4, Some(&proj.root), &HashMap::new());
        assert_eq!(labels(&res_unclosed), vec!["Transaction"]);

        // Aliased unqualified import brings alias (`Tx`) into scope with target's doc,
        // and validator handlers do not leak outside their validator.
        let src = r#"use cardano/transaction.{ Transaction as Tx }

fn outside(items: List<Int>) {
  list.map(items, fn(elem: Int) {
    
  })
}

validator v {
  spend(_d, _r, _o, _self) {
    True
  }
}
"#;
        // Cursor inside closure in `outside` (line 4, col 4)
        let res = completions(src, 4, 4, Some(&proj.root), &HashMap::new());
        let got = labels(&res);
        assert!(got.contains(&"Tx".to_string()));
        assert!(!got.contains(&"Transaction".to_string()));
        assert!(got.contains(&"elem".to_string()));
        assert!(got.contains(&"items".to_string()));
        assert!(!got.contains(&"spend".to_string()));

        let tx_alias = find_item(&res, "Tx").unwrap();
        assert_eq!(tx_alias["kind"], json!(KIND_STRUCT));
        assert_eq!(tx_alias["documentation"]["value"], json!("Transaction record."));

        // Context 1 before `.{` on the same line preserves `.{ ... }`
        proj.write(
            "build/packages/stdlib/lib/aiken/collection/list.ak",
            "pub fn map(x) { x }\n",
        );
        let mid_use = "use aiken/co.{ map }";
        let res_mid = completions(mid_use, 0, 12, Some(&proj.root), &HashMap::new());
        let item = find_item(&res_mid, "aiken/collection/list").unwrap();
        assert_eq!(item["textEdit"]["range"]["start"]["character"], json!(4));
        assert_eq!(item["textEdit"]["range"]["end"]["character"], json!(12));
    }
}
