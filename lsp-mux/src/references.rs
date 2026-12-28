use crate::index::{
    find_item_by_name, is_in_comment_or_string, lex, list_project_files, parse_imports,
    parse_items, read_file_or_buffer, resolve_module_file, ItemInfo, ItemKind, LexKind, LexToken,
};
use crate::project::{is_dependency_file, normalize_file_uri, path_to_uri, uri_to_path};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const HIGHLIGHT_KIND_READ: u32 = 2;
const HIGHLIGHT_KIND_WRITE: u32 = 3;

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

fn range_eq(a: Range, b: Range) -> bool {
    pos_tuple(a.start) == pos_tuple(b.start) && pos_tuple(a.end) == pos_tuple(b.end)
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

fn collect_item_decl_ranges(items: &[ItemInfo], out: &mut Vec<Range>) {
    for item in items {
        out.push(item.selection_range);
        collect_item_decl_ranges(&item.children, out);
    }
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

fn collect_param_decl_positions(
    tokens: &[LexToken],
    items: &[ItemInfo],
    out: &mut HashSet<(u32, u32)>,
) {
    for item in items {
        if matches!(
            item.kind,
            ItemKind::Function
                | ItemKind::Test
                | ItemKind::Bench
                | ItemKind::Validator
                | ItemKind::ValidatorHandler
        ) {
            if let Some(name_idx) = tokens
                .iter()
                .position(|t| t.kind == LexKind::Ident && range_eq(tok_range(t), item.selection_range))
            {
                if name_idx + 1 < tokens.len() && tokens[name_idx + 1].kind == LexKind::LParen {
                    let open_p = name_idx + 1;
                    let close_p =
                        find_matching_delim(tokens, open_p, LexKind::LParen, LexKind::RParen);
                    let mut depth = 0usize;
                    let mut at_param_start = true;
                    for tok in &tokens[(open_p + 1)..close_p] {
                        match tok.kind {
                            LexKind::LParen
                            | LexKind::LBrace
                            | LexKind::LBracket
                            | LexKind::LAngle => {
                                depth += 1;
                                at_param_start = false;
                            }
                            LexKind::RParen
                            | LexKind::RBrace
                            | LexKind::RBracket
                            | LexKind::RAngle => {
                                depth = depth.saturating_sub(1);
                            }
                            LexKind::Comma if depth == 0 => {
                                at_param_start = true;
                            }
                            LexKind::Ident if depth == 0 && at_param_start => {
                                if is_lowercase_ident(&tok.text) && !is_keyword(&tok.text) {
                                    out.insert((tok.line, tok.col_start));
                                }
                                at_param_start = false;
                            }
                            _ if depth == 0 => {
                                at_param_start = false;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        collect_param_decl_positions(tokens, &item.children, out);
    }
}

fn is_let_or_expect_binding(tokens: &[LexToken], idx: usize) -> bool {
    if idx == 0 {
        return false;
    }
    let prev = &tokens[idx - 1];
    prev.kind == LexKind::Ident
        && matches!(prev.text.as_str(), "let" | "expect")
        && is_lowercase_ident(&tokens[idx].text)
        && !is_keyword(&tokens[idx].text)
}

/// Compute LSP `textDocument/documentHighlight` results for the identifier under `(line, character)`.
pub fn document_highlights(src: &str, line: u32, character: u32) -> Value {
    if is_in_comment_or_string(src, line, character) {
        return json!([]);
    }

    let tokens = code_tokens(src);
    let Some(cursor_idx) = find_ident_token_at(&tokens, line, character) else {
        return json!([]);
    };

    let word = &tokens[cursor_idx].text;
    if is_keyword(word) {
        return json!([]);
    }

    let items = parse_items(src);
    let mut decl_ranges = Vec::new();
    collect_item_decl_ranges(&items, &mut decl_ranges);

    let mut param_positions = HashSet::new();
    collect_param_decl_positions(&tokens, &items, &mut param_positions);

    let mut highlights = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != *word {
            continue;
        }

        let range = tok_range(tok);
        let is_write = decl_ranges.iter().any(|r| range_eq(*r, range))
            || param_positions.contains(&(tok.line, tok.col_start))
            || is_let_or_expect_binding(&tokens, idx);

        highlights.push(json!({
            "range": range.to_json(),
            "kind": if is_write { HIGHLIGHT_KIND_WRITE } else { HIGHLIGHT_KIND_READ },
        }));
    }

    Value::Array(highlights)
}

#[derive(Debug, Clone)]
struct UseSpan {
    module_path: String,
    start_tok: usize,
    end_tok: usize,
    /// `(orig_tok_idx, alias_tok_idx_opt)` for each item inside `.{ ... }`.
    unqualified: Vec<(usize, Option<usize>)>,
    /// Token index of the effective module alias (`as m` or last segment of module path).
    alias_tok: Option<usize>,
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
            let mut last_seg_tok = i;
            let mut line_end = tokens[i].line;
            i += 1;

            while i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Slash
                && tokens[i + 1].kind == LexKind::Ident
            {
                mod_parts.push(tokens[i + 1].text.clone());
                last_seg_tok = i + 1;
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

            let mut alias_tok = Some(last_seg_tok);
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Ident
                && tokens[i].text == "as"
                && tokens[i + 1].kind == LexKind::Ident
                && tokens[i].line == line_end
            {
                alias_tok = Some(i + 1);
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
                alias_tok,
            });
            continue;
        }
        i += 1;
    }

    (spans, in_use)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefLocation {
    uri: String,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
}

impl RefLocation {
    fn from_range(uri: &str, range: Range) -> Self {
        Self {
            uri: uri.to_string(),
            start_line: range.start.line,
            start_char: range.start.character,
            end_line: range.end.line,
            end_char: range.end.character,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "uri": self.uri,
            "range": {
                "start": { "line": self.start_line, "character": self.start_char },
                "end": { "line": self.end_line, "character": self.end_char },
            }
        })
    }
}

fn canonical_path_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn module_path_for_file(file_path: &Path, project_root: &Path) -> Option<String> {
    let canon_file = canonical_path_or_self(file_path);
    let canon_root = canonical_path_or_self(project_root);

    for subdir in ["lib", "validators"] {
        let base = canon_root.join(subdir);
        if let Ok(rel) = canon_file.strip_prefix(&base) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if let Some(mod_path) = s.strip_suffix(".ak") {
                return Some(mod_path.to_string());
            }
        }
    }

    let packages_dir = canon_root.join("build").join("packages");
    if let Ok(rel) = canon_file.strip_prefix(&packages_dir) {
        let mut comps = rel.components();
        // Skip `<package_name>` and `lib`
        let _pkg = comps.next()?;
        let lib_comp = comps.next()?;
        if lib_comp.as_os_str() == "lib" {
            let rest: PathBuf = comps.collect();
            let s = rest.to_string_lossy().replace('\\', "/");
            if let Some(mod_path) = s.strip_suffix(".ak") {
                return Some(mod_path.to_string());
            }
        }
    }

    None
}

fn find_item_at_selection<'a>(
    items: &'a [ItemInfo],
    target_range: Range,
    parent: Option<&'a ItemInfo>,
) -> Option<(&'a ItemInfo, bool)> {
    for item in items {
        if range_eq(item.selection_range, target_range) {
            let is_exported = match parent {
                None => item.is_pub,
                Some(p) => match item.kind {
                    ItemKind::EnumVariant | ItemKind::Field => p.is_pub && !p.is_opaque,
                    _ => false,
                },
            };
            return Some((item, is_exported));
        }
        if let Some(found) = find_item_at_selection(&item.children, target_range, Some(item)) {
            return Some(found);
        }
    }
    None
}

fn find_defined_symbol<'a>(
    items: &'a [ItemInfo],
    name: &str,
    allow_fields: bool,
) -> Option<(&'a ItemInfo, bool)> {
    // 1. Top-level items
    for item in items {
        if item.name == name {
            return Some((item, item.is_pub));
        }
    }
    // 2. Enum variants of top-level enums
    for item in items {
        if item.kind == ItemKind::Enum {
            for child in &item.children {
                if child.kind == ItemKind::EnumVariant && child.name == name {
                    return Some((child, item.is_pub && !item.is_opaque));
                }
            }
        }
    }
    // 3. Optional fields / nested items via `find_item_by_name`
    if allow_fields {
        if let Some(item) = find_item_by_name(items, name) {
            let is_exported = if item.kind == ItemKind::Field {
                items
                    .iter()
                    .any(|p| p.is_pub && !p.is_opaque && p.children.iter().any(|c| range_eq(c.selection_range, item.selection_range)))
            } else {
                item.is_pub
            };
            return Some((item, is_exported));
        }
    }
    None
}

/// Find the tightest enclosing item scope for a local variable/parameter.
///
/// For a parameter of a `validator`, returns the whole validator's `range`;
/// for anything inside a validator handler or helper function, returns that child's `range`;
/// otherwise returns the enclosing top-level item's `range`.
fn find_enclosing_scope<'a>(
    items: &'a [ItemInfo],
    line: u32,
    col: u32,
    ident_name: &str,
) -> Option<&'a ItemInfo> {
    for item in items {
        if pos_in_range(line, col, item.range) {
            if item.kind == ItemKind::Validator {
                if item.params.iter().any(|p| p.name == ident_name) {
                    return Some(item);
                }
                for child in &item.children {
                    if pos_in_range(line, col, child.range) {
                        return Some(child);
                    }
                }
            }
            return Some(item);
        }
    }
    None
}

fn is_shadowed_by_param_in_scope(
    items: &[ItemInfo],
    line: u32,
    col: u32,
    ident_name: &str,
) -> bool {
    if let Some(scope) = find_enclosing_scope(items, line, col, ident_name) {
        if matches!(
            scope.kind,
            ItemKind::Function
                | ItemKind::Test
                | ItemKind::Bench
                | ItemKind::Validator
                | ItemKind::ValidatorHandler
        ) && !range_eq(
            scope.selection_range,
            Range {
                start: Position {
                    line,
                    character: col,
                },
                end: Position {
                    line,
                    character: col + ident_name.len() as u32,
                },
            },
        ) {
            return scope.params.iter().any(|p| p.name == ident_name);
        }
    }
    false
}

fn is_preceded_by_dot(tokens: &[LexToken], idx: usize) -> bool {
    idx > 0 && tokens[idx - 1].kind == LexKind::Dot
}

/// If `tokens[idx]` is part of `alias.name` (not chained `x.alias.name`), return `alias`.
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

fn collect_defining_file_refs(
    src: &str,
    uri: &str,
    orig_name: &str,
    decl_range: Option<Range>,
    is_field: bool,
    include_declaration: bool,
    out: &mut Vec<RefLocation>,
) {
    let tokens = code_tokens(src);
    let (_, in_use) = parse_use_spans(&tokens);
    let items = parse_items(src);

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != orig_name {
            continue;
        }
        if in_use[idx] {
            continue;
        }
        let range = tok_range(tok);
        let is_decl = decl_range.map(|dr| range_eq(dr, range)).unwrap_or(false);

        if is_decl {
            if include_declaration {
                out.push(RefLocation::from_range(uri, range));
            }
            continue;
        }

        if !is_field && is_preceded_by_dot(&tokens, idx) {
            continue;
        }
        if !is_field && is_shadowed_by_param_in_scope(&items, tok.line, tok.col_start, orig_name) {
            continue;
        }

        out.push(RefLocation::from_range(uri, range));
    }
}

fn collect_importing_file_refs(
    src: &str,
    uri: &str,
    target_mod: &str,
    orig_name: &str,
    is_field: bool,
    out: &mut Vec<RefLocation>,
) {
    let imports = parse_imports(src);
    let matching_imports: Vec<_> = imports
        .iter()
        .filter(|imp| imp.module_path == target_mod)
        .collect();
    if matching_imports.is_empty() {
        return;
    }

    let mut qualifier_aliases: HashSet<&str> = HashSet::new();
    let mut unqualified_local_names: HashSet<&str> = HashSet::new();

    for imp in &matching_imports {
        if !imp.effective_alias.is_empty() {
            qualifier_aliases.insert(imp.effective_alias.as_str());
        }
        for unq in &imp.unqualified {
            if unq.name == orig_name {
                // Record the import occurrence itself (`orig_name` inside `use mod.{orig_name ...}`).
                out.push(RefLocation::from_range(uri, unq.range));
                let local = unq.alias.as_deref().unwrap_or(unq.name.as_str());
                unqualified_local_names.insert(local);
            }
        }
    }

    let tokens = code_tokens(src);
    let (_, in_use) = parse_use_spans(&tokens);
    let items = parse_items(src);

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || in_use[idx] {
            continue;
        }

        // Qualified reference: `eff_alias.orig_name`
        if tok.text == orig_name {
            if let Some(prefix) = qualified_prefix_alias(&tokens, idx) {
                if qualifier_aliases.contains(prefix) {
                    out.push(RefLocation::from_range(uri, tok_range(tok)));
                    continue;
                }
            }
            if is_field && is_preceded_by_dot(&tokens, idx) {
                out.push(RefLocation::from_range(uri, tok_range(tok)));
                continue;
            }
        }

        // Unqualified reference: `orig_name` or `LocalAlias` (not preceded by `.`)
        if unqualified_local_names.contains(tok.text.as_str())
            && !is_preceded_by_dot(&tokens, idx)
            && !is_shadowed_by_param_in_scope(&items, tok.line, tok.col_start, &tok.text)
        {
            out.push(RefLocation::from_range(uri, tok_range(tok)));
        }
    }
}

fn collect_local_scope_refs(
    src: &str,
    uri: &str,
    ident_name: &str,
    scope_range: Option<Range>,
    include_declaration: bool,
    out: &mut Vec<RefLocation>,
) {
    let tokens = code_tokens(src);
    let (_, in_use) = parse_use_spans(&tokens);
    let items = parse_items(src);
    let mut param_positions = HashSet::new();
    collect_param_decl_positions(&tokens, &items, &mut param_positions);

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != ident_name || in_use[idx] {
            continue;
        }
        if let Some(sr) = scope_range {
            if !pos_in_range(tok.line, tok.col_start, sr) {
                continue;
            }
        }
        if is_preceded_by_dot(&tokens, idx) {
            continue;
        }

        let is_decl = param_positions.contains(&(tok.line, tok.col_start))
            || is_let_or_expect_binding(&tokens, idx);
        if is_decl && !include_declaration {
            continue;
        }

        out.push(RefLocation::from_range(uri, tok_range(tok)));
    }
}

fn collect_module_alias_refs(
    src: &str,
    uri: &str,
    alias: &str,
    decl_range: Range,
    include_declaration: bool,
    out: &mut Vec<RefLocation>,
) {
    let tokens = code_tokens(src);
    let (_, in_use) = parse_use_spans(&tokens);

    if include_declaration {
        out.push(RefLocation::from_range(uri, decl_range));
    }

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != alias || in_use[idx] {
            continue;
        }
        if !is_preceded_by_dot(&tokens, idx)
            && idx + 1 < tokens.len()
            && tokens[idx + 1].kind == LexKind::Dot
        {
            out.push(RefLocation::from_range(uri, tok_range(tok)));
        }
    }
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

    // Also include unsaved in-memory buffers under `<project_root>/lib` or `validators`.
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

#[derive(Debug)]
enum TargetResolution {
    /// Defined in the current file.
    DefinedInCurrent {
        orig_name: String,
        decl_range: Range,
        is_exported: bool,
        is_field: bool,
    },
    /// Imported from `module_path` with original name `orig_name`.
    Imported {
        module_path: String,
        orig_name: String,
    },
    /// Local variable/parameter restricted to `scope_range` in the current file.
    Local {
        name: String,
        scope_range: Option<Range>,
    },
    /// Module qualifier alias in the current file (e.g. `m` in `use a/b as m`).
    ModuleAlias {
        alias: String,
        decl_range: Range,
    },
}

fn resolve_target(
    src: &str,
    tokens: &[LexToken],
    cursor_idx: usize,
) -> Option<TargetResolution> {
    let cursor_tok = &tokens[cursor_idx];
    let word = cursor_tok.text.as_str();
    let cursor_range = tok_range(cursor_tok);

    let (use_spans, in_use) = parse_use_spans(tokens);
    let imports = parse_imports(src);
    let items = parse_items(src);

    // 1. Cursor inside a `use ...` statement.
    if in_use[cursor_idx] {
        for span in &use_spans {
            if cursor_idx >= span.start_tok && cursor_idx < span.end_tok {
                for &(orig_idx, alias_idx_opt) in &span.unqualified {
                    if cursor_idx == orig_idx || alias_idx_opt == Some(cursor_idx) {
                        return Some(TargetResolution::Imported {
                            module_path: span.module_path.clone(),
                            orig_name: tokens[orig_idx].text.clone(),
                        });
                    }
                }
                if span.alias_tok == Some(cursor_idx) {
                    return Some(TargetResolution::ModuleAlias {
                        alias: word.to_string(),
                        decl_range: cursor_range,
                    });
                }
                // Cursor is on an intermediate module path segment (e.g. `aiken` in `use aiken/list`).
                return None;
            }
        }
        return None;
    }

    // 2. Qualified access `alias.word` where `alias` matches an imported module's `effective_alias`.
    if let Some(prefix_alias) = qualified_prefix_alias(tokens, cursor_idx) {
        if let Some(imp) = imports.iter().find(|imp| imp.effective_alias == prefix_alias) {
            return Some(TargetResolution::Imported {
                module_path: imp.module_path.clone(),
                orig_name: word.to_string(),
            });
        }
    }

    // 3. Cursor directly on an item's declaration `selection_range` in `src`.
    if let Some((item, is_exported)) = find_item_at_selection(&items, cursor_range, None) {
        return Some(TargetResolution::DefinedInCurrent {
            orig_name: item.name.clone(),
            decl_range: item.selection_range,
            is_exported,
            is_field: item.kind == ItemKind::Field,
        });
    }

    // 4. Cursor on a local parameter or `let`/`expect` binding inside an enclosing item.
    let mut param_positions = HashSet::new();
    collect_param_decl_positions(tokens, &items, &mut param_positions);
    let scope = find_enclosing_scope(&items, cursor_tok.line, cursor_tok.col_start, word);
    let shadowed_by_param = is_shadowed_by_param_in_scope(
        &items,
        cursor_tok.line,
        cursor_tok.col_start,
        word,
    );
    if !is_preceded_by_dot(tokens, cursor_idx)
        && (param_positions.contains(&(cursor_tok.line, cursor_tok.col_start))
            || is_let_or_expect_binding(tokens, cursor_idx)
            || shadowed_by_param)
    {
        return Some(TargetResolution::Local {
            name: word.to_string(),
            scope_range: scope.map(|s| s.range),
        });
    }

    // 5. Defined in `src` (top-level item, enum variant, or field when accessed via `.field`).
    let allow_fields = is_preceded_by_dot(tokens, cursor_idx);
    if let Some((item, is_exported)) = find_defined_symbol(&items, word, allow_fields) {
        return Some(TargetResolution::DefinedInCurrent {
            orig_name: item.name.clone(),
            decl_range: item.selection_range,
            is_exported,
            is_field: item.kind == ItemKind::Field,
        });
    }

    // 6. Imported unqualified in `src` (`use mod.{Orig}` or `use mod.{Orig as Local}`).
    if !is_preceded_by_dot(tokens, cursor_idx) {
        for imp in &imports {
            for unq in &imp.unqualified {
                let local_name = unq.alias.as_deref().unwrap_or(unq.name.as_str());
                if local_name == word {
                    return Some(TargetResolution::Imported {
                        module_path: imp.module_path.clone(),
                        orig_name: unq.name.clone(),
                    });
                }
            }
        }
    }

    // 7. Module alias used as qualifier (`m` in `m.foo`).
    if !is_preceded_by_dot(tokens, cursor_idx)
        && cursor_idx + 1 < tokens.len()
        && tokens[cursor_idx + 1].kind == LexKind::Dot
    {
        for span in &use_spans {
            if let Some(alias_idx) = span.alias_tok {
                if tokens[alias_idx].text == word {
                    return Some(TargetResolution::ModuleAlias {
                        alias: word.to_string(),
                        decl_range: tok_range(&tokens[alias_idx]),
                    });
                }
            }
        }
    }

    // 8. Fallback: local variable / parameter inside enclosing top-level item.
    Some(TargetResolution::Local {
        name: word.to_string(),
        scope_range: scope.map(|s| s.range),
    })
}

/// Compute LSP `textDocument/references` locations across the current file and project.
pub fn find_references(
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
    include_declaration: bool,
) -> Value {
    if is_in_comment_or_string(src, line, character) {
        return json!([]);
    }

    let tokens = code_tokens(src);
    let Some(cursor_idx) = find_ident_token_at(&tokens, line, character) else {
        return json!([]);
    };

    if is_keyword(&tokens[cursor_idx].text) {
        return json!([]);
    }

    let Some(target) = resolve_target(src, &tokens, cursor_idx) else {
        return json!([]);
    };

    let cur_path = uri_to_path(file_uri);
    let cur_canon = cur_path.as_deref().map(canonical_path_or_self);
    let cur_uri = cur_path
        .as_deref()
        .and_then(path_to_uri)
        .unwrap_or_else(|| normalize_file_uri(file_uri));

    let mut locations: Vec<RefLocation> = Vec::new();

    match target {
        TargetResolution::Local { name, scope_range } => {
            collect_local_scope_refs(
                src,
                &cur_uri,
                &name,
                scope_range,
                include_declaration,
                &mut locations,
            );
        }
        TargetResolution::ModuleAlias { alias, decl_range } => {
            collect_module_alias_refs(
                src,
                &cur_uri,
                &alias,
                decl_range,
                include_declaration,
                &mut locations,
            );
        }
        TargetResolution::DefinedInCurrent {
            orig_name,
            decl_range,
            is_exported,
            is_field,
        } => {
            collect_defining_file_refs(
                src,
                &cur_uri,
                &orig_name,
                Some(decl_range),
                is_field,
                include_declaration,
                &mut locations,
            );

            if is_exported {
                if let (Some(root), Some(cpath)) = (project_root, cur_path.as_deref()) {
                    if let Some(mod_path) = module_path_for_file(cpath, root) {
                        for path in collect_project_file_candidates(root, open_buffers) {
                            let canon = canonical_path_or_self(&path);
                            if cur_canon.as_ref() == Some(&canon) {
                                continue;
                            }
                            let Some(other_src) = read_file_or_buffer(&path, open_buffers) else {
                                continue;
                            };
                            let Some(other_uri) = path_to_uri(&path) else {
                                continue;
                            };
                            collect_importing_file_refs(
                                &other_src,
                                &other_uri,
                                &mod_path,
                                &orig_name,
                                is_field,
                                &mut locations,
                            );
                        }
                    }
                }
            }
        }
        TargetResolution::Imported {
            module_path,
            orig_name,
        } => {
            let mut visited_canons: HashSet<PathBuf> = HashSet::new();
            let mut is_field = false;

            if let Some(root) = project_root {
                // 1. Search defining file if it belongs to the project (`lib/` or `validators/`).
                if let Some(def_path) = resolve_module_file(&module_path, root) {
                    if !is_dependency_file(&def_path, root) {
                        let def_canon = canonical_path_or_self(&def_path);
                        let is_cur = cur_canon.as_ref() == Some(&def_canon);
                        let def_src_opt = if is_cur {
                            Some(src.to_string())
                        } else {
                            read_file_or_buffer(&def_path, open_buffers)
                        };
                        if let Some(def_src) = def_src_opt {
                            let def_uri = if is_cur {
                                cur_uri.clone()
                            } else {
                                path_to_uri(&def_path).unwrap_or_default()
                            };
                            if !def_uri.is_empty() {
                                let def_items = parse_items(&def_src);
                                let def_item = find_defined_symbol(&def_items, &orig_name, true);
                                let decl_range = def_item.map(|(it, _)| it.selection_range);
                                is_field = def_item
                                    .map(|(it, _)| it.kind == ItemKind::Field)
                                    .unwrap_or(false);
                                collect_defining_file_refs(
                                    &def_src,
                                    &def_uri,
                                    &orig_name,
                                    decl_range,
                                    is_field,
                                    include_declaration,
                                    &mut locations,
                                );
                                visited_canons.insert(def_canon);
                            }
                        }
                    }
                }

                // 2. Search all project files importing `module_path`.
                for path in collect_project_file_candidates(root, open_buffers) {
                    let canon = canonical_path_or_self(&path);
                    if !visited_canons.insert(canon.clone()) {
                        continue;
                    }
                    let is_cur = cur_canon.as_ref() == Some(&canon);
                    let other_src_opt = if is_cur {
                        Some(src.to_string())
                    } else {
                        read_file_or_buffer(&path, open_buffers)
                    };
                    let Some(other_src) = other_src_opt else {
                        continue;
                    };
                    let other_uri = if is_cur {
                        cur_uri.clone()
                    } else {
                        match path_to_uri(&path) {
                            Some(u) => u,
                            None => continue,
                        }
                    };
                    collect_importing_file_refs(
                        &other_src,
                        &other_uri,
                        &module_path,
                        &orig_name,
                        is_field,
                        &mut locations,
                    );
                }
            }

            // Ensure current file is searched even if `project_root` is None or file is outside project.
            let cur_already_visited = cur_canon
                .as_ref()
                .map(|c| visited_canons.contains(c))
                .unwrap_or(false);
            if !cur_already_visited {
                collect_importing_file_refs(
                    src,
                    &cur_uri,
                    &module_path,
                    &orig_name,
                    is_field,
                    &mut locations,
                );
            }
        }
    }

    locations.sort_by(|a, b| {
        (&a.uri, a.start_line, a.start_char, a.end_line, a.end_char).cmp(&(
            &b.uri,
            b.start_line,
            b.start_char,
            b.end_line,
            b.end_char,
        ))
    });
    locations.dedup();

    Value::Array(locations.iter().map(RefLocation::to_json).collect())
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
        fn new(label: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "aiken_lsp_mux_refs_{label}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
            Self { root }
        }

        fn write_file(&self, rel: &str, content: &str) -> (PathBuf, String) {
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

    fn extract_locs(val: &Value) -> Vec<(String, u32, u32, u32)> {
        val.as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["uri"].as_str().unwrap().to_string(),
                    v["range"]["start"]["line"].as_u64().unwrap() as u32,
                    v["range"]["start"]["character"].as_u64().unwrap() as u32,
                    v["range"]["end"]["character"].as_u64().unwrap() as u32,
                )
            })
            .collect()
    }

    #[test]
    fn document_highlights_write_vs_read_and_ignores_comments_and_strings() {
        let src = r#"/// Docs mentioning add and total.
// Another comment with add and total.
pub fn add(x: Int, y: Int) -> Int {
  let total = x + y
  expect check = total
  let msg = "add total x"
  total + add(x, check)
}
"#;
        // Highlights for `add` (cursor on `pub fn add`, line 2 col 7)
        let hl_add = document_highlights(src, 2, 7);
        let arr = hl_add.as_array().unwrap();
        assert_eq!(arr.len(), 2, "must ignore comments and strings: {hl_add}");
        assert_eq!(arr[0]["range"]["start"]["line"], 2);
        assert_eq!(arr[0]["kind"], HIGHLIGHT_KIND_WRITE);
        assert_eq!(arr[1]["range"]["start"]["line"], 6);
        assert_eq!(arr[1]["kind"], HIGHLIGHT_KIND_READ);

        // Highlights for `total` (cursor on `let total`, line 3 col 6)
        let hl_total = document_highlights(src, 3, 6);
        let arr = hl_total.as_array().unwrap();
        assert_eq!(arr.len(), 3, "must ignore comments and strings: {hl_total}");
        assert_eq!(arr[0]["range"]["start"]["line"], 3);
        assert_eq!(arr[0]["kind"], HIGHLIGHT_KIND_WRITE);
        assert_eq!(arr[1]["range"]["start"]["line"], 4);
        assert_eq!(arr[1]["kind"], HIGHLIGHT_KIND_READ);
        assert_eq!(arr[2]["range"]["start"]["line"], 6);
        assert_eq!(arr[2]["kind"], HIGHLIGHT_KIND_READ);

        // Highlights for `expect check` (line 4 col 9)
        let hl_check = document_highlights(src, 4, 9);
        let arr = hl_check.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["range"]["start"]["line"], 4);
        assert_eq!(arr[0]["kind"], HIGHLIGHT_KIND_WRITE);
        assert_eq!(arr[1]["range"]["start"]["line"], 6);
        assert_eq!(arr[1]["kind"], HIGHLIGHT_KIND_READ);

        // Highlights for parameter `x` (line 2 col 11)
        let hl_x = document_highlights(src, 2, 11);
        let arr = hl_x.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["range"]["start"]["line"], 2);
        assert_eq!(arr[0]["kind"], HIGHLIGHT_KIND_WRITE);
        assert_eq!(arr[1]["range"]["start"]["line"], 3);
        assert_eq!(arr[1]["kind"], HIGHLIGHT_KIND_READ);
        assert_eq!(arr[2]["range"]["start"]["line"], 6);
        assert_eq!(arr[2]["kind"], HIGHLIGHT_KIND_READ);
    }

    #[test]
    fn document_highlights_returns_empty_on_keywords_comments_strings_and_non_idents() {
        let src = r#"// comment word
pub fn foo() -> Int {
  let s = "hello"
  42
}
"#;
        // Comment
        assert_eq!(document_highlights(src, 0, 5), json!([]));
        // Keywords: `pub`, `fn`, `let`
        assert_eq!(document_highlights(src, 1, 1), json!([]));
        assert_eq!(document_highlights(src, 1, 5), json!([]));
        assert_eq!(document_highlights(src, 2, 3), json!([]));
        // String literal
        assert_eq!(document_highlights(src, 2, 12), json!([]));
        // Numeric literal
        assert_eq!(document_highlights(src, 3, 2), json!([]));
        // Whitespace
        assert_eq!(document_highlights(src, 3, 0), json!([]));
    }

    #[test]
    fn find_references_cross_file_qualified_unqualified_aliased_and_include_decl() {
        let proj = TempProject::new("cross_file");

        let utils_src = r#"pub fn add(x: Int, y: Int) -> Int {
  x + y
}

pub fn inc(n: Int) -> Int {
  add(n, 1)
}
"#;
        let qual_src = r#"use math/utils as m

pub fn run() -> Int {
  // m.add in comment
  let s = "m.add"
  m.add(1, 2)
}
"#;
        let default_qual_src = r#"use math/utils

pub fn run_default() -> Int {
  utils.add(10, 20)
}
"#;
        let unqual_src = r#"use math/utils.{add}

pub fn sum3(a: Int, b: Int, c: Int) -> Int {
  add(add(a, b), c)
}
"#;
        let aliased_src = r#"use math/utils.{add as plus}

pub fn doubled(v: Int) -> Int {
  plus(v, v)
}
"#;
        let unrelated_src = r#"pub fn add(a: Int) -> Int {
  a + 1
}

pub fn caller() -> Int {
  add(5)
}
"#;

        let (_, utils_uri) = proj.write_file("lib/math/utils.ak", utils_src);
        let (_, qual_uri) = proj.write_file("lib/qualified.ak", qual_src);
        let (_, default_qual_uri) = proj.write_file("lib/default_qual.ak", default_qual_src);
        let (_, unqual_uri) = proj.write_file("lib/unqualified.ak", unqual_src);
        let (_, aliased_uri) = proj.write_file("lib/aliased.ak", aliased_src);
        let (_, unrelated_uri) = proj.write_file("lib/unrelated.ak", unrelated_src);

        let buffers = HashMap::new();

        // 1. Trigger from defining file `utils.ak` with `include_declaration: true`
        let res = find_references(
            utils_src,
            0,
            7,
            &utils_uri,
            Some(&proj.root),
            &buffers,
            true,
        );
        let locs = extract_locs(&res);

        let mut expected = vec![
            (utils_uri.clone(), 0, 7, 10),         // pub fn add
            (utils_uri.clone(), 5, 2, 5),          // add(n, 1)
            (qual_uri.clone(), 5, 4, 7),           // m.add
            (default_qual_uri.clone(), 3, 8, 11),  // utils.add
            (unqual_uri.clone(), 0, 16, 19),       // use math/utils.{add}
            (unqual_uri.clone(), 3, 2, 5),         // outer add(...)
            (unqual_uri.clone(), 3, 6, 9),         // inner add(...)
            (aliased_uri.clone(), 0, 16, 19),      // use math/utils.{add as plus}
            (aliased_uri.clone(), 3, 2, 6),        // plus(v, v)
        ];
        expected.sort();

        assert_eq!(locs, expected);
        assert!(
            !locs.iter().any(|(u, ..)| u == &unrelated_uri),
            "unrelated file must not appear"
        );

        // 2. Trigger from defining file with `include_declaration: false`
        let res_no_decl = find_references(
            utils_src,
            0,
            7,
            &utils_uri,
            Some(&proj.root),
            &buffers,
            false,
        );
        let locs_no_decl = extract_locs(&res_no_decl);
        let expected_no_decl: Vec<_> = expected
            .iter()
            .filter(|(u, line, start, _)| !(u == &utils_uri && *line == 0 && *start == 7))
            .cloned()
            .collect();
        assert_eq!(locs_no_decl, expected_no_decl);

        // 3. Trigger from aliased usage `plus` in `aliased.ak` -> identical full cross-file set!
        let res_from_alias = find_references(
            aliased_src,
            3,
            3,
            &aliased_uri,
            Some(&proj.root),
            &buffers,
            true,
        );
        assert_eq!(extract_locs(&res_from_alias), expected);

        // 4. Trigger from qualified usage `m.add` in `qualified.ak` -> identical set!
        let res_from_qual = find_references(
            qual_src,
            5,
            5,
            &qual_uri,
            Some(&proj.root),
            &buffers,
            true,
        );
        assert_eq!(extract_locs(&res_from_qual), expected);

        // 5. Trigger from qualified usage with `include_declaration: false` -> excludes decl in `utils.ak`!
        let res_from_qual_no_decl = find_references(
            qual_src,
            5,
            5,
            &qual_uri,
            Some(&proj.root),
            &buffers,
            false,
        );
        assert_eq!(extract_locs(&res_from_qual_no_decl), expected_no_decl);

        // 6. Trigger from inside `use math/utils.{add as plus}` (both on `add` and on `plus`)
        let res_from_use_orig = find_references(
            aliased_src,
            0,
            17,
            &aliased_uri,
            Some(&proj.root),
            &buffers,
            true,
        );
        assert_eq!(extract_locs(&res_from_use_orig), expected);

        let res_from_use_alias = find_references(
            aliased_src,
            0,
            24,
            &aliased_uri,
            Some(&proj.root),
            &buffers,
            true,
        );
        assert_eq!(extract_locs(&res_from_use_alias), expected);
    }

    #[test]
    fn find_references_private_symbol_stays_file_local() {
        let proj = TempProject::new("private_sym");

        let mod_src = r#"fn secret(x: Int) -> Int {
  x * 2
}

pub fn exposed(x: Int) -> Int {
  secret(x) + 1
}
"#;
        let other_src = r#"use helper.{secret}

pub fn other() -> Int {
  secret(1)
}
"#;

        let (_, mod_uri) = proj.write_file("lib/helper.ak", mod_src);
        let (_, other_uri) = proj.write_file("lib/other.ak", other_src);
        let buffers = HashMap::new();

        let res = find_references(mod_src, 0, 3, &mod_uri, Some(&proj.root), &buffers, true);
        let locs = extract_locs(&res);
        assert_eq!(
            locs,
            vec![(mod_uri.clone(), 0, 3, 9), (mod_uri.clone(), 5, 2, 8)]
        );
        assert!(!locs.iter().any(|(u, ..)| u == &other_uri));

        let res_no_decl =
            find_references(mod_src, 0, 3, &mod_uri, Some(&proj.root), &buffers, false);
        assert_eq!(extract_locs(&res_no_decl), vec![(mod_uri, 5, 2, 8)]);
    }

    #[test]
    fn find_references_exported_enum_variant_vs_opaque_enum_variant() {
        let proj = TempProject::new("enum_variants");

        let types_src = r#"pub type Color {
  Red
  Green
}

pub opaque type Secret {
  Hidden
}

pub fn default_color() -> Color {
  Red
}

fn make_secret() -> Secret {
  Hidden
}
"#;
        let user_src = r#"use types.{Red, Hidden}

pub fn check() -> Color {
  let _ = Hidden
  Red
}
"#;

        let (_, types_uri) = proj.write_file("lib/types.ak", types_src);
        let (_, user_uri) = proj.write_file("lib/user.ak", user_src);
        let buffers = HashMap::new();

        // `Red` is an exported variant of a `pub` non-opaque enum -> cross-file!
        let res_red = find_references(types_src, 1, 2, &types_uri, Some(&proj.root), &buffers, true);
        let locs_red = extract_locs(&res_red);
        let mut expected_red = vec![
            (types_uri.clone(), 1, 2, 5),
            (types_uri.clone(), 10, 2, 5),
            (user_uri.clone(), 0, 11, 14),
            (user_uri.clone(), 4, 2, 5),
        ];
        expected_red.sort();
        assert_eq!(locs_red, expected_red);

        // `Hidden` is inside a `pub opaque` enum -> file-local only!
        let res_hidden =
            find_references(types_src, 6, 2, &types_uri, Some(&proj.root), &buffers, true);
        let locs_hidden = extract_locs(&res_hidden);
        assert_eq!(
            locs_hidden,
            vec![
                (types_uri.clone(), 6, 2, 8),
                (types_uri.clone(), 14, 2, 8),
            ]
        );
        assert!(!locs_hidden.iter().any(|(u, ..)| u == &user_uri));
    }

    #[test]
    fn find_references_local_variable_restricted_to_enclosing_item() {
        let src = r#"pub fn first(value: Int) -> Int {
  let temp = value + 1
  temp + value
}

pub fn second(value: Int) -> Int {
  let temp = value * 2
  temp
}
"#;
        let uri = "file:///tmp/local_test.ak";
        let buffers = HashMap::new();

        // Parameter `value` inside `first` (line 0 col 13)
        let res = find_references(src, 0, 13, uri, None, &buffers, true);
        assert_eq!(
            extract_locs(&res),
            vec![
                (uri.to_string(), 0, 13, 18),
                (uri.to_string(), 1, 13, 18),
                (uri.to_string(), 2, 9, 14),
            ]
        );

        // Local `temp` inside `first` with `include_declaration: false`
        let res_temp = find_references(src, 1, 6, uri, None, &buffers, false);
        assert_eq!(extract_locs(&res_temp), vec![(uri.to_string(), 2, 2, 6)]);
    }

    #[test]
    fn find_references_respects_open_buffers_and_skips_dependency_definitions() {
        let proj = TempProject::new("buffers_and_deps");

        let dep_src = "pub fn map(xs: List<a>, f: fn(a) -> b) -> List<b> { [] }\n";
        let (_, dep_uri) =
            proj.write_file("build/packages/stdlib/lib/aiken/collection/list.ak", dep_src);

        let a_src = r#"use aiken/collection/list

pub fn f(xs: List<Int>) -> List<Int> {
  list.map(xs, fn(x) { x })
}
"#;
        let b_src_disk = r#"use aiken/collection/list.{map}

pub fn g(xs: List<Int>) -> List<Int> {
  xs
}
"#;
        let b_src_open = r#"use aiken/collection/list.{map}

pub fn g(xs: List<Int>) -> List<Int> {
  map(xs, fn(x) { x + 1 })
}
"#;
        let (_, a_uri) = proj.write_file("lib/a.ak", a_src);
        let (_, b_uri) = proj.write_file("lib/b.ak", b_src_disk);

        let mut buffers = HashMap::new();
        buffers.insert(b_uri.clone(), b_src_open.to_string());

        let res = find_references(a_src, 3, 7, &a_uri, Some(&proj.root), &buffers, true);
        let locs = extract_locs(&res);
        let mut expected = vec![
            (a_uri.clone(), 3, 7, 10),
            (b_uri.clone(), 0, 27, 30),
            (b_uri.clone(), 3, 2, 5),
        ];
        expected.sort();
        assert_eq!(locs, expected);
        assert!(
            !locs.iter().any(|(u, ..)| u == &dep_uri),
            "dependency file under build/packages must not be included as defining file"
        );
    }

    #[test]
    fn find_references_validator_param_vs_handler_param_scoping() {
        let src = r#"validator lock(owner: ByteArray) {
  spend(_d: Data, _r: Data, _ref: Data, tx: Data) {
    let ok = owner == tx
    ok
  }

  mint(_r: Data, _pid: Data, tx: Data) {
    owner == tx
  }
}
"#;
        let uri = "file:///tmp/lock.ak";
        let buffers = HashMap::new();

        // Validator param `owner` spans both handlers
        let res_owner = find_references(src, 0, 15, uri, None, &buffers, true);
        assert_eq!(
            extract_locs(&res_owner),
            vec![
                (uri.to_string(), 0, 15, 20),
                (uri.to_string(), 2, 13, 18),
                (uri.to_string(), 7, 4, 9),
            ]
        );

        // Handler param `tx` inside `spend` stays scoped to `spend` (not `mint`)
        let res_tx = find_references(src, 1, 40, uri, None, &buffers, true);
        assert_eq!(
            extract_locs(&res_tx),
            vec![
                (uri.to_string(), 1, 40, 42),
                (uri.to_string(), 2, 22, 24),
            ]
        );
    }

    #[test]
    fn find_references_returns_empty_on_keywords_comments_and_strings() {
        let src = r#"// foo in comment
pub fn foo() -> Int {
  let s = "foo"
  1
}
"#;
        let uri = "file:///tmp/kw_test.ak";
        let buffers = HashMap::new();
        assert_eq!(find_references(src, 0, 4, uri, None, &buffers, true), json!([]));
        assert_eq!(find_references(src, 1, 0, uri, None, &buffers, true), json!([]));
        assert_eq!(find_references(src, 2, 12, uri, None, &buffers, true), json!([]));
    }
}
