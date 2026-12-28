use crate::project::path_to_uri;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

// LSP SymbolKind numeric values (LSP 3.17)
const SYMBOL_KIND_CLASS: u32 = 5;
const SYMBOL_KIND_METHOD: u32 = 6;
const SYMBOL_KIND_FIELD: u32 = 8;
const SYMBOL_KIND_ENUM: u32 = 10;
const SYMBOL_KIND_INTERFACE: u32 = 11;
const SYMBOL_KIND_FUNCTION: u32 = 12;
const SYMBOL_KIND_CONSTANT: u32 = 14;
const SYMBOL_KIND_ENUM_MEMBER: u32 = 22;
const SYMBOL_KIND_STRUCT: u32 = 23;

#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub name: String,
    pub detail: Option<String>,
    pub kind: u32,
    pub range: Range,
    pub selection_range: Range,
    pub children: Vec<SymbolEntry>,
}

#[derive(Debug, Clone, Copy)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Range {
    pub fn to_json(self) -> Value {
        json!({
            "start": { "line": self.start.line, "character": self.start.character },
            "end": { "line": self.end.line, "character": self.end.character },
        })
    }
}

impl SymbolEntry {
    pub fn to_document_symbol_json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "kind": self.kind,
            "range": self.range.to_json(),
            "selectionRange": self.selection_range.to_json(),
        });
        if let Some(detail) = &self.detail {
            obj["detail"] = json!(detail);
        }
        if !self.children.is_empty() {
            obj["children"] = Value::Array(
                self.children
                    .iter()
                    .map(SymbolEntry::to_document_symbol_json)
                    .collect(),
            );
        }
        obj
    }
}

#[derive(Debug, Clone)]
enum TokenKind {
    Ident(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LAngle,
    RAngle,
    Colon,
    Eq,
    Comma,
    Dot,
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: u32,
    col_start: u32,
    col_end: u32,
}

fn tokenize(src: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut line: u32 = 0;
    let mut utf16_col: u32 = 0;
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        if b == b'\n' {
            line += 1;
            utf16_col = 0;
            i += 1;
            continue;
        }
        if b == b'\r' || b == b' ' || b == b'\t' {
            utf16_col += 1;
            i += 1;
            continue;
        }

        // Line comments: //, ///, ////
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // String / byte literals: "..." (preceded optionally by @ or #)
        if b == b'"' {
            let start_col = utf16_col;
            i += 1;
            utf16_col += 1;
            while i < len {
                let ch = src[i..].chars().next().unwrap();
                let ch_len = ch.len_utf8();
                i += ch_len;
                if ch == '\n' {
                    line += 1;
                    utf16_col = 0;
                } else {
                    utf16_col += ch.len_utf16() as u32;
                }
                if ch == '\\' && i < len {
                    let esc = src[i..].chars().next().unwrap();
                    i += esc.len_utf8();
                    if esc == '\n' {
                        line += 1;
                        utf16_col = 0;
                    } else {
                        utf16_col += esc.len_utf16() as u32;
                    }
                    continue;
                }
                if ch == '"' {
                    break;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                line,
                col_start: start_col,
                col_end: utf16_col,
            });
            continue;
        }

        // Identifiers / keywords
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            let start_col = utf16_col;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
                utf16_col += 1;
            }
            let ident = src[start..i].to_string();
            tokens.push(Token {
                kind: TokenKind::Ident(ident),
                line,
                col_start: start_col,
                col_end: utf16_col,
            });
            continue;
        }

        // Punctuation
        let start_col = utf16_col;
        let kind = match b {
            b'{' => TokenKind::LBrace,
            b'}' => TokenKind::RBrace,
            b'(' => TokenKind::LParen,
            b')' => TokenKind::RParen,
            b'<' => TokenKind::LAngle,
            b'>' => TokenKind::RAngle,
            b':' => TokenKind::Colon,
            b'=' => TokenKind::Eq,
            b',' => TokenKind::Comma,
            b'.' => TokenKind::Dot,
            _ => TokenKind::Other,
        };

        let ch = src[i..].chars().next().unwrap();
        i += ch.len_utf8();
        utf16_col += ch.len_utf16() as u32;
        tokens.push(Token {
            kind,
            line,
            col_start: start_col,
            col_end: utf16_col,
        });
    }

    tokens
}

fn is_ident(tok: &Token, kw: &str) -> bool {
    matches!(&tok.kind, TokenKind::Ident(s) if s == kw)
}

fn ident_str(tok: &Token) -> Option<&str> {
    match &tok.kind {
        TokenKind::Ident(s) => Some(s.as_str()),
        _ => None,
    }
}

fn find_matching_brace(tokens: &[Token], open_idx: usize) -> usize {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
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

fn skip_balanced(tokens: &[Token], open_idx: usize, open: fn(&TokenKind) -> bool, close: fn(&TokenKind) -> bool) -> usize {
    let mut depth = 0usize;
    let mut idx = open_idx;
    while idx < tokens.len() {
        if open(&tokens[idx].kind) {
            depth += 1;
        } else if close(&tokens[idx].kind) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return idx + 1;
            }
        }
        idx += 1;
    }
    idx
}

fn tok_start(t: &Token) -> Position {
    Position {
        line: t.line,
        character: t.col_start,
    }
}

fn tok_end(t: &Token) -> Position {
    Position {
        line: t.line,
        character: t.col_end,
    }
}

fn tok_range(t: &Token) -> Range {
    Range {
        start: tok_start(t),
        end: tok_end(t),
    }
}

/// Parse hierarchical Aiken symbols from source text.
pub fn parse_symbols(src: &str) -> Vec<SymbolEntry> {
    let tokens = tokenize(src);
    let mut symbols = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let start_idx = i;
        let mut is_pub = false;
        let mut is_opaque = false;

        if is_ident(&tokens[i], "pub") {
            is_pub = true;
            i += 1;
        }
        if i < tokens.len() && is_ident(&tokens[i], "opaque") {
            is_opaque = true;
            i += 1;
        }
        if i >= tokens.len() {
            break;
        }

        let Some(kw) = ident_str(&tokens[i]) else {
            // Skip balanced braces if we land on one
            if matches!(tokens[i].kind, TokenKind::LBrace) {
                i = find_matching_brace(&tokens, i) + 1;
            } else {
                i += 1;
            }
            continue;
        };

        match kw {
            "fn" => {
                if let Some((sym, next)) = parse_fn(&tokens, start_idx, i, is_pub, "fn", SYMBOL_KIND_FUNCTION) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "test" => {
                if let Some((sym, next)) = parse_fn(&tokens, start_idx, i, is_pub, "test", SYMBOL_KIND_FUNCTION) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "bench" => {
                if let Some((sym, next)) = parse_fn(&tokens, start_idx, i, is_pub, "bench", SYMBOL_KIND_FUNCTION) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "const" => {
                if let Some((sym, next)) = parse_const(&tokens, start_idx, i, is_pub) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "type" => {
                if let Some((sym, next)) = parse_type(&tokens, start_idx, i, is_pub, is_opaque) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "validator" => {
                if let Some((sym, next)) = parse_validator(&tokens, start_idx, i) {
                    symbols.push(sym);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "use" => {
                // Skip imports
                i += 1;
                while i < tokens.len() && tokens[i].line == tokens[start_idx].line {
                    if matches!(tokens[i].kind, TokenKind::LBrace) {
                        i = find_matching_brace(&tokens, i) + 1;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    symbols
}

fn parse_fn(
    tokens: &[Token],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
    kw_label: &str,
    kind: u32,
) -> Option<(SymbolEntry, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    let name = ident_str(name_tok)?.to_string();

    // Find the opening brace of the body (skipping params and return type)
    let mut j = kw_idx + 2;
    if j < tokens.len() && matches!(tokens[j].kind, TokenKind::LParen) {
        j = skip_balanced(
            tokens,
            j,
            |k| matches!(k, TokenKind::LParen),
            |k| matches!(k, TokenKind::RParen),
        );
    }

    let mut brace_idx = None;
    let scan_limit = (j + 40).min(tokens.len());
    while j < scan_limit {
        if matches!(tokens[j].kind, TokenKind::LBrace) {
            brace_idx = Some(j);
            break;
        }
        j += 1;
    }

    let end_idx = if let Some(b) = brace_idx {
        find_matching_brace(tokens, b)
    } else {
        kw_idx + 1
    };

    let detail = if is_pub {
        format!("pub {kw_label}")
    } else {
        kw_label.to_string()
    };

    Some((
        SymbolEntry {
            name,
            detail: Some(detail),
            kind,
            range: Range {
                start: tok_start(&tokens[start_idx]),
                end: tok_end(&tokens[end_idx]),
            },
            selection_range: tok_range(name_tok),
            children: Vec::new(),
        },
        end_idx + 1,
    ))
}

fn parse_const(
    tokens: &[Token],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
) -> Option<(SymbolEntry, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    let name = ident_str(name_tok)?.to_string();

    // Advance past `=` and any balanced block / same-line expression
    let mut j = kw_idx + 2;
    let mut saw_eq = false;
    while j < tokens.len() {
        if matches!(tokens[j].kind, TokenKind::Eq) {
            saw_eq = true;
            j += 1;
            break;
        }
        if tokens[j].line > name_tok.line + 3 {
            break;
        }
        j += 1;
    }

    let end_idx = if saw_eq && j < tokens.len() {
        if matches!(tokens[j].kind, TokenKind::LBrace) {
            find_matching_brace(tokens, j)
        } else {
            let rhs_line = tokens[j].line;
            let mut k = j;
            while k + 1 < tokens.len() && tokens[k + 1].line == rhs_line {
                k += 1;
            }
            k
        }
    } else {
        kw_idx + 1
    };

    Some((
        SymbolEntry {
            name,
            detail: Some(if is_pub { "pub const" } else { "const" }.to_string()),
            kind: SYMBOL_KIND_CONSTANT,
            range: Range {
                start: tok_start(&tokens[start_idx]),
                end: tok_end(&tokens[end_idx]),
            },
            selection_range: tok_range(name_tok),
            children: Vec::new(),
        },
        end_idx + 1,
    ))
}

fn parse_type(
    tokens: &[Token],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
    is_opaque: bool,
) -> Option<(SymbolEntry, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    let name = ident_str(name_tok)?.to_string();

    let mut j = kw_idx + 2;
    if j < tokens.len() && matches!(tokens[j].kind, TokenKind::LAngle) {
        j = skip_balanced(
            tokens,
            j,
            |k| matches!(k, TokenKind::LAngle),
            |k| matches!(k, TokenKind::RAngle),
        );
    }

    let prefix = match (is_pub, is_opaque) {
        (true, true) => "pub opaque type",
        (true, false) => "pub type",
        (false, true) => "opaque type",
        (false, false) => "type",
    };

    if j < tokens.len() && matches!(tokens[j].kind, TokenKind::Eq) {
        // Type alias: `type Foo = Bar`
        let rhs_line = tokens.get(j + 1).map(|t| t.line).unwrap_or(tokens[j].line);
        let mut end_idx = j;
        while end_idx + 1 < tokens.len() && tokens[end_idx + 1].line == rhs_line {
            end_idx += 1;
        }
        return Some((
            SymbolEntry {
                name,
                detail: Some(format!("{prefix} (alias)")),
                kind: SYMBOL_KIND_INTERFACE,
                range: Range {
                    start: tok_start(&tokens[start_idx]),
                    end: tok_end(&tokens[end_idx]),
                },
                selection_range: tok_range(name_tok),
                children: Vec::new(),
            },
            end_idx + 1,
        ));
    }

    if j < tokens.len() && matches!(tokens[j].kind, TokenKind::LBrace) {
        let close_idx = find_matching_brace(tokens, j);
        let (is_struct, children) = parse_type_body(tokens, j + 1, close_idx);
        let kind = if is_struct {
            SYMBOL_KIND_STRUCT
        } else {
            SYMBOL_KIND_ENUM
        };

        return Some((
            SymbolEntry {
                name,
                detail: Some(prefix.to_string()),
                kind,
                range: Range {
                    start: tok_start(&tokens[start_idx]),
                    end: tok_end(&tokens[close_idx]),
                },
                selection_range: tok_range(name_tok),
                children,
            },
            close_idx + 1,
        ));
    }

    Some((
        SymbolEntry {
            name,
            detail: Some(prefix.to_string()),
            kind: SYMBOL_KIND_STRUCT,
            range: Range {
                start: tok_start(&tokens[start_idx]),
                end: tok_end(name_tok),
            },
            selection_range: tok_range(name_tok),
            children: Vec::new(),
        },
        j,
    ))
}

fn parse_type_body(tokens: &[Token], start: usize, end: usize) -> (bool, Vec<SymbolEntry>) {
    // Distinguish struct `{ field: Type }` vs enum `{ VariantA | VariantB(...) | VariantC { ... } }`
    // In Aiken, field names start with lowercase and are followed by `:`, while enum variants start with uppercase.
    let mut children = Vec::new();
    let mut is_struct = false;
    let mut i = start;

    while i < end {
        if let Some(id) = ident_str(&tokens[i]) {
            let first_char = id.chars().next().unwrap_or('_');
            if first_char.is_ascii_lowercase()
                && i + 1 < end
                && matches!(tokens[i + 1].kind, TokenKind::Colon)
            {
                is_struct = true;
                let field_tok = &tokens[i];
                // Advance to end of field (comma or next line with colon)
                let mut k = i + 2;
                while k < end {
                    match tokens[k].kind {
                        TokenKind::Comma => {
                            k += 1;
                            break;
                        }
                        TokenKind::LAngle => {
                            k = skip_balanced(
                                tokens,
                                k,
                                |tk| matches!(tk, TokenKind::LAngle),
                                |tk| matches!(tk, TokenKind::RAngle),
                            );
                        }
                        TokenKind::LParen => {
                            k = skip_balanced(
                                tokens,
                                k,
                                |tk| matches!(tk, TokenKind::LParen),
                                |tk| matches!(tk, TokenKind::RParen),
                            );
                        }
                        TokenKind::Ident(_)
                            if k + 1 < end && matches!(tokens[k + 1].kind, TokenKind::Colon) =>
                        {
                            break;
                        }
                        _ => k += 1,
                    }
                }
                let field_end = k.saturating_sub(1).max(i);
                children.push(SymbolEntry {
                    name: id.to_string(),
                    detail: None,
                    kind: SYMBOL_KIND_FIELD,
                    range: Range {
                        start: tok_start(field_tok),
                        end: tok_end(&tokens[field_end]),
                    },
                    selection_range: tok_range(field_tok),
                    children: Vec::new(),
                });
                i = k;
                continue;
            } else if first_char.is_ascii_uppercase() {
                let variant_tok = &tokens[i];
                let mut k = i + 1;
                let mut variant_children = Vec::new();
                if k < end && matches!(tokens[k].kind, TokenKind::LParen) {
                    k = skip_balanced(
                        tokens,
                        k,
                        |tk| matches!(tk, TokenKind::LParen),
                        |tk| matches!(tk, TokenKind::RParen),
                    );
                } else if k < end && matches!(tokens[k].kind, TokenKind::LBrace) {
                    let v_close = find_matching_brace(tokens, k);
                    let (_, fields) = parse_type_body(tokens, k + 1, v_close);
                    variant_children = fields;
                    k = v_close + 1;
                }
                let variant_end = k.saturating_sub(1).max(i);
                children.push(SymbolEntry {
                    name: id.to_string(),
                    detail: None,
                    kind: SYMBOL_KIND_ENUM_MEMBER,
                    range: Range {
                        start: tok_start(variant_tok),
                        end: tok_end(&tokens[variant_end]),
                    },
                    selection_range: tok_range(variant_tok),
                    children: variant_children,
                });
                i = k;
                continue;
            }
        }
        i += 1;
    }

    (is_struct, children)
}

fn parse_validator(
    tokens: &[Token],
    start_idx: usize,
    kw_idx: usize,
) -> Option<(SymbolEntry, usize)> {
    let mut j = kw_idx + 1;
    let (name, selection_range) = if j < tokens.len() {
        if let Some(id) = ident_str(&tokens[j]) {
            let tok = &tokens[j];
            j += 1;
            (id.to_string(), tok_range(tok))
        } else {
            ("validator".to_string(), tok_range(&tokens[kw_idx]))
        }
    } else {
        return None;
    };

    if j < tokens.len() && matches!(tokens[j].kind, TokenKind::LParen) {
        j = skip_balanced(
            tokens,
            j,
            |k| matches!(k, TokenKind::LParen),
            |k| matches!(k, TokenKind::RParen),
        );
    }

    let brace_idx = if j < tokens.len() && matches!(tokens[j].kind, TokenKind::LBrace) {
        j
    } else {
        return None;
    };

    let close_idx = find_matching_brace(tokens, brace_idx);
    let mut children = Vec::new();
    let mut k = brace_idx + 1;

    while k < close_idx {
        let item_start = k;
        let mut is_pub = false;
        if is_ident(&tokens[k], "pub") {
            is_pub = true;
            k += 1;
        }
        if k >= close_idx {
            break;
        }

        if is_ident(&tokens[k], "fn") {
            if let Some((sym, next)) =
                parse_fn(tokens, item_start, k, is_pub, "fn", SYMBOL_KIND_FUNCTION)
            {
                children.push(sym);
                k = next;
                continue;
            }
        } else if let Some(handler_name) = ident_str(&tokens[k]) {
            // Validator handler (`spend(...)`, `mint(...)`, `else(_)`)
            if k + 1 < close_idx && matches!(tokens[k + 1].kind, TokenKind::LParen) {
                let name_tok = &tokens[k];
                let after_params = skip_balanced(
                    tokens,
                    k + 1,
                    |tk| matches!(tk, TokenKind::LParen),
                    |tk| matches!(tk, TokenKind::RParen),
                );
                let mut b = after_params;
                let mut found_brace = None;
                while b < close_idx && b < after_params + 25 {
                    if matches!(tokens[b].kind, TokenKind::LBrace) {
                        found_brace = Some(b);
                        break;
                    }
                    b += 1;
                }
                if let Some(hb) = found_brace {
                    let h_close = find_matching_brace(tokens, hb);
                    children.push(SymbolEntry {
                        name: handler_name.to_string(),
                        detail: Some("handler".to_string()),
                        kind: SYMBOL_KIND_METHOD,
                        range: Range {
                            start: tok_start(name_tok),
                            end: tok_end(&tokens[h_close]),
                        },
                        selection_range: tok_range(name_tok),
                        children: Vec::new(),
                    });
                    k = h_close + 1;
                    continue;
                }
            }
        }

        if matches!(tokens[k].kind, TokenKind::LBrace) {
            k = find_matching_brace(tokens, k) + 1;
        } else {
            k += 1;
        }
    }

    Some((
        SymbolEntry {
            name,
            detail: Some("validator".to_string()),
            kind: SYMBOL_KIND_CLASS,
            range: Range {
                start: tok_start(&tokens[start_idx]),
                end: tok_end(&tokens[close_idx]),
            },
            selection_range,
            children,
        },
        close_idx + 1,
    ))
}

/// Produce an LSP `DocumentSymbol[]` JSON array for an Aiken source document.
pub fn document_symbols_json(src: &str) -> Value {
    let entries = parse_symbols(src);
    Value::Array(
        entries
            .iter()
            .map(SymbolEntry::to_document_symbol_json)
            .collect(),
    )
}

/// Produce LSP `SymbolInformation[]` across all discovered projects in the workspace.
pub fn workspace_symbols_json(
    projects: &[PathBuf],
    workspace_roots: &[PathBuf],
    open_buffers: &HashMap<String, String>,
    query: &str,
) -> Value {
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();
    let multi_project = projects.len() > 1;

    for project_root in projects {
        let proj_label = crate::project::project_label(project_root, workspace_roots);
        for subdir in ["lib", "validators"] {
            let root_dir = project_root.join(subdir);
            if !root_dir.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            collect_ak_files(&root_dir, &mut files);
            for file in files {
                let Some(uri) = path_to_uri(&file) else {
                    continue;
                };
                let src = if let Some(buf) = open_buffers.get(&uri) {
                    buf.clone()
                } else if let Ok(text) = fs::read_to_string(&file) {
                    text
                } else {
                    continue;
                };

                let mod_name = file
                    .strip_prefix(&root_dir)
                    .ok()
                    .and_then(|p| p.to_str())
                    .map(|s| s.trim_end_matches(".ak").to_string())
                    .unwrap_or_default();

                let container = if multi_project {
                    format!("{proj_label} :: {mod_name}")
                } else {
                    mod_name
                };

                let symbols = parse_symbols(&src);
                flatten_workspace_symbols(&symbols, &uri, &container, &query_lower, &mut results);
                if results.len() >= 500 {
                    return Value::Array(results);
                }
            }
        }
    }

    Value::Array(results)
}

fn flatten_workspace_symbols(
    entries: &[SymbolEntry],
    uri: &str,
    container: &str,
    query_lower: &str,
    out: &mut Vec<Value>,
) {
    for entry in entries {
        if fuzzy_matches(&entry.name, query_lower) {
            out.push(json!({
                "name": entry.name,
                "kind": entry.kind,
                "containerName": container,
                "location": {
                    "uri": uri,
                    "range": entry.selection_range.to_json(),
                }
            }));
        }
        if !entry.children.is_empty() {
            let child_container = format!("{container}.{}", entry.name);
            flatten_workspace_symbols(&entry.children, uri, &child_container, query_lower, out);
        }
    }
}

fn fuzzy_matches(name: &str, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    let name_lower = name.to_lowercase();
    if name_lower.contains(query_lower) {
        return true;
    }
    // Subsequence match
    let mut chars = name_lower.chars();
    for qc in query_lower.chars() {
        if !chars.any(|nc| nc == qc) {
            return false;
        }
    }
    true
}

fn collect_ak_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_ak_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("ak") {
            out.push(path);
        }
    }
}

/// Fallback Go-to-Definition when `aiken lsp` returns `null` (or inside `build/packages` dependencies).
///
/// Supports:
/// 1. `use foo/bar` and `use foo/bar.{Item, Type as Alias}` -> jumps to module file or specific item.
/// 2. Qualified calls `mod_alias.ident` -> resolves via `use ...` imports in the file.
/// 3. Same-file definitions (functions, types, constants, validators, tests, benchmarks).
pub fn resolve_fallback_definition(
    src: &str,
    line: u32,
    character: u32,
    file_uri: &str,
    project_root: Option<&Path>,
) -> Option<Value> {
    let lines: Vec<&str> = src.lines().collect();
    let line_text = *lines.get(line as usize)?;
    let byte_col = utf16_to_byte_col(line_text, character);

    // 1. Check if cursor is on a `use ...` import line
    let trimmed = line_text.trim_start();
    if trimmed.starts_with("use ") {
        if let Some(loc) = resolve_use_line(line_text, byte_col, project_root?) {
            return Some(loc);
        }
    }

    // Extract identifier under cursor
    let (word, word_start) = extract_word_at(line_text, byte_col)?;

    // 2. Check for `qualifier.word` (e.g. `list.map` or `tx.outputs`)
    if word_start >= 2 && line_text.as_bytes()[word_start - 1] == b'.' {
        if let Some((qualifier, _)) = extract_word_at(line_text, word_start - 2) {
            if let Some(root) = project_root {
                if let Some(target_file) = find_imported_module_for_alias(src, qualifier, root) {
                    if let Some(loc) = find_symbol_in_file(&target_file, word) {
                        return Some(loc);
                    }
                }
            }
        }
    }

    // 3. Check unqualified imports `use some/mod.{word}` or `use some/mod.{Orig as word}`
    if let Some(root) = project_root {
        if let Some((mod_path, orig_name)) = find_unqualified_import(src, word) {
            if let Some(target_file) = resolve_module_file(&mod_path, root) {
                if let Some(loc) = find_symbol_in_file(&target_file, &orig_name) {
                    return Some(loc);
                }
            }
        }
    }

    // 4. Check same-file definitions
    let syms = parse_symbols(src);
    if let Some(range) = find_symbol_range(&syms, word) {
        return Some(json!({
            "uri": file_uri,
            "range": range.to_json(),
        }));
    }

    None
}

fn utf16_to_byte_col(line: &str, utf16_col: u32) -> usize {
    let mut cur = 0u32;
    for (byte_idx, ch) in line.char_indices() {
        if cur >= utf16_col {
            return byte_idx;
        }
        cur += ch.len_utf16() as u32;
    }
    line.len()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn extract_word_at(line: &str, byte_col: usize) -> Option<(&str, usize)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = byte_col.min(bytes.len().saturating_sub(1));
    if !is_word_byte(bytes[pos]) {
        if pos > 0 && is_word_byte(bytes[pos - 1]) {
            pos -= 1;
        } else {
            return None;
        }
    }
    let mut start = pos;
    while start > 0 && is_word_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos + 1;
    while end < bytes.len() && is_word_byte(bytes[end]) {
        end += 1;
    }
    Some((&line[start..end], start))
}

fn resolve_use_line(line: &str, byte_col: usize, project_root: &Path) -> Option<Value> {
    let use_idx = line.find("use ")?;
    let rest_start = use_idx + 4;
    let rest = &line[rest_start..];
    let rest_no_comment = rest.split("//").next().unwrap_or(rest).trim_end();

    // Parse module path up to `.{`, ` as `, or whitespace
    let mod_end = rest_no_comment
        .find(|c: char| c == '.' || c.is_whitespace())
        .unwrap_or(rest_no_comment.len());
    let mod_path = rest_no_comment[..mod_end].trim();
    if mod_path.is_empty() {
        return None;
    }

    let target_file = resolve_module_file(mod_path, project_root)?;
    let target_uri = path_to_uri(&target_file)?;

    // If cursor is inside `{ ... }`, try jumping to the specific imported symbol
    if let Some(brace_rel) = rest_no_comment.find('{') {
        let brace_abs = rest_start + brace_rel;
        if byte_col > brace_abs {
            if let Some((word, _)) = extract_word_at(line, byte_col) {
                if word != "as" {
                    if let Some(loc) = find_symbol_in_file(&target_file, word) {
                        return Some(loc);
                    }
                }
            }
        }
    }

    Some(json!({
        "uri": target_uri,
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 0 },
        }
    }))
}

fn resolve_module_file(mod_path: &str, project_root: &Path) -> Option<PathBuf> {
    let rel = format!("{mod_path}.ak");

    // 1. Project's own `lib/` and `validators/`
    for subdir in ["lib", "validators"] {
        let candidate = project_root.join(subdir).join(&rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 2. Dependencies in `build/packages/*/lib/`
    let packages_dir = project_root.join("build").join("packages");
    if let Ok(entries) = fs::read_dir(&packages_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("lib").join(&rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn find_imported_module_for_alias(src: &str, alias: &str, project_root: &Path) -> Option<PathBuf> {
    for line in src.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("use ") else {
            continue;
        };
        let rest = rest.split("//").next().unwrap_or(rest).trim();
        let mod_end = rest
            .find(|c: char| c == '.' || c.is_whitespace())
            .unwrap_or(rest.len());
        let mod_path = rest[..mod_end].trim();
        let after = rest[mod_end..].trim();

        // Check `as <alias>` outside braces
        let explicit_alias = if let Some(after_braces) = after.rsplit_once('}') {
            after_braces.1.trim().strip_prefix("as ").map(str::trim)
        } else {
            after.strip_prefix("as ").map(str::trim)
        };

        let effective_alias = explicit_alias
            .or_else(|| mod_path.rsplit('/').next())
            .unwrap_or("");

        if effective_alias == alias {
            return resolve_module_file(mod_path, project_root);
        }
    }
    None
}

fn find_unqualified_import(src: &str, symbol: &str) -> Option<(String, String)> {
    // Handle single-line and multi-line `use mod/path.{A, B as C}`
    let mut chars_iter = src.lines().peekable();
    while let Some(line) = chars_iter.next() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("use ") else {
            continue;
        };
        let mut stmt = rest.split("//").next().unwrap_or(rest).to_string();
        while stmt.contains('{') && !stmt.contains('}') {
            if let Some(next_line) = chars_iter.next() {
                stmt.push(' ');
                stmt.push_str(next_line.split("//").next().unwrap_or(next_line).trim());
            } else {
                break;
            }
        }

        let Some((mod_part, items_part)) = stmt.split_once(".{") else {
            continue;
        };
        let Some((inside, _)) = items_part.split_once('}') else {
            continue;
        };
        let mod_path = mod_part.trim();
        for item in inside.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if let Some((orig, alias)) = item.split_once(" as ") {
                if alias.trim() == symbol {
                    return Some((mod_path.to_string(), orig.trim().to_string()));
                }
            } else if item == symbol {
                return Some((mod_path.to_string(), symbol.to_string()));
            }
        }
    }
    None
}

fn find_symbol_in_file(path: &Path, symbol: &str) -> Option<Value> {
    let src = fs::read_to_string(path).ok()?;
    let uri = path_to_uri(path)?;
    let syms = parse_symbols(&src);
    let range = find_symbol_range(&syms, symbol)?;
    Some(json!({
        "uri": uri,
        "range": range.to_json(),
    }))
}

fn find_symbol_range(syms: &[SymbolEntry], target: &str) -> Option<Range> {
    for sym in syms {
        if sym.name == target {
            return Some(sym.selection_range);
        }
        if let Some(r) = find_symbol_range(&sym.children, target) {
            return Some(r);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_validators_types_functions_tests_and_consts() {
        let src = r#"
use aiken/crypto.{VerificationKeyHash}

pub const max_amount: Int = 100

pub type Datum {
  owner: VerificationKeyHash,
  amount: Int,
}

pub type Action {
  Spend
  Burn { reason: ByteArray }
}

pub type Amount = Int

pub fn helper(x: Int) -> Int {
  x + 1
}

validator treasury(admin: VerificationKeyHash) {
  spend(datum: Option<Datum>, redeemer: Action, _ref: Data, _tx: Data) {
    True
  }

  else(_) {
    fail
  }
}

test helper_adds_one() {
  helper(1) == 2
}

bench perf_test(x via fuzzer) {
  helper(x)
}
"#;
        let syms = parse_symbols(src);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["max_amount", "Datum", "Action", "Amount", "helper", "treasury", "helper_adds_one", "perf_test"]
        );

        // Datum fields
        let datum = &syms[1];
        assert_eq!(datum.kind, SYMBOL_KIND_STRUCT);
        let datum_fields: Vec<&str> = datum.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(datum_fields, vec!["owner", "amount"]);

        // Action variants
        let action = &syms[2];
        assert_eq!(action.kind, SYMBOL_KIND_ENUM);
        let variants: Vec<&str> = action.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(variants, vec!["Spend", "Burn"]);
        assert_eq!(action.children[1].children[0].name, "reason");

        // Validator handlers
        let treasury = &syms[5];
        assert_eq!(treasury.kind, SYMBOL_KIND_CLASS);
        let handlers: Vec<&str> = treasury.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(handlers, vec!["spend", "else"]);
    }
}
