use crate::project::path_to_uri;
use crate::symbols::{Position, Range};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Function,
    Test,
    Bench,
    Constant,
    Struct,
    Enum,
    TypeAlias,
    Validator,
    ValidatorHandler,
    Field,
    EnumVariant,
}

#[derive(Debug, Clone)]
pub struct FunctionParam {
    pub name: String,
    pub ty: Option<String>,
    pub raw: String,
}

#[derive(Debug, Clone)]
pub struct ItemInfo {
    pub name: String,
    pub kind: ItemKind,
    pub is_pub: bool,
    pub is_opaque: bool,
    pub signature: String,
    pub params: Vec<FunctionParam>,
    pub return_type: Option<String>,
    pub doc: Option<String>,
    pub range: Range,
    pub selection_range: Range,
    pub children: Vec<ItemInfo>,
}

#[derive(Debug, Clone)]
pub struct UnqualifiedImport {
    pub name: String,
    pub alias: Option<String>,
    pub range: Range,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ImportInfo {
    pub module_path: String,
    pub explicit_alias: Option<String>,
    /// Effective qualifier alias (`explicit_alias` or last segment of `module_path`).
    pub effective_alias: String,
    pub unqualified: Vec<UnqualifiedImport>,
    pub line_start: u32,
    pub line_end: u32,
}

/// Token emitted by the Aiken lexer with exact byte & UTF-16 positions.
#[derive(Debug, Clone)]
pub struct LexToken {
    pub kind: LexKind,
    pub text: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub line: u32,
    pub col_start: u32,
    pub col_end: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexKind {
    Ident,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LAngle,
    RAngle,
    Colon,
    Eq,
    Comma,
    Dot,
    Slash,
    Arrow,
    String,
    Comment,
    DocComment,
    Other,
}

/// Lex Aiken source into tokens, preserving comments and strings with exact line/UTF-16 ranges.
pub fn lex(src: &str) -> Vec<LexToken> {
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
            let start = i;
            let start_col = utf16_col;
            let is_doc = i + 2 < len && bytes[i + 2] == b'/' && (i + 3 >= len || bytes[i + 3] != b'/');
            while i < len && bytes[i] != b'\n' {
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
                utf16_col += ch.len_utf16() as u32;
            }
            tokens.push(LexToken {
                kind: if is_doc { LexKind::DocComment } else { LexKind::Comment },
                text: src[start..i].to_string(),
                byte_start: start,
                byte_end: i,
                line,
                col_start: start_col,
                col_end: utf16_col,
            });
            continue;
        }

        // String / bytearray string literals: "..."
        if b == b'"' {
            let start = i;
            let start_line = line;
            let start_col = utf16_col;
            i += 1;
            utf16_col += 1;
            while i < len {
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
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
            tokens.push(LexToken {
                kind: LexKind::String,
                text: src[start..i].to_string(),
                byte_start: start,
                byte_end: i,
                line: start_line,
                col_start: start_col,
                col_end: utf16_col,
            });
            continue;
        }

        // Arrow `->`
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            let start = i;
            let start_col = utf16_col;
            i += 2;
            utf16_col += 2;
            tokens.push(LexToken {
                kind: LexKind::Arrow,
                text: "->".to_string(),
                byte_start: start,
                byte_end: i,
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
            tokens.push(LexToken {
                kind: LexKind::Ident,
                text: src[start..i].to_string(),
                byte_start: start,
                byte_end: i,
                line,
                col_start: start_col,
                col_end: utf16_col,
            });
            continue;
        }

        // Single-char punctuation / other
        let start = i;
        let start_col = utf16_col;
        let kind = match b {
            b'{' => LexKind::LBrace,
            b'}' => LexKind::RBrace,
            b'(' => LexKind::LParen,
            b')' => LexKind::RParen,
            b'[' => LexKind::LBracket,
            b']' => LexKind::RBracket,
            b'<' => LexKind::LAngle,
            b'>' => LexKind::RAngle,
            b':' => LexKind::Colon,
            b'=' => LexKind::Eq,
            b',' => LexKind::Comma,
            b'.' => LexKind::Dot,
            b'/' => LexKind::Slash,
            _ => LexKind::Other,
        };
        let ch = src[i..].chars().next().unwrap();
        i += ch.len_utf8();
        utf16_col += ch.len_utf16() as u32;
        tokens.push(LexToken {
            kind,
            text: src[start..i].to_string(),
            byte_start: start,
            byte_end: i,
            line,
            col_start: start_col,
            col_end: utf16_col,
        });
    }

    tokens
}

pub fn utf16_to_byte_col(line: &str, utf16_col: u32) -> usize {
    let mut cur = 0u32;
    for (byte_idx, ch) in line.char_indices() {
        if cur >= utf16_col {
            return byte_idx;
        }
        cur += ch.len_utf16() as u32;
    }
    line.len()
}

pub fn byte_to_utf16_col(line: &str, byte_col: usize) -> u32 {
    let clamped = byte_col.min(line.len());
    line[..clamped].encode_utf16().count() as u32
}

pub fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Extract identifier word around `byte_col` in `line`, returning `(word, start_byte, end_byte)`.
pub fn extract_word_at(line: &str, byte_col: usize) -> Option<(&str, usize, usize)> {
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
    Some((&line[start..end], start, end))
}

/// Returns true if `(line, utf16_col)` falls inside a comment or string literal.
pub fn is_in_comment_or_string(src: &str, line: u32, utf16_col: u32) -> bool {
    let tokens = lex(src);
    for tok in &tokens {
        if matches!(tok.kind, LexKind::Comment | LexKind::DocComment | LexKind::String) {
            if tok.line == line && utf16_col >= tok.col_start && utf16_col <= tok.col_end {
                return true;
            }
        }
    }
    false
}

/// Extract contiguous `///` doc comments immediately preceding `item_line` (0-indexed).
pub fn extract_doc_comment(lines: &[&str], item_line: u32) -> Option<String> {
    if item_line == 0 {
        return None;
    }
    let mut doc_lines = Vec::new();
    let mut idx = item_line as isize - 1;
    while idx >= 0 {
        let trimmed = lines[idx as usize].trim_start();
        if let Some(rest) = trimmed.strip_prefix("///") {
            if rest.starts_with('/') {
                break; // `////` module comment
            }
            doc_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
            idx -= 1;
        } else if trimmed.starts_with('@') {
            // Skip decorator lines (e.g. `@tag(1)`) between doc comment and item.
            idx -= 1;
        } else {
            break;
        }
    }
    if doc_lines.is_empty() {
        return None;
    }
    doc_lines.reverse();
    Some(doc_lines.join("\n").trim().to_string())
}

fn tok_start(t: &LexToken) -> Position {
    Position {
        line: t.line,
        character: t.col_start,
    }
}

fn tok_end(t: &LexToken) -> Position {
    Position {
        line: t.line,
        character: t.col_end,
    }
}

fn tok_range(t: &LexToken) -> Range {
    Range {
        start: tok_start(t),
        end: tok_end(t),
    }
}

fn code_tokens(src: &str) -> Vec<LexToken> {
    lex(src)
        .into_iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect()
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

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_params_str(params_src: &str) -> Vec<FunctionParam> {
    let inner = params_src.trim();
    if inner.is_empty() {
        return Vec::new();
    }
    let mut params = Vec::new();
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut depth_brace = 0i32;
    let mut depth_bracket = 0i32;
    let mut start = 0usize;

    for (idx, ch) in inner.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            '{' => depth_brace += 1,
            '}' => depth_brace = (depth_brace - 1).max(0),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = (depth_bracket - 1).max(0),
            ',' if depth_angle == 0 && depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                if let Some(p) = parse_single_param(&inner[start..idx]) {
                    params.push(p);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < inner.len() {
        if let Some(p) = parse_single_param(&inner[start..]) {
            params.push(p);
        }
    }
    params
}

fn parse_single_param(raw_seg: &str) -> Option<FunctionParam> {
    let cleaned = normalize_ws(raw_seg);
    if cleaned.is_empty() {
        return None;
    }
    // Strip trailing `via ...` fuzzer expression for signature clarity.
    let main_part = cleaned.split(" via ").next().unwrap_or(&cleaned).trim();
    if let Some((lhs, rhs)) = main_part.split_once(':') {
        let lhs = lhs.trim();
        let name = lhs
            .split_whitespace()
            .next()
            .unwrap_or(lhs)
            .to_string();
        Some(FunctionParam {
            name,
            ty: Some(rhs.trim().to_string()),
            raw: cleaned,
        })
    } else {
        let name = main_part
            .split_whitespace()
            .next()
            .unwrap_or(main_part)
            .to_string();
        Some(FunctionParam {
            name,
            ty: None,
            raw: cleaned,
        })
    }
}

/// Parse all top-level and nested Aiken items with signatures, parameters, return types, and docs.
pub fn parse_items(src: &str) -> Vec<ItemInfo> {
    let lines: Vec<&str> = src.lines().collect();
    let tokens = code_tokens(src);
    let mut items = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let start_idx = i;
        let mut is_pub = false;
        let mut is_opaque = false;

        if tokens[i].kind == LexKind::Ident && tokens[i].text == "pub" {
            is_pub = true;
            i += 1;
        }
        if i < tokens.len() && tokens[i].kind == LexKind::Ident && tokens[i].text == "opaque" {
            is_opaque = true;
            i += 1;
        }
        if i >= tokens.len() {
            break;
        }

        if tokens[i].kind != LexKind::Ident {
            if tokens[i].kind == LexKind::LBrace {
                i = find_matching_brace(&tokens, i) + 1;
            } else {
                i += 1;
            }
            continue;
        }

        match tokens[i].text.as_str() {
            "fn" => {
                if let Some((item, next)) =
                    parse_fn_item(src, &lines, &tokens, start_idx, i, is_pub, ItemKind::Function)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "test" => {
                if let Some((item, next)) =
                    parse_fn_item(src, &lines, &tokens, start_idx, i, is_pub, ItemKind::Test)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "bench" => {
                if let Some((item, next)) =
                    parse_fn_item(src, &lines, &tokens, start_idx, i, is_pub, ItemKind::Bench)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "const" => {
                if let Some((item, next)) =
                    parse_const_item(src, &lines, &tokens, start_idx, i, is_pub)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "type" => {
                if let Some((item, next)) =
                    parse_type_item(src, &lines, &tokens, start_idx, i, is_pub, is_opaque)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "validator" => {
                if let Some((item, next)) = parse_validator_item(src, &lines, &tokens, start_idx, i)
                {
                    items.push(item);
                    i = next;
                } else {
                    i += 1;
                }
            }
            "use" => {
                i += 1;
                while i < tokens.len() && tokens[i].line == tokens[start_idx].line {
                    if tokens[i].kind == LexKind::LBrace {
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

    items
}

fn parse_fn_item(
    src: &str,
    lines: &[&str],
    tokens: &[LexToken],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
    kind: ItemKind,
) -> Option<(ItemInfo, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    if name_tok.kind != LexKind::Ident {
        return None;
    }

    let mut j = kw_idx + 2;
    let mut params = Vec::new();
    let mut header_end_byte = name_tok.byte_end;

    if j < tokens.len() && tokens[j].kind == LexKind::LParen {
        let close_p = find_matching_delim(tokens, j, LexKind::LParen, LexKind::RParen);
        let params_slice = &src[tokens[j].byte_end..tokens[close_p].byte_start];
        params = parse_params_str(params_slice);
        header_end_byte = tokens[close_p].byte_end;
        j = close_p + 1;
    }

    let mut brace_idx = None;
    let mut return_type = None;
    let scan_limit = (j + 60).min(tokens.len());
    let mut k = j;
    while k < scan_limit {
        if tokens[k].kind == LexKind::LBrace {
            brace_idx = Some(k);
            break;
        }
        k += 1;
    }

    if let Some(b) = brace_idx {
        // Check for `-> ReturnType` between `)` and `{`
        if j < b && tokens[j].kind == LexKind::Arrow {
            let ret_slice = &src[tokens[j].byte_end..tokens[b].byte_start];
            let ret_clean = normalize_ws(ret_slice);
            if !ret_clean.is_empty() {
                return_type = Some(ret_clean);
            }
        }
        header_end_byte = tokens[b].byte_start;
    }

    let sig_raw = &src[tokens[start_idx].byte_start..header_end_byte];
    let signature = normalize_ws(sig_raw);

    let end_idx = brace_idx
        .map(|b| find_matching_brace(tokens, b))
        .unwrap_or(kw_idx + 1);

    let doc = extract_doc_comment(lines, tokens[start_idx].line);

    Some((
        ItemInfo {
            name: name_tok.text.clone(),
            kind,
            is_pub,
            is_opaque: false,
            signature,
            params,
            return_type,
            doc,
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

fn parse_const_item(
    src: &str,
    lines: &[&str],
    tokens: &[LexToken],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
) -> Option<(ItemInfo, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    if name_tok.kind != LexKind::Ident {
        return None;
    }

    let mut j = kw_idx + 2;
    let mut saw_eq = false;
    let mut return_type = None;
    if j < tokens.len() && tokens[j].kind == LexKind::Colon {
        let colon_end = tokens[j].byte_end;
        j += 1;
        while j < tokens.len() && tokens[j].kind != LexKind::Eq && tokens[j].line <= name_tok.line + 3
        {
            j += 1;
        }
        if j < tokens.len() && tokens[j].kind == LexKind::Eq {
            return_type = Some(normalize_ws(&src[colon_end..tokens[j].byte_start]));
            saw_eq = true;
            j += 1;
        }
    } else {
        while j < tokens.len() && tokens[j].line <= name_tok.line + 3 {
            if tokens[j].kind == LexKind::Eq {
                saw_eq = true;
                j += 1;
                break;
            }
            j += 1;
        }
    }

    let end_idx = if saw_eq && j < tokens.len() {
        if tokens[j].kind == LexKind::LBrace {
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

    let sig = normalize_ws(&src[tokens[start_idx].byte_start..tokens[end_idx].byte_end]);
    let doc = extract_doc_comment(lines, tokens[start_idx].line);

    Some((
        ItemInfo {
            name: name_tok.text.clone(),
            kind: ItemKind::Constant,
            is_pub,
            is_opaque: false,
            signature: sig,
            params: Vec::new(),
            return_type,
            doc,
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

fn parse_type_item(
    src: &str,
    lines: &[&str],
    tokens: &[LexToken],
    start_idx: usize,
    kw_idx: usize,
    is_pub: bool,
    is_opaque: bool,
) -> Option<(ItemInfo, usize)> {
    let name_tok = tokens.get(kw_idx + 1)?;
    if name_tok.kind != LexKind::Ident {
        return None;
    }

    let mut j = kw_idx + 2;
    if j < tokens.len() && tokens[j].kind == LexKind::LAngle {
        j = find_matching_delim(tokens, j, LexKind::LAngle, LexKind::RAngle) + 1;
    }

    let doc = extract_doc_comment(lines, tokens[start_idx].line);

    if j < tokens.len() && tokens[j].kind == LexKind::Eq {
        let rhs_line = tokens.get(j + 1).map(|t| t.line).unwrap_or(tokens[j].line);
        let mut end_idx = j;
        while end_idx + 1 < tokens.len() && tokens[end_idx + 1].line == rhs_line {
            end_idx += 1;
        }
        let sig = normalize_ws(&src[tokens[start_idx].byte_start..tokens[end_idx].byte_end]);
        return Some((
            ItemInfo {
                name: name_tok.text.clone(),
                kind: ItemKind::TypeAlias,
                is_pub,
                is_opaque,
                signature: sig,
                params: Vec::new(),
                return_type: None,
                doc,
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

    if j < tokens.len() && tokens[j].kind == LexKind::LBrace {
        let close_idx = find_matching_brace(tokens, j);
        let (is_struct, children) = parse_type_body_items(src, lines, tokens, j + 1, close_idx, is_pub && !is_opaque);
        let kind = if is_struct {
            ItemKind::Struct
        } else {
            ItemKind::Enum
        };
        let raw_block = &src[tokens[start_idx].byte_start..tokens[close_idx].byte_end];
        let sig = if raw_block.lines().count() <= 14 {
            raw_block.trim().to_string()
        } else {
            format!(
                "{} {{ ... }}",
                normalize_ws(&src[tokens[start_idx].byte_start..tokens[j].byte_start])
            )
        };
        return Some((
            ItemInfo {
                name: name_tok.text.clone(),
                kind,
                is_pub,
                is_opaque,
                signature: sig,
                params: Vec::new(),
                return_type: None,
                doc,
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

    let sig = normalize_ws(&src[tokens[start_idx].byte_start..name_tok.byte_end]);
    Some((
        ItemInfo {
            name: name_tok.text.clone(),
            kind: ItemKind::Struct,
            is_pub,
            is_opaque,
            signature: sig,
            params: Vec::new(),
            return_type: None,
            doc,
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

fn parse_type_body_items(
    src: &str,
    lines: &[&str],
    tokens: &[LexToken],
    start: usize,
    end: usize,
    children_pub: bool,
) -> (bool, Vec<ItemInfo>) {
    let mut children = Vec::new();
    let mut is_struct = false;
    let mut i = start;

    while i < end {
        if tokens[i].kind == LexKind::Ident {
            let first = tokens[i].text.chars().next().unwrap_or('_');
            if first.is_ascii_lowercase() && i + 1 < end && tokens[i + 1].kind == LexKind::Colon {
                is_struct = true;
                let field_tok = &tokens[i];
                let mut k = i + 2;
                while k < end {
                    match tokens[k].kind {
                        LexKind::Comma => {
                            k += 1;
                            break;
                        }
                        LexKind::LAngle => {
                            k = find_matching_delim(tokens, k, LexKind::LAngle, LexKind::RAngle) + 1;
                        }
                        LexKind::LParen => {
                            k = find_matching_delim(tokens, k, LexKind::LParen, LexKind::RParen) + 1;
                        }
                        LexKind::Ident
                            if k + 1 < end && tokens[k + 1].kind == LexKind::Colon =>
                        {
                            break;
                        }
                        _ => k += 1,
                    }
                }
                let field_end = k.saturating_sub(1).max(i);
                let field_sig = normalize_ws(
                    src[field_tok.byte_start..tokens[field_end].byte_end].trim_end_matches(','),
                );
                let ty = field_sig.split_once(':').map(|(_, r)| r.trim().to_string());
                children.push(ItemInfo {
                    name: field_tok.text.clone(),
                    kind: ItemKind::Field,
                    is_pub: children_pub,
                    is_opaque: false,
                    signature: field_sig,
                    params: Vec::new(),
                    return_type: ty,
                    doc: extract_doc_comment(lines, field_tok.line),
                    range: Range {
                        start: tok_start(field_tok),
                        end: tok_end(&tokens[field_end]),
                    },
                    selection_range: tok_range(field_tok),
                    children: Vec::new(),
                });
                i = k;
                continue;
            } else if first.is_ascii_uppercase() {
                let var_tok = &tokens[i];
                let mut k = i + 1;
                let mut params = Vec::new();
                let mut var_children = Vec::new();
                if k < end && tokens[k].kind == LexKind::LParen {
                    let close_p = find_matching_delim(tokens, k, LexKind::LParen, LexKind::RParen);
                    params = parse_params_str(&src[tokens[k].byte_end..tokens[close_p].byte_start]);
                    k = close_p + 1;
                } else if k < end && tokens[k].kind == LexKind::LBrace {
                    let v_close = find_matching_brace(tokens, k);
                    let (_, fields) =
                        parse_type_body_items(src, lines, tokens, k + 1, v_close, children_pub);
                    var_children = fields;
                    k = v_close + 1;
                }
                let var_end = k.saturating_sub(1).max(i);
                let sig = normalize_ws(&src[var_tok.byte_start..tokens[var_end].byte_end]);
                children.push(ItemInfo {
                    name: var_tok.text.clone(),
                    kind: ItemKind::EnumVariant,
                    is_pub: children_pub,
                    is_opaque: false,
                    signature: sig,
                    params,
                    return_type: None,
                    doc: extract_doc_comment(lines, var_tok.line),
                    range: Range {
                        start: tok_start(var_tok),
                        end: tok_end(&tokens[var_end]),
                    },
                    selection_range: tok_range(var_tok),
                    children: var_children,
                });
                i = k;
                continue;
            }
        }
        i += 1;
    }

    (is_struct, children)
}

fn parse_validator_item(
    src: &str,
    lines: &[&str],
    tokens: &[LexToken],
    start_idx: usize,
    kw_idx: usize,
) -> Option<(ItemInfo, usize)> {
    let mut j = kw_idx + 1;
    let (name, selection_range) = if j < tokens.len() && tokens[j].kind == LexKind::Ident {
        let tok = &tokens[j];
        j += 1;
        (tok.text.clone(), tok_range(tok))
    } else {
        ("validator".to_string(), tok_range(&tokens[kw_idx]))
    };

    let mut params = Vec::new();
    if j < tokens.len() && tokens[j].kind == LexKind::LParen {
        let close_p = find_matching_delim(tokens, j, LexKind::LParen, LexKind::RParen);
        params = parse_params_str(&src[tokens[j].byte_end..tokens[close_p].byte_start]);
        j = close_p + 1;
    }

    if j >= tokens.len() || tokens[j].kind != LexKind::LBrace {
        return None;
    }

    let header_sig = normalize_ws(&src[tokens[start_idx].byte_start..tokens[j].byte_start]);
    let close_idx = find_matching_brace(tokens, j);
    let mut children = Vec::new();
    let mut k = j + 1;

    while k < close_idx {
        let item_start = k;
        let mut is_pub = false;
        if tokens[k].kind == LexKind::Ident && tokens[k].text == "pub" {
            is_pub = true;
            k += 1;
        }
        if k >= close_idx {
            break;
        }

        if tokens[k].kind == LexKind::Ident && tokens[k].text == "fn" {
            if let Some((item, next)) =
                parse_fn_item(src, lines, tokens, item_start, k, is_pub, ItemKind::Function)
            {
                children.push(item);
                k = next;
                continue;
            }
        } else if tokens[k].kind == LexKind::Ident
            && k + 1 < close_idx
            && tokens[k + 1].kind == LexKind::LParen
        {
            if let Some((item, next)) = parse_fn_item(
                src,
                lines,
                tokens,
                k,
                k.saturating_sub(1),
                false,
                ItemKind::ValidatorHandler,
            ) {
                // parse_fn_item expects kw_idx + 1 == name_tok, so handle directly below
                let _ = (item, next);
            }
            let name_tok = &tokens[k];
            let close_p = find_matching_delim(tokens, k + 1, LexKind::LParen, LexKind::RParen);
            let h_params =
                parse_params_str(&src[tokens[k + 1].byte_end..tokens[close_p].byte_start]);
            let mut b = close_p + 1;
            let mut found_brace = None;
            while b < close_idx && b < close_p + 25 {
                if tokens[b].kind == LexKind::LBrace {
                    found_brace = Some(b);
                    break;
                }
                b += 1;
            }
            if let Some(hb) = found_brace {
                let h_close = find_matching_brace(tokens, hb);
                let h_sig = normalize_ws(&src[name_tok.byte_start..tokens[hb].byte_start]);
                let ret = if close_p + 1 < hb && tokens[close_p + 1].kind == LexKind::Arrow {
                    Some(normalize_ws(&src[tokens[close_p + 1].byte_end..tokens[hb].byte_start]))
                } else {
                    None
                };
                children.push(ItemInfo {
                    name: name_tok.text.clone(),
                    kind: ItemKind::ValidatorHandler,
                    is_pub: false,
                    is_opaque: false,
                    signature: h_sig,
                    params: h_params,
                    return_type: ret,
                    doc: extract_doc_comment(lines, name_tok.line),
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

        if tokens[k].kind == LexKind::LBrace {
            k = find_matching_brace(tokens, k) + 1;
        } else {
            k += 1;
        }
    }

    Some((
        ItemInfo {
            name,
            kind: ItemKind::Validator,
            is_pub: false,
            is_opaque: false,
            signature: header_sig,
            params,
            return_type: None,
            doc: extract_doc_comment(lines, tokens[start_idx].line),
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

/// Parse all `use ...` imports (single-line and multi-line) from an Aiken source file.
pub fn parse_imports(src: &str) -> Vec<ImportInfo> {
    let tokens = code_tokens(src);
    let mut imports = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind == LexKind::Ident && tokens[i].text == "use" {
            let line_start = tokens[i].line;
            i += 1;
            if i >= tokens.len() || tokens[i].kind != LexKind::Ident {
                continue;
            }

            // Collect `foo/bar/baz`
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

            // Optional `.{ A, B as C }`
            let mut unqualified = Vec::new();
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Dot
                && tokens[i + 1].kind == LexKind::LBrace
            {
                let close_b = find_matching_brace(&tokens, i + 1);
                line_end = tokens[close_b].line;
                let mut k = i + 2;
                while k < close_b {
                    if tokens[k].kind == LexKind::Ident {
                        let orig = &tokens[k];
                        let mut alias = None;
                        let mut next = k + 1;
                        if next + 1 < close_b
                            && tokens[next].kind == LexKind::Ident
                            && tokens[next].text == "as"
                            && tokens[next + 1].kind == LexKind::Ident
                        {
                            alias = Some(tokens[next + 1].text.clone());
                            next += 2;
                        }
                        unqualified.push(UnqualifiedImport {
                            name: orig.text.clone(),
                            alias,
                            range: tok_range(orig),
                        });
                        k = next;
                    } else {
                        k += 1;
                    }
                }
                i = close_b + 1;
            }

            // Optional `as <alias>`
            let mut explicit_alias = None;
            if i + 1 < tokens.len()
                && tokens[i].kind == LexKind::Ident
                && tokens[i].text == "as"
                && tokens[i + 1].kind == LexKind::Ident
                && tokens[i].line == line_end
            {
                explicit_alias = Some(tokens[i + 1].text.clone());
                line_end = tokens[i + 1].line;
                i += 2;
            }

            let effective_alias = explicit_alias
                .clone()
                .or_else(|| mod_parts.last().cloned())
                .unwrap_or_default();

            imports.push(ImportInfo {
                module_path,
                explicit_alias,
                effective_alias,
                unqualified,
                line_start,
                line_end,
            });
            continue;
        }
        i += 1;
    }

    imports
}

/// Find an item by name (including enum variants and validator handlers).
pub fn find_item_by_name<'a>(items: &'a [ItemInfo], name: &str) -> Option<&'a ItemInfo> {
    for item in items {
        if item.name == name {
            return Some(item);
        }
        if let Some(child) = find_item_by_name(&item.children, name) {
            return Some(child);
        }
    }
    None
}

/// Resolve a module path (e.g. `aiken/collection/list`) to its `.ak` file inside `project_root`.
pub fn resolve_module_file(mod_path: &str, project_root: &Path) -> Option<PathBuf> {
    let rel = format!("{mod_path}.ak");
    for subdir in ["lib", "validators"] {
        let candidate = project_root.join(subdir).join(&rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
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

/// List all importable modules `(module_path, file_path)` in `lib/`, `validators/`, and `build/packages/*/lib/`.
pub fn list_importable_modules(project_root: &Path) -> Vec<(String, PathBuf)> {
    let mut map: BTreeMap<String, PathBuf> = BTreeMap::new();

    for subdir in ["lib", "validators"] {
        let base = project_root.join(subdir);
        if base.is_dir() {
            collect_modules(&base, &base, &mut map);
        }
    }

    let packages_dir = project_root.join("build").join("packages");
    if let Ok(entries) = fs::read_dir(&packages_dir) {
        for entry in entries.flatten() {
            let pkg_lib = entry.path().join("lib");
            if pkg_lib.is_dir() {
                collect_modules(&pkg_lib, &pkg_lib, &mut map);
            }
        }
    }

    map.into_iter().collect()
}

fn collect_modules(root: &Path, dir: &Path, out: &mut BTreeMap<String, PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_modules(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("ak") {
            if let Ok(rel) = path.strip_prefix(root) {
                let mod_path = rel
                    .to_string_lossy()
                    .replace('\\', "/")
                    .trim_end_matches(".ak")
                    .to_string();
                out.entry(mod_path).or_insert(path);
            }
        }
    }
}

/// List all project-owned `.ak` files under `lib/` and `validators/` (excludes `build/packages`).
pub fn list_project_files(project_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for subdir in ["lib", "validators"] {
        let base = project_root.join(subdir);
        if base.is_dir() {
            collect_ak_paths(&base, &mut files);
        }
    }
    files.sort();
    files
}

fn collect_ak_paths(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_ak_paths(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("ak") {
            out.push(path);
        }
    }
}

/// Read an Aiken file preferring the in-memory open buffer if present.
pub fn read_file_or_buffer(
    path: &Path,
    open_buffers: &HashMap<String, String>,
) -> Option<String> {
    if let Some(uri) = path_to_uri(path) {
        if let Some(buf) = open_buffers.get(&uri) {
            return Some(buf.clone());
        }
    }
    fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_items_with_docs_params_and_imports() {
        let src = r#"
use aiken/collection/list as l
use cardano/transaction.{
  Input,
  Transaction as Tx,
}

/// Adds two numbers together.
/// Returns their sum.
pub fn add(x: Int, y: Int) -> Int {
  x + y
}

/// A datum record.
pub type Datum {
  owner: ByteArray,
  amount: Int,
}
"#;
        let imports = parse_imports(src);
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].module_path, "aiken/collection/list");
        assert_eq!(imports[0].effective_alias, "l");
        assert_eq!(imports[1].module_path, "cardano/transaction");
        assert_eq!(imports[1].unqualified.len(), 2);
        assert_eq!(imports[1].unqualified[1].name, "Transaction");
        assert_eq!(imports[1].unqualified[1].alias.as_deref(), Some("Tx"));

        let items = parse_items(src);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "add");
        assert!(items[0].is_pub);
        assert_eq!(items[0].params.len(), 2);
        assert_eq!(items[0].params[0].name, "x");
        assert_eq!(items[0].params[0].ty.as_deref(), Some("Int"));
        assert_eq!(items[0].return_type.as_deref(), Some("Int"));
        assert_eq!(
            items[0].doc.as_deref(),
            Some("Adds two numbers together.\nReturns their sum.")
        );
        assert_eq!(items[1].name, "Datum");
        assert_eq!(items[1].children.len(), 2);
    }
}
