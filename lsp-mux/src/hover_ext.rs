use crate::index::{
    byte_to_utf16_col, extract_word_at, find_item_by_name, is_in_comment_or_string, lex,
    list_importable_modules, list_project_files, parse_imports, parse_items, read_file_or_buffer,
    resolve_module_file, utf16_to_byte_col, ImportInfo, ItemInfo, ItemKind, LexKind, LexToken,
};
use crate::project::{normalize_file_uri, path_to_uri};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Builtin / generic wrapper type names that should be deprioritized below user types
/// when extracting target types from `aiken lsp` hover strings.
const BUILTIN_OR_WRAPPER_TYPES: &[&str] = &[
    "Option",
    "List",
    "Pair",
    "Pairs",
    "Dict",
    "Fuzzer",
    "Data",
    "Int",
    "Bool",
    "ByteArray",
    "String",
    "Void",
    "Never",
    "Ordering",
    "PRNG",
    "Sampler",
    "True",
    "False",
    "Some",
    "None",
    "Less",
    "Equal",
    "Greater",
];

/// Aiken syntax keywords that should not be resolved as symbol names during fallback hover.
const SYNTAX_KEYWORDS: &[&str] = &[
    "pub", "opaque", "fn", "let", "expect", "if", "when", "is", "and", "or", "use", "type",
    "const", "as", "via", "trace", "fail", "todo",
];

/// Fallback hover provider used when upstream `aiken lsp` returns `null`
/// (e.g., hovering on type annotations, `use` imports, module names, or inside `build/packages/*`).
pub fn fallback_hover(
    src: &str,
    line: u32,
    character: u32,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    if is_in_comment_or_string(src, line, character) {
        return None;
    }

    // 1 & 2. Handle hovering directly on `use mod/path`, `use mod/path as alias`,
    // or `use mod/path.{Item, Orig as Local}` (single-line or multi-line).
    match hover_on_import(src, line, character, project_root, open_buffers) {
        ImportHoverOutcome::Found(val) => return Some(val),
        ImportHoverOutcome::OnImportNoHover => return None,
        ImportHoverOutcome::NotOnImport => {}
    }

    let line_text = src.lines().nth(line as usize)?;
    let line_utf16_len = byte_to_utf16_col(line_text, line_text.len());
    if character > line_utf16_len {
        return None;
    }

    let byte_col = utf16_to_byte_col(line_text, character);
    let (word, start_byte, end_byte) = extract_word_at(line_text, byte_col)?;
    if word.is_empty() || word.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }

    let word_range = Range {
        start: Position {
            line,
            character: byte_to_utf16_col(line_text, start_byte),
        },
        end: Position {
            line,
            character: byte_to_utf16_col(line_text, end_byte),
        },
    };

    let imports = parse_imports(src);
    let same_file_items = parse_items(src);

    // 3a. Qualified `alias.item` when cursor is on `item`.
    if let Some(qualifier) = preceding_qualifier(line_text, start_byte) {
        if let Some(root) = project_root {
            for imp in &imports {
                if imp.effective_alias == qualifier {
                    if let Some(item) =
                        resolve_module_item(&imp.module_path, word, root, open_buffers)
                    {
                        return Some(format_item_hover(&item, word_range));
                    }
                }
            }
        }

        // Not a module alias: try resolving a struct field via the qualifier's annotated type.
        if let Some(field_item) = resolve_field_via_var_type(
            qualifier,
            word,
            src,
            line,
            &same_file_items,
            &imports,
            project_root,
            open_buffers,
        ) {
            return Some(format_item_hover(&field_item, word_range));
        }

        // Fall back to same-file field/item lookup.
        if let Some(item) = find_best_item(&same_file_items, word, false, true) {
            return Some(format_item_hover(item, word_range));
        }
        return None;
    }

    // 3b. Qualified `alias.item` when cursor is on `alias`.
    if has_following_dot(line_text, end_byte) {
        if let Some(root) = project_root {
            for imp in &imports {
                if imp.effective_alias == word {
                    if let Some(val) =
                        build_module_hover(&imp.module_path, word_range, root, open_buffers)
                    {
                        return Some(val);
                    }
                }
            }
        }
    }

    // Direct hover on a same-file item's definition name takes precedence over imports.
    if let Some(item) = find_item_at_selection(&same_file_items, line, character) {
        return Some(format_item_hover(item, item.selection_range));
    }

    if SYNTAX_KEYWORDS.contains(&word) {
        return None;
    }

    // 4. Unqualified imported symbol (`use mod/path.{Orig as Local}` or `{Sym}`).
    if let Some(root) = project_root {
        for imp in &imports {
            for u in &imp.unqualified {
                let local_name = u.alias.as_deref().unwrap_or(&u.name);
                if local_name == word {
                    if let Some(item) =
                        resolve_module_item(&imp.module_path, &u.name, root, open_buffers)
                    {
                        return Some(format_item_hover(&item, word_range));
                    }
                }
            }
        }
    }

    // 5. Same-file definitions (functions, types, enum variants, fields, constants, validators, tests, benches).
    if let Some(item) = find_best_item(&same_file_items, word, false, false) {
        return Some(format_item_hover(item, word_range));
    }

    None
}

/// Resolve LSP `textDocument/typeDefinition` using optional upstream `aiken lsp` hover output,
/// falling back to cursor type/variable annotations, and resolving across same-file, imports,
/// project files, and dependency modules.
pub fn resolve_type_definition(
    hover_result: Option<&Value>,
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let same_file_items = parse_items(src);
    let imports = parse_imports(src);

    let mut hover_wrappers: Vec<TypeCandidate> = Vec::new();

    // 1. Extract candidate capitalized type names from upstream `hover_result`.
    if let Some(hover_val) = hover_result.filter(|v| !v.is_null()) {
        if let Some(hover_text) = extract_hover_text(hover_val) {
            let code_snippet = extract_primary_code_snippet(&hover_text);
            let (user_types, wrapper_types) = extract_type_candidates(code_snippet);
            hover_wrappers = wrapper_types;

            for candidate in &user_types {
                if let Some(loc) = resolve_type_candidate(
                    candidate,
                    file_uri,
                    &same_file_items,
                    &imports,
                    project_root,
                    open_buffers,
                ) {
                    return Some(loc);
                }
            }
        }
    }

    // 2. If `hover_result` is `None` or yielded no resolved user type, inspect identifier under cursor.
    let mut cursor_wrappers: Vec<TypeCandidate> = Vec::new();
    if !is_in_comment_or_string(src, line, character) {
        if let Some(line_text) = src.lines().nth(line as usize) {
            let line_utf16_len = byte_to_utf16_col(line_text, line_text.len());
            if character <= line_utf16_len {
                let byte_col = utf16_to_byte_col(line_text, character);
                if let Some((word, start_byte, _)) = extract_word_at(line_text, byte_col) {
                    if let Some(first_ch) = word.chars().next() {
                        if first_ch.is_ascii_uppercase() {
                            let qualifier =
                                preceding_qualifier(line_text, start_byte).map(str::to_string);
                            let candidate = TypeCandidate {
                                qualifier,
                                name: word.to_string(),
                            };
                            if !is_builtin_or_wrapper(word) {
                                if let Some(loc) = resolve_type_candidate(
                                    &candidate,
                                    file_uri,
                                    &same_file_items,
                                    &imports,
                                    project_root,
                                    open_buffers,
                                ) {
                                    return Some(loc);
                                }
                            } else {
                                cursor_wrappers.push(candidate);
                            }
                        } else if (first_ch.is_ascii_lowercase() || first_ch == '_')
                            && !SYNTAX_KEYWORDS.contains(&word)
                        {
                            let annotations =
                                find_var_type_annotations(src, &same_file_items, word, line);
                            for ty_expr in &annotations {
                                let (user_types, wrappers) = extract_type_candidates(ty_expr);
                                for candidate in &user_types {
                                    if let Some(loc) = resolve_type_candidate(
                                        candidate,
                                        file_uri,
                                        &same_file_items,
                                        &imports,
                                        project_root,
                                        open_buffers,
                                    ) {
                                        return Some(loc);
                                    }
                                }
                                cursor_wrappers.extend(wrappers);
                            }
                        }
                    }
                }
            }
        }
    }

    // Final fallback: try deprioritized wrapper types (e.g. stdlib `Dict` or `Fuzzer`) if defined in modules.
    for candidate in hover_wrappers.iter().chain(cursor_wrappers.iter()) {
        if let Some(loc) = resolve_type_candidate(
            candidate,
            file_uri,
            &same_file_items,
            &imports,
            project_root,
            open_buffers,
        ) {
            return Some(loc);
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Hover helpers
// ---------------------------------------------------------------------------

enum ImportHoverOutcome {
    NotOnImport,
    Found(Value),
    OnImportNoHover,
}

fn code_tokens(src: &str) -> Vec<LexToken> {
    lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect()
}

fn tok_range(t: &LexToken) -> Range {
    Range {
        start: Position {
            line: t.line,
            character: t.col_start,
        },
        end: Position {
            line: t.line,
            character: t.col_end,
        },
    }
}

fn pos_in_token(t: &LexToken, line: u32, character: u32) -> bool {
    t.line == line && character >= t.col_start && character <= t.col_end
}

fn find_matching_brace(tokens: &[LexToken], open_idx: usize) -> usize {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            LexKind::LBrace => depth += 1,
            LexKind::RBrace => {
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

fn find_matching_delim(
    tokens: &[LexToken],
    open_idx: usize,
    open: LexKind,
    close: LexKind,
) -> usize {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.kind == open {
            depth += 1;
        } else if tok.kind == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return idx;
            }
        }
    }
    tokens.len().saturating_sub(1)
}

fn hover_on_import(
    src: &str,
    line: u32,
    character: u32,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> ImportHoverOutcome {
    let tokens = code_tokens(src);
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident && tokens[i].text == "use" {
            let use_start_line = tokens[i].line;
            let use_kw_idx = i;
            i += 1;
            if i >= tokens.len() || tokens[i].kind != LexKind::Ident {
                continue;
            }

            let path_start_idx = i;
            let mut mod_parts = vec![tokens[i].text.clone()];
            let mut path_end_idx = i;
            let mut stmt_end_line = tokens[i].line;
            i += 1;

            while i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Slash
                && tokens[i + 1].kind == LexKind::Ident
            {
                mod_parts.push(tokens[i + 1].text.clone());
                path_end_idx = i + 1;
                stmt_end_line = tokens[i + 1].line;
                i += 2;
            }
            let module_path = mod_parts.join("/");

            // Optional `.{ A, B as C }`
            let mut brace_span: Option<(usize, usize)> = None;
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Dot
                && tokens[i + 1].kind == LexKind::LBrace
            {
                let open_b = i + 1;
                let close_b = find_matching_brace(&tokens, open_b);
                stmt_end_line = tokens[close_b].line;
                brace_span = Some((open_b, close_b));
                i = close_b + 1;
            }

            // Optional `as <alias>`
            let mut alias_tok_idx: Option<usize> = None;
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Ident
                && tokens[i].text == "as"
                && tokens[i + 1].kind == LexKind::Ident
                && tokens[i].line == stmt_end_line
            {
                alias_tok_idx = Some(i + 1);
                stmt_end_line = tokens[i + 1].line;
                i += 2;
            }

            if line < use_start_line || line > stmt_end_line {
                continue;
            }

            // Check cursor on module path (`aiken/collection/list`).
            let on_mod_path = (path_start_idx..=path_end_idx)
                .any(|idx| pos_in_token(&tokens[idx], line, character));
            if on_mod_path {
                let path_range = Range {
                    start: Position {
                        line: tokens[path_start_idx].line,
                        character: tokens[path_start_idx].col_start,
                    },
                    end: Position {
                        line: tokens[path_end_idx].line,
                        character: tokens[path_end_idx].col_end,
                    },
                };
                if let Some(root) = project_root {
                    if let Some(val) =
                        build_module_hover(&module_path, path_range, root, open_buffers)
                    {
                        return ImportHoverOutcome::Found(val);
                    }
                }
                return ImportHoverOutcome::OnImportNoHover;
            }

            // Check cursor on explicit module alias (`as <alias>`).
            if let Some(a_idx) = alias_tok_idx {
                if pos_in_token(&tokens[a_idx], line, character) {
                    if let Some(root) = project_root {
                        if let Some(val) = build_module_hover(
                            &module_path,
                            tok_range(&tokens[a_idx]),
                            root,
                            open_buffers,
                        ) {
                            return ImportHoverOutcome::Found(val);
                        }
                    }
                    return ImportHoverOutcome::OnImportNoHover;
                }
            }

            // Check cursor on unqualified import items inside `.{ ... }`.
            if let Some((open_b, close_b)) = brace_span {
                let mut k = open_b + 1;
                while k < close_b {
                    if tokens[k].kind == LexKind::Ident {
                        let orig_tok = &tokens[k];
                        let mut alias_tok: Option<&LexToken> = None;
                        let mut next = k + 1;
                        if next + 1 < close_b
                            && tokens[next].kind == LexKind::Ident
                            && tokens[next].text == "as"
                            && tokens[next + 1].kind == LexKind::Ident
                        {
                            alias_tok = Some(&tokens[next + 1]);
                            next += 2;
                        }

                        if pos_in_token(orig_tok, line, character) {
                            if let Some(root) = project_root {
                                if let Some(item) = resolve_module_item(
                                    &module_path,
                                    &orig_tok.text,
                                    root,
                                    open_buffers,
                                ) {
                                    return ImportHoverOutcome::Found(format_item_hover(
                                        &item,
                                        tok_range(orig_tok),
                                    ));
                                }
                            }
                            return ImportHoverOutcome::OnImportNoHover;
                        }

                        if let Some(at) = alias_tok {
                            if pos_in_token(at, line, character) {
                                if let Some(root) = project_root {
                                    if let Some(item) = resolve_module_item(
                                        &module_path,
                                        &orig_tok.text,
                                        root,
                                        open_buffers,
                                    ) {
                                        return ImportHoverOutcome::Found(format_item_hover(
                                            &item,
                                            tok_range(at),
                                        ));
                                    }
                                }
                                return ImportHoverOutcome::OnImportNoHover;
                            }
                        }

                        k = next;
                    } else {
                        k += 1;
                    }
                }
            }

            // Cursor is on punctuation or `use`/`as` keyword of this import statement.
            if line == use_start_line
                && (pos_in_token(&tokens[use_kw_idx], line, character)
                    || brace_span.is_some()
                    || line == stmt_end_line)
            {
                return ImportHoverOutcome::OnImportNoHover;
            }
            if brace_span.is_some() {
                return ImportHoverOutcome::OnImportNoHover;
            }
            continue;
        }
        i += 1;
    }

    ImportHoverOutcome::NotOnImport
}

fn extract_module_doc(src: &str) -> Option<String> {
    let mut doc_lines = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("////") {
            doc_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    let joined = doc_lines.join("\n").trim().to_string();
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn build_module_hover(
    mod_path: &str,
    range: Range,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let file_path = resolve_module_file(mod_path, project_root)?;
    let mod_src = read_file_or_buffer(&file_path, open_buffers)?;
    let mod_doc = extract_module_doc(&mod_src);
    let items = parse_items(&mod_src);
    let exported_count = items.iter().filter(|it| it.is_pub).count();
    let item_word = if exported_count == 1 {
        "exported item"
    } else {
        "exported items"
    };

    let value = match mod_doc {
        Some(doc) => format!("```aiken\nuse {mod_path}\n```\n\n{doc}\n\n*{exported_count} {item_word}*"),
        None => format!("```aiken\nuse {mod_path}\n```\n\n*{exported_count} {item_word}*"),
    };

    Some(json!({
        "contents": {
            "kind": "markdown",
            "value": value,
        },
        "range": range.to_json(),
    }))
}

fn format_item_hover(item: &ItemInfo, range: Range) -> Value {
    let value = match item.doc.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(doc) => format!("```aiken\n{}\n```\n\n{}", item.signature, doc),
        None => format!("```aiken\n{}\n```", item.signature),
    };
    json!({
        "contents": {
            "kind": "markdown",
            "value": value,
        },
        "range": range.to_json(),
    })
}

fn resolve_module_item(
    mod_path: &str,
    item_name: &str,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<ItemInfo> {
    let file_path = resolve_module_file(mod_path, project_root)?;
    let mod_src = read_file_or_buffer(&file_path, open_buffers)?;
    let items = parse_items(&mod_src);
    find_best_item(&items, item_name, true, false).cloned()
}

fn find_best_item<'a>(
    items: &'a [ItemInfo],
    name: &str,
    prefer_pub: bool,
    prefer_field: bool,
) -> Option<&'a ItemInfo> {
    if prefer_field {
        for item in items {
            for child in &item.children {
                if child.kind == ItemKind::Field && child.name == name {
                    return Some(child);
                }
                for grand in &child.children {
                    if grand.kind == ItemKind::Field && grand.name == name {
                        return Some(grand);
                    }
                }
            }
        }
    }

    if prefer_pub {
        if let Some(item) = items.iter().find(|it| it.is_pub && it.name == name) {
            return Some(item);
        }
        for item in items {
            if let Some(variant) = item
                .children
                .iter()
                .find(|c| c.is_pub && c.kind == ItemKind::EnumVariant && c.name == name)
            {
                return Some(variant);
            }
        }
        for item in items {
            if let Some(child) = item.children.iter().find(|c| c.is_pub && c.name == name) {
                return Some(child);
            }
        }
    }

    if let Some(item) = items.iter().find(|it| it.name == name) {
        return Some(item);
    }

    find_item_by_name(items, name)
}

fn find_item_at_selection<'a>(items: &'a [ItemInfo], line: u32, col: u32) -> Option<&'a ItemInfo> {
    for item in items {
        let sr = item.selection_range;
        if sr.start.line == line && col >= sr.start.character && col <= sr.end.character {
            return Some(item);
        }
        if let Some(child) = find_item_at_selection(&item.children, line, col) {
            return Some(child);
        }
    }
    None
}

fn preceding_qualifier(line_text: &str, word_start: usize) -> Option<&str> {
    let before = line_text[..word_start].trim_end();
    let before_dot = before.strip_suffix('.')?;
    let trimmed = before_dot.trim_end();
    if trimmed.is_empty() || trimmed.ends_with('.') {
        return None;
    }
    let (qual, _, qual_end) = extract_word_at(trimmed, trimmed.len().saturating_sub(1))?;
    if qual_end == trimmed.len() && !qual.starts_with(|c: char| c.is_ascii_digit()) {
        Some(qual)
    } else {
        None
    }
}

fn has_following_dot(line_text: &str, word_end: usize) -> bool {
    let after = line_text[word_end..].trim_start();
    after.starts_with('.') && !after.starts_with("..")
}

#[allow(clippy::too_many_arguments)]
fn resolve_field_via_var_type(
    var_name: &str,
    field_name: &str,
    src: &str,
    line: u32,
    same_file_items: &[ItemInfo],
    imports: &[ImportInfo],
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<ItemInfo> {
    let annotations = find_var_type_annotations(src, same_file_items, var_name, line);
    for ty_expr in &annotations {
        let (user_types, _) = extract_type_candidates(ty_expr);
        for candidate in &user_types {
            if let Some(type_item) = resolve_type_item_info(
                candidate,
                same_file_items,
                imports,
                project_root,
                open_buffers,
            ) {
                if let Some(field) = find_field_in_item(&type_item, field_name) {
                    return Some(field.clone());
                }
            }
        }
    }
    None
}

fn find_field_in_item<'a>(item: &'a ItemInfo, field_name: &str) -> Option<&'a ItemInfo> {
    for child in &item.children {
        if child.kind == ItemKind::Field && child.name == field_name {
            return Some(child);
        }
        if let Some(nested) = find_field_in_item(child, field_name) {
            return Some(nested);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Type definition helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TypeCandidate {
    qualifier: Option<String>,
    name: String,
}

fn is_builtin_or_wrapper(name: &str) -> bool {
    BUILTIN_OR_WRAPPER_TYPES.contains(&name)
}

fn extract_hover_text(hover_result: &Value) -> Option<String> {
    let contents = hover_result.get("contents")?;
    match contents {
        Value::String(s) => Some(s.clone()),
        Value::Object(obj) => obj.get("value").and_then(Value::as_str).map(str::to_string),
        Value::Array(arr) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|elem| match elem {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj.get("value").and_then(Value::as_str),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn extract_primary_code_snippet(markdown: &str) -> &str {
    if let Some(fence_start) = markdown.find("```") {
        let after_ticks = &markdown[fence_start + 3..];
        if let Some(newline_pos) = after_ticks.find('\n') {
            let body_start = &after_ticks[newline_pos + 1..];
            if let Some(fence_end) = body_start.find("```") {
                return body_start[..fence_end].trim();
            }
            return body_start.trim();
        }
    }
    markdown.trim()
}

/// Extract capitalized type candidates from a type expression, partitioned into
/// `(non_builtin_user_types, builtin_or_wrapper_types)` while preserving order.
fn extract_type_candidates(type_expr: &str) -> (Vec<TypeCandidate>, Vec<TypeCandidate>) {
    let tokens = code_tokens(type_expr);
    let mut user_types = Vec::new();
    let mut wrapper_types = Vec::new();
    let mut seen: HashSet<TypeCandidate> = HashSet::new();

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident {
            continue;
        }
        let Some(first) = tok.text.chars().next() else {
            continue;
        };
        if !first.is_ascii_uppercase() {
            continue;
        }

        let qualifier = if idx >= 2
            && tokens[idx - 1].kind == LexKind::Dot
            && tokens[idx - 2].kind == LexKind::Ident
            && tokens[idx - 2]
                .text
                .chars()
                .next()
                .map(|c| c.is_ascii_lowercase())
                .unwrap_or(false)
        {
            Some(tokens[idx - 2].text.clone())
        } else {
            None
        };

        let candidate = TypeCandidate {
            qualifier,
            name: tok.text.clone(),
        };
        if !seen.insert(candidate.clone()) {
            continue;
        }

        if is_builtin_or_wrapper(&candidate.name) && candidate.qualifier.is_none() {
            wrapper_types.push(candidate);
        } else {
            user_types.push(candidate);
        }
    }

    (user_types, wrapper_types)
}

fn find_var_type_annotations(
    src: &str,
    items: &[ItemInfo],
    var_name: &str,
    cursor_line: u32,
) -> Vec<String> {
    let mut result = Vec::new();
    let mut enclosing_range: Option<Range> = None;

    // 1. Check parameters of enclosing item (and enclosing validator handler).
    for item in items {
        if cursor_line >= item.range.start.line && cursor_line <= item.range.end.line {
            enclosing_range = Some(item.range);
            for child in &item.children {
                if cursor_line >= child.range.start.line && cursor_line <= child.range.end.line {
                    for p in &child.params {
                        if p.name == var_name {
                            if let Some(ty) = &p.ty {
                                result.push(ty.clone());
                            }
                        }
                    }
                }
            }
            for p in &item.params {
                if p.name == var_name {
                    if let Some(ty) = &p.ty {
                        result.push(ty.clone());
                    }
                }
            }
        }
    }

    // 2. Scan `let`, `expect`, and anonymous `fn(...)` annotations in source.
    let mut scoped_decls: Vec<(u32, String)> = Vec::new();
    let mut other_decls: Vec<(u32, String)> = Vec::new();
    let tokens = code_tokens(src);

    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident
            && (tokens[i].text == "let" || tokens[i].text == "expect")
        {
            let decl_line = tokens[i].line;
            if let Some(ty) = extract_let_or_expect_var_type(src, &tokens, i, var_name) {
                let in_scope = enclosing_range
                    .map(|r| decl_line >= r.start.line && decl_line <= r.end.line)
                    .unwrap_or(false);
                if in_scope && decl_line <= cursor_line {
                    scoped_decls.push((decl_line, ty));
                } else {
                    other_decls.push((decl_line, ty));
                }
            }
        } else if tokens[i].kind == LexKind::Ident
            && tokens[i].text == "fn"
            && i + 1 < tokens.len()
            && tokens[i + 1].kind == LexKind::LParen
        {
            let decl_line = tokens[i].line;
            let close_p = find_matching_delim(&tokens, i + 1, LexKind::LParen, LexKind::RParen);
            let params_src = &src[tokens[i + 1].byte_end..tokens[close_p].byte_start];
            if let Some(ty) = extract_param_type_from_list(params_src, var_name) {
                let in_scope = enclosing_range
                    .map(|r| decl_line >= r.start.line && decl_line <= r.end.line)
                    .unwrap_or(false);
                if in_scope && decl_line <= cursor_line {
                    scoped_decls.push((decl_line, ty));
                } else {
                    other_decls.push((decl_line, ty));
                }
            }
        }
        i += 1;
    }

    // Prefer the closest preceding declaration in the enclosing scope.
    scoped_decls.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, ty) in scoped_decls {
        if !result.contains(&ty) {
            result.push(ty);
        }
    }

    // 3. Top-level `const var_name: Type = ...`.
    for item in items {
        if item.kind == ItemKind::Constant && item.name == var_name {
            if let Some(ty) = &item.return_type {
                if !result.contains(ty) {
                    result.push(ty.clone());
                }
            }
        }
    }

    // 4. Fallback to other declarations/parameters elsewhere in the same file.
    other_decls.sort_by_key(|(l, _)| l.abs_diff(cursor_line));
    for (_, ty) in other_decls {
        if !result.contains(&ty) {
            result.push(ty);
        }
    }
    for item in items {
        for p in &item.params {
            if p.name == var_name {
                if let Some(ty) = &p.ty {
                    if !result.contains(ty) {
                        result.push(ty.clone());
                    }
                }
            }
        }
        for child in &item.children {
            for p in &child.params {
                if p.name == var_name {
                    if let Some(ty) = &p.ty {
                        if !result.contains(ty) {
                            result.push(ty.clone());
                        }
                    }
                }
            }
        }
    }

    result
}

fn extract_let_or_expect_var_type(
    src: &str,
    tokens: &[LexToken],
    kw_idx: usize,
    var_name: &str,
) -> Option<String> {
    let start_line = tokens[kw_idx].line;
    let mut depth_paren = 0usize;
    let mut depth_brace = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_angle = 0usize;
    let mut colon_idx: Option<usize> = None;
    let mut eq_idx: Option<usize> = None;

    let mut j = kw_idx + 1;
    while j < tokens.len() && tokens[j].line <= start_line + 10 {
        let tok = &tokens[j];
        let at_top =
            depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 && depth_angle == 0;

        match tok.kind {
            LexKind::LParen => depth_paren += 1,
            LexKind::RParen => depth_paren = depth_paren.saturating_sub(1),
            LexKind::LBrace => depth_brace += 1,
            LexKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            LexKind::LBracket => depth_bracket += 1,
            LexKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            LexKind::LAngle => depth_angle += 1,
            LexKind::RAngle => depth_angle = depth_angle.saturating_sub(1),
            LexKind::Colon if at_top && colon_idx.is_none() => {
                colon_idx = Some(j);
            }
            LexKind::Eq if at_top => {
                eq_idx = Some(j);
                break;
            }
            LexKind::Ident
                if at_top
                    && matches!(
                        tok.text.as_str(),
                        "let" | "expect" | "pub" | "fn" | "type" | "validator"
                    ) =>
            {
                break;
            }
            _ => {}
        }
        j += 1;
    }

    let (c_idx, e_idx) = (colon_idx?, eq_idx?);
    if c_idx >= e_idx {
        return None;
    }

    // Check if `var_name` is bound in the pattern `tokens[kw_idx + 1 .. c_idx]`.
    let mut matched = false;
    for k in (kw_idx + 1)..c_idx {
        if tokens[k].kind == LexKind::Ident && tokens[k].text == var_name {
            let prev_is_dot = k > kw_idx + 1 && tokens[k - 1].kind == LexKind::Dot;
            let next_is_colon = k + 1 < c_idx && tokens[k + 1].kind == LexKind::Colon;
            if !prev_is_dot && !next_is_colon {
                matched = true;
                break;
            }
        }
    }
    if !matched {
        return None;
    }

    let ty_raw = src[tokens[c_idx].byte_end..tokens[e_idx].byte_start].trim();
    if ty_raw.is_empty() {
        None
    } else {
        Some(ty_raw.to_string())
    }
}

fn extract_param_type_from_list(params_src: &str, var_name: &str) -> Option<String> {
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut depth_brace = 0i32;
    let mut depth_bracket = 0i32;
    let mut start = 0usize;

    let mut segments = Vec::new();
    for (idx, ch) in params_src.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            '{' => depth_brace += 1,
            '}' => depth_brace = (depth_brace - 1).max(0),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = (depth_bracket - 1).max(0),
            ',' if depth_angle == 0
                && depth_paren == 0
                && depth_brace == 0
                && depth_bracket == 0 =>
            {
                segments.push(&params_src[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < params_src.len() {
        segments.push(&params_src[start..]);
    }

    for seg in segments {
        let trimmed = seg.trim();
        let main = trimmed.split(" via ").next().unwrap_or(trimmed).trim();
        if let Some((lhs, rhs)) = main.split_once(':') {
            let name = lhs.trim().split_whitespace().next().unwrap_or("");
            if name == var_name {
                let ty = rhs.trim();
                if !ty.is_empty() {
                    return Some(ty.to_string());
                }
            }
        }
    }
    None
}

fn is_type_item(item: &ItemInfo) -> bool {
    matches!(
        item.kind,
        ItemKind::Struct | ItemKind::Enum | ItemKind::TypeAlias
    )
}

fn find_type_item_in_list<'a>(
    items: &'a [ItemInfo],
    name: &str,
    require_pub: bool,
) -> Option<&'a ItemInfo> {
    items
        .iter()
        .find(|it| is_type_item(it) && it.name == name && (!require_pub || it.is_pub))
}

fn find_enum_for_variant<'a>(
    items: &'a [ItemInfo],
    variant_name: &str,
    require_pub: bool,
) -> Option<&'a ItemInfo> {
    items.iter().find(|it| {
        it.kind == ItemKind::Enum
            && (!require_pub || (it.is_pub && !it.is_opaque))
            && it
                .children
                .iter()
                .any(|c| c.kind == ItemKind::EnumVariant && c.name == variant_name)
    })
}

fn location_json(uri: &str, range: Range) -> Value {
    json!({
        "uri": normalize_file_uri(uri),
        "range": range.to_json(),
    })
}

fn resolve_type_candidate(
    candidate: &TypeCandidate,
    file_uri: &str,
    same_file_items: &[ItemInfo],
    imports: &[ImportInfo],
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let type_name = &candidate.name;

    // If explicitly qualified (e.g. `tx.Transaction`), check that imported module first.
    if let (Some(qual), Some(root)) = (&candidate.qualifier, project_root) {
        for imp in imports {
            if imp.effective_alias == *qual {
                if let Some(loc) =
                    find_type_location_in_module(&imp.module_path, type_name, true, root, open_buffers)
                {
                    return Some(loc);
                }
            }
        }
    }

    // (a) Same file (`parse_items(src)`)
    if let Some(item) = find_type_item_in_list(same_file_items, type_name, false) {
        return Some(location_json(file_uri, item.selection_range));
    }

    let root = project_root?;
    let mut visited_files: HashSet<PathBuf> = HashSet::new();

    // (b) Unqualified imports (`parse_imports(src)`)
    for imp in imports {
        for u in &imp.unqualified {
            let local_name = u.alias.as_deref().unwrap_or(&u.name);
            if local_name == type_name {
                if let Some(path) = resolve_module_file(&imp.module_path, root) {
                    if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
                        let mod_items = parse_items(&mod_src);
                        if let Some(item) = find_type_item_in_list(&mod_items, &u.name, false)
                            .or_else(|| find_enum_for_variant(&mod_items, &u.name, false))
                        {
                            if let Some(uri) = path_to_uri(&path) {
                                return Some(location_json(&uri, item.selection_range));
                            }
                        }
                    }
                    visited_files.insert(path);
                }
            }
        }
    }

    // (c) All imported modules (`parse_imports(src)`) -> check their `pub` type items.
    for imp in imports {
        if let Some(path) = resolve_module_file(&imp.module_path, root) {
            if !visited_files.insert(path.clone()) {
                continue;
            }
            if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
                if !mod_src.contains(type_name.as_str()) {
                    continue;
                }
                let mod_items = parse_items(&mod_src);
                if let Some(item) = find_type_item_in_list(&mod_items, type_name, true) {
                    if let Some(uri) = path_to_uri(&path) {
                        return Some(location_json(&uri, item.selection_range));
                    }
                }
            }
        }
    }

    // (d) Project files (`list_project_files`) and dependency modules (`list_importable_modules`).
    for path in list_project_files(root) {
        if !visited_files.insert(path.clone()) {
            continue;
        }
        if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
            if !mod_src.contains(type_name.as_str()) {
                continue;
            }
            let mod_items = parse_items(&mod_src);
            if let Some(item) = find_type_item_in_list(&mod_items, type_name, true) {
                if let Some(uri) = path_to_uri(&path) {
                    return Some(location_json(&uri, item.selection_range));
                }
            }
        }
    }

    for (_, path) in list_importable_modules(root) {
        if !visited_files.insert(path.clone()) {
            continue;
        }
        if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
            if !mod_src.contains(type_name.as_str()) {
                continue;
            }
            let mod_items = parse_items(&mod_src);
            if let Some(item) = find_type_item_in_list(&mod_items, type_name, true) {
                if let Some(uri) = path_to_uri(&path) {
                    return Some(location_json(&uri, item.selection_range));
                }
            }
        }
    }

    // Secondary same-file check: if `type_name` is an enum variant constructor in the current file,
    // jump to its owning Enum type definition.
    if let Some(parent_enum) = find_enum_for_variant(same_file_items, type_name, false) {
        return Some(location_json(file_uri, parent_enum.selection_range));
    }

    None
}

fn find_type_location_in_module(
    mod_path: &str,
    type_name: &str,
    require_pub: bool,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let path = resolve_module_file(mod_path, project_root)?;
    let mod_src = read_file_or_buffer(&path, open_buffers)?;
    let mod_items = parse_items(&mod_src);
    let item = find_type_item_in_list(&mod_items, type_name, require_pub)
        .or_else(|| find_enum_for_variant(&mod_items, type_name, require_pub))?;
    let uri = path_to_uri(&path)?;
    Some(location_json(&uri, item.selection_range))
}

/// Resolve a `TypeCandidate` to its `ItemInfo` (used for resolving struct fields on variables).
fn resolve_type_item_info(
    candidate: &TypeCandidate,
    same_file_items: &[ItemInfo],
    imports: &[ImportInfo],
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<ItemInfo> {
    let type_name = &candidate.name;

    if let (Some(qual), Some(root)) = (&candidate.qualifier, project_root) {
        for imp in imports {
            if imp.effective_alias == *qual {
                if let Some(path) = resolve_module_file(&imp.module_path, root) {
                    if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
                        let mod_items = parse_items(&mod_src);
                        if let Some(it) = find_type_item_in_list(&mod_items, type_name, true) {
                            return Some(it.clone());
                        }
                    }
                }
            }
        }
    }

    if let Some(it) = find_type_item_in_list(same_file_items, type_name, false) {
        return Some(it.clone());
    }

    let root = project_root?;
    for imp in imports {
        for u in &imp.unqualified {
            let local_name = u.alias.as_deref().unwrap_or(&u.name);
            if local_name == type_name {
                if let Some(path) = resolve_module_file(&imp.module_path, root) {
                    if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
                        let mod_items = parse_items(&mod_src);
                        if let Some(it) = find_type_item_in_list(&mod_items, &u.name, false) {
                            return Some(it.clone());
                        }
                    }
                }
            }
        }
    }

    for imp in imports {
        if let Some(path) = resolve_module_file(&imp.module_path, root) {
            if let Some(mod_src) = read_file_or_buffer(&path, open_buffers) {
                if mod_src.contains(type_name.as_str()) {
                    let mod_items = parse_items(&mod_src);
                    if let Some(it) = find_type_item_in_list(&mod_items, type_name, true) {
                        return Some(it.clone());
                    }
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempProject {
        root: PathBuf,
    }

    impl TempProject {
        fn new(tag: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir().join(format!(
                "aiken_hover_ext_test_{tag}_{}_{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("lib")).unwrap();
            fs::create_dir_all(root.join("validators")).unwrap();
            fs::write(root.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
            Self { root }
        }

        fn write_file(&self, rel: &str, content: &str) -> PathBuf {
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

    fn hover_value(hover: &Value) -> &str {
        hover["contents"]["value"].as_str().unwrap()
    }

    #[test]
    fn fallback_hover_skips_comments_and_strings() {
        let src = r#"
// Datum in a comment
pub type Datum {
  owner: ByteArray,
}
pub const label = "Datum"
"#;
        let buffers = HashMap::new();
        // Line 1: `// Datum in a comment` -> cursor on `Datum`
        assert!(fallback_hover(src, 1, 5, None, &buffers).is_none());
        // Line 5: `pub const label = "Datum"` -> cursor inside `"Datum"`
        assert!(fallback_hover(src, 5, 21, None, &buffers).is_none());
    }

    #[test]
    fn fallback_hover_on_use_module_path_and_items() {
        let proj = TempProject::new("use_imports");
        proj.write_file(
            "lib/my/types.ak",
            r#"//// Core protocol types.
//// Used across validators.

/// The on-chain escrow datum.
pub type Datum {
  owner: ByteArray,
  amount: Int,
}

/// Public helper function.
pub fn is_valid(d: Datum) -> Bool {
  d.amount > 0
}

fn private_helper() -> Int {
  1
}
"#,
        );

        let src = r#"use my/types as t
use my/types.{
  Datum,
  is_valid as check_valid,
}

pub fn run(d: Datum) -> Bool {
  t.is_valid(d) && check_valid(d)
}
"#;
        let buffers = HashMap::new();

        // 1. Hover on `use my/types` module path
        let mod_hover = fallback_hover(src, 0, 8, Some(&proj.root), &buffers)
            .expect("expected module hover");
        assert_eq!(mod_hover["contents"]["kind"], "markdown");
        let val = hover_value(&mod_hover);
        assert!(val.contains("my/types"), "got: {val}");
        assert!(val.contains("Core protocol types."), "got: {val}");
        assert!(val.contains("2 exported items"), "got: {val}");
        assert_eq!(mod_hover["range"]["start"]["character"], 4);
        assert_eq!(mod_hover["range"]["end"]["character"], 12);

        // 1b. Hover on explicit module alias `t` in `use my/types as t`
        let alias_hover = fallback_hover(src, 0, 16, Some(&proj.root), &buffers)
            .expect("expected alias module hover");
        assert!(hover_value(&alias_hover).contains("Core protocol types."));

        // 2. Hover on `Datum` inside multi-line `use my/types.{ Datum, ... }`
        let item_hover = fallback_hover(src, 2, 4, Some(&proj.root), &buffers)
            .expect("expected unqualified import item hover");
        let val = hover_value(&item_hover);
        assert!(val.contains("```aiken\npub type Datum"), "got: {val}");
        assert!(val.contains("The on-chain escrow datum."), "got: {val}");

        // 2b. Hover on alias `check_valid` inside `is_valid as check_valid`
        let alias_item_hover = fallback_hover(src, 3, 18, Some(&proj.root), &buffers)
            .expect("expected aliased import item hover");
        let val = hover_value(&alias_item_hover);
        assert!(
            val.contains("pub fn is_valid(d: Datum) -> Bool"),
            "got: {val}"
        );
        assert!(val.contains("Public helper function."), "got: {val}");

        // 3. Hover on qualified call `t.is_valid`
        let qual_hover = fallback_hover(src, 7, 6, Some(&proj.root), &buffers)
            .expect("expected qualified hover");
        let val = hover_value(&qual_hover);
        assert!(
            val.contains("pub fn is_valid(d: Datum) -> Bool"),
            "got: {val}"
        );
        assert!(val.contains("Public helper function."), "got: {val}");

        // 4. Hover on unqualified imported type annotation `Datum` in `fn run(d: Datum)`
        let ty_ann_hover = fallback_hover(src, 6, 15, Some(&proj.root), &buffers)
            .expect("expected type annotation hover");
        assert!(hover_value(&ty_ann_hover).contains("pub type Datum"));
        assert!(hover_value(&ty_ann_hover).contains("The on-chain escrow datum."));

        // 4b. Hover on unqualified aliased symbol `check_valid(d)`
        let unqual_alias_hover = fallback_hover(src, 7, 22, Some(&proj.root), &buffers)
            .expect("expected unqualified aliased symbol hover");
        assert!(hover_value(&unqual_alias_hover).contains("pub fn is_valid"));
    }

    #[test]
    fn fallback_hover_same_file_items_and_docs() {
        let src = r#"/// Escrow state datum.
pub type Datum {
  /// Owner verification key hash.
  owner: ByteArray,
  amount: Int,
}

/// Allowed validator actions.
pub type Action {
  /// Claim funds.
  Claim
  Cancel(Int)
}

/// Minimum lovelace amount.
pub const min_lovelace: Int = 2_000_000

/// Computes the doubled amount.
pub fn double(d: Datum) -> Int {
  let _ = Claim
  let _ = d.owner
  d.amount * 2 + min_lovelace
}
"#;
        let buffers = HashMap::new();

        // Hover on `Datum` in type annotation `d: Datum` (line 18)
        let h_datum = fallback_hover(src, 18, 18, None, &buffers).unwrap();
        assert!(hover_value(&h_datum).contains("pub type Datum"));
        assert!(hover_value(&h_datum).contains("Escrow state datum."));

        // Hover on `Claim` enum variant usage (line 19)
        let h_variant = fallback_hover(src, 19, 12, None, &buffers).unwrap();
        assert!(hover_value(&h_variant).contains("Claim"));
        assert!(hover_value(&h_variant).contains("Claim funds."));

        // Hover on `owner` in `d.owner` (line 20)
        let h_field = fallback_hover(src, 20, 14, None, &buffers).unwrap();
        assert!(hover_value(&h_field).contains("owner: ByteArray"));
        assert!(hover_value(&h_field).contains("Owner verification key hash."));

        // Hover on `min_lovelace` constant usage (line 21)
        let h_const = fallback_hover(src, 21, 20, None, &buffers).unwrap();
        assert!(hover_value(&h_const).contains("pub const min_lovelace: Int = 2_000_000"));
        assert!(hover_value(&h_const).contains("Minimum lovelace amount."));
    }

    #[test]
    fn fallback_hover_validator_test_and_bench_items() {
        let src = r#"/// Main escrow validator.
validator escrow(owner: ByteArray) {
  /// Spend handler doc.
  spend(datum: Option<ByteArray>, _r: Data, _utxo: Data, _tx: Data) {
    True
  }
}

/// Smoke test for escrow.
test escrow_smoke() {
  True
}

/// Throughput benchmark.
bench escrow_bench(n via fuzz.int()) {
  n == n
}
"#;
        let buffers = HashMap::new();

        let h_val = fallback_hover(src, 1, 12, None, &buffers).unwrap();
        assert!(hover_value(&h_val).contains("validator escrow(owner: ByteArray)"));
        assert!(hover_value(&h_val).contains("Main escrow validator."));

        let h_handler = fallback_hover(src, 3, 4, None, &buffers).unwrap();
        assert!(hover_value(&h_handler).contains("spend("));
        assert!(hover_value(&h_handler).contains("Spend handler doc."));

        let h_test = fallback_hover(src, 9, 8, None, &buffers).unwrap();
        assert!(hover_value(&h_test).contains("test escrow_smoke()"));
        assert!(hover_value(&h_test).contains("Smoke test for escrow."));

        let h_bench = fallback_hover(src, 14, 9, None, &buffers).unwrap();
        assert!(hover_value(&h_bench).contains("bench escrow_bench"));
        assert!(hover_value(&h_bench).contains("Throughput benchmark."));
    }

    #[test]
    fn fallback_hover_works_with_dependency_packages_and_open_buffers() {
        let proj = TempProject::new("deps_and_buffers");
        let dep_path = proj.write_file(
            "build/packages/aiken-lang-stdlib/lib/aiken/collection/list.ak",
            r#"//// List utilities.

/// Map over a list.
pub fn map(self: List<a>, with: fn(a) -> b) -> List<b> {
  todo
}
"#,
        );

        let src = r#"use aiken/collection/list

pub fn demo(xs: List<Int>) {
  list.map(xs, fn(x) { x + 1 })
}
"#;

        // First test from disk
        let mut buffers = HashMap::new();
        let h = fallback_hover(src, 3, 8, Some(&proj.root), &buffers).unwrap();
        assert!(hover_value(&h).contains("Map over a list."));

        // Override via open_buffers
        let dep_uri = path_to_uri(&dep_path).unwrap();
        buffers.insert(
            dep_uri,
            r#"//// Updated in-memory docs.

/// Updated map doc.
pub fn map(self: List<a>, with: fn(a) -> b) -> List<b> {
  todo
}
"#
            .to_string(),
        );
        let h2 = fallback_hover(src, 3, 8, Some(&proj.root), &buffers).unwrap();
        assert!(hover_value(&h2).contains("Updated map doc."));
    }

    #[test]
    fn resolve_type_definition_from_hover_option_and_fn_types() {
        let proj = TempProject::new("typedef_hover");
        let types_path = proj.write_file(
            "lib/my/types.ak",
            r#"pub type Datum {
  owner: ByteArray,
}

pub type Redeemer {
  Spend
  Refund
}
"#,
        );
        let val_path = proj.write_file(
            "validators/escrow.ak",
            r#"use my/types.{Datum}

pub fn check(d: Option<Datum>) -> Bool {
  True
}
"#,
        );
        let src = fs::read_to_string(&val_path).unwrap();
        let file_uri = path_to_uri(&val_path).unwrap();
        let types_uri = path_to_uri(&types_path).unwrap();
        let buffers = HashMap::new();

        // 1. Hover result as MarkupContent object with `Option<Datum>`
        let hover_option = json!({
            "contents": {
                "kind": "markdown",
                "value": "```aiken\nOption<Datum>\n```"
            }
        });
        let loc = resolve_type_definition(
            Some(&hover_option),
            &src,
            2,
            13,
            &file_uri,
            Some(&proj.root),
            &buffers,
        )
        .expect("should resolve Datum from Option<Datum>");
        assert_eq!(loc["uri"], types_uri);
        assert_eq!(loc["range"]["start"]["line"], 0);
        assert_eq!(loc["range"]["start"]["character"], 9);

        // 2. Hover result as raw string with `fn(Datum) -> Bool`
        let hover_fn = json!({
            "contents": "```aiken\nfn(Datum) -> Bool\n```"
        });
        let loc2 = resolve_type_definition(
            Some(&hover_fn),
            &src,
            2,
            8,
            &file_uri,
            Some(&proj.root),
            &buffers,
        )
        .expect("should resolve Datum from fn(Datum) -> Bool");
        assert_eq!(loc2["uri"], types_uri);
        assert_eq!(loc2["range"]["start"]["line"], 0);

        // 3. Hover result with `Redeemer` (imported module, not unqualified -> priority (c))
        let hover_red = json!({
            "contents": {
                "kind": "markdown",
                "value": "```aiken\nList<Redeemer>\n```"
            }
        });
        let loc3 = resolve_type_definition(
            Some(&hover_red),
            &src,
            2,
            8,
            &file_uri,
            Some(&proj.root),
            &buffers,
        )
        .expect("should resolve Redeemer from imported module");
        assert_eq!(loc3["uri"], types_uri);
        assert_eq!(loc3["range"]["start"]["line"], 4);

        // 4. Builtin-only hover `Int` with no user type annotation returns None
        let hover_int = json!({
            "contents": "```aiken\nInt\n```"
        });
        assert!(resolve_type_definition(
            Some(&hover_int),
            "pub fn f(x: Int) -> Int { x }",
            0,
            26,
            &file_uri,
            Some(&proj.root),
            &buffers,
        )
        .is_none());
    }

    #[test]
    fn resolve_type_definition_from_cursor_annotations_and_variables() {
        let proj = TempProject::new("typedef_cursor");
        let dep_path = proj.write_file(
            "build/packages/cardano-stdlib/lib/cardano/transaction.ak",
            r#"pub type Transaction {
  inputs: List<ByteArray>,
}
"#,
        );
        let extra_path = proj.write_file(
            "lib/my/extra.ak",
            r#"pub type AssetTag = ByteArray
"#,
        );
        let src = r#"use cardano/transaction.{Transaction as Tx}

pub type LocalDatum {
  owner: ByteArray,
}

pub fn handle(datum: Option<LocalDatum>, tx: Tx) -> Bool {
  expect tag: AssetTag = #"aa"
  let _ = datum
  let _ = tx
  let _ = tag
  True
}
"#;
        let file_uri = "file:///tmp/virtual/validators/main.ak";
        let dep_uri = path_to_uri(&dep_path).unwrap();
        let extra_uri = path_to_uri(&extra_path).unwrap();
        let buffers = HashMap::new();

        // Direct hover on capitalized type annotation `LocalDatum` (same file, priority a)
        let loc_same =
            resolve_type_definition(None, src, 6, 30, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve LocalDatum");
        assert_eq!(loc_same["uri"], file_uri);
        assert_eq!(loc_same["range"]["start"]["line"], 2);

        // Lowercase parameter `datum` on line 8 (`let _ = datum`) -> `Option<LocalDatum>` -> `LocalDatum`
        let loc_param =
            resolve_type_definition(None, src, 8, 12, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve datum param type");
        assert_eq!(loc_param["uri"], file_uri);
        assert_eq!(loc_param["range"]["start"]["line"], 2);

        // Lowercase parameter `tx` on line 9 (`let _ = tx`) -> aliased unqualified import `Tx` -> `Transaction` in dep
        let loc_tx =
            resolve_type_definition(None, src, 9, 11, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve aliased import Tx -> Transaction");
        assert_eq!(loc_tx["uri"], dep_uri);
        assert_eq!(loc_tx["range"]["start"]["line"], 0);

        // Lowercase `expect` variable `tag` on line 10 (`let _ = tag`) -> `AssetTag` type alias in project files (priority d)
        let loc_alias =
            resolve_type_definition(None, src, 10, 11, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve AssetTag from project files");
        assert_eq!(loc_alias["uri"], extra_uri);
        assert_eq!(loc_alias["range"]["start"]["line"], 0);
    }

    #[test]
    fn resolve_type_definition_respects_priority_order() {
        let proj = TempProject::new("typedef_priority");
        let imported_path = proj.write_file(
            "lib/my/imported.ak",
            "pub type Shared {\n  from_import: Int,\n}\n",
        );
        let _other_path = proj.write_file(
            "lib/my/other.ak",
            "pub type Shared {\n  from_other: Int,\n}\n",
        );
        let buffers = HashMap::new();

        // Same file beats imported module
        let src_same = "use my/imported.{Shared}\npub type Shared { local: Int }\npub fn f(x: Shared) { x }\n";
        let same_uri = "file:///tmp/same.ak";
        let loc_same =
            resolve_type_definition(None, src_same, 2, 14, same_uri, Some(&proj.root), &buffers)
                .unwrap();
        assert_eq!(loc_same["uri"], same_uri);

        // Imported module beats unimported project file
        let src_imp = "use my/imported\npub fn f(x: Shared) { x }\n";
        let loc_imp =
            resolve_type_definition(None, src_imp, 1, 14, same_uri, Some(&proj.root), &buffers)
                .unwrap();
        assert_eq!(loc_imp["uri"], path_to_uri(&imported_path).unwrap());
    }

    #[test]
    fn resolve_type_definition_destructured_expect_validator_and_dep_fallback() {
        let proj = TempProject::new("typedef_destruct_dep");
        let dep_path = proj.write_file(
            "build/packages/cardano-stdlib/lib/cardano/assets.ak",
            "pub type PolicyId = ByteArray\n",
        );
        let src = r#"pub type Datum {
  owner: ByteArray,
}

validator vault(policy: PolicyId) {
  spend(raw: Option<Datum>, _r: Data, _u: Data, _tx: Data) {
    expect Some(d): Option<Datum> = raw
    let _ = policy
    d.owner != #""
  }
}
"#;
        let file_uri = "file:///tmp/virtual/validators/vault.ak";
        let dep_uri = path_to_uri(&dep_path).unwrap();
        let buffers = HashMap::new();

        // `d` bound via `expect Some(d): Option<Datum> = raw` (cursor on `d` at line 8, col 4)
        let loc_d =
            resolve_type_definition(None, src, 8, 4, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve destructured expect variable d -> Datum");
        assert_eq!(loc_d["uri"], file_uri);
        assert_eq!(loc_d["range"]["start"]["line"], 0);

        // `policy` validator param referencing unimported dependency type `PolicyId` (line 7, col 14)
        let loc_policy =
            resolve_type_definition(None, src, 7, 14, file_uri, Some(&proj.root), &buffers)
                .expect("should resolve unimported dependency PolicyId");
        assert_eq!(loc_policy["uri"], dep_uri);
        assert_eq!(loc_policy["range"]["start"]["line"], 0);
    }
}
