use crate::index::{
    byte_to_utf16_col, extract_word_at, find_item_by_name, is_in_comment_or_string, lex,
    list_project_files, parse_imports, parse_items, read_file_or_buffer, resolve_module_file,
    utf16_to_byte_col, ItemInfo, ItemKind, LexKind, LexToken,
};
use crate::project::{is_inside_build_packages, normalize_file_uri, path_to_uri, uri_to_path};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const AIKEN_KEYWORDS: &[&str] = &[
    "use",
    "pub",
    "opaque",
    "type",
    "fn",
    "validator",
    "test",
    "bench",
    "const",
    "let",
    "expect",
    "when",
    "is",
    "if",
    "else",
    "trace",
    "fail",
    "error",
    "todo",
    "as",
    "via",
    "and",
    "or",
    "once",
    "True",
    "False",
];

const EXTERNAL_PACKAGE_ERR: &str = "Cannot rename symbol defined in external package";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EditSpan {
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
}

impl EditSpan {
    fn from_token(tok: &LexToken) -> Self {
        Self {
            start_line: tok.line,
            start_char: tok.col_start,
            end_line: tok.line,
            end_char: tok.col_end,
        }
    }

    fn from_range(range: Range) -> Self {
        Self {
            start_line: range.start.line,
            start_char: range.start.character,
            end_line: range.end.line,
            end_char: range.end.character,
        }
    }

    fn to_text_edit_json(self, new_name: &str) -> Value {
        json!({
            "range": {
                "start": { "line": self.start_line, "character": self.start_char },
                "end": { "line": self.end_line, "character": self.end_char },
            },
            "newText": new_name,
        })
    }
}

#[derive(Debug, Clone)]
struct UnqualifiedSpan {
    orig_name: String,
    orig_idx: usize,
    alias: Option<(String, usize)>,
}

#[derive(Debug, Clone)]
struct ImportSpan {
    start_idx: usize,
    end_idx: usize,
    module_path: String,
    effective_alias: String,
    explicit_alias: Option<(String, usize)>,
    unqualified: Vec<UnqualifiedSpan>,
}

enum RenameReject {
    ExternalPackage,
    NotRenamable(String),
}

enum RenameTarget {
    ProjectPublic {
        def_path: PathBuf,
        module_path: Option<String>,
        name: String,
        is_field: bool,
    },
    CurrentFileTopLevel {
        name: String,
        is_field: bool,
    },
    LocalScoped {
        name: String,
        scope_range: Range,
        skip_header_selection: Option<Range>,
    },
    LocalSymbolAlias {
        alias: String,
        alias_tok_idx: usize,
    },
    LocalModuleAlias {
        alias: String,
        alias_tok_idx: usize,
    },
}

/// Handle LSP `textDocument/prepareRename`.
///
/// Returns `{ "range": ..., "placeholder": "<ident>" }` if the identifier at `(line, character)`
/// can be safely renamed, or `None` if renaming is disallowed at this position.
pub fn prepare_rename(
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    project_root: Option<&Path>,
) -> Option<Value> {
    if is_uri_in_build_packages(file_uri) {
        return None;
    }

    let tokens = code_tokens(src);
    let tok_idx = find_ident_at(src, &tokens, line, character)?;
    let tok = &tokens[tok_idx];

    let empty_buffers = HashMap::new();
    match resolve_target(
        src,
        &tokens,
        tok_idx,
        file_uri,
        project_root,
        &empty_buffers,
    ) {
        Ok(_) => Some(json!({
            "range": {
                "start": { "line": tok.line, "character": tok.col_start },
                "end": { "line": tok.line, "character": tok.col_end },
            },
            "placeholder": tok.text,
        })),
        Err(_) => None,
    }
}

/// Handle LSP `textDocument/rename`.
///
/// Validates `new_name` (identifier syntax + Aiken casing rules), refuses external package
/// definitions (except local import aliases), and returns an LSP `WorkspaceEdit` with
/// deduplicated, sorted token-level edits.
pub fn rename_symbol(
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    new_name: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Result<Value, String> {
    if is_uri_in_build_packages(file_uri) {
        return Err(EXTERNAL_PACKAGE_ERR.to_string());
    }

    let tokens = code_tokens(src);
    let tok_idx = find_ident_at(src, &tokens, line, character)
        .ok_or_else(|| "No renameable identifier at cursor position".to_string())?;
    let old_name = tokens[tok_idx].text.clone();

    let target = resolve_target(src, &tokens, tok_idx, file_uri, project_root, open_buffers)
        .map_err(|rej| match rej {
            RenameReject::ExternalPackage => EXTERNAL_PACKAGE_ERR.to_string(),
            RenameReject::NotRenamable(msg) => msg,
        })?;

    validate_new_name(&old_name, new_name)?;

    if new_name == old_name {
        return Ok(json!({ "changes": {} }));
    }

    let norm_current_uri = normalize_file_uri(file_uri);
    let current_path = uri_to_path(&norm_current_uri);
    let mut edits_by_uri: BTreeMap<String, BTreeSet<EditSpan>> = BTreeMap::new();

    match target {
        RenameTarget::LocalScoped {
            name,
            scope_range,
            skip_header_selection,
        } => {
            let enclosing = compute_enclosing_delims(&tokens);
            let spans = collect_scoped_edits(
                src,
                &tokens,
                &enclosing,
                &name,
                scope_range,
                skip_header_selection,
            );
            add_file_edits(&mut edits_by_uri, &norm_current_uri, spans);
        }
        RenameTarget::LocalModuleAlias {
            alias,
            alias_tok_idx,
        } => {
            let spans = collect_local_module_alias_edits(src, &tokens, &alias, alias_tok_idx);
            add_file_edits(&mut edits_by_uri, &norm_current_uri, spans);
        }
        RenameTarget::LocalSymbolAlias {
            alias,
            alias_tok_idx,
        } => {
            let spans = collect_local_symbol_alias_edits(src, &tokens, &alias, alias_tok_idx);
            add_file_edits(&mut edits_by_uri, &norm_current_uri, spans);
        }
        RenameTarget::CurrentFileTopLevel { name, is_field } => {
            let spans = collect_defining_file_edits(src, &tokens, &name, is_field);
            add_file_edits(&mut edits_by_uri, &norm_current_uri, spans);
        }
        RenameTarget::ProjectPublic {
            def_path,
            module_path,
            name,
            is_field,
        } => {
            let is_def_current = current_path
                .as_deref()
                .map(|cp| same_file(cp, &def_path))
                .unwrap_or(false);

            let (def_uri, def_src_owned) = if is_def_current {
                (norm_current_uri.clone(), None)
            } else {
                let uri = path_to_uri(&def_path).unwrap_or_else(|| norm_current_uri.clone());
                let content = read_file_or_buffer_norm(&def_path, open_buffers);
                (uri, content)
            };

            if is_def_current {
                let spans = collect_defining_file_edits(src, &tokens, &name, is_field);
                add_file_edits(&mut edits_by_uri, &def_uri, spans);
            } else if let Some(def_src) = def_src_owned.as_deref() {
                let def_tokens = code_tokens(def_src);
                let spans = collect_defining_file_edits(def_src, &def_tokens, &name, is_field);
                add_file_edits(&mut edits_by_uri, &def_uri, spans);
            }

            if let Some(root) = project_root {
                let target_mod =
                    module_path.or_else(|| file_to_module_path(&def_path, root));

                if let Some(mod_path) = target_mod {
                    let project_files = collect_candidate_project_files(root, open_buffers);
                    for other_path in project_files {
                        if same_file(&other_path, &def_path) {
                            continue;
                        }
                        let is_other_current = current_path
                            .as_deref()
                            .map(|cp| same_file(cp, &other_path))
                            .unwrap_or(false);

                        if is_other_current {
                            let spans =
                                collect_cross_file_edits(src, &mod_path, &name, is_field);
                            add_file_edits(&mut edits_by_uri, &norm_current_uri, spans);
                        } else if let Some(other_src) =
                            read_file_or_buffer_norm(&other_path, open_buffers)
                        {
                            let spans =
                                collect_cross_file_edits(&other_src, &mod_path, &name, is_field);
                            if !spans.is_empty() {
                                if let Some(other_uri) = path_to_uri(&other_path) {
                                    add_file_edits(&mut edits_by_uri, &other_uri, spans);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut changes = serde_json::Map::new();
    for (uri, spans) in edits_by_uri {
        if spans.is_empty() {
            continue;
        }
        let edits: Vec<Value> = spans
            .into_iter()
            .map(|s| s.to_text_edit_json(new_name))
            .collect();
        changes.insert(uri, Value::Array(edits));
    }

    Ok(json!({ "changes": Value::Object(changes) }))
}

fn add_file_edits(
    edits_by_uri: &mut BTreeMap<String, BTreeSet<EditSpan>>,
    uri: &str,
    spans: Vec<EditSpan>,
) {
    if spans.is_empty() {
        return;
    }
    let entry = edits_by_uri.entry(uri.to_string()).or_default();
    for span in spans {
        entry.insert(span);
    }
}

fn is_aiken_keyword(name: &str) -> bool {
    AIKEN_KEYWORDS.contains(&name)
}

fn validate_new_name(old_name: &str, new_name: &str) -> Result<(), String> {
    if new_name.is_empty() {
        return Err("New name cannot be empty".to_string());
    }
    let first = new_name.chars().next().unwrap();
    if first.is_ascii_digit() {
        return Err(format!(
            "Invalid identifier `{new_name}`: cannot start with a digit"
        ));
    }
    if !new_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(format!(
            "Invalid identifier `{new_name}`: must contain only ASCII letters, digits, and `_`"
        ));
    }
    if is_aiken_keyword(new_name) {
        return Err(format!(
            "Invalid identifier `{new_name}`: cannot use an Aiken keyword"
        ));
    }

    let old_first = old_name.chars().next().unwrap_or('_');
    if old_first.is_ascii_uppercase() {
        if !first.is_ascii_uppercase() {
            return Err(format!(
                "Invalid casing for `{new_name}`: types and constructors must start with an uppercase ASCII letter"
            ));
        }
    } else if !(first.is_ascii_lowercase() || first == '_') {
        return Err(format!(
            "Invalid casing for `{new_name}`: values, functions, and fields must start with a lowercase ASCII letter or `_`"
        ));
    }

    Ok(())
}

fn is_uri_in_build_packages(file_uri: &str) -> bool {
    if let Some(path) = uri_to_path(file_uri) {
        if is_inside_build_packages(&path) {
            return true;
        }
    }
    file_uri.contains("/build/packages/")
}

fn code_tokens(src: &str) -> Vec<LexToken> {
    lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect()
}

fn is_preceded_by_digit(src: &str, tok: &LexToken) -> bool {
    tok.byte_start > 0 && src.as_bytes()[tok.byte_start - 1].is_ascii_digit()
}

fn find_ident_at(src: &str, tokens: &[LexToken], line: u32, character: u32) -> Option<usize> {
    if is_in_comment_or_string(src, line, character) {
        return None;
    }

    // Verify with line-level word extraction that the cursor is not on a numeric literal like `0xabc` or `1_000`.
    if let Some(line_str) = src.lines().nth(line as usize) {
        let byte_col = utf16_to_byte_col(line_str, character);
        if let Some((word, start_b, _end_b)) = extract_word_at(line_str, byte_col) {
            let start_u16 = byte_to_utf16_col(line_str, start_b);
            if word.as_bytes().first().is_some_and(|b| b.is_ascii_digit())
                && character >= start_u16
            {
                return None;
            }
        }
    }

    let mut right_edge_match = None;
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.line != line || tok.kind != LexKind::Ident {
            continue;
        }
        if tok.col_start <= character && character < tok.col_end {
            if is_preceded_by_digit(src, tok) || is_aiken_keyword(&tok.text) || tok.text == "_" {
                return None;
            }
            return Some(idx);
        }
        if character == tok.col_end {
            right_edge_match = Some(idx);
        }
    }

    if let Some(idx) = right_edge_match {
        let tok = &tokens[idx];
        if !is_preceded_by_digit(src, tok) && !is_aiken_keyword(&tok.text) && tok.text != "_" {
            return Some(idx);
        }
    }

    None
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

fn parse_import_spans(tokens: &[LexToken]) -> Vec<ImportSpan> {
    let mut imports = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident && tokens[i].text == "use" {
            let start_idx = i;
            i += 1;
            if i >= tokens.len() || tokens[i].kind != LexKind::Ident {
                continue;
            }

            let mut mod_parts = vec![tokens[i].text.clone()];
            let mut end_idx = i;
            let mut line_end = tokens[i].line;
            i += 1;

            while i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Slash
                && tokens[i + 1].kind == LexKind::Ident
            {
                mod_parts.push(tokens[i + 1].text.clone());
                end_idx = i + 1;
                line_end = tokens[i + 1].line;
                i += 2;
            }
            let module_path = mod_parts.join("/");

            let mut unqualified = Vec::new();
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Dot
                && tokens[i + 1].kind == LexKind::LBrace
            {
                let close_b = find_matching_brace(tokens, i + 1);
                end_idx = close_b;
                line_end = tokens[close_b].line;
                let mut k = i + 2;
                while k < close_b {
                    if tokens[k].kind == LexKind::Ident {
                        let orig_name = tokens[k].text.clone();
                        let orig_idx = k;
                        let mut alias = None;
                        let mut next = k + 1;
                        if next + 1 < close_b
                            && tokens[next].kind == LexKind::Ident
                            && tokens[next].text == "as"
                            && tokens[next + 1].kind == LexKind::Ident
                        {
                            alias = Some((tokens[next + 1].text.clone(), next + 1));
                            next += 2;
                        }
                        unqualified.push(UnqualifiedSpan {
                            orig_name,
                            orig_idx,
                            alias,
                        });
                        k = next;
                    } else {
                        k += 1;
                    }
                }
                i = close_b + 1;
            }

            let mut explicit_alias = None;
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Ident
                && tokens[i].text == "as"
                && tokens[i + 1].kind == LexKind::Ident
                && tokens[i].line == line_end
            {
                explicit_alias = Some((tokens[i + 1].text.clone(), i + 1));
                end_idx = i + 1;
                i += 2;
            }

            let effective_alias = explicit_alias
                .as_ref()
                .map(|(a, _)| a.clone())
                .or_else(|| mod_parts.last().cloned())
                .unwrap_or_default();

            imports.push(ImportSpan {
                start_idx,
                end_idx,
                module_path,
                effective_alias,
                explicit_alias,
                unqualified,
            });
            continue;
        }
        i += 1;
    }

    imports
}

fn is_in_any_import(import_spans: &[ImportSpan], tok_idx: usize) -> bool {
    import_spans
        .iter()
        .any(|imp| imp.start_idx <= tok_idx && tok_idx <= imp.end_idx)
}

fn compute_enclosing_delims(tokens: &[LexToken]) -> Vec<Option<LexKind>> {
    let mut result = Vec::with_capacity(tokens.len());
    let mut stack: Vec<LexKind> = Vec::new();
    for tok in tokens {
        match tok.kind {
            LexKind::LBrace | LexKind::LParen | LexKind::LBracket => {
                result.push(stack.last().copied());
                stack.push(tok.kind);
            }
            LexKind::RBrace => {
                if stack.last() == Some(&LexKind::LBrace) {
                    stack.pop();
                }
                result.push(stack.last().copied());
            }
            LexKind::RParen => {
                if stack.last() == Some(&LexKind::LParen) {
                    stack.pop();
                }
                result.push(stack.last().copied());
            }
            LexKind::RBracket => {
                if stack.last() == Some(&LexKind::LBracket) {
                    stack.pop();
                }
                result.push(stack.last().copied());
            }
            _ => {
                result.push(stack.last().copied());
            }
        }
    }
    result
}

fn is_record_field_label(tokens: &[LexToken], enclosing: &[Option<LexKind>], idx: usize) -> bool {
    if enclosing.get(idx).copied().flatten() != Some(LexKind::LBrace) {
        return false;
    }
    let next_is_colon = tokens
        .get(idx + 1)
        .map(|t| t.kind == LexKind::Colon)
        .unwrap_or(false);
    if !next_is_colon {
        return false;
    }
    idx > 0 && matches!(tokens[idx - 1].kind, LexKind::LBrace | LexKind::Comma)
}

fn pos_le(a: Position, b: Position) -> bool {
    (a.line, a.character) <= (b.line, b.character)
}

fn tok_in_range(tok: &LexToken, range: Range) -> bool {
    let start = Position {
        line: tok.line,
        character: tok.col_start,
    };
    let end = Position {
        line: tok.line,
        character: tok.col_end,
    };
    pos_le(range.start, start) && pos_le(end, range.end)
}

fn tok_matches_range(tok: &LexToken, range: Range) -> bool {
    tok.line == range.start.line
        && tok.col_start == range.start.character
        && tok.line == range.end.line
        && tok.col_end == range.end.character
}

fn is_single_assignment_eq(tokens: &[LexToken], idx: usize) -> bool {
    if tokens[idx].kind != LexKind::Eq {
        return false;
    }
    if idx > 0 {
        let prev = &tokens[idx - 1];
        if matches!(prev.kind, LexKind::Eq | LexKind::LAngle | LexKind::RAngle)
            || prev.text == "!"
        {
            return false;
        }
    }
    if let Some(next) = tokens.get(idx + 1) {
        if matches!(next.kind, LexKind::Eq | LexKind::RAngle) {
            return false;
        }
    }
    true
}

fn extract_pattern_bindings(pat_tokens: &[LexToken], out: &mut HashSet<String>) {
    let mut brace_depth = 0usize;
    for (k, tok) in pat_tokens.iter().enumerate() {
        match tok.kind {
            LexKind::LBrace => brace_depth += 1,
            LexKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            LexKind::Ident => {
                if is_aiken_keyword(&tok.text) || tok.text == "_" {
                    continue;
                }
                let first = tok.text.chars().next().unwrap_or('A');
                if !(first.is_ascii_lowercase() || first == '_') {
                    continue;
                }
                let prev_is_dot = k > 0 && pat_tokens[k - 1].kind == LexKind::Dot;
                let next_is_dot = pat_tokens
                    .get(k + 1)
                    .map(|t| t.kind == LexKind::Dot)
                    .unwrap_or(false);
                if prev_is_dot || next_is_dot {
                    continue;
                }
                // Inside `{ field: pat }`, `field` is the field name, not a binding.
                let next_is_colon = pat_tokens
                    .get(k + 1)
                    .map(|t| t.kind == LexKind::Colon)
                    .unwrap_or(false);
                if brace_depth > 0 && next_is_colon {
                    continue;
                }
                out.insert(tok.text.clone());
            }
            _ => {}
        }
    }
}

fn extract_param_list_bindings(param_tokens: &[LexToken], out: &mut HashSet<String>) {
    let mut depth_paren = 0usize;
    let mut depth_brace = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_angle = 0usize;
    let mut seg_start = 0usize;

    let mut process_seg = |seg: &[LexToken]| {
        let mut d_p = 0usize;
        let mut d_b = 0usize;
        let mut d_k = 0usize;
        let mut d_a = 0usize;
        let mut pat_end = seg.len();
        for (i, t) in seg.iter().enumerate() {
            match t.kind {
                LexKind::LParen => d_p += 1,
                LexKind::RParen => d_p = d_p.saturating_sub(1),
                LexKind::LBrace => d_b += 1,
                LexKind::RBrace => d_b = d_b.saturating_sub(1),
                LexKind::LBracket => d_k += 1,
                LexKind::RBracket => d_k = d_k.saturating_sub(1),
                LexKind::LAngle => d_a += 1,
                LexKind::RAngle => d_a = d_a.saturating_sub(1),
                LexKind::Colon if d_p == 0 && d_b == 0 && d_k == 0 && d_a == 0 => {
                    pat_end = i;
                    break;
                }
                LexKind::Ident
                    if t.text == "via" && d_p == 0 && d_b == 0 && d_k == 0 && d_a == 0 =>
                {
                    pat_end = i;
                    break;
                }
                _ => {}
            }
        }
        extract_pattern_bindings(&seg[..pat_end], out);
    };

    for (idx, tok) in param_tokens.iter().enumerate() {
        match tok.kind {
            LexKind::LParen => depth_paren += 1,
            LexKind::RParen => depth_paren = depth_paren.saturating_sub(1),
            LexKind::LBrace => depth_brace += 1,
            LexKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            LexKind::LBracket => depth_bracket += 1,
            LexKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            LexKind::LAngle => depth_angle += 1,
            LexKind::RAngle => depth_angle = depth_angle.saturating_sub(1),
            LexKind::Comma
                if depth_paren == 0
                    && depth_brace == 0
                    && depth_bracket == 0
                    && depth_angle == 0 =>
            {
                process_seg(&param_tokens[seg_start..idx]);
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    if seg_start < param_tokens.len() {
        process_seg(&param_tokens[seg_start..]);
    }
}

/// Collect all local parameter and pattern bindings declared in `item`.
///
/// For `ItemKind::Validator`, only header parameters are collected (handler locals belong to
/// each individual handler).
fn collect_local_bindings(tokens: &[LexToken], item: &ItemInfo) -> HashSet<String> {
    let mut bindings = HashSet::new();

    let Some(start_idx) = tokens.iter().position(|t| tok_in_range(t, item.range)) else {
        return bindings;
    };
    let mut end_idx = start_idx;
    while end_idx < tokens.len() && tok_in_range(&tokens[end_idx], item.range) {
        end_idx += 1;
    }
    let slice = &tokens[start_idx..end_idx];

    // 1. Extract header parameters (first `(...)` before the opening `{`).
    let mut body_brace = None;
    let mut i = 0;
    while i < slice.len() {
        if slice[i].kind == LexKind::LParen {
            let close_p = find_matching_delim(slice, i, LexKind::LParen, LexKind::RParen);
            if close_p > i {
                extract_param_list_bindings(&slice[i + 1..close_p], &mut bindings);
            }
            i = close_p + 1;
            continue;
        }
        if slice[i].kind == LexKind::LBrace {
            body_brace = Some(i);
            break;
        }
        i += 1;
    }

    // For a Validator, only its own parameters are scoped to the whole validator.
    if item.kind == ItemKind::Validator {
        return bindings;
    }

    let Some(body_start) = body_brace else {
        return bindings;
    };
    let body_end = find_matching_brace(slice, body_start);

    // 2. Scan the body for `let`, `expect`, anonymous `fn(...)`, `if ... is`, and `when ... is`.
    let mut k = body_start + 1;
    while k < body_end {
        if slice[k].kind == LexKind::Ident {
            match slice[k].text.as_str() {
                "let" | "expect" => {
                    let is_expect = slice[k].text == "expect";
                    let pat_start = k + 1;
                    let mut p = pat_start;
                    let mut d_p = 0usize;
                    let mut d_b = 0usize;
                    let mut d_k = 0usize;
                    let mut colon_pos = None;
                    let mut eq_pos = None;

                    while p < body_end {
                        match slice[p].kind {
                            LexKind::LParen => d_p += 1,
                            LexKind::RParen => d_p = d_p.saturating_sub(1),
                            LexKind::LBrace => d_b += 1,
                            LexKind::RBrace => {
                                if d_b == 0 {
                                    break;
                                }
                                d_b -= 1;
                            }
                            LexKind::LBracket => d_k += 1,
                            LexKind::RBracket => d_k = d_k.saturating_sub(1),
                            LexKind::Colon if d_p == 0 && d_b == 0 && d_k == 0 => {
                                if colon_pos.is_none() {
                                    colon_pos = Some(p);
                                }
                            }
                            LexKind::Eq
                                if d_p == 0
                                    && d_b == 0
                                    && d_k == 0
                                    && is_single_assignment_eq(slice, p) =>
                            {
                                eq_pos = Some(p);
                                break;
                            }
                            LexKind::Ident
                                if is_expect
                                    && d_p == 0
                                    && d_b == 0
                                    && d_k == 0
                                    && matches!(
                                        slice[p].text.as_str(),
                                        "let"
                                            | "expect"
                                            | "when"
                                            | "if"
                                            | "trace"
                                            | "fail"
                                            | "error"
                                            | "todo"
                                    ) =>
                            {
                                break;
                            }
                            _ => {}
                        }
                        p += 1;
                    }

                    if let Some(eq_idx) = eq_pos {
                        let pat_end = colon_pos.unwrap_or(eq_idx);
                        if pat_start < pat_end {
                            extract_pattern_bindings(&slice[pat_start..pat_end], &mut bindings);
                        }
                        k = eq_idx + 1;
                        continue;
                    }
                }
                "fn" => {
                    if k + 1 < body_end && slice[k + 1].kind == LexKind::LParen {
                        let close_p =
                            find_matching_delim(slice, k + 1, LexKind::LParen, LexKind::RParen);
                        if close_p > k + 1 {
                            extract_param_list_bindings(&slice[k + 2..close_p], &mut bindings);
                        }
                        k = close_p + 1;
                        continue;
                    }
                }
                "is" => {
                    // `when <expr> is { <pat> -> <body> ... }` or `if <expr> is <pat> { ... }`
                    if k + 1 < body_end && slice[k + 1].kind == LexKind::LBrace {
                        let w_close = find_matching_brace(slice, k + 1);
                        extract_when_arm_bindings(slice, k + 2, w_close, &mut bindings);
                    } else {
                        // `if <expr> is <pat> [: Type] { ... }`
                        let pat_start = k + 1;
                        let mut p = pat_start;
                        let mut d_p = 0usize;
                        let mut d_k = 0usize;
                        let mut pat_end = None;
                        while p < body_end {
                            match slice[p].kind {
                                LexKind::LParen => d_p += 1,
                                LexKind::RParen => d_p = d_p.saturating_sub(1),
                                LexKind::LBracket => d_k += 1,
                                LexKind::RBracket => d_k = d_k.saturating_sub(1),
                                LexKind::LBrace if d_p == 0 && d_k == 0 => {
                                    // Could be a struct pattern `Datum { ... }` or body `{`.
                                    // If preceded by an uppercase Ident, skip the struct pattern braces.
                                    let is_struct_pat = p > pat_start
                                        && slice[p - 1].kind == LexKind::Ident
                                        && slice[p - 1]
                                            .text
                                            .chars()
                                            .next()
                                            .is_some_and(|c| c.is_ascii_uppercase());
                                    if is_struct_pat {
                                        p = find_matching_brace(slice, p) + 1;
                                        continue;
                                    }
                                    pat_end = Some(p);
                                    break;
                                }
                                LexKind::Colon if d_p == 0 && d_k == 0 => {
                                    pat_end = Some(p);
                                    break;
                                }
                                _ => {}
                            }
                            p += 1;
                        }
                        if let Some(pe) = pat_end {
                            if pat_start < pe {
                                extract_pattern_bindings(&slice[pat_start..pe], &mut bindings);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        k += 1;
    }

    bindings
}

fn extract_when_arm_bindings(
    slice: &[LexToken],
    start: usize,
    end: usize,
    out: &mut HashSet<String>,
) {
    let mut depth_brace = 0usize;
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut i = start;

    while i < end {
        match slice[i].kind {
            LexKind::LBrace => depth_brace += 1,
            LexKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            LexKind::LParen => depth_paren += 1,
            LexKind::RParen => depth_paren = depth_paren.saturating_sub(1),
            LexKind::LBracket => depth_bracket += 1,
            LexKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            LexKind::Arrow if depth_brace == 0 && depth_paren == 0 && depth_bracket == 0 => {
                // Walk backward to the start of this pattern (stop at previous line's body or `{`).
                let arrow_line = slice[i].line;
                let mut pat_start = i;
                let mut b_p = 0usize;
                let mut b_b = 0usize;
                let mut b_k = 0usize;
                let mut guard_if = None;
                while pat_start > start {
                    let prev = pat_start - 1;
                    match slice[prev].kind {
                        LexKind::RParen => b_p += 1,
                        LexKind::LParen => {
                            if b_p == 0 {
                                break;
                            }
                            b_p -= 1;
                        }
                        LexKind::RBrace => b_b += 1,
                        LexKind::LBrace => {
                            if b_b == 0 {
                                break;
                            }
                            b_b -= 1;
                        }
                        LexKind::RBracket => b_k += 1,
                        LexKind::LBracket => {
                            if b_k == 0 {
                                break;
                            }
                            b_k -= 1;
                        }
                        LexKind::Arrow if b_p == 0 && b_b == 0 && b_k == 0 => break,
                        LexKind::Ident
                            if b_p == 0 && b_b == 0 && b_k == 0 && slice[prev].text == "if" =>
                        {
                            guard_if = Some(prev);
                        }
                        _ => {
                            if b_p == 0 && b_b == 0 && b_k == 0 && slice[prev].line < arrow_line {
                                break;
                            }
                        }
                    }
                    pat_start = prev;
                }
                let pat_end = guard_if.unwrap_or(i);
                if pat_start < pat_end {
                    extract_pattern_bindings(&slice[pat_start..pat_end], out);
                }
            }
            _ => {}
        }
        i += 1;
    }
}

fn find_enclosing_scopes<'a>(
    items: &'a [ItemInfo],
    tok: &LexToken,
) -> (Option<&'a ItemInfo>, Option<&'a ItemInfo>) {
    for item in items {
        if !tok_in_range(tok, item.range) {
            continue;
        }
        match item.kind {
            ItemKind::Function | ItemKind::Test | ItemKind::Bench => {
                return (Some(item), None);
            }
            ItemKind::Validator => {
                for child in &item.children {
                    if tok_in_range(tok, child.range)
                        && matches!(child.kind, ItemKind::ValidatorHandler | ItemKind::Function)
                    {
                        return (Some(child), Some(item));
                    }
                }
                return (Some(item), None);
            }
            _ => {}
        }
    }
    (None, None)
}

fn find_item_at_definition<'a>(
    items: &'a [ItemInfo],
    tok: &LexToken,
) -> Option<(&'a ItemInfo, Option<&'a ItemInfo>)> {
    for item in items {
        if tok_matches_range(tok, item.selection_range) {
            return Some((item, None));
        }
        for child in &item.children {
            if tok_matches_range(tok, child.selection_range) {
                return Some((child, Some(item)));
            }
            for grandchild in &child.children {
                if tok_matches_range(tok, grandchild.selection_range) {
                    return Some((grandchild, Some(item)));
                }
            }
        }
    }
    None
}

fn find_field_by_name<'a>(items: &'a [ItemInfo], name: &str) -> Option<&'a ItemInfo> {
    for item in items {
        if item.kind == ItemKind::Field && item.name == name {
            return Some(item);
        }
        if let Some(found) = find_field_by_name(&item.children, name) {
            return Some(found);
        }
    }
    None
}

fn find_non_field_top_level_or_variant<'a>(
    items: &'a [ItemInfo],
    name: &str,
) -> Option<&'a ItemInfo> {
    for item in items {
        if item.name == name && !matches!(item.kind, ItemKind::Field | ItemKind::ValidatorHandler) {
            return Some(item);
        }
        for child in &item.children {
            if child.name == name && child.kind == ItemKind::EnumVariant {
                return Some(child);
            }
        }
    }
    None
}

fn resolve_target(
    src: &str,
    tokens: &[LexToken],
    tok_idx: usize,
    file_uri: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Result<RenameTarget, RenameReject> {
    if is_uri_in_build_packages(file_uri) {
        return Err(RenameReject::ExternalPackage);
    }

    let tok = &tokens[tok_idx];
    let import_spans = parse_import_spans(tokens);
    let items = parse_items(src);
    let enclosing = compute_enclosing_delims(tokens);
    let current_path = uri_to_path(file_uri);

    // 1. Inside a `use` import statement.
    for imp in &import_spans {
        if imp.start_idx <= tok_idx && tok_idx <= imp.end_idx {
            if let Some((alias, alias_idx)) = &imp.explicit_alias {
                if *alias_idx == tok_idx {
                    return Ok(RenameTarget::LocalModuleAlias {
                        alias: alias.clone(),
                        alias_tok_idx: *alias_idx,
                    });
                }
            }
            for u in &imp.unqualified {
                if let Some((alias, alias_idx)) = &u.alias {
                    if *alias_idx == tok_idx {
                        return Ok(RenameTarget::LocalSymbolAlias {
                            alias: alias.clone(),
                            alias_tok_idx: *alias_idx,
                        });
                    }
                }
                if u.orig_idx == tok_idx {
                    return resolve_imported_symbol(
                        &imp.module_path,
                        &u.orig_name,
                        project_root,
                        open_buffers,
                    );
                }
            }
            // Cursor is on a module path segment in `use a/b/c`.
            return Err(RenameReject::NotRenamable(
                "Cannot rename module path in import".to_string(),
            ));
        }
    }

    let (inner_scope, outer_scope) = find_enclosing_scopes(&items, tok);

    let is_locally_bound_in_scope = |name: &str| -> Option<(&ItemInfo, Range)> {
        let first = name.chars().next().unwrap_or('A');
        if !(first.is_ascii_lowercase() || first == '_') {
            return None;
        }
        if let Some(inner) = inner_scope {
            if collect_local_bindings(tokens, inner).contains(name) {
                return Some((inner, inner.range));
            }
        }
        if let Some(outer) = outer_scope {
            if collect_local_bindings(tokens, outer).contains(name) {
                return Some((outer, outer.range));
            }
        }
        None
    };

    // 2. Qualified access `qual.member`.
    let prev_is_dot = tok_idx > 0 && tokens[tok_idx - 1].kind == LexKind::Dot;
    let next_is_dot = tokens
        .get(tok_idx + 1)
        .map(|t| t.kind == LexKind::Dot)
        .unwrap_or(false);

    if prev_is_dot
        && tok_idx >= 2
        && tokens[tok_idx - 2].kind == LexKind::Ident
        && (tok_idx < 3 || tokens[tok_idx - 3].kind != LexKind::Dot)
    {
        let qual = &tokens[tok_idx - 2].text;
        if is_locally_bound_in_scope(qual).is_none() {
            if let Some(imp) = import_spans.iter().find(|imp| imp.effective_alias == *qual) {
                return resolve_imported_symbol(
                    &imp.module_path,
                    &tok.text,
                    project_root,
                    open_buffers,
                );
            }
        }
    }

    if !prev_is_dot && next_is_dot {
        // Could be a local var (`datum.field`), top-level const (`cfg.field`), or module alias (`m.fn`).
        if is_locally_bound_in_scope(&tok.text).is_none()
            && find_non_field_top_level_or_variant(&items, &tok.text).is_none()
        {
            if let Some(imp) = import_spans
                .iter()
                .find(|imp| imp.effective_alias == tok.text)
            {
                if let Some((alias, alias_idx)) = &imp.explicit_alias {
                    return Ok(RenameTarget::LocalModuleAlias {
                        alias: alias.clone(),
                        alias_tok_idx: *alias_idx,
                    });
                }
                if let Some(root) = project_root {
                    if let Some(mod_file) = resolve_module_file(&imp.module_path, root) {
                        if is_inside_build_packages(&mod_file) {
                            return Err(RenameReject::ExternalPackage);
                        }
                    }
                }
                return Err(RenameReject::NotRenamable(
                    "Cannot rename module qualifier without an explicit `as` alias".to_string(),
                ));
            }
        }
    }

    // 3. Cursor directly on an item definition's selection range.
    if let Some((def_item, parent_item)) = find_item_at_definition(&items, tok) {
        if let Some(parent) = parent_item {
            match def_item.kind {
                ItemKind::Function | ItemKind::ValidatorHandler => {
                    return Ok(RenameTarget::LocalScoped {
                        name: def_item.name.clone(),
                        scope_range: parent.range,
                        skip_header_selection: None,
                    });
                }
                ItemKind::Field => {
                    return Ok(make_current_file_target(
                        &def_item.name,
                        def_item.is_pub,
                        true,
                        current_path.as_deref(),
                        project_root,
                    ));
                }
                ItemKind::EnumVariant => {
                    return Ok(make_current_file_target(
                        &def_item.name,
                        def_item.is_pub,
                        false,
                        current_path.as_deref(),
                        project_root,
                    ));
                }
                _ => {}
            }
        } else {
            return Ok(make_current_file_target(
                &def_item.name,
                def_item.is_pub,
                false,
                current_path.as_deref(),
                project_root,
            ));
        }
    }

    // 4. Struct field access (`x.field`) or record field label (`Type { field: val }`).
    if prev_is_dot || is_record_field_label(tokens, &enclosing, tok_idx) {
        if let Some(field) = find_field_by_name(&items, &tok.text) {
            return Ok(make_current_file_target(
                &field.name,
                field.is_pub,
                true,
                current_path.as_deref(),
                project_root,
            ));
        }
        return Ok(RenameTarget::CurrentFileTopLevel {
            name: tok.text.clone(),
            is_field: true,
        });
    }

    // 5. Local variable / parameter inside enclosing scope.
    if let Some((scope_item, scope_range)) = is_locally_bound_in_scope(&tok.text) {
        return Ok(RenameTarget::LocalScoped {
            name: tok.text.clone(),
            scope_range,
            skip_header_selection: Some(scope_item.selection_range),
        });
    }

    // 6. Top-level item or enum variant defined in the current file.
    if let Some(item) = find_non_field_top_level_or_variant(&items, &tok.text) {
        return Ok(make_current_file_target(
            &item.name,
            item.is_pub,
            false,
            current_path.as_deref(),
            project_root,
        ));
    }

    // 7. Nested helper function inside the same validator.
    if let Some(outer) = outer_scope {
        if outer.kind == ItemKind::Validator {
            if outer
                .children
                .iter()
                .any(|c| c.kind == ItemKind::Function && c.name == tok.text)
            {
                return Ok(RenameTarget::LocalScoped {
                    name: tok.text.clone(),
                    scope_range: outer.range,
                    skip_header_selection: None,
                });
            }
        }
    }

    // 8. Unqualified import (local alias or direct import).
    for imp in &import_spans {
        for u in &imp.unqualified {
            if let Some((alias, alias_idx)) = &u.alias {
                if *alias == tok.text {
                    return Ok(RenameTarget::LocalSymbolAlias {
                        alias: alias.clone(),
                        alias_tok_idx: *alias_idx,
                    });
                }
            } else if u.orig_name == tok.text {
                return resolve_imported_symbol(
                    &imp.module_path,
                    &u.orig_name,
                    project_root,
                    open_buffers,
                );
            }
        }
    }

    // 9. Fallback: if inside a function/handler and lowercase, scope locally; else current file.
    if let Some(inner) = inner_scope {
        let first = tok.text.chars().next().unwrap_or('A');
        if first.is_ascii_lowercase() || first == '_' {
            return Ok(RenameTarget::LocalScoped {
                name: tok.text.clone(),
                scope_range: inner.range,
                skip_header_selection: Some(inner.selection_range),
            });
        }
    }

    Ok(RenameTarget::CurrentFileTopLevel {
        name: tok.text.clone(),
        is_field: false,
    })
}

fn make_current_file_target(
    name: &str,
    is_pub: bool,
    is_field: bool,
    current_path: Option<&Path>,
    project_root: Option<&Path>,
) -> RenameTarget {
    if is_pub {
        if let (Some(cp), Some(root)) = (current_path, project_root) {
            let mod_path = file_to_module_path(cp, root);
            return RenameTarget::ProjectPublic {
                def_path: cp.to_path_buf(),
                module_path: mod_path,
                name: name.to_string(),
                is_field,
            };
        }
    }
    RenameTarget::CurrentFileTopLevel {
        name: name.to_string(),
        is_field,
    }
}

fn resolve_imported_symbol(
    mod_path: &str,
    sym_name: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Result<RenameTarget, RenameReject> {
    if let Some(root) = project_root {
        if let Some(mod_file) = resolve_module_file(mod_path, root) {
            if is_inside_build_packages(&mod_file) {
                return Err(RenameReject::ExternalPackage);
            }
            let is_field = read_file_or_buffer_norm(&mod_file, open_buffers)
                .map(|s| {
                    let items = parse_items(&s);
                    find_item_by_name(&items, sym_name)
                        .map(|it| it.kind == ItemKind::Field)
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            return Ok(RenameTarget::ProjectPublic {
                def_path: mod_file,
                module_path: Some(mod_path.to_string()),
                name: sym_name.to_string(),
                is_field,
            });
        }
    }
    Ok(RenameTarget::CurrentFileTopLevel {
        name: sym_name.to_string(),
        is_field: false,
    })
}

fn collect_shadowed_ranges(
    tokens: &[LexToken],
    items: &[ItemInfo],
    name: &str,
) -> Vec<Range> {
    let first = name.chars().next().unwrap_or('A');
    if !(first.is_ascii_lowercase() || first == '_') {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    for item in items {
        match item.kind {
            ItemKind::Function | ItemKind::Test | ItemKind::Bench => {
                if collect_local_bindings(tokens, item).contains(name) {
                    ranges.push(item.range);
                }
            }
            ItemKind::Validator => {
                if collect_local_bindings(tokens, item).contains(name) {
                    ranges.push(item.range);
                } else {
                    for child in &item.children {
                        if matches!(child.kind, ItemKind::ValidatorHandler | ItemKind::Function)
                            && collect_local_bindings(tokens, child).contains(name)
                        {
                            ranges.push(child.range);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    ranges
}

fn collect_scoped_edits(
    src: &str,
    tokens: &[LexToken],
    enclosing: &[Option<LexKind>],
    name: &str,
    scope_range: Range,
    skip_header_selection: Option<Range>,
) -> Vec<EditSpan> {
    let mut edits = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != name {
            continue;
        }
        if !tok_in_range(tok, scope_range) {
            continue;
        }
        if let Some(skip_sel) = skip_header_selection {
            if tok_matches_range(tok, skip_sel) {
                continue;
            }
        }
        if is_preceded_by_digit(src, tok) {
            continue;
        }
        if i > 0 && tokens[i - 1].kind == LexKind::Dot {
            continue;
        }
        if is_record_field_label(tokens, enclosing, i) {
            continue;
        }
        edits.push(EditSpan::from_token(tok));
    }
    edits
}

fn collect_local_module_alias_edits(
    src: &str,
    tokens: &[LexToken],
    alias: &str,
    alias_tok_idx: usize,
) -> Vec<EditSpan> {
    let import_spans = parse_import_spans(tokens);
    let items = parse_items(src);
    let shadowed = collect_shadowed_ranges(tokens, &items, alias);

    let mut edits = Vec::new();
    if let Some(alias_tok) = tokens.get(alias_tok_idx) {
        edits.push(EditSpan::from_token(alias_tok));
    }

    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != alias {
            continue;
        }
        if is_in_any_import(&import_spans, i) || is_preceded_by_digit(src, tok) {
            continue;
        }
        let prev_is_dot = i > 0 && tokens[i - 1].kind == LexKind::Dot;
        let next_is_dot = tokens
            .get(i + 1)
            .map(|t| t.kind == LexKind::Dot)
            .unwrap_or(false);
        if prev_is_dot || !next_is_dot {
            continue;
        }
        if shadowed.iter().any(|r| tok_in_range(tok, *r)) {
            continue;
        }
        edits.push(EditSpan::from_token(tok));
    }

    edits
}

fn collect_local_symbol_alias_edits(
    src: &str,
    tokens: &[LexToken],
    alias: &str,
    alias_tok_idx: usize,
) -> Vec<EditSpan> {
    let import_spans = parse_import_spans(tokens);
    let items = parse_items(src);
    let enclosing = compute_enclosing_delims(tokens);
    let shadowed = collect_shadowed_ranges(tokens, &items, alias);

    let mut edits = Vec::new();
    if let Some(alias_tok) = tokens.get(alias_tok_idx) {
        edits.push(EditSpan::from_token(alias_tok));
    }

    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != alias {
            continue;
        }
        if is_in_any_import(&import_spans, i) || is_preceded_by_digit(src, tok) {
            continue;
        }
        if i > 0 && tokens[i - 1].kind == LexKind::Dot {
            continue;
        }
        if is_record_field_label(tokens, &enclosing, i) {
            continue;
        }
        if shadowed.iter().any(|r| tok_in_range(tok, *r)) {
            continue;
        }
        edits.push(EditSpan::from_token(tok));
    }

    edits
}

fn collect_defining_file_edits(
    src: &str,
    tokens: &[LexToken],
    name: &str,
    is_field: bool,
) -> Vec<EditSpan> {
    let import_spans = parse_import_spans(tokens);
    let items = parse_items(src);
    let enclosing = compute_enclosing_delims(tokens);
    let shadowed = if is_field {
        Vec::new()
    } else {
        collect_shadowed_ranges(tokens, &items, name)
    };
    let top_level_selection = find_non_field_top_level_or_variant(&items, name)
        .map(|it| it.selection_range);

    let mut edits = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != name {
            continue;
        }
        if is_in_any_import(&import_spans, i) || is_preceded_by_digit(src, tok) {
            continue;
        }

        if is_field {
            let prev_is_dot = i > 0 && tokens[i - 1].kind == LexKind::Dot;
            let is_label = is_record_field_label(tokens, &enclosing, i);
            let is_def = find_field_by_name(&items, name)
                .map(|f| tok_matches_range(tok, f.selection_range))
                .unwrap_or(false);
            if prev_is_dot || is_label || is_def {
                edits.push(EditSpan::from_token(tok));
            }
            continue;
        }

        if i > 0 && tokens[i - 1].kind == LexKind::Dot {
            continue;
        }
        if is_record_field_label(tokens, &enclosing, i) {
            continue;
        }
        let is_own_def = top_level_selection
            .map(|sel| tok_matches_range(tok, sel))
            .unwrap_or(false);
        if !is_own_def && shadowed.iter().any(|r| tok_in_range(tok, *r)) {
            continue;
        }
        edits.push(EditSpan::from_token(tok));
    }

    edits
}

fn collect_cross_file_edits(
    other_src: &str,
    target_mod: &str,
    old_name: &str,
    is_field: bool,
) -> Vec<EditSpan> {
    let imports = parse_imports(other_src);
    let matching_imports: Vec<_> = imports
        .iter()
        .filter(|imp| imp.module_path == target_mod)
        .collect();
    if matching_imports.is_empty() {
        return Vec::new();
    }

    let mut edits = Vec::new();
    let mut qualifiers: HashSet<String> = HashSet::new();
    let mut imported_unqualified_without_alias = false;

    for imp in &matching_imports {
        qualifiers.insert(imp.effective_alias.clone());
        for u in &imp.unqualified {
            if u.name == old_name {
                edits.push(EditSpan::from_range(u.range));
                if u.alias.is_none() {
                    imported_unqualified_without_alias = true;
                }
            }
        }
    }

    let tokens = code_tokens(other_src);
    let import_spans = parse_import_spans(&tokens);
    let items = parse_items(other_src);
    let enclosing = compute_enclosing_delims(&tokens);

    let shadowed_name_ranges = if imported_unqualified_without_alias && !is_field {
        collect_shadowed_ranges(&tokens, &items, old_name)
    } else {
        Vec::new()
    };
    let top_level_shadows_name = find_non_field_top_level_or_variant(&items, old_name).is_some();

    let mut shadowed_qual_ranges: HashMap<String, Vec<Range>> = HashMap::new();
    for qual in &qualifiers {
        shadowed_qual_ranges.insert(
            qual.clone(),
            collect_shadowed_ranges(&tokens, &items, qual),
        );
    }

    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != LexKind::Ident || tok.text != old_name {
            continue;
        }
        if is_in_any_import(&import_spans, i) || is_preceded_by_digit(other_src, tok) {
            continue;
        }

        // Qualified reference: `mod_alias.old_name`
        if i >= 2
            && tokens[i - 1].kind == LexKind::Dot
            && tokens[i - 2].kind == LexKind::Ident
            && (i < 3 || tokens[i - 3].kind != LexKind::Dot)
        {
            let qual = &tokens[i - 2].text;
            if qualifiers.contains(qual) {
                let qual_shadowed = shadowed_qual_ranges
                    .get(qual)
                    .map(|rs| rs.iter().any(|r| tok_in_range(&tokens[i - 2], *r)))
                    .unwrap_or(false);
                if !qual_shadowed {
                    edits.push(EditSpan::from_token(tok));
                }
            } else if is_field {
                edits.push(EditSpan::from_token(tok));
            }
            continue;
        }

        if is_field {
            if is_record_field_label(&tokens, &enclosing, i) {
                edits.push(EditSpan::from_token(tok));
            }
            continue;
        }

        if imported_unqualified_without_alias && !top_level_shadows_name {
            if i > 0 && tokens[i - 1].kind == LexKind::Dot {
                continue;
            }
            if is_record_field_label(&tokens, &enclosing, i) {
                continue;
            }
            if shadowed_name_ranges.iter().any(|r| tok_in_range(tok, *r)) {
                continue;
            }
            edits.push(EditSpan::from_token(tok));
        }
    }

    edits
}

fn file_to_module_path(file_path: &Path, project_root: &Path) -> Option<String> {
    let canonical_file = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());
    let canonical_root =
        fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());

    for (f, r) in [
        (canonical_file.as_path(), canonical_root.as_path()),
        (file_path, project_root),
    ] {
        for subdir in ["lib", "validators"] {
            let base = r.join(subdir);
            if let Ok(rel) = f.strip_prefix(&base) {
                let mod_path = rel
                    .to_string_lossy()
                    .replace('\\', "/")
                    .trim_end_matches(".ak")
                    .to_string();
                if !mod_path.is_empty() {
                    return Some(mod_path);
                }
            }
        }
    }
    None
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

fn read_file_or_buffer_norm(
    path: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<String> {
    if let Some(uri) = path_to_uri(path) {
        if let Some(buf) = open_buffers.get(&uri) {
            return Some(buf.clone());
        }
    }
    for (k, v) in open_buffers {
        if let Some(bp) = uri_to_path(k) {
            if same_file(&bp, path) {
                return Some(v.clone());
            }
        }
    }
    read_file_or_buffer(path, open_buffers)
}

fn collect_candidate_project_files(
    project_root: &Path,
    open_buffers: &HashMap<String, String>,
) -> Vec<PathBuf> {
    let mut files = list_project_files(project_root);
    let canonical_root =
        fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());

    for uri in open_buffers.keys() {
        if let Some(path) = uri_to_path(uri) {
            if path.extension().and_then(|e| e.to_str()) != Some("ak") {
                continue;
            }
            if is_inside_build_packages(&path) {
                continue;
            }
            let cp = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if (cp.starts_with(&canonical_root) || path.starts_with(project_root))
                && !files.iter().any(|existing| same_file(existing, &path))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_project(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aiken_lsp_mux_rename_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::create_dir_all(dir.join("validators")).unwrap();
        fs::write(dir.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
        dir
    }

    /// Apply LSP TextEdits (for a single file) to verify the exact resulting source text.
    fn apply_edits(src: &str, edits: &[Value]) -> String {
        let lines: Vec<&str> = src.split('\n').collect();
        let mut line_starts = Vec::with_capacity(lines.len());
        let mut offset = 0usize;
        for l in &lines {
            line_starts.push(offset);
            offset += l.len() + 1;
        }

        let mut byte_edits: Vec<(usize, usize, String)> = edits
            .iter()
            .map(|e| {
                let sl = e["range"]["start"]["line"].as_u64().unwrap() as usize;
                let sc = e["range"]["start"]["character"].as_u64().unwrap() as u32;
                let el = e["range"]["end"]["line"].as_u64().unwrap() as usize;
                let ec = e["range"]["end"]["character"].as_u64().unwrap() as u32;
                let start = line_starts[sl] + utf16_to_byte_col(lines[sl], sc);
                let end = line_starts[el] + utf16_to_byte_col(lines[el], ec);
                let new_text = e["newText"].as_str().unwrap().to_string();
                (start, end, new_text)
            })
            .collect();

        // Apply from back to front so offsets stay valid.
        byte_edits.sort_by(|a, b| b.0.cmp(&a.0));
        let mut out = src.to_string();
        for (start, end, new_text) in byte_edits {
            out.replace_range(start..end, &new_text);
        }
        out
    }

    #[test]
    fn prepare_rename_accepts_valid_ident_and_rejects_keyword_comment_and_dep() {
        let src = "// comment word\npub fn compute(val: Int) -> Int {\n  let msg = \"val\"\n  val + 1\n}\n";
        let uri = "file:///tmp/proj/lib/sample.ak";

        // Valid identifier: `compute` at line 1, col 7
        let res = prepare_rename(src, 1, 7, uri, None).expect("compute should be renameable");
        assert_eq!(res["placeholder"], "compute");
        assert_eq!(res["range"]["start"]["line"], 1);
        assert_eq!(res["range"]["start"]["character"], 7);
        assert_eq!(res["range"]["end"]["line"], 1);
        assert_eq!(res["range"]["end"]["character"], 14);

        // Keyword: `pub` at line 1, col 0; `fn` at line 1, col 4; `let` at line 2, col 2
        assert!(prepare_rename(src, 1, 0, uri, None).is_none());
        assert!(prepare_rename(src, 1, 4, uri, None).is_none());
        assert!(prepare_rename(src, 2, 2, uri, None).is_none());

        // Inside comment: `word` at line 0, col 11
        assert!(prepare_rename(src, 0, 11, uri, None).is_none());

        // Inside string literal: `"val"` at line 2, col 14
        assert!(prepare_rename(src, 2, 14, uri, None).is_none());

        // Inside build/packages/*
        let dep_uri = "file:///tmp/proj/build/packages/aiken-lang-stdlib/lib/aiken/list.ak";
        assert!(prepare_rename(src, 1, 7, dep_uri, None).is_none());
    }

    #[test]
    fn prepare_rename_rejects_stdlib_import_but_allows_local_alias() {
        let root = make_temp_project("stdlib_alias");
        let dep_dir = root.join("build/packages/aiken-lang-stdlib/lib/aiken/collection");
        fs::create_dir_all(&dep_dir).unwrap();
        fs::write(
            dep_dir.join("list.ak"),
            "pub fn has(xs: List<a>, x: a) -> Bool { True }\n",
        )
        .unwrap();

        let main_path = root.join("validators/main.ak");
        let src = "\
use aiken/collection/list as l
use aiken/collection/list.{has, has as list_has}

pub fn check(xs: List<Int>) -> Bool {
  l.has(xs, 1) && has(xs, 2) && list_has(xs, 3)
}
";
        fs::write(&main_path, src).unwrap();
        let uri = path_to_uri(&main_path).unwrap();

        // `has` in `use ... {has, ...}` -> external stdlib symbol, must reject
        assert!(prepare_rename(src, 1, 27, &uri, Some(&root)).is_none());
        // `has` in `l.has(...)` -> external stdlib symbol, must reject
        assert!(prepare_rename(src, 4, 4, &uri, Some(&root)).is_none());
        // `has` in `has(xs, 2)` -> external stdlib symbol, must reject
        assert!(prepare_rename(src, 4, 18, &uri, Some(&root)).is_none());

        // `l` in `use ... as l` and `l.has(...)` -> local module alias, allowed!
        let mod_alias_prep = prepare_rename(src, 0, 29, &uri, Some(&root))
            .expect("local module alias should be renameable");
        assert_eq!(mod_alias_prep["placeholder"], "l");

        // `list_has` in `use ... as list_has` and `list_has(xs, 3)` -> local symbol alias, allowed!
        let sym_alias_prep = prepare_rename(src, 4, 34, &uri, Some(&root))
            .expect("local import alias should be renameable");
        assert_eq!(sym_alias_prep["placeholder"], "list_has");

        // Renaming external `has` returns Err
        let err = rename_symbol(src, 4, 18, &uri, "contains", Some(&root), &HashMap::new())
            .expect_err("renaming external stdlib symbol must fail");
        assert!(err.contains("external package"));

        // Renaming local alias `list_has` -> `has_item` only edits the current file
        let edit = rename_symbol(src, 4, 34, &uri, "has_item", Some(&root), &HashMap::new())
            .expect("renaming local import alias should succeed");
        let changes = edit["changes"].as_object().unwrap();
        assert_eq!(changes.len(), 1);
        let updated = apply_edits(src, changes[&uri].as_array().unwrap());
        assert!(updated.contains("use aiken/collection/list.{has, has as has_item}"));
        assert!(updated.contains("l.has(xs, 1) && has(xs, 2) && has_item(xs, 3)"));

        // Renaming local module alias `l` -> `lst` updates `as l` and `l.has`
        let mod_edit = rename_symbol(src, 0, 29, &uri, "lst", Some(&root), &HashMap::new())
            .expect("renaming local module alias should succeed");
        let mod_updated = apply_edits(src, mod_edit["changes"][&uri].as_array().unwrap());
        assert!(mod_updated.contains("use aiken/collection/list as lst"));
        assert!(mod_updated.contains("lst.has(xs, 1)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_symbol_validates_identifier_and_aiken_casing() {
        let src = "pub type Datum {\n  owner: ByteArray,\n}\npub fn add(x: Int) -> Int {\n  x + 1\n}\n";
        let uri = "file:///tmp/proj/lib/casing.ak";
        let buffers = HashMap::new();

        // Lowercase for Type `Datum` -> must fail
        assert!(rename_symbol(src, 0, 9, uri, "datum", None, &buffers).is_err());
        // Uppercase for fn `add` -> must fail
        assert!(rename_symbol(src, 3, 7, uri, "Add", None, &buffers).is_err());
        // Empty, leading digit, invalid char, keyword -> all fail
        assert!(rename_symbol(src, 3, 7, uri, "", None, &buffers).is_err());
        assert!(rename_symbol(src, 3, 7, uri, "1add", None, &buffers).is_err());
        assert!(rename_symbol(src, 3, 7, uri, "add-one", None, &buffers).is_err());
        assert!(rename_symbol(src, 3, 7, uri, "when", None, &buffers).is_err());
        assert!(rename_symbol(src, 0, 9, uri, "True", None, &buffers).is_err());

        // Valid uppercase for Type -> succeeds
        assert!(rename_symbol(src, 0, 9, uri, "VaultDatum", None, &buffers).is_ok());
        // Valid lowercase / leading `_` for fn -> succeeds
        assert!(rename_symbol(src, 3, 7, uri, "_add_one", None, &buffers).is_ok());
    }

    #[test]
    fn rename_local_var_scoped_to_enclosing_function() {
        let src = "\
fn first(amount: Int) -> Int {
  // amount in comment must not change
  let bonus = amount + 1
  let msg = \"bonus\"
  bonus + amount
}

fn second(amount: Int) -> Int {
  let bonus = amount * 2
  bonus + amount
}
";
        let uri = "file:///tmp/proj/lib/local.ak";

        // Rename `bonus` inside `first` (line 2, col 6) -> `reward`
        let res = rename_symbol(src, 2, 6, uri, "reward", None, &HashMap::new()).unwrap();
        let updated = apply_edits(src, res["changes"][uri].as_array().unwrap());

        assert_eq!(
            updated,
            "\
fn first(amount: Int) -> Int {
  // amount in comment must not change
  let reward = amount + 1
  let msg = \"bonus\"
  reward + amount
}

fn second(amount: Int) -> Int {
  let bonus = amount * 2
  bonus + amount
}
"
        );

        // Rename parameter `amount` inside `first` (line 0, col 9) -> `qty`
        let res2 = rename_symbol(src, 0, 9, uri, "qty", None, &HashMap::new()).unwrap();
        let updated2 = apply_edits(src, res2["changes"][uri].as_array().unwrap());
        assert!(updated2.contains("fn first(qty: Int) -> Int"));
        assert!(updated2.contains("// amount in comment must not change"));
        assert!(updated2.contains("let bonus = qty + 1"));
        assert!(updated2.contains("bonus + qty"));
        assert!(updated2.contains("fn second(amount: Int) -> Int"));
        assert!(updated2.contains("let bonus = amount * 2"));
    }

    #[test]
    fn rename_pub_fn_cross_file_updates_imports_qualified_and_preserves_aliases() {
        let root = make_temp_project("cross_file");

        let math_path = root.join("lib/utils/math.ak");
        fs::create_dir_all(math_path.parent().unwrap()).unwrap();
        let math_src = "\
/// Adds two integers.
pub fn add(a: Int, b: Int) -> Int {
  a + b
}

pub fn double_add(x: Int) -> Int {
  add(x, x)
}
";
        fs::write(&math_path, math_src).unwrap();

        // Consumer 1: unqualified import `use utils/math.{add}` + qualified `math.add`
        let c1_path = root.join("validators/c1.ak");
        let c1_src = "\
use utils/math.{add}

pub fn run(x: Int) -> Int {
  // add in comment
  add(x, 1) + math.add(x, 2)
}
";
        fs::write(&c1_path, c1_src).unwrap();

        // Consumer 2: aliased symbol import `use utils/math.{add as sum_ints}` + aliased module `use utils/math as m`
        let c2_path = root.join("validators/c2.ak");
        let c2_src = "\
use utils/math.{add as sum_ints}
use utils/math as m

pub fn run(x: Int) -> Int {
  sum_ints(x, 1) + m.add(x, 2)
}
";
        fs::write(&c2_path, c2_src).unwrap();

        // Consumer 3: unrelated file with its own `add` -> must NOT be touched
        let c3_path = root.join("validators/unrelated.ak");
        let c3_src = "\
fn add(a: Int) -> Int {
  a + 1
}
";
        fs::write(&c3_path, c3_src).unwrap();

        let math_uri = path_to_uri(&math_path).unwrap();
        let c1_uri = path_to_uri(&c1_path).unwrap();
        let c2_uri = path_to_uri(&c2_path).unwrap();
        let c3_uri = path_to_uri(&c3_path).unwrap();

        // Trigger rename on `add` in `lib/utils/math.ak` (line 1, col 7) -> `plus`
        let edit = rename_symbol(
            math_src,
            1,
            7,
            &math_uri,
            "plus",
            Some(&root),
            &HashMap::new(),
        )
        .expect("cross-file pub fn rename should succeed");

        let changes = edit["changes"].as_object().unwrap();
        assert!(changes.contains_key(&math_uri));
        assert!(changes.contains_key(&c1_uri));
        assert!(changes.contains_key(&c2_uri));
        assert!(!changes.contains_key(&c3_uri));

        let math_after = apply_edits(math_src, changes[&math_uri].as_array().unwrap());
        assert_eq!(
            math_after,
            "\
/// Adds two integers.
pub fn plus(a: Int, b: Int) -> Int {
  a + b
}

pub fn double_add(x: Int) -> Int {
  plus(x, x)
}
"
        );

        let c1_after = apply_edits(c1_src, changes[&c1_uri].as_array().unwrap());
        assert_eq!(
            c1_after,
            "\
use utils/math.{plus}

pub fn run(x: Int) -> Int {
  // add in comment
  plus(x, 1) + math.plus(x, 2)
}
"
        );

        let c2_after = apply_edits(c2_src, changes[&c2_uri].as_array().unwrap());
        assert_eq!(
            c2_after,
            "\
use utils/math.{plus as sum_ints}
use utils/math as m

pub fn run(x: Int) -> Int {
  sum_ints(x, 1) + m.plus(x, 2)
}
"
        );

        // Also verify triggering rename from consumer file (`c1.ak`, `math.add` at line 4, col 20)
        let edit_from_c1 = rename_symbol(
            c1_src,
            4,
            20,
            &c1_uri,
            "plus",
            Some(&root),
            &HashMap::new(),
        )
        .expect("cross-file rename from consumer should succeed");
        assert_eq!(edit_from_c1, edit);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_preserves_struct_field_label_when_renaming_local_param() {
        let src = "\
pub type Datum {
  owner: ByteArray,
}

pub fn make_datum(owner: ByteArray) -> Datum {
  Datum { owner: owner }
}
";
        let uri = "file:///tmp/proj/lib/datum.ak";
        let res = rename_symbol(src, 4, 18, uri, "payer", None, &HashMap::new()).unwrap();
        let updated = apply_edits(src, res["changes"][uri].as_array().unwrap());
        assert!(updated.contains("pub fn make_datum(payer: ByteArray) -> Datum"));
        assert!(updated.contains("Datum { owner: payer }"));
    }

    #[test]
    fn rename_private_top_level_item_stays_in_current_file() {
        let root = make_temp_project("private_top");
        let a_path = root.join("lib/a.ak");
        let a_src = "fn helper(x: Int) -> Int {\n  x + 1\n}\npub fn run(x: Int) -> Int {\n  helper(x)\n}\n";
        fs::write(&a_path, a_src).unwrap();

        let b_path = root.join("lib/b.ak");
        let b_src = "use a\npub fn other() -> Int {\n  a.helper(1)\n}\n";
        fs::write(&b_path, b_src).unwrap();

        let a_uri = path_to_uri(&a_path).unwrap();
        let edit = rename_symbol(a_src, 0, 3, &a_uri, "step", Some(&root), &HashMap::new()).unwrap();
        let changes = edit["changes"].as_object().unwrap();
        assert_eq!(changes.len(), 1);
        assert!(changes.contains_key(&a_uri));
        let a_after = apply_edits(a_src, changes[&a_uri].as_array().unwrap());
        assert!(a_after.contains("fn step(x: Int) -> Int"));
        assert!(a_after.contains("step(x)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_validator_handler_local_vs_validator_param() {
        let src = "\
validator vault(owner: ByteArray) {
  spend(datum: Option<Int>, _r: Void, _o: OutputReference, self: Transaction) {
    let ok = datum != None
    ok && owner != #\"\" && self.id != #\"\"
  }

  mint(_r: Void, _p: ByteArray, self: Transaction) {
    owner != #\"\" && self.id != #\"\"
  }
}
";
        let uri = "file:///tmp/proj/validators/vault.ak";

        // Renaming `self` inside `spend` (line 1, col 59) only updates `spend`, not `mint`
        let res_self = rename_symbol(src, 1, 59, uri, "tx", None, &HashMap::new()).unwrap();
        let after_self = apply_edits(src, res_self["changes"][uri].as_array().unwrap());
        assert!(after_self.contains("spend(datum: Option<Int>, _r: Void, _o: OutputReference, tx: Transaction)"));
        assert!(after_self.contains("ok && owner != #\"\" && tx.id != #\"\""));
        assert!(after_self.contains("mint(_r: Void, _p: ByteArray, self: Transaction)"));
        assert!(after_self.contains("owner != #\"\" && self.id != #\"\""));

        // Renaming validator param `owner` (line 0, col 16) updates header, `spend`, and `mint`
        let res_owner = rename_symbol(src, 0, 16, uri, "admin", None, &HashMap::new()).unwrap();
        let after_owner = apply_edits(src, res_owner["changes"][uri].as_array().unwrap());
        assert!(after_owner.contains("validator vault(admin: ByteArray)"));
        assert!(after_owner.contains("ok && admin != #\"\" && self.id != #\"\""));
        assert!(after_owner.contains("admin != #\"\" && self.id != #\"\""));
    }

    #[test]
    fn rename_pub_type_cross_file_uses_open_buffers_and_sorts_edits() {
        let root = make_temp_project("pub_type_open_buf");
        let types_path = root.join("lib/types.ak");
        let types_src = "pub type Datum {\n  owner: ByteArray,\n}\n";
        fs::write(&types_path, types_src).unwrap();

        let consumer_path = root.join("validators/spend.ak");
        // Disk version doesn't even have the latest edit
        fs::write(&consumer_path, "use types.{Datum}\n").unwrap();

        let types_uri = path_to_uri(&types_path).unwrap();
        let consumer_uri = path_to_uri(&consumer_path).unwrap();

        let unsaved_consumer = "\
use types.{Datum}

pub fn check(d: Datum) -> Bool {
  expect Datum { owner } = d
  owner != #\"\"
}
";
        let mut buffers = HashMap::new();
        buffers.insert(consumer_uri.clone(), unsaved_consumer.to_string());

        let edit = rename_symbol(
            types_src,
            0,
            9,
            &types_uri,
            "VaultDatum",
            Some(&root),
            &buffers,
        )
        .unwrap();

        let consumer_edits = edit["changes"][&consumer_uri].as_array().unwrap();
        assert_eq!(consumer_edits.len(), 3);
        // Verify strictly sorted and deduplicated
        for w in consumer_edits.windows(2) {
            let a = (
                w[0]["range"]["start"]["line"].as_u64().unwrap(),
                w[0]["range"]["start"]["character"].as_u64().unwrap(),
            );
            let b = (
                w[1]["range"]["start"]["line"].as_u64().unwrap(),
                w[1]["range"]["start"]["character"].as_u64().unwrap(),
            );
            assert!(a < b, "edits must be strictly sorted and deduplicated");
        }

        let consumer_after = apply_edits(unsaved_consumer, consumer_edits);
        assert!(consumer_after.contains("use types.{VaultDatum}"));
        assert!(consumer_after.contains("pub fn check(d: VaultDatum) -> Bool"));
        assert!(consumer_after.contains("expect VaultDatum { owner } = d"));

        let _ = fs::remove_dir_all(&root);
    }
}
