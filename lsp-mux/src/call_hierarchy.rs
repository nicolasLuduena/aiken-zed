use crate::index::{
    extract_word_at, find_item_by_name, is_in_comment_or_string, lex, list_project_files,
    parse_imports, parse_items, read_file_or_buffer, resolve_module_file, utf16_to_byte_col,
    ItemInfo, ItemKind, LexKind, LexToken,
};
use crate::project::{is_inside_build_packages, normalize_file_uri, path_to_uri, uri_to_path};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const SYMBOL_KIND_CLASS: u32 = 5;
const SYMBOL_KIND_METHOD: u32 = 6;
const SYMBOL_KIND_FUNCTION: u32 = 12;

fn is_callable(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::Function
            | ItemKind::Test
            | ItemKind::Bench
            | ItemKind::Validator
            | ItemKind::ValidatorHandler
    )
}

fn callable_symbol_kind(kind: ItemKind) -> u32 {
    match kind {
        ItemKind::Function | ItemKind::Test | ItemKind::Bench => SYMBOL_KIND_FUNCTION,
        ItemKind::Validator => SYMBOL_KIND_CLASS,
        ItemKind::ValidatorHandler => SYMBOL_KIND_METHOD,
        _ => SYMBOL_KIND_FUNCTION,
    }
}

fn callable_kind_tag(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Function => "function",
        ItemKind::Test => "test",
        ItemKind::Bench => "bench",
        ItemKind::Validator => "validator",
        ItemKind::ValidatorHandler => "validator_handler",
        _ => "function",
    }
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "use"
            | "pub"
            | "opaque"
            | "type"
            | "fn"
            | "validator"
            | "test"
            | "bench"
            | "const"
            | "let"
            | "expect"
            | "when"
            | "is"
            | "if"
            | "else"
            | "trace"
            | "fail"
            | "error"
            | "todo"
            | "as"
            | "via"
            | "and"
            | "or"
            | "once"
    )
}

fn is_lowercase_ident(name: &str) -> bool {
    name.chars()
        .next()
        .map(|c| c.is_ascii_lowercase() || c == '_')
        .unwrap_or(false)
}

fn pos_tuple(p: Position) -> (u32, u32) {
    (p.line, p.character)
}

fn range_key(r: Range) -> (u32, u32, u32, u32) {
    (r.start.line, r.start.character, r.end.line, r.end.character)
}

fn range_eq(a: Range, b: Range) -> bool {
    range_key(a) == range_key(b)
}

fn pos_in_range(line: u32, col: u32, range: Range) -> bool {
    let p = (line, col);
    p >= pos_tuple(range.start) && p <= pos_tuple(range.end)
}

fn tok_range(tok: &LexToken) -> Range {
    Range {
        start: Position {
            line: tok.line,
            character: tok.col_start,
        },
        end: Position {
            line: tok.line,
            character: tok.col_end,
        },
    }
}

fn code_tokens(src: &str) -> Vec<LexToken> {
    lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect()
}

fn find_ident_token_at(tokens: &[LexToken], line: u32, character: u32) -> Option<usize> {
    tokens.iter().position(|tok| {
        tok.kind == LexKind::Ident
            && tok.line == line
            && character >= tok.col_start
            && character <= tok.col_end
    })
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

fn canonical_path_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn module_path_for_file(file_path: &Path, project_root: Option<&Path>) -> String {
    let canon_file = canonical_path_or_self(file_path);

    if let Some(root) = project_root {
        let canon_root = canonical_path_or_self(root);
        for subdir in ["lib", "validators"] {
            let base = canon_root.join(subdir);
            if let Ok(rel) = canon_file.strip_prefix(&base) {
                let s = rel.to_string_lossy().replace('\\', "/");
                if let Some(mod_path) = s.strip_suffix(".ak") {
                    return mod_path.to_string();
                }
            }
        }

        let packages_dir = canon_root.join("build").join("packages");
        if let Ok(rel) = canon_file.strip_prefix(&packages_dir) {
            let mut comps = rel.components();
            if comps.next().is_some() {
                if let Some(lib_comp) = comps.next() {
                    if lib_comp.as_os_str() == "lib" {
                        let rest: PathBuf = comps.collect();
                        let s = rest.to_string_lossy().replace('\\', "/");
                        if let Some(mod_path) = s.strip_suffix(".ak") {
                            return mod_path.to_string();
                        }
                    }
                }
            }
        }
    }

    if is_inside_build_packages(&canon_file) {
        let comps: Vec<String> = canon_file
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        for w in 0..comps.len() {
            if comps[w] == "build"
                && comps.get(w + 1).map(String::as_str) == Some("packages")
                && comps.get(w + 3).map(String::as_str) == Some("lib")
                && w + 4 < comps.len()
            {
                let joined = comps[w + 4..].join("/");
                if let Some(mod_path) = joined.strip_suffix(".ak") {
                    return mod_path.to_string();
                }
            }
        }
    }

    let comps: Vec<String> = canon_file
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if let Some(idx) = comps.iter().rposition(|c| c == "lib" || c == "validators") {
        if idx + 1 < comps.len() {
            let joined = comps[idx + 1..].join("/");
            if let Some(mod_path) = joined.strip_suffix(".ak") {
                return mod_path.to_string();
            }
        }
    }

    canon_file
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn module_path_for_uri(uri: &str, project_root: Option<&Path>) -> String {
    if let Some(path) = uri_to_path(uri) {
        return module_path_for_file(&path, project_root);
    }
    String::new()
}

fn read_uri_or_buffer(uri: &str, open_buffers: &HashMap<String, String>) -> Option<String> {
    let norm = normalize_file_uri(uri);
    if let Some(buf) = open_buffers.get(&norm) {
        return Some(buf.clone());
    }
    if let Some(buf) = open_buffers.get(uri) {
        return Some(buf.clone());
    }
    let path = uri_to_path(&norm)?;
    read_file_or_buffer(&path, open_buffers)
}

fn build_call_hierarchy_item(
    item: &ItemInfo,
    uri: &str,
    module_path: &str,
    parent_validator: Option<&str>,
) -> Value {
    let norm_uri = normalize_file_uri(uri);
    let detail = parent_validator.unwrap_or(module_path);
    json!({
        "name": item.name,
        "kind": callable_symbol_kind(item.kind),
        "detail": detail,
        "uri": norm_uri,
        "range": item.range.to_json(),
        "selectionRange": item.selection_range.to_json(),
        "data": {
            "modulePath": module_path,
            "isPub": item.is_pub,
            "kind": callable_kind_tag(item.kind),
        }
    })
}

fn parse_range(val: &Value) -> Option<Range> {
    let start = val.get("start")?;
    let end = val.get("end")?;
    Some(Range {
        start: Position {
            line: start.get("line")?.as_u64()? as u32,
            character: start.get("character")?.as_u64()? as u32,
        },
        end: Position {
            line: end.get("line")?.as_u64()? as u32,
            character: end.get("character")?.as_u64()? as u32,
        },
    })
}

#[derive(Debug, Clone)]
struct UseSpan {
    module_path: String,
    start_tok: usize,
    end_tok: usize,
    /// `(orig_tok_idx, alias_tok_idx_opt)` for each item inside `.{ ... }`.
    unqualified: Vec<(usize, Option<usize>)>,
}

fn parse_use_spans(tokens: &[LexToken]) -> (Vec<UseSpan>, Vec<bool>) {
    let mut spans = Vec::new();
    let mut in_use = vec![false; tokens.len()];
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident && tokens[i].text == "use" {
            let start_tok = i;
            i += 1;
            if i >= tokens.len() || tokens[i].kind != LexKind::Ident {
                continue;
            }

            let mut mod_parts = vec![tokens[i].text.clone()];
            let mut line_end = tokens[i].line;
            i += 1;

            while i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Slash
                && tokens[i + 1].kind == LexKind::Ident
            {
                mod_parts.push(tokens[i + 1].text.clone());
                line_end = tokens[i + 1].line;
                i += 2;
            }

            let module_path = mod_parts.join("/");
            let mut unqualified = Vec::new();

            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Dot
                && tokens[i + 1].kind == LexKind::LBrace
            {
                let close_b = find_matching_delim(tokens, i + 1, LexKind::LBrace, LexKind::RBrace);
                line_end = tokens[close_b].line;
                let mut k = i + 2;
                while k < close_b {
                    if tokens[k].kind == LexKind::Ident {
                        let orig_idx = k;
                        let mut alias_idx = None;
                        let mut next = k + 1;
                        if next + 1 < close_b
                            && tokens[next].kind == LexKind::Ident
                            && tokens[next].text == "as"
                            && tokens[next + 1].kind == LexKind::Ident
                        {
                            alias_idx = Some(next + 1);
                            next += 2;
                        }
                        unqualified.push((orig_idx, alias_idx));
                        k = next;
                    } else {
                        k += 1;
                    }
                }
                i = close_b + 1;
            }

            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Ident
                && tokens[i].text == "as"
                && tokens[i + 1].kind == LexKind::Ident
                && tokens[i].line == line_end
            {
                i += 2;
            }

            let end_tok = i;
            for flag in &mut in_use[start_tok..end_tok] {
                *flag = true;
            }
            spans.push(UseSpan {
                module_path,
                start_tok,
                end_tok,
                unqualified,
            });
            continue;
        }
        i += 1;
    }

    (spans, in_use)
}

fn find_item_at_cursor<'a>(
    items: &'a [ItemInfo],
    line: u32,
    character: u32,
    parent_validator: Option<&'a ItemInfo>,
) -> Option<(&'a ItemInfo, Option<&'a ItemInfo>)> {
    for item in items {
        if pos_in_range(line, character, item.selection_range) {
            return Some((item, parent_validator));
        }
        let next_parent = if item.kind == ItemKind::Validator {
            Some(item)
        } else {
            parent_validator
        };
        if let Some(found) = find_item_at_cursor(&item.children, line, character, next_parent) {
            return Some(found);
        }
    }
    None
}

fn find_callable_in_items<'a>(
    items: &'a [ItemInfo],
    name: &str,
) -> Option<(&'a ItemInfo, Option<&'a ItemInfo>)> {
    // Check top-level callables first so struct fields/variants never shadow functions.
    for item in items {
        if is_callable(item.kind) && item.name == name {
            return Some((item, None));
        }
    }
    // Check nested callables inside validators (handlers or nested helper functions).
    for item in items {
        if item.kind == ItemKind::Validator {
            if let Some(child) = find_item_by_name(&item.children, name) {
                if is_callable(child.kind) {
                    return Some((child, Some(item)));
                }
            }
        }
    }
    None
}

fn find_callable_by_selection<'a>(
    items: &'a [ItemInfo],
    sel_range: Range,
    parent_validator: Option<&'a ItemInfo>,
) -> Option<(&'a ItemInfo, Option<&'a ItemInfo>)> {
    for item in items {
        if is_callable(item.kind) && range_eq(item.selection_range, sel_range) {
            return Some((item, parent_validator));
        }
        let next_parent = if item.kind == ItemKind::Validator {
            Some(item)
        } else {
            parent_validator
        };
        if let Some(found) = find_callable_by_selection(&item.children, sel_range, next_parent) {
            return Some(found);
        }
    }
    None
}

fn find_enclosing_validator<'a>(items: &'a [ItemInfo], line: u32, col: u32) -> Option<&'a ItemInfo> {
    items
        .iter()
        .find(|item| item.kind == ItemKind::Validator && pos_in_range(line, col, item.range))
}

fn is_shadowed_by_enclosing_param(items: &[ItemInfo], line: u32, col: u32, name: &str) -> bool {
    for item in items {
        if !pos_in_range(line, col, item.range) {
            continue;
        }
        if item.kind == ItemKind::Validator {
            if item.params.iter().any(|p| p.name == name) {
                return true;
            }
            for child in &item.children {
                if pos_in_range(line, col, child.range)
                    && child.params.iter().any(|p| p.name == name)
                {
                    return true;
                }
            }
        } else if is_callable(item.kind) && item.params.iter().any(|p| p.name == name) {
            return true;
        }
    }
    false
}

fn is_preceded_by_dot(tokens: &[LexToken], idx: usize) -> bool {
    idx > 0 && tokens[idx - 1].kind == LexKind::Dot
}

/// If `tokens[idx]` is `alias.name` (not chained `x.alias.name`), returns `Some(alias)`.
fn qualified_prefix_alias<'a>(tokens: &'a [LexToken], idx: usize) -> Option<&'a str> {
    if idx >= 2
        && tokens[idx - 1].kind == LexKind::Dot
        && tokens[idx - 2].kind == LexKind::Ident
        && (idx < 3 || tokens[idx - 3].kind != LexKind::Dot)
    {
        Some(tokens[idx - 2].text.as_str())
    } else {
        None
    }
}

fn is_pipe_ending_at(tokens: &[LexToken], gt_idx: usize) -> bool {
    if gt_idx == 0 {
        return false;
    }
    let bar = &tokens[gt_idx - 1];
    let gt = &tokens[gt_idx];
    bar.kind == LexKind::Other
        && bar.text == "|"
        && gt.kind == LexKind::RAngle
        && bar.byte_end == gt.byte_start
}

fn is_preceded_by_pipe(tokens: &[LexToken], idx: usize, is_qualified: bool) -> bool {
    if is_qualified {
        idx >= 4 && is_pipe_ending_at(tokens, idx - 3)
    } else {
        idx >= 2 && is_pipe_ending_at(tokens, idx - 1)
    }
}

/// Locate the token index slice `(body_start, body_end)` inside a callable's opening `{ ... }`,
/// skipping the callable's signature header (parameters and return type).
fn find_callable_body_tokens(
    tokens: &[LexToken],
    item_range: Range,
    selection_range: Option<Range>,
) -> Option<(usize, usize)> {
    let mut start_idx = selection_range
        .and_then(|sr| {
            tokens
                .iter()
                .position(|t| t.kind == LexKind::Ident && range_eq(tok_range(t), sr))
        })
        .or_else(|| {
            tokens
                .iter()
                .position(|t| pos_in_range(t.line, t.col_start, item_range))
        })?;

    // Advance past the selection name token so we look at `(` or `{`.
    if selection_range.is_some() {
        start_idx += 1;
    }

    let mut j = start_idx;
    while j < tokens.len() && pos_in_range(tokens[j].line, tokens[j].col_start, item_range) {
        match tokens[j].kind {
            LexKind::LParen => {
                j = find_matching_delim(tokens, j, LexKind::LParen, LexKind::RParen) + 1;
            }
            LexKind::LBrace => {
                let close = find_matching_delim(tokens, j, LexKind::LBrace, LexKind::RBrace);
                return Some((j + 1, close));
            }
            _ => {
                j += 1;
            }
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelimKind {
    CallParen,
    OtherParen,
    Brace,
    Bracket,
}

fn is_call_lparen(tokens: &[LexToken], lparen_idx: usize) -> bool {
    if lparen_idx == 0 {
        return false;
    }
    let prev = &tokens[lparen_idx - 1];
    match prev.kind {
        LexKind::RParen => true,
        LexKind::Ident => {
            if is_keyword(&prev.text) {
                return false;
            }
            if is_lowercase_ident(&prev.text) {
                return true;
            }
            // Uppercase constructor call vs pattern (`let Foo(x) = ...` or `Foo(x) -> ...`):
            if lparen_idx >= 2
                && tokens[lparen_idx - 2].kind == LexKind::Ident
                && matches!(tokens[lparen_idx - 2].text.as_str(), "let" | "expect")
            {
                return false;
            }
            let close_p =
                find_matching_delim(tokens, lparen_idx, LexKind::LParen, LexKind::RParen);
            if close_p + 1 < tokens.len()
                && matches!(tokens[close_p + 1].kind, LexKind::Arrow | LexKind::Eq)
            {
                return false;
            }
            true
        }
        _ => false,
    }
}

fn is_local_binding_at(tokens: &[LexToken], idx: usize) -> bool {
    if idx == 0 {
        return false;
    }
    let prev = &tokens[idx - 1];
    prev.kind == LexKind::Ident
        && matches!(prev.text.as_str(), "let" | "expect")
        && is_lowercase_ident(&tokens[idx].text)
        && !is_keyword(&tokens[idx].text)
}

fn is_call_site(
    tokens: &[LexToken],
    idx: usize,
    body_end: usize,
    is_qualified: bool,
    delim_stack: &[DelimKind],
    is_locally_bound: bool,
) -> bool {
    // 1. Direct call: `foo(...)` or `m.foo(...)`
    if idx + 1 < body_end && tokens[idx + 1].kind == LexKind::LParen {
        return true;
    }
    // 2. Piped call: `x |> foo` or `x |> m.foo`
    if is_preceded_by_pipe(tokens, idx, is_qualified) {
        return true;
    }
    // 3. Passed as a function value inside a call argument: `list.map(xs, foo)` or `list.map(xs, m.foo)`
    if !is_locally_bound && delim_stack.last() == Some(&DelimKind::CallParen) {
        let next_is_dot_or_colon = idx + 1 < body_end
            && matches!(tokens[idx + 1].kind, LexKind::Dot | LexKind::Colon);
        if !next_is_dot_or_colon {
            return true;
        }
    }
    false
}

fn resolve_module_callable(
    mod_path: &str,
    callee_name: &str,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let target_file = resolve_module_file(mod_path, project_root)?;
    let target_uri = path_to_uri(&target_file)?;
    let target_src = read_file_or_buffer(&target_file, open_buffers)?;
    let target_items = parse_items(&target_src);
    let (item, parent_val) = find_callable_in_items(&target_items, callee_name)?;
    Some(build_call_hierarchy_item(
        item,
        &target_uri,
        mod_path,
        parent_val.map(|v| v.name.as_str()),
    ))
}

/// Compute LSP `textDocument/prepareCallHierarchy` for the symbol at `(line, character)`.
pub fn prepare_call_hierarchy(
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    if is_in_comment_or_string(src, line, character) {
        return json!([]);
    }

    let Some(line_text) = src.lines().nth(line as usize) else {
        return json!([]);
    };
    let byte_col = utf16_to_byte_col(line_text, character);
    if extract_word_at(line_text, byte_col).is_none() {
        return json!([]);
    }

    let tokens = code_tokens(src);
    let Some(cursor_idx) = find_ident_token_at(&tokens, line, character) else {
        return json!([]);
    };

    let items = parse_items(src);
    let current_mod_path = module_path_for_uri(file_uri, project_root);

    // 1. Cursor on a declaration's own selection range (checked before keyword filter so
    //    validator `else(_)` and anonymous `validator` work).
    if let Some((item, parent_val)) = find_item_at_cursor(&items, line, character, None) {
        if is_callable(item.kind) {
            return json!([build_call_hierarchy_item(
                item,
                file_uri,
                &current_mod_path,
                parent_val.map(|v| v.name.as_str()),
            )]);
        }
        return json!([]);
    }

    let (use_spans, in_use) = parse_use_spans(&tokens);

    // 2. Cursor inside a `use ...` statement: resolve unqualified imported callable if cursor is on it.
    if in_use[cursor_idx] {
        if let Some(root) = project_root {
            for span in &use_spans {
                if cursor_idx >= span.start_tok && cursor_idx < span.end_tok {
                    for &(orig_idx, alias_idx_opt) in &span.unqualified {
                        if cursor_idx == orig_idx || alias_idx_opt == Some(cursor_idx) {
                            if let Some(ch_item) = resolve_module_callable(
                                &span.module_path,
                                &tokens[orig_idx].text,
                                root,
                                open_buffers,
                            ) {
                                return json!([ch_item]);
                            }
                        }
                    }
                    break;
                }
            }
        }
        return json!([]);
    }

    let word = tokens[cursor_idx].text.as_str();
    if is_keyword(word) {
        return json!([]);
    }

    let imports = parse_imports(src);

    // 3. Qualified call site: `alias.func`
    if is_preceded_by_dot(&tokens, cursor_idx) {
        if let Some(alias) = qualified_prefix_alias(&tokens, cursor_idx) {
            if let Some(root) = project_root {
                for imp in &imports {
                    if imp.effective_alias == alias {
                        if let Some(ch_item) =
                            resolve_module_callable(&imp.module_path, word, root, open_buffers)
                        {
                            return json!([ch_item]);
                        }
                    }
                }
            }
        }
        return json!([]);
    }

    // 4. Unqualified call site: check same-file callables first, then unqualified imports.
    if !is_shadowed_by_enclosing_param(&items, line, character, word) {
        // Check sibling helper function inside the same validator first (if inside one).
        if let Some(val) = find_enclosing_validator(&items, line, character) {
            if let Some(child) = val
                .children
                .iter()
                .find(|c| c.kind == ItemKind::Function && c.name == word)
            {
                return json!([build_call_hierarchy_item(
                    child,
                    file_uri,
                    &current_mod_path,
                    Some(val.name.as_str()),
                )]);
            }
        }

        // Check top-level callables in the current file.
        if let Some(item) = items.iter().find(|it| is_callable(it.kind) && it.name == word) {
            return json!([build_call_hierarchy_item(
                item,
                file_uri,
                &current_mod_path,
                None,
            )]);
        }

        // Check unqualified imports (`use mod.{func}` / `use mod.{orig as func}`).
        if let Some(root) = project_root {
            for imp in &imports {
                for unq in &imp.unqualified {
                    let local = unq.alias.as_deref().unwrap_or(unq.name.as_str());
                    if local == word {
                        if let Some(ch_item) = resolve_module_callable(
                            &imp.module_path,
                            &unq.name,
                            root,
                            open_buffers,
                        ) {
                            return json!([ch_item]);
                        }
                    }
                }
            }
        }
    }

    json!([])
}

struct CallableBody<'a> {
    item: &'a ItemInfo,
    parent_validator: Option<&'a ItemInfo>,
    body_start: usize,
    body_end: usize,
}

fn collect_callable_bodies<'a>(
    items: &'a [ItemInfo],
    tokens: &[LexToken],
) -> Vec<CallableBody<'a>> {
    let mut out = Vec::new();
    for item in items {
        if item.kind == ItemKind::Validator {
            for child in &item.children {
                if is_callable(child.kind) {
                    if let Some((body_start, body_end)) =
                        find_callable_body_tokens(tokens, child.range, Some(child.selection_range))
                    {
                        out.push(CallableBody {
                            item: child,
                            parent_validator: Some(item),
                            body_start,
                            body_end,
                        });
                    }
                }
            }
        } else if is_callable(item.kind) {
            if let Some((body_start, body_end)) =
                find_callable_body_tokens(tokens, item.range, Some(item.selection_range))
            {
                out.push(CallableBody {
                    item,
                    parent_validator: None,
                    body_start,
                    body_end,
                });
            }
        }
    }
    out
}

fn collect_project_file_candidates(
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Vec<PathBuf> {
    let mut seen_canon = HashSet::new();
    let mut result = Vec::new();

    for path in list_project_files(project_root) {
        let canon = canonical_path_or_self(&path);
        if seen_canon.insert(canon) {
            result.push(path);
        }
    }

    let canon_root = canonical_path_or_self(project_root);
    let lib_root = canon_root.join("lib");
    let val_root = canon_root.join("validators");
    for uri in open_buffers.keys() {
        if let Some(path) = uri_to_path(uri) {
            if path.extension().and_then(|e| e.to_str()) != Some("ak") {
                continue;
            }
            let canon = canonical_path_or_self(&path);
            if (canon.starts_with(&lib_root) || canon.starts_with(&val_root))
                && seen_canon.insert(canon)
            {
                result.push(path);
            }
        }
    }

    result
}

fn body_param_names<'a>(body: &CallableBody<'a>) -> HashSet<&'a str> {
    let mut names = HashSet::new();
    for p in &body.item.params {
        names.insert(p.name.as_str());
    }
    if let Some(val) = body.parent_validator {
        for p in &val.params {
            names.insert(p.name.as_str());
        }
    }
    names
}

fn scan_file_for_incoming_calls(
    src: &str,
    file_uri: &str,
    file_mod_path: &str,
    target_name: &str,
    target_sel_range: Option<Range>,
    is_defining_file: bool,
    qualifier_aliases: &HashSet<String>,
    unqualified_local_names: &HashSet<String>,
    out: &mut Vec<((String, u32, u32, String), Value)>,
) {
    let tokens = code_tokens(src);
    let (_, in_use) = parse_use_spans(&tokens);
    let items = parse_items(src);
    let bodies = collect_callable_bodies(&items, &tokens);

    for body in &bodies {
        let params = body_param_names(body);
        let mut delim_stack: Vec<DelimKind> = Vec::new();
        let mut local_bindings: HashSet<String> = HashSet::new();
        let mut from_ranges: Vec<Range> = Vec::new();

        for idx in body.body_start..body.body_end {
            let tok = &tokens[idx];
            match tok.kind {
                LexKind::LParen => {
                    let kind = if is_call_lparen(&tokens, idx) {
                        DelimKind::CallParen
                    } else {
                        DelimKind::OtherParen
                    };
                    delim_stack.push(kind);
                    continue;
                }
                LexKind::RParen => {
                    if matches!(
                        delim_stack.last(),
                        Some(DelimKind::CallParen | DelimKind::OtherParen)
                    ) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::LBrace => {
                    delim_stack.push(DelimKind::Brace);
                    continue;
                }
                LexKind::RBrace => {
                    if delim_stack.last() == Some(&DelimKind::Brace) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::LBracket => {
                    delim_stack.push(DelimKind::Bracket);
                    continue;
                }
                LexKind::RBracket => {
                    if delim_stack.last() == Some(&DelimKind::Bracket) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::Ident => {}
                _ => continue,
            }

            if in_use[idx] {
                continue;
            }

            if is_local_binding_at(&tokens, idx) {
                local_bindings.insert(tok.text.clone());
                continue;
            }

            let range = tok_range(tok);
            if is_defining_file && target_sel_range.map(|sr| range_eq(sr, range)).unwrap_or(false) {
                continue;
            }

            let mut matched_qualified = false;
            let mut matched_unqualified = false;

            if is_defining_file {
                if tok.text == target_name
                    && !is_preceded_by_dot(&tokens, idx)
                    && !params.contains(tok.text.as_str())
                {
                    matched_unqualified = true;
                }
            } else {
                if tok.text == target_name {
                    if let Some(prefix) = qualified_prefix_alias(&tokens, idx) {
                        if qualifier_aliases.contains(prefix) {
                            matched_qualified = true;
                        }
                    }
                }
                if !matched_qualified
                    && unqualified_local_names.contains(&tok.text)
                    && !is_preceded_by_dot(&tokens, idx)
                    && !params.contains(tok.text.as_str())
                {
                    matched_unqualified = true;
                }
            }

            if !matched_qualified && !matched_unqualified {
                continue;
            }

            let is_locally_bound = matched_unqualified && local_bindings.contains(&tok.text);
            if is_call_site(
                &tokens,
                idx,
                body.body_end,
                matched_qualified,
                &delim_stack,
                is_locally_bound,
            ) {
                from_ranges.push(range);
            }
        }

        if !from_ranges.is_empty() {
            from_ranges.sort_by_key(|r| range_key(*r));
            from_ranges.dedup_by(|a, b| range_eq(*a, *b));

            let from_item = build_call_hierarchy_item(
                body.item,
                file_uri,
                file_mod_path,
                body.parent_validator.map(|v| v.name.as_str()),
            );
            let norm_uri = normalize_file_uri(file_uri);
            let sort_key = (
                norm_uri,
                body.item.selection_range.start.line,
                body.item.selection_range.start.character,
                body.item.name.clone(),
            );
            out.push((
                sort_key,
                json!({
                    "from": from_item,
                    "fromRanges": from_ranges.into_iter().map(Range::to_json).collect::<Vec<_>>(),
                }),
            ));
        }
    }
}

/// Compute LSP `callHierarchy/incomingCalls` for the given `CallHierarchyItem`.
pub fn incoming_calls(
    item: &Value,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    let Some(target_name) = item.get("name").and_then(|v| v.as_str()) else {
        return json!([]);
    };
    let Some(raw_uri) = item.get("uri").and_then(|v| v.as_str()) else {
        return json!([]);
    };
    let target_uri = normalize_file_uri(raw_uri);
    let target_sel_range = item.get("selectionRange").and_then(parse_range);

    let data = item.get("data");
    let mut target_mod_path = data
        .and_then(|d| d.get("modulePath"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| module_path_for_uri(&target_uri, project_root));

    let target_src = read_uri_or_buffer(&target_uri, open_buffers);

    let is_pub = data
        .and_then(|d| d.get("isPub"))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| {
            target_src
                .as_deref()
                .map(|src| {
                    let parsed = parse_items(src);
                    if let Some(sr) = target_sel_range {
                        if let Some((it, _)) = find_callable_by_selection(&parsed, sr, None) {
                            return it.is_pub;
                        }
                    }
                    find_callable_in_items(&parsed, target_name)
                        .map(|(it, _)| it.is_pub)
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        });

    if target_mod_path.is_empty() {
        target_mod_path = module_path_for_uri(&target_uri, project_root);
    }

    let mut results: Vec<((String, u32, u32, String), Value)> = Vec::new();
    let empty_set = HashSet::new();

    // 1. Scan the defining file itself.
    if let Some(src) = &target_src {
        scan_file_for_incoming_calls(
            src,
            &target_uri,
            &target_mod_path,
            target_name,
            target_sel_range,
            true,
            &empty_set,
            &empty_set,
            &mut results,
        );
    }

    // 2. If `isPub` and `modulePath` is known, scan all importing project files.
    if is_pub && !target_mod_path.is_empty() {
        if let Some(root) = project_root {
            let target_canon = uri_to_path(&target_uri).map(|p| canonical_path_or_self(&p));
            for file_path in collect_project_file_candidates(root, open_buffers) {
                let file_canon = canonical_path_or_self(&file_path);
                if target_canon.as_ref() == Some(&file_canon) {
                    continue;
                }
                let Some(file_uri) = path_to_uri(&file_path) else {
                    continue;
                };
                if normalize_file_uri(&file_uri) == target_uri {
                    continue;
                }
                let Some(src) = read_file_or_buffer(&file_path, open_buffers) else {
                    continue;
                };

                let imports = parse_imports(&src);
                let mut qualifier_aliases: HashSet<String> = HashSet::new();
                let mut unqualified_local_names: HashSet<String> = HashSet::new();

                for imp in &imports {
                    if imp.module_path != target_mod_path {
                        continue;
                    }
                    if !imp.effective_alias.is_empty() {
                        qualifier_aliases.insert(imp.effective_alias.clone());
                    }
                    for unq in &imp.unqualified {
                        if unq.name == target_name {
                            let local = unq.alias.as_deref().unwrap_or(unq.name.as_str());
                            unqualified_local_names.insert(local.to_string());
                        }
                    }
                }

                if qualifier_aliases.is_empty() && unqualified_local_names.is_empty() {
                    continue;
                }

                let file_mod_path = module_path_for_file(&file_path, Some(root));
                scan_file_for_incoming_calls(
                    &src,
                    &file_uri,
                    &file_mod_path,
                    target_name,
                    None,
                    false,
                    &qualifier_aliases,
                    &unqualified_local_names,
                    &mut results,
                );
            }
        }
    }

    results.sort_by(|(a, _), (b, _)| {
        (&a.0, a.1, &a.3, a.2).cmp(&(&b.0, b.1, &b.3, b.2))
    });

    Value::Array(results.into_iter().map(|(_, v)| v).collect())
}

struct CachedModule {
    uri: String,
    items: Vec<ItemInfo>,
}

fn load_module_cached<'a>(
    mod_path: &str,
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
    cache: &'a mut HashMap<String, Option<CachedModule>>,
) -> Option<&'a CachedModule> {
    if !cache.contains_key(mod_path) {
        let loaded = resolve_module_file(mod_path, project_root).and_then(|path| {
            let uri = path_to_uri(&path)?;
            let src = read_file_or_buffer(&path, open_buffers)?;
            let items = parse_items(&src);
            Some(CachedModule { uri, items })
        });
        cache.insert(mod_path.to_string(), loaded);
    }
    cache.get(mod_path).and_then(|o| o.as_ref())
}

/// Compute LSP `callHierarchy/outgoingCalls` for the given `CallHierarchyItem`.
pub fn outgoing_calls(
    item: &Value,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Value {
    let Some(raw_uri) = item.get("uri").and_then(|v| v.as_str()) else {
        return json!([]);
    };
    let file_uri = normalize_file_uri(raw_uri);
    let Some(item_range) = item.get("range").and_then(parse_range) else {
        return json!([]);
    };
    let item_sel_range = item.get("selectionRange").and_then(parse_range);

    let Some(src) = read_uri_or_buffer(&file_uri, open_buffers) else {
        return json!([]);
    };

    let tokens = code_tokens(&src);
    let (_, in_use) = parse_use_spans(&tokens);
    let file_items = parse_items(&src);
    let imports = parse_imports(&src);
    let current_mod_path = item
        .get("data")
        .and_then(|d| d.get("modulePath"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| module_path_for_uri(&file_uri, project_root));

    let mut alias_to_mods: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut unqualified_map: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for imp in &imports {
        if !imp.effective_alias.is_empty() {
            alias_to_mods
                .entry(imp.effective_alias.as_str())
                .or_default()
                .push(imp.module_path.as_str());
        }
        for unq in &imp.unqualified {
            let local = unq.alias.as_deref().unwrap_or(unq.name.as_str());
            unqualified_map
                .entry(local)
                .or_default()
                .push((imp.module_path.as_str(), unq.name.as_str()));
        }
    }

    // Determine which body token slice(s) to scan and their parameter sets / enclosing validator.
    struct ScanSlice<'a> {
        body_start: usize,
        body_end: usize,
        params: HashSet<String>,
        enclosing_validator: Option<&'a ItemInfo>,
    }

    let mut slices: Vec<ScanSlice<'_>> = Vec::new();
    let matched_item = item_sel_range
        .and_then(|sr| find_callable_by_selection(&file_items, sr, None))
        .or_else(|| {
            file_items
                .iter()
                .find(|it| is_callable(it.kind) && range_eq(it.range, item_range))
                .map(|it| (it, None))
        });

    if let Some((parsed_item, parent_val)) = matched_item {
        if parsed_item.kind == ItemKind::Validator {
            let val_params: HashSet<String> =
                parsed_item.params.iter().map(|p| p.name.clone()).collect();
            for child in &parsed_item.children {
                if is_callable(child.kind) {
                    if let Some((body_start, body_end)) = find_callable_body_tokens(
                        &tokens,
                        child.range,
                        Some(child.selection_range),
                    ) {
                        let mut params = val_params.clone();
                        for p in &child.params {
                            params.insert(p.name.clone());
                        }
                        slices.push(ScanSlice {
                            body_start,
                            body_end,
                            params,
                            enclosing_validator: Some(parsed_item),
                        });
                    }
                }
            }
        } else if let Some((body_start, body_end)) = find_callable_body_tokens(
            &tokens,
            parsed_item.range,
            Some(parsed_item.selection_range),
        ) {
            let mut params: HashSet<String> =
                parsed_item.params.iter().map(|p| p.name.clone()).collect();
            if let Some(val) = parent_val {
                for p in &val.params {
                    params.insert(p.name.clone());
                }
            }
            slices.push(ScanSlice {
                body_start,
                body_end,
                params,
                enclosing_validator: parent_val,
            });
        }
    } else if let Some((body_start, body_end)) =
        find_callable_body_tokens(&tokens, item_range, item_sel_range)
    {
        slices.push(ScanSlice {
            body_start,
            body_end,
            params: HashSet::new(),
            enclosing_validator: None,
        });
    }

    let mut module_cache: HashMap<String, Option<CachedModule>> = HashMap::new();
    // Key: (to.uri, to.selectionRange.start.line, to.name, to.selectionRange.start.character)
    let mut grouped: BTreeMap<(String, u32, String, u32), (Value, Vec<Range>)> = BTreeMap::new();

    for slice in &slices {
        let mut delim_stack: Vec<DelimKind> = Vec::new();
        let mut local_bindings: HashSet<String> = HashSet::new();

        for idx in slice.body_start..slice.body_end {
            let tok = &tokens[idx];
            match tok.kind {
                LexKind::LParen => {
                    let kind = if is_call_lparen(&tokens, idx) {
                        DelimKind::CallParen
                    } else {
                        DelimKind::OtherParen
                    };
                    delim_stack.push(kind);
                    continue;
                }
                LexKind::RParen => {
                    if matches!(
                        delim_stack.last(),
                        Some(DelimKind::CallParen | DelimKind::OtherParen)
                    ) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::LBrace => {
                    delim_stack.push(DelimKind::Brace);
                    continue;
                }
                LexKind::RBrace => {
                    if delim_stack.last() == Some(&DelimKind::Brace) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::LBracket => {
                    delim_stack.push(DelimKind::Bracket);
                    continue;
                }
                LexKind::RBracket => {
                    if delim_stack.last() == Some(&DelimKind::Bracket) {
                        delim_stack.pop();
                    }
                    continue;
                }
                LexKind::Ident => {}
                _ => continue,
            }

            if in_use[idx] {
                continue;
            }

            if is_local_binding_at(&tokens, idx) {
                local_bindings.insert(tok.text.clone());
                continue;
            }

            let word = tok.text.as_str();
            if is_keyword(word) {
                continue;
            }

            let mut resolved_target: Option<Value> = None;

            if is_preceded_by_dot(&tokens, idx) {
                if let Some(prefix) = qualified_prefix_alias(&tokens, idx) {
                    if let Some(mod_paths) = alias_to_mods.get(prefix) {
                        if is_call_site(
                            &tokens,
                            idx,
                            slice.body_end,
                            true,
                            &delim_stack,
                            false,
                        ) {
                            if let Some(root) = project_root {
                                for &mod_path in mod_paths {
                                    if let Some(cached) = load_module_cached(
                                        mod_path,
                                        root,
                                        open_buffers,
                                        &mut module_cache,
                                    ) {
                                        if let Some((callee, parent_val)) =
                                            find_callable_in_items(&cached.items, word)
                                        {
                                            resolved_target = Some(build_call_hierarchy_item(
                                                callee,
                                                &cached.uri,
                                                mod_path,
                                                parent_val.map(|v| v.name.as_str()),
                                            ));
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Unqualified call: skip capitalized constructors and shadowed parameters.
                if !is_lowercase_ident(word) || slice.params.contains(word) {
                    continue;
                }
                let is_locally_bound = local_bindings.contains(word);
                if !is_call_site(
                    &tokens,
                    idx,
                    slice.body_end,
                    false,
                    &delim_stack,
                    is_locally_bound,
                ) {
                    continue;
                }

                // 1. Check sibling helper function inside the same validator (if any).
                if let Some(val) = slice.enclosing_validator {
                    if let Some(child) = val
                        .children
                        .iter()
                        .find(|c| c.kind == ItemKind::Function && c.name == word)
                    {
                        resolved_target = Some(build_call_hierarchy_item(
                            child,
                            &file_uri,
                            &current_mod_path,
                            Some(val.name.as_str()),
                        ));
                    }
                }

                // 2. Check top-level callables in the same file.
                if resolved_target.is_none() {
                    if let Some(callee) = file_items
                        .iter()
                        .find(|it| is_callable(it.kind) && it.name == word)
                    {
                        resolved_target = Some(build_call_hierarchy_item(
                            callee,
                            &file_uri,
                            &current_mod_path,
                            None,
                        ));
                    }
                }

                // 3. Check unqualified imports (`use mod.{func}` / `use mod.{orig as func}`).
                if resolved_target.is_none() {
                    if let (Some(root), Some(candidates)) =
                        (project_root, unqualified_map.get(word))
                    {
                        for &(mod_path, orig_name) in candidates {
                            if let Some(cached) = load_module_cached(
                                mod_path,
                                root,
                                open_buffers,
                                &mut module_cache,
                            ) {
                                if let Some((callee, parent_val)) =
                                    find_callable_in_items(&cached.items, orig_name)
                                {
                                    resolved_target = Some(build_call_hierarchy_item(
                                        callee,
                                        &cached.uri,
                                        mod_path,
                                        parent_val.map(|v| v.name.as_str()),
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            if let Some(to_item) = resolved_target {
                let to_uri = to_item
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let to_name = to_item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let (to_line, to_char) = to_item
                    .get("selectionRange")
                    .and_then(parse_range)
                    .map(|r| (r.start.line, r.start.character))
                    .unwrap_or((0, 0));

                let key = (to_uri, to_line, to_name, to_char);
                grouped
                    .entry(key)
                    .or_insert_with(|| (to_item, Vec::new()))
                    .1
                    .push(tok_range(tok));
            }
        }
    }

    let out: Vec<Value> = grouped
        .into_values()
        .map(|(to_item, mut ranges)| {
            ranges.sort_by_key(|r| range_key(*r));
            ranges.dedup_by(|a, b| range_eq(*a, *b));
            json!({
                "to": to_item,
                "fromRanges": ranges.into_iter().map(Range::to_json).collect::<Vec<_>>(),
            })
        })
        .collect();

    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempProject {
        root: PathBuf,
    }

    impl TempProject {
        fn new(tag: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "aiken_lsp_mux_call_hierarchy_{tag}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("lib")).unwrap();
            fs::create_dir_all(root.join("validators")).unwrap();
            fs::write(root.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, content: &str) -> (PathBuf, String) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
            let uri = path_to_uri(&path).unwrap();
            (path, uri)
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn find_pos(src: &str, needle: &str) -> (u32, u32) {
        let byte_idx = src
            .find(needle)
            .unwrap_or_else(|| panic!("needle `{needle}` not found in:\n{src}"));
        let prefix = &src[..byte_idx];
        let line = prefix.matches('\n').count() as u32;
        let last_nl = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = prefix[last_nl..].encode_utf16().count() as u32;
        (line, col)
    }

    #[test]
    fn prepare_on_definition_call_site_validator_handler_and_qualified_import() {
        let proj = TempProject::new("prepare");

        let dep_src = r#"pub fn map(xs: List<a>, f: fn(a) -> b) -> List<b> {
  xs
}
"#;
        let (_, dep_uri) = proj.write(
            "build/packages/aiken-lang-stdlib/lib/aiken/collection/list.ak",
            dep_src,
        );

        let math_src = r#"pub fn add(x: Int, y: Int) -> Int {
  x + y
}

pub fn double(x: Int) -> Int {
  add(x, x)
}
"#;
        let (_, math_uri) = proj.write("lib/math_alpha.ak", math_src);

        let val_src = r#"use aiken/collection/list
use math_alpha as ma
use math_alpha.{double as dbl}

pub type Datum {
  owner: ByteArray,
}

fn check_val(x: Int) -> Bool {
  // comment mentioning add
  let _s = "add"
  let ys = list.map([x], dbl)
  ma.add(x, 1) > 0 && ys == ys
}

validator treasury(admin: ByteArray) {
  spend(_d: Option<Datum>, _r: Data, _ref: Data, _tx: Data) {
    check_val(42)
  }

  else(_) {
    fail
  }
}
"#;
        let (_, val_uri) = proj.write("validators/treasury.ak", val_src);
        let open_buffers = HashMap::new();

        // 1. Definition of `check_val`
        let (line, col) = find_pos(val_src, "check_val(x:");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let arr = res.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "check_val");
        assert_eq!(arr[0]["kind"], SYMBOL_KIND_FUNCTION);
        assert_eq!(arr[0]["detail"], "treasury");
        assert_eq!(arr[0]["data"]["modulePath"], "treasury");
        assert_eq!(arr[0]["data"]["isPub"], false);
        assert_eq!(arr[0]["data"]["kind"], "function");

        // 2. Same-file call site `check_val(42)` inside validator handler
        let (line, col) = find_pos(val_src, "check_val(42)");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "check_val");
        assert_eq!(res[0]["uri"], val_uri);

        // 3. Validator handler `spend` definition
        let (line, col) = find_pos(val_src, "spend(_d:");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "spend");
        assert_eq!(res[0]["kind"], SYMBOL_KIND_METHOD);
        assert_eq!(res[0]["detail"], "treasury");
        assert_eq!(res[0]["data"]["kind"], "validator_handler");

        // 4. Validator handler `else` definition (keyword name!)
        let (line, col) = find_pos(val_src, "else(_)");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "else");
        assert_eq!(res[0]["kind"], SYMBOL_KIND_METHOD);
        assert_eq!(res[0]["detail"], "treasury");

        // 5. Qualified imported call `ma.add(x, 1)`
        let (line, col) = find_pos(val_src, "add(x, 1)");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "add");
        assert_eq!(res[0]["uri"], math_uri);
        assert_eq!(res[0]["detail"], "math_alpha");
        assert_eq!(res[0]["data"]["modulePath"], "math_alpha");
        assert_eq!(res[0]["data"]["isPub"], true);

        // 6. Qualified dependency call `list.map`
        let (line, col) = find_pos(val_src, "map([x]");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "map");
        assert_eq!(res[0]["uri"], dep_uri);
        assert_eq!(res[0]["data"]["modulePath"], "aiken/collection/list");

        // 7. Aliased unqualified call/reference `dbl`
        let (line, col) = find_pos(val_src, "dbl)");
        let res = prepare_call_hierarchy(
            val_src,
            line,
            col,
            &val_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(res[0]["name"], "double");
        assert_eq!(res[0]["uri"], math_uri);

        // 8. Comment, string, and non-callable type return []
        let (c_line, c_col) = find_pos(val_src, "mentioning add");
        assert_eq!(
            prepare_call_hierarchy(val_src, c_line, c_col + 11, &val_uri, Some(&proj.root), &open_buffers),
            json!([])
        );
        let (s_line, s_col) = find_pos(val_src, "\"add\"");
        assert_eq!(
            prepare_call_hierarchy(val_src, s_line, s_col + 1, &val_uri, Some(&proj.root), &open_buffers),
            json!([])
        );
        let (t_line, t_col) = find_pos(val_src, "Datum {");
        assert_eq!(
            prepare_call_hierarchy(val_src, t_line, t_col, &val_uri, Some(&proj.root), &open_buffers),
            json!([])
        );
    }

    #[test]
    fn incoming_calls_across_project_files_qualified_unqualified_aliased_and_piped() {
        let proj = TempProject::new("incoming_multi");

        let math_src = r#"pub fn inc(x: Int) -> Int {
  x + 1
}

pub fn inc_twice(x: Int) -> Int {
  inc(x) |> inc
}
"#;
        let (_, math_uri) = proj.write("lib/math_alpha.ak", math_src);

        let qual_src = r#"use math_alpha as ma

pub fn use_qualified(a: Int) -> Int {
  ma.inc(a) + (a |> ma.inc)
}
"#;
        let (_, qual_uri) = proj.write("lib/caller_qual.ak", qual_src);

        let unq_src = r#"use math_alpha.{inc}
use aiken/collection/list

pub fn use_unqualified(xs: List<Int>) -> List<Int> {
  let _ = inc(1)
  list.map(xs, inc)
}
"#;
        let (_, unq_uri) = proj.write("lib/caller_unq.ak", unq_src);

        let alias_src = r#"use math_alpha.{inc as bump}

pub fn use_aliased(n: Int) -> Int {
  n |> bump
}

test test_bump() {
  bump(3) == 4
}
"#;
        let (_, alias_uri) = proj.write("lib/caller_alias.ak", alias_src);

        // File that does NOT import math_alpha: its own `inc` must NOT be reported.
        let unrelated_src = r#"fn inc(x: Int) -> Int {
  x + 10
}

pub fn unrelated_caller(x: Int) -> Int {
  inc(x)
}
"#;
        proj.write("lib/unrelated.ak", unrelated_src);

        let val_src = r#"use math_alpha

validator vault {
  spend(_d: Option<Data>, _r: Data, _ref: Data, _tx: Data) {
    math_alpha.inc(1) == 2
  }
}
"#;
        let (_, val_uri) = proj.write("validators/vault.ak", val_src);

        let open_buffers = HashMap::new();
        let (line, col) = find_pos(math_src, "inc(x:");
        let prepared = prepare_call_hierarchy(
            math_src,
            line,
            col,
            &math_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let target = &prepared[0];

        let incoming = incoming_calls(target, Some(&proj.root), &open_buffers);
        let calls = incoming.as_array().unwrap();

        let summary: Vec<(&str, &str, usize)> = calls
            .iter()
            .map(|c| {
                (
                    c["from"]["uri"].as_str().unwrap(),
                    c["from"]["name"].as_str().unwrap(),
                    c["fromRanges"].as_array().unwrap().len(),
                )
            })
            .collect();

        // Expect callers from: caller_alias (use_aliased, test_bump), caller_qual (use_qualified),
        // caller_unq (use_unqualified), math_alpha (inc_twice), vault (spend).
        let mut expected = vec![
            (alias_uri.as_str(), "use_aliased", 1usize),
            (alias_uri.as_str(), "test_bump", 1usize),
            (qual_uri.as_str(), "use_qualified", 2usize),
            (unq_uri.as_str(), "use_unqualified", 2usize),
            (math_uri.as_str(), "inc_twice", 2usize),
            (val_uri.as_str(), "spend", 1usize),
        ];
        // Sort expected by (uri, line, name) - within alias_uri, use_aliased is before test_bump
        expected.sort_by(|a, b| a.0.cmp(b.0));

        assert_eq!(summary, expected);

        // Verify validator handler caller metadata
        let vault_call = calls
            .iter()
            .find(|c| c["from"]["uri"] == val_uri)
            .unwrap();
        assert_eq!(vault_call["from"]["name"], "spend");
        assert_eq!(vault_call["from"]["kind"], SYMBOL_KIND_METHOD);
        assert_eq!(vault_call["from"]["detail"], "vault");
    }

    #[test]
    fn private_function_incoming_calls_stay_file_local() {
        let proj = TempProject::new("private_local");

        let mod_a = r#"fn secret(x: Int) -> Int {
  x * 2
}

pub fn public_entry(x: Int) -> Int {
  secret(x)
}
"#;
        let (_, a_uri) = proj.write("lib/mod_a.ak", mod_a);

        // Another file imports mod_a and even references `mod_a.secret` / `secret`
        let mod_b = r#"use mod_a
use mod_a.{secret}

pub fn intruder(x: Int) -> Int {
  mod_a.secret(x) + secret(x)
}
"#;
        proj.write("lib/mod_b.ak", mod_b);

        let open_buffers = HashMap::new();
        let (line, col) = find_pos(mod_a, "secret(x:");
        let prepared = prepare_call_hierarchy(
            mod_a,
            line,
            col,
            &a_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let target = &prepared[0];
        assert_eq!(target["data"]["isPub"], false);

        let incoming = incoming_calls(target, Some(&proj.root), &open_buffers);
        let calls = incoming.as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["from"]["name"], "public_entry");
        assert_eq!(calls[0]["from"]["uri"], a_uri);
    }

    #[test]
    fn outgoing_calls_resolves_same_file_imported_and_dependency_callees_with_grouped_ranges() {
        let proj = TempProject::new("outgoing");

        let list_src = r#"pub fn map(xs: List<a>, f: fn(a) -> b) -> List<b> {
  xs
}

pub fn length(xs: List<a>) -> Int {
  0
}
"#;
        let (_, list_uri) = proj.write(
            "build/packages/aiken-lang-stdlib/lib/aiken/collection/list.ak",
            list_src,
        );

        let math_src = r#"pub fn add(a: Int, b: Int) -> Int {
  a + b
}

pub fn square(x: Int) -> Int {
  x * x
}
"#;
        let (_, math_uri) = proj.write("lib/math_alpha.ak", math_src);

        let app_src = r#"use aiken/collection/list
use math_alpha as ma
use math_alpha.{square as sq}

pub type Boxed {
  Boxed(Int)
}

fn local_helper(n: Int) -> Int {
  n + 1
}

pub fn pipeline(local_param: Int, xs: List<Int>) -> Boxed {
  let a = local_helper(local_param)
  let b = local_helper(a)
  let c = ma.add(a, b) |> sq
  let mapped = xs |> list.map(local_helper)
  let _len = list.length(mapped)
  Boxed(c)
}
"#;
        let (_, app_uri) = proj.write("lib/app.ak", app_src);

        let open_buffers = HashMap::new();
        let (line, col) = find_pos(app_src, "pipeline(");
        let prepared = prepare_call_hierarchy(
            app_src,
            line,
            col,
            &app_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let caller = &prepared[0];

        let outgoing = outgoing_calls(caller, Some(&proj.root), &open_buffers);
        let calls = outgoing.as_array().unwrap();

        let summary: Vec<(&str, &str, usize)> = calls
            .iter()
            .map(|c| {
                (
                    c["to"]["uri"].as_str().unwrap(),
                    c["to"]["name"].as_str().unwrap(),
                    c["fromRanges"].as_array().unwrap().len(),
                )
            })
            .collect();

        let mut expected = vec![
            (list_uri.as_str(), "map", 1usize),
            (list_uri.as_str(), "length", 1usize),
            (app_uri.as_str(), "local_helper", 3usize), // 2 direct calls + 1 function-value arg
            (math_uri.as_str(), "add", 1usize),
            (math_uri.as_str(), "square", 1usize),
        ];
        expected.sort_by(|a, b| a.0.cmp(b.0));

        assert_eq!(summary, expected);
        // Constructor `Boxed(...)` must not appear as a callable.
        assert!(!calls.iter().any(|c| c["to"]["name"] == "Boxed"));
    }

    #[test]
    fn open_buffer_overrides_disk_for_incoming_and_outgoing_calls() {
        let proj = TempProject::new("open_buffers");

        let lib_src = r#"pub fn helper(x: Int) -> Int {
  x + 1
}
"#;
        let (_, lib_uri) = proj.write("lib/helper_mod.ak", lib_src);

        let disk_caller = r#"use helper_mod

pub fn run(x: Int) -> Int {
  x
}
"#;
        let (_, caller_uri) = proj.write("lib/runner.ak", disk_caller);

        let edited_caller = r#"use helper_mod

pub fn run(x: Int) -> Int {
  helper_mod.helper(x)
}
"#;
        let mut open_buffers = HashMap::new();
        open_buffers.insert(caller_uri.clone(), edited_caller.to_string());

        let (line, col) = find_pos(lib_src, "helper(x:");
        let prepared = prepare_call_hierarchy(
            lib_src,
            line,
            col,
            &lib_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let incoming = incoming_calls(&prepared[0], Some(&proj.root), &open_buffers);
        let inc_arr = incoming.as_array().unwrap();
        assert_eq!(inc_arr.len(), 1);
        assert_eq!(inc_arr[0]["from"]["name"], "run");

        let (r_line, r_col) = find_pos(edited_caller, "run(x:");
        let run_item = prepare_call_hierarchy(
            edited_caller,
            r_line,
            r_col,
            &caller_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let outgoing = outgoing_calls(&run_item[0], Some(&proj.root), &open_buffers);
        let out_arr = outgoing.as_array().unwrap();
        assert_eq!(out_arr.len(), 1);
        assert_eq!(out_arr[0]["to"]["name"], "helper");
        assert_eq!(out_arr[0]["to"]["uri"], lib_uri);
    }

    #[test]
    fn outgoing_calls_skips_header_params_and_handles_validator_and_handler() {
        let proj = TempProject::new("validator_outgoing");

        let src = r#"fn helper(x: Int) -> Int {
  x
}

fn shadowed_fn(helper: Int) -> Int {
  let _ = helper
  helper
}

validator gate(owner: ByteArray) {
  spend(_d: Option<Data>, _r: Data, _ref: Data, _tx: Data) {
    helper(1) == 1 && local_check(owner)
  }

  fn local_check(_b: ByteArray) -> Bool {
    True
  }
}
"#;
        let (_, uri) = proj.write("validators/gate.ak", src);
        let open_buffers = HashMap::new();

        // Parameter named `helper` inside `shadowed_fn` must not produce an outgoing call to `fn helper`.
        let (s_line, s_col) = find_pos(src, "shadowed_fn(");
        let shadowed = prepare_call_hierarchy(src, s_line, s_col, &uri, Some(&proj.root), &open_buffers);
        let out = outgoing_calls(&shadowed[0], Some(&proj.root), &open_buffers);
        assert_eq!(out.as_array().unwrap().len(), 0);

        // Outgoing calls from validator handler `spend` finds both `helper` and validator-local `local_check`.
        let (h_line, h_col) = find_pos(src, "spend(");
        let spend = prepare_call_hierarchy(src, h_line, h_col, &uri, Some(&proj.root), &open_buffers);
        let spend_out = outgoing_calls(&spend[0], Some(&proj.root), &open_buffers);
        let names: Vec<&str> = spend_out
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["to"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["helper", "local_check"]);

        // Outgoing calls on the `validator gate` item itself also aggregates handler calls without treating `spend(` as a call.
        let (v_line, v_col) = find_pos(src, "gate(");
        let gate = prepare_call_hierarchy(src, v_line, v_col, &uri, Some(&proj.root), &open_buffers);
        assert_eq!(gate[0]["kind"], SYMBOL_KIND_CLASS);
        let gate_out = outgoing_calls(&gate[0], Some(&proj.root), &open_buffers);
        let gate_names: Vec<&str> = gate_out
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["to"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(gate_names, vec!["helper", "local_check"]);
    }

    #[test]
    fn recursive_calls_and_dependency_incoming_calls_work() {
        let proj = TempProject::new("recursive_and_dep");

        let dep_src = r#"pub fn fold(xs: List<a>, acc: b, f: fn(a, b) -> b) -> b {
  fold(xs, acc, f)
}
"#;
        let (_, dep_uri) = proj.write(
            "build/packages/aiken-lang-stdlib/lib/aiken/collection/list.ak",
            dep_src,
        );

        let user_src = r#"use aiken/collection/list

pub fn sum(xs: List<Int>) -> Int {
  list.fold(xs, 0, add_two)
}

fn add_two(a: Int, b: Int) -> Int {
  a + b
}

bench bench_sum(xs via fuzzer) {
  sum(xs)
}
"#;
        let (_, user_uri) = proj.write("lib/sums.ak", user_src);
        let open_buffers = HashMap::new();

        // Prepare on `list.fold` call site in user file -> resolves to dependency item.
        let (line, col) = find_pos(user_src, "fold(xs");
        let prepared = prepare_call_hierarchy(
            user_src,
            line,
            col,
            &user_uri,
            Some(&proj.root),
            &open_buffers,
        );
        assert_eq!(prepared[0]["name"], "fold");
        assert_eq!(prepared[0]["uri"], dep_uri);

        // Incoming calls to `list.fold` finds both its recursive self-call and `sums.sum`.
        let incoming = incoming_calls(&prepared[0], Some(&proj.root), &open_buffers);
        let inc_names: Vec<(&str, &str)> = incoming
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["from"]["uri"].as_str().unwrap(),
                    c["from"]["name"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(inc_names.len(), 2);
        assert!(inc_names.contains(&(dep_uri.as_str(), "fold")));
        assert!(inc_names.contains(&(user_uri.as_str(), "sum")));

        // Incoming calls to `sum` finds `bench_sum`.
        let (s_line, s_col) = find_pos(user_src, "sum(xs:");
        let sum_item = prepare_call_hierarchy(
            user_src,
            s_line,
            s_col,
            &user_uri,
            Some(&proj.root),
            &open_buffers,
        );
        let sum_inc = incoming_calls(&sum_item[0], Some(&proj.root), &open_buffers);
        assert_eq!(sum_inc.as_array().unwrap().len(), 1);
        assert_eq!(sum_inc[0]["from"]["name"], "bench_sum");
        assert_eq!(sum_inc[0]["from"]["data"]["kind"], "bench");
    }
}
