use crate::index::{byte_to_utf16_col, lex, parse_imports, parse_items, ItemInfo, LexKind, LexToken};
use crate::symbols::{Position, Range};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy)]
struct LineSlice<'a> {
    byte_start: usize,
    text: &'a str,
    utf16_len: u32,
}

struct LineIndex<'a> {
    lines: Vec<LineSlice<'a>>,
}

impl<'a> LineIndex<'a> {
    fn new(src: &'a str) -> Self {
        let mut lines = Vec::new();
        let mut offset = 0usize;
        for raw_line in src.split('\n') {
            let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let utf16_len = byte_to_utf16_col(text, text.len());
            lines.push(LineSlice {
                byte_start: offset,
                text,
                utf16_len,
            });
            offset += raw_line.len() + 1;
        }
        Self { lines }
    }

    fn len(&self) -> usize {
        self.lines.len()
    }

    fn doc_range(&self) -> Range {
        let last_idx = self.lines.len().saturating_sub(1);
        Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: last_idx as u32,
                character: self.lines[last_idx].utf16_len,
            },
        }
    }

    fn byte_to_pos(&self, byte_offset: usize) -> Position {
        let idx = match self
            .lines
            .binary_search_by_key(&byte_offset, |l| l.byte_start)
        {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line = &self.lines[idx];
        let rel = byte_offset
            .saturating_sub(line.byte_start)
            .min(line.text.len());
        Position {
            line: idx as u32,
            character: byte_to_utf16_col(line.text, rel),
        }
    }

    fn is_blank_line(&self, line: usize) -> bool {
        self.lines
            .get(line)
            .map(|l| l.text.trim().is_empty())
            .unwrap_or(true)
    }

    fn trimmed_line_range(&self, line: u32) -> Option<Range> {
        let slice = self.lines.get(line as usize)?;
        let trimmed_start = slice.text.len() - slice.text.trim_start().len();
        let trimmed_end = slice.text.trim_end().len();
        if trimmed_start >= trimmed_end {
            return None;
        }
        Some(Range {
            start: Position {
                line,
                character: byte_to_utf16_col(slice.text, trimmed_start),
            },
            end: Position {
                line,
                character: byte_to_utf16_col(slice.text, trimmed_end),
            },
        })
    }
}

fn pos_key(p: Position) -> (u32, u32) {
    (p.line, p.character)
}

fn pos_le(a: Position, b: Position) -> bool {
    pos_key(a) <= pos_key(b)
}

fn pos_lt(a: Position, b: Position) -> bool {
    pos_key(a) < pos_key(b)
}

fn pos_eq(a: Position, b: Position) -> bool {
    pos_key(a) == pos_key(b)
}

fn range_eq(a: Range, b: Range) -> bool {
    pos_eq(a.start, b.start) && pos_eq(a.end, b.end)
}

fn range_contains_pos(r: Range, p: Position) -> bool {
    pos_le(r.start, p) && pos_le(p, r.end)
}

fn range_strictly_contains(outer: Range, inner: Range) -> bool {
    pos_le(outer.start, inner.start) && pos_le(inner.end, outer.end) && !range_eq(outer, inner)
}

fn token_start_pos(tok: &LexToken) -> Position {
    Position {
        line: tok.line,
        character: tok.col_start,
    }
}

fn token_end_pos(tok: &LexToken) -> Position {
    if tok.kind == LexKind::String && tok.text.contains('\n') {
        let extra_lines = tok.text.bytes().filter(|&b| b == b'\n').count() as u32;
        Position {
            line: tok.line + extra_lines,
            character: tok.col_end,
        }
    } else {
        Position {
            line: tok.line,
            character: tok.col_end,
        }
    }
}

fn token_range(tok: &LexToken) -> Range {
    Range {
        start: token_start_pos(tok),
        end: token_end_pos(tok),
    }
}

fn comment_only_lines(tokens: &[LexToken], line_count: usize) -> Vec<bool> {
    let mut has_comment = vec![false; line_count];
    let mut has_non_comment = vec![false; line_count];

    for tok in tokens {
        let start_line = tok.line as usize;
        if matches!(tok.kind, LexKind::Comment | LexKind::DocComment) {
            if start_line < line_count {
                has_comment[start_line] = true;
            }
        } else {
            let end_line = token_end_pos(tok).line as usize;
            let clamped_end = end_line.min(line_count.saturating_sub(1));
            for line in start_line..=clamped_end {
                has_non_comment[line] = true;
            }
        }
    }

    (0..line_count)
        .map(|l| has_comment[l] && !has_non_comment[l])
        .collect()
}

fn comment_blocks(comment_only: &[bool]) -> Vec<(u32, u32)> {
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < comment_only.len() {
        if comment_only[i] {
            let start = i;
            while i + 1 < comment_only.len() && comment_only[i + 1] {
                i += 1;
            }
            if i > start {
                blocks.push((start as u32, i as u32));
            }
        }
        i += 1;
    }
    blocks
}

#[derive(Debug, Clone, Copy)]
struct DelimPair {
    open_idx: usize,
    close_idx: usize,
}

fn match_delimiters(code_tokens: &[&LexToken]) -> Vec<DelimPair> {
    let mut stack: Vec<(LexKind, usize)> = Vec::new();
    let mut pairs = Vec::new();

    for (idx, tok) in code_tokens.iter().enumerate() {
        match tok.kind {
            LexKind::LBrace | LexKind::LParen | LexKind::LBracket => {
                stack.push((tok.kind, idx));
            }
            LexKind::RBrace | LexKind::RParen | LexKind::RBracket => {
                let expected = match tok.kind {
                    LexKind::RBrace => LexKind::LBrace,
                    LexKind::RParen => LexKind::LParen,
                    LexKind::RBracket => LexKind::LBracket,
                    _ => unreachable!(),
                };
                if let Some(pos) = stack.iter().rposition(|(k, _)| *k == expected) {
                    let (_, open_idx) = stack[pos];
                    stack.truncate(pos);
                    pairs.push(DelimPair {
                        open_idx,
                        close_idx: idx,
                    });
                }
            }
            _ => {}
        }
    }

    pairs
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FoldingEntry {
    start_line: u32,
    start_character: Option<u32>,
    end_line: u32,
    end_character: Option<u32>,
    kind: &'static str,
}

/// Compute LSP `textDocument/foldingRange` entries for an Aiken source document.
pub fn folding_ranges(src: &str) -> Value {
    let line_index = LineIndex::new(src);
    let all_tokens = lex(src);
    let comment_only = comment_only_lines(&all_tokens, line_index.len());

    let mut entries: Vec<FoldingEntry> = Vec::new();

    // 1. Imports ("imports"): group contiguous `use ...` statements (allowing blank lines or
    //    comment-only lines between consecutive `use` statements) and any multi-line `use` block.
    let mut imports = parse_imports(src);
    imports.sort_by_key(|imp| (imp.line_start, imp.line_end));
    if !imports.is_empty() {
        let mut group_start = imports[0].line_start;
        let mut group_end = imports[0].line_end;

        for imp in imports.iter().skip(1) {
            let gap_start = (group_end + 1) as usize;
            let gap_end = imp.line_start as usize;
            let contiguous = if gap_start >= gap_end {
                true
            } else {
                (gap_start..gap_end).all(|l| {
                    line_index.is_blank_line(l) || comment_only.get(l).copied().unwrap_or(false)
                })
            };

            if contiguous {
                group_end = group_end.max(imp.line_end);
            } else {
                if group_start < group_end {
                    entries.push(FoldingEntry {
                        start_line: group_start,
                        start_character: None,
                        end_line: group_end,
                        end_character: None,
                        kind: "imports",
                    });
                }
                group_start = imp.line_start;
                group_end = imp.line_end;
            }
        }

        if group_start < group_end {
            entries.push(FoldingEntry {
                start_line: group_start,
                start_character: None,
                end_line: group_end,
                end_character: None,
                kind: "imports",
            });
        }
    }

    // 2. Comments ("comment"): contiguous comment-only lines of length >= 2.
    for (start_line, end_line) in comment_blocks(&comment_only) {
        entries.push(FoldingEntry {
            start_line,
            start_character: None,
            end_line,
            end_character: None,
            kind: "comment",
        });
    }

    // 3. Delimited regions ("region"): balanced {}, (), [] spanning multiple lines.
    let code_tokens: Vec<&LexToken> = all_tokens
        .iter()
        .filter(|t| !matches!(t.kind, LexKind::Comment | LexKind::DocComment))
        .collect();
    for pair in match_delimiters(&code_tokens) {
        let open = code_tokens[pair.open_idx];
        let close = code_tokens[pair.close_idx];
        if open.line < close.line {
            entries.push(FoldingEntry {
                start_line: open.line,
                start_character: Some(open.col_end),
                end_line: close.line,
                end_character: Some(close.col_start),
                kind: "region",
            });
        }
    }

    // 4. Sort deterministically and deduplicate by (startLine, endLine, kind).
    // Sort by startCharacter ascending within identical (startLine, endLine, kind) so outer
    // delimiters win over inner delimiters sharing the same start/end lines (e.g. `foo({\n...\n})`).
    entries.sort_by(|a, b| {
        (
            a.start_line,
            a.end_line,
            a.kind,
            a.start_character.unwrap_or(0),
            b.end_character.unwrap_or(0),
        )
            .cmp(&(
                b.start_line,
                b.end_line,
                b.kind,
                b.start_character.unwrap_or(0),
                a.end_character.unwrap_or(0),
            ))
    });

    let mut seen: HashSet<(u32, u32, &'static str)> = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if !seen.insert((entry.start_line, entry.end_line, entry.kind)) {
            continue;
        }
        let mut obj = json!({
            "startLine": entry.start_line,
            "endLine": entry.end_line,
            "kind": entry.kind,
        });
        if let Some(sc) = entry.start_character {
            obj["startCharacter"] = json!(sc);
        }
        if let Some(ec) = entry.end_character {
            obj["endCharacter"] = json!(ec);
        }
        out.push(obj);
    }

    Value::Array(out)
}

fn is_keyword(s: &str) -> bool {
    matches!(
        s,
        "if" | "when"
            | "let"
            | "expect"
            | "return"
            | "and"
            | "or"
            | "is"
            | "else"
            | "fn"
            | "pub"
            | "use"
            | "type"
            | "opaque"
            | "const"
            | "validator"
            | "test"
            | "bench"
            | "trace"
            | "fail"
            | "todo"
    )
}

fn can_attach_callee(code_tokens: &[&LexToken], ident_idx: usize, delim_kind: LexKind) -> bool {
    let tok = code_tokens[ident_idx];
    if tok.kind != LexKind::Ident {
        return false;
    }
    match delim_kind {
        LexKind::LParen => {
            if is_keyword(&tok.text) {
                return false;
            }
            if ident_idx > 0
                && code_tokens[ident_idx - 1].kind == LexKind::Ident
                && matches!(
                    code_tokens[ident_idx - 1].text.as_str(),
                    "fn" | "test" | "bench" | "validator"
                )
            {
                return false;
            }
            true
        }
        LexKind::LBracket => !is_keyword(&tok.text),
        LexKind::LBrace => {
            let starts_upper = tok
                .text
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase());
            if !starts_upper {
                return false;
            }
            if ident_idx > 0
                && code_tokens[ident_idx - 1].kind == LexKind::Ident
                && code_tokens[ident_idx - 1].text == "type"
            {
                return false;
            }
            true
        }
        _ => false,
    }
}

/// Try to insert `range` into a strictly-nested ascending chain (`chain[0] ⊂ chain[1] ⊂ ...`).
/// Succeeds if and only if `range` contains `cursor`, is non-degenerate relative to existing
/// entries, and is strictly comparable (no partial crossing) with every existing entry in `chain`.
fn try_insert_range(chain: &mut Vec<Range>, range: Range, cursor: Position) {
    if !pos_le(range.start, range.end) || !range_contains_pos(range, cursor) {
        return;
    }

    let mut smaller_count = 0usize;
    let mut larger_count = 0usize;
    for &existing in chain.iter() {
        if range_eq(existing, range) {
            return;
        }
        if range_strictly_contains(range, existing) {
            smaller_count += 1;
        } else if range_strictly_contains(existing, range) {
            larger_count += 1;
        } else {
            // Partial overlap (crossing range) — preserve existing stricter backbone.
            return;
        }
    }

    if smaller_count + larger_count == chain.len() {
        chain.insert(smaller_count, range);
    }
}

fn collect_enclosing_items(items: &[ItemInfo], cursor: Position, out: &mut Vec<Range>) {
    for item in items {
        if pos_le(item.range.start, item.range.end) && range_contains_pos(item.range, cursor) {
            out.push(item.range);
            collect_enclosing_items(&item.children, cursor, out);
        }
    }
}

fn is_numeric_part(tok: &LexToken) -> bool {
    if tok.kind == LexKind::Other {
        tok.text.len() == 1 && tok.text.as_bytes()[0].is_ascii_digit()
    } else if tok.kind == LexKind::Ident {
        true
    } else {
        false
    }
}

fn expand_numeric_literal(all_tokens: &[LexToken], idx: usize) -> Option<Range> {
    let tok = &all_tokens[idx];
    let is_digit = tok.kind == LexKind::Other
        && tok.text.len() == 1
        && tok.text.as_bytes()[0].is_ascii_digit();
    if !is_digit {
        // Also handle cursor on suffix of e.g. `0xff` or `1_000` where an Ident immediately follows a digit.
        if tok.kind == LexKind::Ident && idx > 0 {
            let prev = &all_tokens[idx - 1];
            if prev.kind == LexKind::Other
                && prev.text.len() == 1
                && prev.text.as_bytes()[0].is_ascii_digit()
                && prev.byte_end == tok.byte_start
            {
                return expand_numeric_literal(all_tokens, idx - 1);
            }
        }
        return None;
    }

    let mut start = idx;
    while start > 0
        && is_numeric_part(&all_tokens[start - 1])
        && all_tokens[start - 1].byte_end == all_tokens[start].byte_start
    {
        start -= 1;
    }
    // Only treat as numeric literal if it begins with a digit.
    if !(all_tokens[start].kind == LexKind::Other
        && all_tokens[start].text.len() == 1
        && all_tokens[start].text.as_bytes()[0].is_ascii_digit())
    {
        return None;
    }

    let mut end = idx;
    while end + 1 < all_tokens.len()
        && is_numeric_part(&all_tokens[end + 1])
        && all_tokens[end].byte_end == all_tokens[end + 1].byte_start
    {
        end += 1;
    }

    Some(Range {
        start: token_start_pos(&all_tokens[start]),
        end: token_end_pos(&all_tokens[end]),
    })
}

fn pick_token_at(all_tokens: &[LexToken], cursor: Position) -> Option<usize> {
    let mut best: Option<(usize, u8, u8)> = None;
    for (idx, tok) in all_tokens.iter().enumerate() {
        let r = token_range(tok);
        if !range_contains_pos(r, cursor) {
            continue;
        }
        let meaningful = match tok.kind {
            LexKind::Ident | LexKind::String | LexKind::Comment | LexKind::DocComment => 2u8,
            LexKind::Other
                if tok.text.len() == 1 && tok.text.as_bytes()[0].is_ascii_digit() =>
            {
                2u8
            }
            _ => 1u8,
        };
        let interior = if pos_lt(cursor, r.end) { 1u8 } else { 0u8 };
        let key = (meaningful, interior);
        if best.map_or(true, |(_, m, i)| key > (m, i)) {
            best = Some((idx, meaningful, interior));
        }
    }
    best.map(|(idx, _, _)| idx)
}

fn expand_module_path(code_tokens: &[&LexToken], idx: usize) -> Option<Range> {
    if code_tokens[idx].kind != LexKind::Ident {
        return None;
    }
    let mut start = idx;
    while start >= 2
        && code_tokens[start - 1].kind == LexKind::Slash
        && code_tokens[start - 2].kind == LexKind::Ident
        && code_tokens[start - 2].byte_end == code_tokens[start - 1].byte_start
        && code_tokens[start - 1].byte_end == code_tokens[start].byte_start
    {
        start -= 2;
    }
    let mut end = idx;
    while end + 2 < code_tokens.len()
        && code_tokens[end + 1].kind == LexKind::Slash
        && code_tokens[end + 2].kind == LexKind::Ident
        && code_tokens[end].byte_end == code_tokens[end + 1].byte_start
        && code_tokens[end + 1].byte_end == code_tokens[end + 2].byte_start
    {
        end += 2;
    }
    if start < end {
        Some(Range {
            start: token_start_pos(code_tokens[start]),
            end: token_end_pos(code_tokens[end]),
        })
    } else {
        None
    }
}

fn collect_postfix_chains(
    code_tokens: &[&LexToken],
    anchor_start: usize,
    open_to_close: &HashMap<usize, usize>,
    close_to_open: &HashMap<usize, usize>,
    out: &mut Vec<Range>,
) {
    let mut root = anchor_start;
    loop {
        if root >= 2 && code_tokens[root - 1].kind == LexKind::Dot {
            let prev = code_tokens[root - 2];
            if prev.kind == LexKind::Ident {
                root -= 2;
                continue;
            } else if let Some(&open_i) = close_to_open.get(&(root - 2)) {
                root = open_i;
                continue;
            }
        }
        if root >= 1
            && can_attach_callee(code_tokens, root - 1, code_tokens[root].kind)
        {
            root -= 1;
            continue;
        }
        break;
    }

    let mut cur_end = root;
    if matches!(
        code_tokens[root].kind,
        LexKind::LParen | LexKind::LBracket | LexKind::LBrace
    ) {
        if let Some(&close_i) = open_to_close.get(&root) {
            cur_end = close_i;
        }
    }

    loop {
        if cur_end + 2 < code_tokens.len()
            && code_tokens[cur_end + 1].kind == LexKind::Dot
            && code_tokens[cur_end + 2].kind == LexKind::Ident
        {
            cur_end += 2;
            out.push(Range {
                start: token_start_pos(code_tokens[root]),
                end: token_end_pos(code_tokens[cur_end]),
            });
            continue;
        }

        if cur_end + 1 < code_tokens.len() {
            let next_kind = code_tokens[cur_end + 1].kind;
            let allow_attach = match next_kind {
                LexKind::LParen | LexKind::LBracket => {
                    matches!(code_tokens[cur_end].kind, LexKind::RParen | LexKind::RBracket)
                        || can_attach_callee(code_tokens, cur_end, next_kind)
                }
                LexKind::LBrace => can_attach_callee(code_tokens, cur_end, next_kind),
                _ => false,
            };
            if allow_attach {
                if let Some(&close_i) = open_to_close.get(&(cur_end + 1)) {
                    cur_end = close_i;
                    out.push(Range {
                        start: token_start_pos(code_tokens[root]),
                        end: token_end_pos(code_tokens[cur_end]),
                    });
                    continue;
                }
            }
        }

        break;
    }
}

fn comma_separated_element(
    code_tokens: &[&LexToken],
    open_idx: usize,
    close_idx: usize,
    cursor: Position,
) -> Option<Range> {
    if open_idx + 1 >= close_idx {
        return None;
    }

    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut depth_angle = 0usize;

    let mut comma_indices = Vec::new();
    for idx in (open_idx + 1)..close_idx {
        let tok = code_tokens[idx];
        match tok.kind {
            LexKind::LParen => depth_paren += 1,
            LexKind::RParen => depth_paren = depth_paren.saturating_sub(1),
            LexKind::LBracket => depth_bracket += 1,
            LexKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            LexKind::LBrace => depth_brace += 1,
            LexKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            LexKind::LAngle => {
                // Only treat `<` as generic type parameter list when immediately following an
                // uppercase identifier (e.g. `Dict<ByteArray, Int>`), not comparison `a < b`.
                if idx > open_idx + 1
                    && code_tokens[idx - 1].kind == LexKind::Ident
                    && code_tokens[idx - 1]
                        .text
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                    && code_tokens[idx - 1].byte_end == tok.byte_start
                {
                    depth_angle += 1;
                }
            }
            LexKind::RAngle => depth_angle = depth_angle.saturating_sub(1),
            LexKind::Comma
                if depth_paren == 0
                    && depth_bracket == 0
                    && depth_brace == 0
                    && depth_angle == 0 =>
            {
                comma_indices.push(idx);
            }
            _ => {}
        }
    }

    if comma_indices.is_empty() {
        return None;
    }

    let mut seg_start = open_idx + 1;
    for comma_idx in comma_indices.into_iter().chain(std::iter::once(close_idx)) {
        if seg_start < comma_idx {
            let seg_range = Range {
                start: token_start_pos(code_tokens[seg_start]),
                end: token_end_pos(code_tokens[comma_idx - 1]),
            };
            if range_contains_pos(seg_range, cursor) {
                return Some(seg_range);
            }
        }
        seg_start = comma_idx + 1;
    }

    None
}

fn trimmed_inner_range(
    src: &str,
    line_index: &LineIndex<'_>,
    open: &LexToken,
    close: &LexToken,
) -> Option<Range> {
    if open.byte_end >= close.byte_start || close.byte_start > src.len() {
        return None;
    }
    let slice = &src[open.byte_end..close.byte_start];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed_len = slice.trim_end().len();
    if lead >= trimmed_len {
        return None;
    }
    let start_byte = open.byte_end + lead;
    let end_byte = open.byte_end + trimmed_len;
    Some(Range {
        start: line_index.byte_to_pos(start_byte),
        end: line_index.byte_to_pos(end_byte),
    })
}

fn nest_selection_chain(chain: &[Range]) -> Value {
    // Build from outermost (last) to innermost (first) so innermost is the root object.
    let mut acc: Option<Value> = None;
    for &range in chain.iter().rev() {
        let mut obj = json!({
            "range": range.to_json(),
        });
        if let Some(parent) = acc {
            obj["parent"] = parent;
        }
        acc = Some(obj);
    }
    acc.unwrap_or_else(|| {
        json!({
            "range": Range {
                start: Position { line: 0, character: 0 },
                end: Position { line: 0, character: 0 },
            }.to_json()
        })
    })
}

/// Compute LSP `textDocument/selectionRange` chains for each `(line, character)` position.
pub fn selection_ranges(src: &str, positions: &[(u32, u32)]) -> Value {
    let line_index = LineIndex::new(src);
    let all_tokens = lex(src);
    let comment_only = comment_only_lines(&all_tokens, line_index.len());
    let c_blocks = comment_blocks(&comment_only);

    let mut code_tokens: Vec<&LexToken> = Vec::new();
    let mut all_to_code: HashMap<usize, usize> = HashMap::new();
    for (all_idx, tok) in all_tokens.iter().enumerate() {
        if !matches!(tok.kind, LexKind::Comment | LexKind::DocComment) {
            let code_idx = code_tokens.len();
            code_tokens.push(tok);
            all_to_code.insert(all_idx, code_idx);
        }
    }

    let delim_pairs = match_delimiters(&code_tokens);
    let mut open_to_close: HashMap<usize, usize> = HashMap::with_capacity(delim_pairs.len());
    let mut close_to_open: HashMap<usize, usize> = HashMap::with_capacity(delim_pairs.len());
    for pair in &delim_pairs {
        open_to_close.insert(pair.open_idx, pair.close_idx);
        close_to_open.insert(pair.close_idx, pair.open_idx);
    }

    let items = parse_items(src);
    let base_doc_range = line_index.doc_range();

    let mut results = Vec::with_capacity(positions.len());

    for &(line, character) in positions {
        let cursor = Position { line, character };
        let mut chain: Vec<Range> = Vec::new();

        // 1. Outermost document range (ensure it always contains `cursor` even if out-of-bounds).
        let doc_range = Range {
            start: base_doc_range.start,
            end: if pos_lt(base_doc_range.end, cursor) {
                cursor
            } else {
                base_doc_range.end
            },
        };
        try_insert_range(&mut chain, doc_range, cursor);

        // 2. Enclosing ItemInfo declarations (top-level and nested).
        let mut item_ranges = Vec::new();
        collect_enclosing_items(&items, cursor, &mut item_ranges);
        for r in item_ranges {
            try_insert_range(&mut chain, r, cursor);
        }

        // 3. Exact lexed token containing cursor (plus string inner content, numeric literals,
        //    and multi-line comment blocks). Inserted before delimiters so boundary cursors like
        //    `foo|(1, 2)` select `foo` -> `foo(1, 2)` rather than dropping `foo`.
        let picked_all_idx = pick_token_at(&all_tokens, cursor);
        if let Some(tok_idx) = picked_all_idx {
            let tok = &all_tokens[tok_idx];
            match tok.kind {
                LexKind::String => {
                    if tok.text.len() >= 2
                        && tok.text.starts_with('"')
                        && tok.text.ends_with('"')
                    {
                        let inner = Range {
                            start: line_index.byte_to_pos(tok.byte_start + 1),
                            end: line_index.byte_to_pos(tok.byte_end - 1),
                        };
                        if pos_lt(inner.start, inner.end) {
                            try_insert_range(&mut chain, inner, cursor);
                        }
                    }
                    let full_str = token_range(tok);
                    try_insert_range(&mut chain, full_str, cursor);
                    // Include `#` prefix for bytearray literals like `#"deadbeef"`.
                    if tok_idx > 0
                        && all_tokens[tok_idx - 1].kind == LexKind::Other
                        && all_tokens[tok_idx - 1].text == "#"
                        && all_tokens[tok_idx - 1].byte_end == tok.byte_start
                    {
                        try_insert_range(
                            &mut chain,
                            Range {
                                start: token_start_pos(&all_tokens[tok_idx - 1]),
                                end: full_str.end,
                            },
                            cursor,
                        );
                    }
                }
                LexKind::Comment | LexKind::DocComment => {
                    try_insert_range(&mut chain, token_range(tok), cursor);
                    for &(b_start, b_end) in &c_blocks {
                        if tok.line >= b_start && tok.line <= b_end {
                            if let (Some(first_line), Some(last_line)) = (
                                line_index.trimmed_line_range(b_start),
                                line_index.trimmed_line_range(b_end),
                            ) {
                                try_insert_range(
                                    &mut chain,
                                    Range {
                                        start: first_line.start,
                                        end: last_line.end,
                                    },
                                    cursor,
                                );
                            }
                        }
                    }
                }
                _ => {
                    if let Some(num_range) = expand_numeric_literal(&all_tokens, tok_idx) {
                        try_insert_range(&mut chain, num_range, cursor);
                    } else {
                        try_insert_range(&mut chain, token_range(tok), cursor);
                    }
                }
            }
        }

        // 4. Enclosing balanced delimiters (full and trimmed inner).
        let mut enclosing_pairs: Vec<DelimPair> = delim_pairs
            .iter()
            .copied()
            .filter(|p| {
                let r = Range {
                    start: token_start_pos(code_tokens[p.open_idx]),
                    end: token_end_pos(code_tokens[p.close_idx]),
                };
                range_contains_pos(r, cursor)
            })
            .collect();
        // Sort innermost-first by span length in token indices.
        enclosing_pairs.sort_by_key(|p| p.close_idx - p.open_idx);

        for pair in &enclosing_pairs {
            let open = code_tokens[pair.open_idx];
            let close = code_tokens[pair.close_idx];
            let full = Range {
                start: token_start_pos(open),
                end: token_end_pos(close),
            };
            if let Some(inner) = trimmed_inner_range(src, &line_index, open, close) {
                try_insert_range(&mut chain, inner, cursor);
            }
            try_insert_range(&mut chain, full, cursor);
        }

        // 5. Qualified member/call chains and comma-separated elements inside delimiters.
        if let Some(tok_idx) = picked_all_idx {
            if let Some(&code_idx) = all_to_code.get(&tok_idx) {
                if let Some(mod_range) = expand_module_path(&code_tokens, code_idx) {
                    try_insert_range(&mut chain, mod_range, cursor);
                }
                let mut postfix_ranges = Vec::new();
                collect_postfix_chains(
                    &code_tokens,
                    code_idx,
                    &open_to_close,
                    &close_to_open,
                    &mut postfix_ranges,
                );
                for r in postfix_ranges {
                    try_insert_range(&mut chain, r, cursor);
                }
            }
        }

        for pair in &enclosing_pairs {
            if let Some(elem_range) =
                comma_separated_element(&code_tokens, pair.open_idx, pair.close_idx, cursor)
            {
                try_insert_range(&mut chain, elem_range, cursor);
            }
            let mut postfix_ranges = Vec::new();
            collect_postfix_chains(
                &code_tokens,
                pair.open_idx,
                &open_to_close,
                &close_to_open,
                &mut postfix_ranges,
            );
            for r in postfix_ranges {
                try_insert_range(&mut chain, r, cursor);
            }
        }

        // 6. Enclosing non-empty trimmed statement line.
        if let Some(trimmed_line) = line_index.trimmed_line_range(line) {
            try_insert_range(&mut chain, trimmed_line, cursor);
        }

        results.push(nest_selection_chain(&chain));
    }

    Value::Array(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_chain(val: &Value) -> Vec<((u32, u32), (u32, u32))> {
        let mut out = Vec::new();
        let mut cur = Some(val);
        while let Some(node) = cur {
            let r = &node["range"];
            let s = (
                r["start"]["line"].as_u64().unwrap() as u32,
                r["start"]["character"].as_u64().unwrap() as u32,
            );
            let e = (
                r["end"]["line"].as_u64().unwrap() as u32,
                r["end"]["character"].as_u64().unwrap() as u32,
            );
            out.push((s, e));
            cur = node.get("parent");
        }
        out
    }

    fn assert_strict_chain(val: &Value, cursor: (u32, u32)) -> Vec<((u32, u32), (u32, u32))> {
        let chain = extract_chain(val);
        assert!(!chain.is_empty(), "selection chain must be non-empty");
        let (first_s, first_e) = chain[0];
        assert!(
            first_s <= cursor && cursor <= first_e,
            "innermost range {:?}..{:?} must contain cursor {:?}",
            first_s,
            first_e,
            cursor
        );
        for w in chain.windows(2) {
            let (cs, ce) = w[0];
            let (ps, pe) = w[1];
            assert!(
                ps <= cs && pe >= ce && (ps, pe) != (cs, ce),
                "parent {:?}..{:?} must strictly contain child {:?}..{:?}",
                ps,
                pe,
                cs,
                ce
            );
        }
        chain
    }

    fn slice_range(src: &str, r: ((u32, u32), (u32, u32))) -> String {
        let lines: Vec<&str> = src.split('\n').collect();
        let ((sl, sc), (el, ec)) = r;
        if sl == el {
            let line = lines[sl as usize];
            let sb = crate::index::utf16_to_byte_col(line, sc);
            let eb = crate::index::utf16_to_byte_col(line, ec);
            line[sb..eb].to_string()
        } else {
            let mut out = String::new();
            let first = lines[sl as usize];
            let sb = crate::index::utf16_to_byte_col(first, sc);
            out.push_str(&first[sb..]);
            for l in (sl + 1)..el {
                out.push('\n');
                out.push_str(lines[l as usize]);
            }
            out.push('\n');
            let last = lines[el as usize];
            let eb = crate::index::utf16_to_byte_col(last, ec);
            out.push_str(&last[..eb]);
            out
        }
    }

    #[test]
    fn folds_contiguous_and_multiline_imports() {
        let src = r#"use aiken/collection/list
// stdlib cardano imports
use cardano/transaction.{
  Input,
  Transaction,
}

use my_pkg/utils

pub fn main() -> Int {
  1
}"#;
        let res = folding_ranges(src);
        let arr = res.as_array().unwrap();

        let import_folds: Vec<_> = arr
            .iter()
            .filter(|f| f["kind"] == "imports")
            .collect();
        assert_eq!(import_folds.len(), 1);
        assert_eq!(import_folds[0]["startLine"], 0);
        assert_eq!(import_folds[0]["endLine"], 7);

        // Multi-line brace inside `use cardano/transaction.{ ... }` also folds as a region.
        assert!(arr.iter().any(|f| {
            f["kind"] == "region" && f["startLine"] == 2 && f["endLine"] == 5
        }));
    }

    #[test]
    fn folds_single_multiline_import_but_not_single_line_import() {
        let single_line = "use aiken/collection/list\npub fn f() -> Int { 1 }";
        let arr = folding_ranges(single_line);
        assert!(arr
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["kind"] != "imports"));

        let multi_line = "use cardano/transaction.{\n  Input,\n  Transaction,\n}\n";
        let arr2 = folding_ranges(multi_line);
        let imp: Vec<_> = arr2
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "imports")
            .collect();
        assert_eq!(imp.len(), 1);
        assert_eq!(imp[0]["startLine"], 0);
        assert_eq!(imp[0]["endLine"], 3);
    }

    #[test]
    fn folds_comment_blocks_and_ignores_inline_comments() {
        let src = r#"//// Module doc line 1
//// Module doc line 2

/// Function doc line 1
/// Function doc line 2
/// Function doc line 3
pub fn foo() -> Int {
  let a = 1 // inline comment 1
  let b = 2 // inline comment 2
  // standalone comment 1
  // standalone comment 2
  a + b
}"#;
        let res = folding_ranges(src);
        let comment_folds: Vec<_> = res
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "comment")
            .map(|f| (f["startLine"].as_u64().unwrap(), f["endLine"].as_u64().unwrap()))
            .collect();

        assert_eq!(comment_folds, vec![(0, 1), (3, 5), (9, 10)]);
    }

    #[test]
    fn folds_multiline_delimiters_with_characters_and_ignores_strings() {
        let src = r#"pub fn demo() {
  let s = "{
  not a real brace
  }"
  let xs = [
    1,
    2,
  ]
  foo(
    xs,
    s,
  )
}"#;
        let res = folding_ranges(src);
        let regions: Vec<_> = res
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "region")
            .collect();

        assert_eq!(regions.len(), 3);
        // Outer function `{ ... }`
        assert_eq!(regions[0]["startLine"], 0);
        assert_eq!(regions[0]["startCharacter"], 15);
        assert_eq!(regions[0]["endLine"], 12);
        assert_eq!(regions[0]["endCharacter"], 0);

        // List `[ ... ]`
        assert_eq!(regions[1]["startLine"], 4);
        assert_eq!(regions[1]["startCharacter"], 12);
        assert_eq!(regions[1]["endLine"], 7);
        assert_eq!(regions[1]["endCharacter"], 2);

        // Call `( ... )`
        assert_eq!(regions[2]["startLine"], 8);
        assert_eq!(regions[2]["startCharacter"], 6);
        assert_eq!(regions[2]["endLine"], 11);
        assert_eq!(regions[2]["endCharacter"], 2);
    }

    #[test]
    fn folding_ranges_are_sorted_and_deduplicated() {
        let src = r#"use a/b
use c/d

fn f() {
  g({
    1
  })
}"#;
        let res = folding_ranges(src);
        let arr = res.as_array().unwrap();
        let mut seen = HashSet::new();
        let mut prev = (0u64, 0u64);
        for f in arr {
            let sl = f["startLine"].as_u64().unwrap();
            let el = f["endLine"].as_u64().unwrap();
            let kind = f["kind"].as_str().unwrap().to_string();
            assert!(seen.insert((sl, el, kind)));
            assert!((sl, el) >= prev);
            prev = (sl, el);
        }
    }

    #[test]
    fn selection_ranges_tokens_strings_and_calls() {
        let src = r#"pub fn greet(name: String) -> String {
  let msg = fmt.join("hello", name)
  msg
}"#;
        // Cursor inside "hello" on 'e' (line 1, col 23)
        // Line 1: `  let msg = fmt.join("hello", name)`
        //          01234567890123456789012345678901234
        let res = selection_ranges(src, &[(1, 23), (1, 17)]);
        let arr = res.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        let chain0 = assert_strict_chain(&arr[0], (1, 23));
        let texts0: Vec<String> = chain0.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts0[0], "hello");
        assert_eq!(texts0[1], "\"hello\"");
        assert!(texts0.contains(&"\"hello\", name".to_string()));
        assert!(texts0.contains(&"(\"hello\", name)".to_string()));
        assert!(texts0.contains(&"fmt.join(\"hello\", name)".to_string()));
        assert!(texts0.contains(&"let msg = fmt.join(\"hello\", name)".to_string()));
        assert_eq!(texts0.last().unwrap(), src);

        // Cursor on `join` in `fmt.join("hello", name)` (line 1, col 17)
        let chain1 = assert_strict_chain(&arr[1], (1, 17));
        let texts1: Vec<String> = chain1.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts1[0], "join");
        assert!(texts1.contains(&"fmt.join".to_string()));
        assert!(texts1.contains(&"fmt.join(\"hello\", name)".to_string()));
        assert!(texts1.contains(&"let msg = fmt.join(\"hello\", name)".to_string()));
        assert_eq!(texts1.last().unwrap(), src);
    }

    #[test]
    fn selection_ranges_validator_handler_and_nested_blocks() {
        let src = r#"use cardano/transaction.{OutputReference, Transaction}

pub type Datum {
  owner: ByteArray,
  amount: Int,
}

validator lock {
  spend(datum: Option<Datum>, redeemer: Int, _oref: OutputReference, self: Transaction) {
    let ok = when datum is {
      Some(d) -> d.amount == redeemer
      None -> False
    }
    ok
  }
}"#;
        // Multiple positions in one request:
        // 1. Inside `d.amount` on `amount` (line 10, col 20)
        // 2. Inside `owner: ByteArray,` on `ByteArray` (line 3, col 10)
        // 3. Inside `datum: Option<Datum>` param on `datum` (line 8, col 10)
        let positions = &[(10, 20), (3, 10), (8, 10)];
        let res = selection_ranges(src, positions);
        let arr = res.as_array().unwrap();
        assert_eq!(arr.len(), positions.len());

        // Position 1: `amount` -> `d.amount` -> line -> when block -> spend handler -> validator -> whole doc
        let chain0 = assert_strict_chain(&arr[0], (10, 20));
        let texts0: Vec<String> = chain0.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts0[0], "amount");
        assert!(texts0.contains(&"d.amount".to_string()));
        assert!(texts0.contains(&"Some(d) -> d.amount == redeemer".to_string()));
        assert!(texts0.iter().any(|t| t.starts_with("spend(") && t.ends_with('}')));
        assert!(texts0
            .iter()
            .any(|t| t.starts_with("validator lock {") && t.ends_with('}')));
        assert_eq!(texts0.last().unwrap(), src);

        // Position 2: `ByteArray` -> `owner: ByteArray` -> `pub type Datum { ... }` -> whole doc
        let chain1 = assert_strict_chain(&arr[1], (3, 10));
        let texts1: Vec<String> = chain1.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts1[0], "ByteArray");
        assert!(texts1.contains(&"owner: ByteArray".to_string()));
        assert!(texts1
            .iter()
            .any(|t| t.starts_with("pub type Datum {") && t.ends_with('}')));
        assert_eq!(texts1.last().unwrap(), src);

        // Position 3: `datum` -> `datum: Option<Datum>` -> params -> spend handler -> validator -> whole doc
        let chain2 = assert_strict_chain(&arr[2], (8, 10));
        let texts2: Vec<String> = chain2.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts2[0], "datum");
        assert!(texts2.contains(&"datum: Option<Datum>".to_string()));
        assert!(texts2.iter().any(|t| t.starts_with("spend(") && t.ends_with('}')));
        assert_eq!(texts2.last().unwrap(), src);
    }

    #[test]
    fn selection_ranges_handles_edge_cases_and_omits_root_parent() {
        let src = "/// doc 1\n/// doc 2\nconst x = 12345\n";
        let positions = &[(0, 5), (2, 12), (3, 0)];
        let res = selection_ranges(src, positions);
        let arr = res.as_array().unwrap();
        assert_eq!(arr.len(), 3);

        // Comment line -> comment block -> doc
        let chain0 = assert_strict_chain(&arr[0], (0, 5));
        let texts0: Vec<String> = chain0.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts0[0], "/// doc 1");
        assert_eq!(texts0[1], "/// doc 1\n/// doc 2");
        assert_eq!(texts0.last().unwrap(), src);

        // Multi-digit numeric literal -> const -> doc
        let chain1 = assert_strict_chain(&arr[1], (2, 12));
        let texts1: Vec<String> = chain1.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(texts1[0], "12345");
        assert!(texts1.contains(&"const x = 12345".to_string()));
        assert_eq!(texts1.last().unwrap(), src);

        // Trailing empty line -> doc only, no "parent" key on outermost root
        let _ = assert_strict_chain(&arr[2], (3, 0));
        let mut node = &arr[2];
        while let Some(p) = node.get("parent") {
            node = p;
        }
        assert!(node.get("parent").is_none());

        // Empty file
        let empty = selection_ranges("", &[(0, 0)]);
        assert_eq!(empty.as_array().unwrap().len(), 1);
        assert_strict_chain(&empty[0], (0, 0));
    }

    #[test]
    fn folds_separated_import_blocks_and_tolerates_unclosed_delimiters() {
        let src = r#"use a/b
use c/d

const x = 1

use e/f
use g/h

fn broken() {
  let y = bar(1, 2
}"#;
        let res = folding_ranges(src);
        let arr = res.as_array().unwrap();

        let import_folds: Vec<_> = arr
            .iter()
            .filter(|f| f["kind"] == "imports")
            .map(|f| (f["startLine"].as_u64().unwrap(), f["endLine"].as_u64().unwrap()))
            .collect();
        assert_eq!(import_folds, vec![(0, 1), (5, 6)]);

        // Outer `fn broken() { ... }` still folds even with unclosed `(` inside.
        assert!(arr.iter().any(|f| {
            f["kind"] == "region" && f["startLine"] == 8 && f["endLine"] == 10
        }));
    }

    #[test]
    fn selection_ranges_boundary_cursor_utf16_and_exhaustive_invariant() {
        let src = r#"//// Module doc
//// Second line
use aiken/collection/list
use cardano/transaction.{OutputReference, Transaction}

pub type Action {
  Mint(Int)
  Burn { amount: Int, label: String }
}

pub fn demo(items: Dict<ByteArray, Int>, name: String) -> Bool {
  let msg = "héllo 🚀 world"
  let d = Action.Burn { amount: 1_000, label: msg }
  let ok = foo(1 + 2, list.has(items, #"deadbeef"))
  ok && d.amount > 0
}"#;

        // 1. Boundary cursor right between `foo` and `(` on line 13: `  let ok = foo(1 + 2, ...)`
        let line13 = src.lines().nth(13).unwrap();
        let foo_end_col = line13.find("foo(").unwrap() as u32 + 3;
        let boundary_res = selection_ranges(src, &[(13, foo_end_col)]);
        let b_chain = assert_strict_chain(&boundary_res[0], (13, foo_end_col));
        let b_texts: Vec<String> = b_chain.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(b_texts[0], "foo");
        assert!(b_texts.contains(&"foo(1 + 2, list.has(items, #\"deadbeef\"))".to_string()));

        // 2. UTF-16 string with emoji: cursor on 'w' in `"héllo 🚀 world"` (line 11)
        let line11 = src.lines().nth(11).unwrap();
        let w_byte = line11.find("world").unwrap();
        let w_utf16 = byte_to_utf16_col(line11, w_byte);
        let u16_res = selection_ranges(src, &[(11, w_utf16)]);
        let u16_chain = assert_strict_chain(&u16_res[0], (11, w_utf16));
        let u16_texts: Vec<String> = u16_chain.iter().map(|&r| slice_range(src, r)).collect();
        assert_eq!(u16_texts[0], "héllo 🚀 world");
        assert_eq!(u16_texts[1], "\"héllo 🚀 world\"");

        // 3. Exhaustive check: EVERY valid (line, utf16_col) in the file satisfies strict nesting.
        let mut all_positions = Vec::new();
        for (line_idx, line_text) in src.split('\n').enumerate() {
            let mut utf16_col = 0u32;
            all_positions.push((line_idx as u32, 0));
            for ch in line_text.chars() {
                utf16_col += ch.len_utf16() as u32;
                all_positions.push((line_idx as u32, utf16_col));
            }
        }
        let all_res = selection_ranges(src, &all_positions);
        let arr = all_res.as_array().unwrap();
        assert_eq!(arr.len(), all_positions.len());
        for (item, &pos) in arr.iter().zip(all_positions.iter()) {
            let chain = assert_strict_chain(item, pos);
            // Verify outermost root covers whole document and omits "parent".
            assert_eq!(slice_range(src, *chain.last().unwrap()), src);
        }
    }
}
