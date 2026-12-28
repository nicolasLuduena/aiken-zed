use crate::index::{
    byte_to_utf16_col, extract_word_at, is_in_comment_or_string, lex, list_importable_modules,
    parse_imports, parse_items, read_file_or_buffer, utf16_to_byte_col, ImportInfo, ItemInfo,
    ItemKind, LexKind, LexToken,
};
use crate::project::{is_inside_build_packages, normalize_file_uri, uri_to_path};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_ACTIONS: usize = 10;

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

const BUILTIN_SYMBOLS: &[&str] = &[
    "Bool",
    "ByteArray",
    "Data",
    "Equal",
    "False",
    "Greater",
    "Int",
    "Less",
    "List",
    "Never",
    "None",
    "Option",
    "Ordering",
    "Pair",
    "Pairs",
    "Some",
    "String",
    "True",
    "Void",
];

/// Compute LSP `CodeAction` quick-fixes that auto-import unresolved symbols from project or package modules.
pub fn auto_import_code_actions(
    src: &str,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    diagnostics: &[Value],
    file_uri: &str,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Vec<Value> {
    let Some(root) = project_root else {
        return Vec::new();
    };

    let imports = parse_imports(src);
    let local_items = parse_items(src);

    let mut known_names: HashSet<String> = HashSet::new();
    collect_local_item_names(&local_items, &mut known_names);
    collect_imported_names(&imports, &mut known_names);

    let candidates = collect_candidates(
        src,
        start_line,
        start_char,
        end_line,
        end_char,
        diagnostics,
        &known_names,
    );
    if candidates.is_empty() {
        return Vec::new();
    }

    let current_file: Option<PathBuf> = uri_to_path(file_uri)
        .map(|p| fs::canonicalize(&p).unwrap_or(p));

    let mut modules = list_importable_modules(root);
    // Prefer project-local modules over dependency packages, preserving deterministic ordering.
    modules.sort_by(|(ma, pa), (mb, pb)| {
        let a_dep = is_inside_build_packages(pa);
        let b_dep = is_inside_build_packages(pb);
        a_dep.cmp(&b_dep).then_with(|| ma.cmp(mb))
    });

    let normalized_uri = normalize_file_uri(file_uri);
    let code_tokens: Vec<LexToken> = lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect();

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut actions: Vec<Value> = Vec::new();

    for (mod_path, mod_file) in modules {
        if actions.len() >= MAX_ACTIONS {
            break;
        }

        // Skip current file's own module.
        if let Some(cur) = &current_file {
            let canon_mod = fs::canonicalize(&mod_file).unwrap_or_else(|_| mod_file.clone());
            if &canon_mod == cur {
                continue;
            }
        }

        let Some(mod_src) = read_file_or_buffer(&mod_file, open_buffers) else {
            continue;
        };

        // Fast pre-filter before full item parsing.
        if !candidates.iter().any(|c| mod_src.contains(c.as_str())) {
            continue;
        }

        let mod_items = parse_items(&mod_src);
        for symbol in &candidates {
            if actions.len() >= MAX_ACTIONS {
                break;
            }
            if !module_exports_symbol(&mod_items, symbol) {
                continue;
            }
            if !seen.insert((mod_path.clone(), symbol.clone())) {
                continue;
            }

            let text_edit = build_import_edit(src, &code_tokens, &imports, &mod_path, symbol);
            actions.push(json!({
                "title": format!("Import {symbol} from {mod_path}"),
                "kind": "quickfix",
                "edit": {
                    "changes": {
                        normalized_uri.clone(): [text_edit]
                    }
                }
            }));
        }
    }

    actions
}

fn collect_local_item_names(items: &[ItemInfo], out: &mut HashSet<String>) {
    for item in items {
        out.insert(item.name.clone());
        collect_local_item_names(&item.children, out);
    }
}

fn collect_imported_names(imports: &[ImportInfo], out: &mut HashSet<String>) {
    for imp in imports {
        if !imp.effective_alias.is_empty() {
            out.insert(imp.effective_alias.clone());
        }
        for unq in &imp.unqualified {
            let local_name = unq.alias.as_deref().unwrap_or(unq.name.as_str());
            out.insert(local_name.to_string());
        }
    }
}

fn is_valid_candidate(name: &str, known_names: &HashSet<String>) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    if AIKEN_KEYWORDS.contains(&name) || BUILTIN_SYMBOLS.contains(&name) {
        return false;
    }
    !known_names.contains(name)
}

fn collect_candidates(
    src: &str,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    diagnostics: &[Value],
    known_names: &HashSet<String>,
) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut result: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_candidate = |name: &str| {
        if is_valid_candidate(name, known_names) && seen.insert(name.to_string()) {
            result.push(name.to_string());
        }
    };

    // 1. Extract unresolved symbol names from passed diagnostics.
    for diag in diagnostics {
        let Some(msg) = diag.get("message").and_then(Value::as_str) else {
            continue;
        };
        if !is_unresolved_diagnostic_message(msg) {
            continue;
        }

        let mut extracted_any = false;
        for ident in extract_quoted_identifiers(msg) {
            push_candidate(&ident);
            extracted_any = true;
        }

        if !extracted_any {
            if let Some(start) = diag.pointer("/range/start") {
                if let (Some(dl), Some(dc)) = (
                    start.get("line").and_then(Value::as_u64),
                    start.get("character").and_then(Value::as_u64),
                ) {
                    if let Some(line_str) = lines.get(dl as usize) {
                        let byte_col = utf16_to_byte_col(line_str, dc as u32);
                        if let Some((word, _, _)) = extract_word_at(line_str, byte_col) {
                            push_candidate(word);
                        }
                    }
                }
            }
        }
    }

    // 2. Identifier under cursor `(start_line, start_char)` (or single-line selection).
    if !is_in_comment_or_string(src, start_line, start_char) {
        if let Some(line_str) = lines.get(start_line as usize) {
            let byte_col = utf16_to_byte_col(line_str, start_char);
            if let Some((word, word_start, _)) = extract_word_at(line_str, byte_col) {
                // Avoid offering unqualified import on member/qualified access (`foo.bar`).
                let preceded_by_dot =
                    word_start > 0 && line_str.as_bytes()[word_start - 1] == b'.';
                if !preceded_by_dot {
                    push_candidate(word);
                }
            } else if start_line == end_line && end_char > start_char {
                let end_byte = utf16_to_byte_col(line_str, end_char);
                if byte_col < end_byte {
                    let selected = line_str[byte_col..end_byte].trim();
                    push_candidate(selected);
                }
            }
        }
    }

    result
}

fn is_unresolved_diagnostic_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unknown")
        || lower.contains("undefined")
        || lower.contains("unresolved")
        || lower.contains("not found")
        || lower.contains("cannot find")
        || lower.contains("can't find")
        || lower.contains("don't know")
        || lower.contains("not in scope")
        || lower.contains("unbound")
}

/// Extract backticked or quoted identifiers from a diagnostic message (ignoring "Did you mean ...").
fn extract_quoted_identifiers(msg: &str) -> Vec<String> {
    let primary = msg
        .split("Did you mean")
        .next()
        .unwrap_or(msg)
        .split("did you mean")
        .next()
        .unwrap_or(msg);

    let mut out = Vec::new();
    let bytes = primary.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let quote = bytes[i];
        if quote == b'`' || quote == b'\'' || quote == b'"' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j] != quote {
                j += 1;
            }
            if j < bytes.len() && j > start {
                let candidate = &primary[start..j];
                if candidate
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphabetic())
                    .unwrap_or(false)
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    out.push(candidate.to_string());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }

    out
}

fn module_exports_symbol(items: &[ItemInfo], symbol: &str) -> bool {
    for item in items {
        if item.is_pub
            && matches!(
                item.kind,
                ItemKind::Function
                    | ItemKind::Constant
                    | ItemKind::Struct
                    | ItemKind::Enum
                    | ItemKind::TypeAlias
            )
            && item.name == symbol
        {
            return true;
        }
        if item.kind == ItemKind::Enum && item.is_pub && !item.is_opaque {
            for child in &item.children {
                if child.kind == ItemKind::EnumVariant && child.is_pub && child.name == symbol {
                    return true;
                }
            }
        }
    }
    false
}

/// Details of an existing `use <mod_path>...` statement located in the token stream.
struct ExistingUseSpan {
    mod_end_line: u32,
    mod_end_col: u32,
    brace_range: Option<(usize, usize)>,
}

fn find_existing_use_span(tokens: &[LexToken], mod_path: &str) -> Option<ExistingUseSpan> {
    let mut best_without_braces: Option<ExistingUseSpan> = None;
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident && tokens[i].text == "use" {
            let mut j = i + 1;
            if j >= tokens.len() || tokens[j].kind != LexKind::Ident {
                i += 1;
                continue;
            }

            let mut parts = vec![tokens[j].text.as_str()];
            let mut last_mod_tok = &tokens[j];
            j += 1;

            while j + 1 < tokens.len()
                && tokens[j].kind == LexKind::Slash
                && tokens[j + 1].kind == LexKind::Ident
            {
                parts.push(tokens[j + 1].text.as_str());
                last_mod_tok = &tokens[j + 1];
                j += 2;
            }

            let parsed_mod = parts.join("/");
            let brace_range = if j + 1 < tokens.len()
                && tokens[j].kind == LexKind::Dot
                && tokens[j + 1].kind == LexKind::LBrace
            {
                let open_b = j + 1;
                let close_b = find_matching_brace(tokens, open_b);
                j = close_b + 1;
                Some((open_b, close_b))
            } else {
                None
            };

            if parsed_mod == mod_path {
                let span = ExistingUseSpan {
                    mod_end_line: last_mod_tok.line,
                    mod_end_col: last_mod_tok.col_end,
                    brace_range,
                };
                if span.brace_range.is_some() {
                    return Some(span);
                }
                if best_without_braces.is_none() {
                    best_without_braces = Some(span);
                }
            }

            i = j;
            continue;
        }
        i += 1;
    }

    best_without_braces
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

fn build_import_edit(
    src: &str,
    tokens: &[LexToken],
    imports: &[ImportInfo],
    mod_path: &str,
    symbol: &str,
) -> Value {
    let lines: Vec<&str> = src.lines().collect();

    if let Some(existing) = find_existing_use_span(tokens, mod_path) {
        if let Some((open_b, close_b)) = existing.brace_range {
            let open_tok = &tokens[open_b];
            let close_tok = &tokens[close_b];

            // Empty `{}` -> insert `<Symbol>` right before `}`.
            if close_b == open_b + 1 {
                if close_tok.line > open_tok.line {
                    return insert_edit(close_tok.line, 0, format!("  {symbol}\n"));
                }
                return insert_edit(close_tok.line, close_tok.col_start, symbol.to_string());
            }

            let last_inner = &tokens[close_b - 1];
            let is_multiline = close_tok.line > open_tok.line;

            if is_multiline {
                let indent = lines
                    .get(last_inner.line as usize)
                    .map(|l| {
                        l.chars()
                            .take_while(|c| *c == ' ' || *c == '\t')
                            .collect::<String>()
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "  ".to_string());

                if last_inner.kind == LexKind::Comma {
                    return insert_edit(close_tok.line, 0, format!("{indent}{symbol},\n"));
                }
                return insert_edit(
                    last_inner.line,
                    last_inner.col_end,
                    format!(",\n{indent}{symbol}"),
                );
            }

            // Single-line `use mod.{A, B}` or `use mod.{A,}`
            if last_inner.kind == LexKind::Comma {
                return insert_edit(last_inner.line, last_inner.col_end, format!(" {symbol}"));
            }
            return insert_edit(last_inner.line, last_inner.col_end, format!(", {symbol}"));
        }

        // `use <mod_path>` without `.{...}` -> append `.{<Symbol>}` right after module path.
        return insert_edit(
            existing.mod_end_line,
            existing.mod_end_col,
            format!(".{{{symbol}}}"),
        );
    }

    // No existing import for `mod_path`: insert new `use <mod_path>.{<Symbol>}\n`.
    let insert_line = if let Some(last_use_end) = imports.iter().map(|i| i.line_end).max() {
        last_use_end + 1
    } else {
        leading_module_doc_end_line(&lines)
    };

    let line_count = lines.len() as u32;
    if insert_line < line_count || src.ends_with('\n') || src.is_empty() {
        insert_edit(insert_line, 0, format!("use {mod_path}.{{{symbol}}}\n"))
    } else {
        let last_idx = line_count.saturating_sub(1);
        let last_len = lines
            .get(last_idx as usize)
            .map(|l| byte_to_utf16_col(l, l.len()))
            .unwrap_or(0);
        insert_edit(last_idx, last_len, format!("\nuse {mod_path}.{{{symbol}}}\n"))
    }
}

fn leading_module_doc_end_line(lines: &[&str]) -> u32 {
    let mut line_idx = 0u32;
    for line in lines {
        if line.trim_start().starts_with("////") {
            line_idx += 1;
        } else {
            break;
        }
    }
    line_idx
}

fn insert_edit(line: u32, character: u32, new_text: String) -> Value {
    json!({
        "range": {
            "start": { "line": line, "character": character },
            "end": { "line": line, "character": character }
        },
        "newText": new_text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::path_to_uri;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_project(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("aiken_code_actions_test_{tag}_{nanos}"));
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(dir.join("aiken.toml"), "name = \"test/proj\"\n").unwrap();
        dir
    }

    /// Apply a single LSP TextEdit to `src` to verify resulting source text.
    fn apply_single_edit(src: &str, edit: &Value) -> String {
        let sl = edit["range"]["start"]["line"].as_u64().unwrap() as usize;
        let sc = edit["range"]["start"]["character"].as_u64().unwrap() as u32;
        let el = edit["range"]["end"]["line"].as_u64().unwrap() as usize;
        let ec = edit["range"]["end"]["character"].as_u64().unwrap() as u32;
        let new_text = edit["newText"].as_str().unwrap();

        let mut line_starts = vec![0usize];
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }

        let pos_to_byte = |line: usize, utf16_col: u32| -> usize {
            if line >= line_starts.len() {
                return src.len();
            }
            let start = line_starts[line];
            let end = if line + 1 < line_starts.len() {
                line_starts[line + 1].saturating_sub(1)
            } else {
                src.len()
            };
            start + utf16_to_byte_col(&src[start..end], utf16_col)
        };

        let s_byte = pos_to_byte(sl, sc);
        let e_byte = pos_to_byte(el, ec);
        let mut out = String::with_capacity(src.len() + new_text.len());
        out.push_str(&src[..s_byte]);
        out.push_str(new_text);
        out.push_str(&src[e_byte..]);
        out
    }

    #[test]
    fn inserts_new_use_line_after_module_docs_or_existing_uses() {
        let root = make_temp_project("new_use");
        fs::create_dir_all(root.join("lib/aiken")).unwrap();
        fs::write(
            root.join("lib/aiken/crypto.ak"),
            "pub type VerificationKeyHash = ByteArray\n",
        )
        .unwrap();
        let current_path = root.join("lib/main.ak");
        let uri = path_to_uri(&current_path).unwrap();

        // Case 1: Leading `////` module comments, no existing `use`.
        let src = "//// Main module\n//// Docs\n\npub fn check(k: VerificationKeyHash) -> Bool {\n  True\n}\n";
        let actions = auto_import_code_actions(
            src,
            3,
            18,
            3,
            18,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0]["title"],
            "Import VerificationKeyHash from aiken/crypto"
        );
        assert_eq!(actions[0]["kind"], "quickfix");
        let edit = &actions[0]["edit"]["changes"][&uri][0];
        let patched = apply_single_edit(src, edit);
        assert_eq!(
            patched,
            "//// Main module\n//// Docs\nuse aiken/crypto.{VerificationKeyHash}\n\npub fn check(k: VerificationKeyHash) -> Bool {\n  True\n}\n"
        );

        // Case 2: Existing unrelated `use` statement -> insert right after it.
        let src2 = "use aiken/collection/list\n\npub fn check(k: VerificationKeyHash) -> Bool {\n  True\n}\n";
        let diag = json!({
            "range": { "start": { "line": 2, "character": 16 }, "end": { "line": 2, "character": 35 } },
            "message": "Unknown type `VerificationKeyHash`"
        });
        let actions2 = auto_import_code_actions(
            src2,
            2,
            0,
            2,
            0,
            &[diag],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions2.len(), 1);
        let patched2 = apply_single_edit(src2, &actions2[0]["edit"]["changes"][&uri][0]);
        assert_eq!(
            patched2,
            "use aiken/collection/list\nuse aiken/crypto.{VerificationKeyHash}\n\npub fn check(k: VerificationKeyHash) -> Bool {\n  True\n}\n"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn merges_into_existing_use_braces_and_bare_use() {
        let root = make_temp_project("merge_use");
        fs::create_dir_all(root.join("lib/cardano")).unwrap();
        fs::write(
            root.join("lib/cardano/transaction.ak"),
            "pub type Input { id: Int }\npub type Output { val: Int }\npub type Action {\n  Mint\n  Burn\n}\npub opaque type Secret {\n  Hidden\n}\n",
        )
        .unwrap();
        let current_path = root.join("lib/app.ak");
        let uri = path_to_uri(&current_path).unwrap();

        // Merge into existing `use cardano/transaction.{Input}`
        let src = "use cardano/transaction.{Input}\n\npub fn f(o: Output) -> Output {\n  o\n}\n";
        let actions = auto_import_code_actions(
            src,
            2,
            13,
            2,
            13,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions.len(), 1);
        let patched = apply_single_edit(src, &actions[0]["edit"]["changes"][&uri][0]);
        assert_eq!(
            patched,
            "use cardano/transaction.{Input, Output}\n\npub fn f(o: Output) -> Output {\n  o\n}\n"
        );

        // Append `.{Mint}` to bare `use cardano/transaction`
        let src_bare = "use cardano/transaction\n\npub fn g() -> Action {\n  Mint\n}\n";
        let actions_bare = auto_import_code_actions(
            src_bare,
            3,
            3,
            3,
            3,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions_bare.len(), 1);
        let patched_bare =
            apply_single_edit(src_bare, &actions_bare[0]["edit"]["changes"][&uri][0]);
        assert_eq!(
            patched_bare,
            "use cardano/transaction.{Mint}\n\npub fn g() -> Action {\n  Mint\n}\n"
        );

        // Merge into existing multi-line `use cardano/transaction.{\n  Input,\n}`
        let src_multi = "use cardano/transaction.{\n  Input,\n}\n\npub fn f2(o: Output) -> Output {\n  o\n}\n";
        let actions_multi = auto_import_code_actions(
            src_multi,
            4,
            14,
            4,
            14,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions_multi.len(), 1);
        let patched_multi =
            apply_single_edit(src_multi, &actions_multi[0]["edit"]["changes"][&uri][0]);
        assert_eq!(
            patched_multi,
            "use cardano/transaction.{\n  Input,\n  Output,\n}\n\npub fn f2(o: Output) -> Output {\n  o\n}\n"
        );

        // Merge into empty `use cardano/transaction.{}`
        let src_empty = "use cardano/transaction.{}\n\npub fn f3(o: Output) -> Output {\n  o\n}\n";
        let actions_empty = auto_import_code_actions(
            src_empty,
            2,
            14,
            2,
            14,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions_empty.len(), 1);
        let patched_empty =
            apply_single_edit(src_empty, &actions_empty[0]["edit"]["changes"][&uri][0]);
        assert_eq!(
            patched_empty,
            "use cardano/transaction.{Output}\n\npub fn f3(o: Output) -> Output {\n  o\n}\n"
        );

        // Opaque enum variant `Hidden` must NOT be suggested for import.
        let src_opaque = "pub fn h() {\n  Hidden\n}\n";
        let actions_opaque = auto_import_code_actions(
            src_opaque,
            1,
            3,
            1,
            3,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert!(actions_opaque.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ignores_already_imported_local_builtin_and_same_file_symbols() {
        let root = make_temp_project("ignore");
        fs::create_dir_all(root.join("lib/utils")).unwrap();
        fs::write(
            root.join("lib/utils/helpers.ak"),
            "pub fn helper() -> Int { 1 }\npub const LIMIT: Int = 10\n",
        )
        .unwrap();
        let current_path = root.join("lib/main.ak");
        let uri = path_to_uri(&current_path).unwrap();

        // Already imported `helper` -> no actions.
        let src = "use utils/helpers.{helper}\n\npub fn main() -> Int {\n  helper()\n}\n";
        let actions = auto_import_code_actions(
            src,
            3,
            3,
            3,
            3,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert!(actions.is_empty());

        // Builtin `Int` -> no actions.
        let actions_builtin = auto_import_code_actions(
            src,
            2,
            18,
            2,
            18,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert!(actions_builtin.is_empty());

        // Locally defined `LIMIT` -> no actions.
        let src_local = "const LIMIT: Int = 5\npub fn main() -> Int {\n  LIMIT\n}\n";
        let actions_local = auto_import_code_actions(
            src_local,
            2,
            3,
            2,
            3,
            &[],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert!(actions_local.is_empty());

        // Same file module itself -> no self-import action.
        let helpers_uri = path_to_uri(&root.join("lib/utils/helpers.ak")).unwrap();
        let src_self = "pub fn other() -> Int { helper() }\n";
        let actions_self = auto_import_code_actions(
            src_self,
            0,
            25,
            0,
            25,
            &[],
            &helpers_uri,
            Some(&root),
            &HashMap::new(),
        );
        assert!(actions_self.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deduplicates_and_caps_at_ten_actions() {
        let root = make_temp_project("cap");
        for idx in 0..12 {
            fs::write(
                root.join(format!("lib/mod_{idx:02}.ak")),
                "pub fn shared_fn() -> Int { 1 }\n",
            )
            .unwrap();
        }
        let current_path = root.join("lib/main.ak");
        let uri = path_to_uri(&current_path).unwrap();

        let src = "pub fn run() -> Int {\n  shared_fn()\n}\n";
        let diag = json!({
            "range": { "start": { "line": 1, "character": 2 }, "end": { "line": 1, "character": 11 } },
            "message": "Unknown variable `shared_fn`"
        });
        let actions = auto_import_code_actions(
            src,
            1,
            3,
            1,
            3,
            &[diag],
            &uri,
            Some(&root),
            &HashMap::new(),
        );
        assert_eq!(actions.len(), 10);
        let titles: HashSet<&str> = actions
            .iter()
            .map(|a| a["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles.len(), 10);

        let _ = fs::remove_dir_all(root);
    }
}
