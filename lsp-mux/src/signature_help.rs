use crate::index::{
    find_item_by_name, lex, parse_imports, parse_items, read_file_or_buffer, resolve_module_file,
    utf16_to_byte_col, FunctionParam, ItemInfo, ItemKind, LexKind, LexToken,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

struct CallContext<'a> {
    qualifier: Option<&'a str>,
    callee: &'a str,
    comma_count: usize,
    arg_label: Option<&'a str>,
    is_piped: bool,
}

struct ResolvedParam {
    name: Option<String>,
    display: String,
}

/// Provide LSP `textDocument/signatureHelp` at `(line, character)` (0-based, UTF-16 character).
pub fn signature_help(
    src: &str,
    line: u32,
    character: u32,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<Value> {
    let cursor_offset = position_to_byte_offset(src, line, character)?;
    let raw_tokens = lex(src);

    // Do not trigger signature help when the cursor is strictly inside a comment.
    for tok in &raw_tokens {
        if matches!(tok.kind, LexKind::Comment | LexKind::DocComment)
            && tok.byte_start < cursor_offset
            && cursor_offset <= tok.byte_end
        {
            return None;
        }
    }

    // Keep all non-comment tokens that end at or before the cursor.
    // Strings remain single `LexKind::String` tokens, so parens/commas inside strings are ignored.
    let tokens: Vec<&LexToken> = raw_tokens
        .iter()
        .filter(|t| {
            !matches!(t.kind, LexKind::Comment | LexKind::DocComment)
                && t.byte_end <= cursor_offset
        })
        .collect();

    let call = find_enclosing_call(&tokens)?;
    let item = resolve_callee(src, &call, project_root, open_buffers)?;
    let params = extract_callable_params(&item);

    let raw_active = resolve_active_parameter(&call, &params);
    let active_param = raw_active.min(params.len().saturating_sub(1));

    Some(build_signature_help(&item, &params, active_param))
}

fn position_to_byte_offset(src: &str, line: u32, character: u32) -> Option<usize> {
    let mut cur_line: u32 = 0;
    let mut line_start: usize = 0;

    for (idx, b) in src.bytes().enumerate() {
        if cur_line == line {
            let line_end = src[line_start..]
                .find('\n')
                .map(|rel| line_start + rel)
                .unwrap_or(src.len());
            let line_str = src[line_start..line_end].trim_end_matches('\r');
            let byte_col = utf16_to_byte_col(line_str, character);
            return Some(line_start + byte_col);
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }

    if cur_line == line {
        let line_str = src[line_start..].trim_end_matches('\r');
        let byte_col = utf16_to_byte_col(line_str, character);
        return Some(line_start + byte_col);
    }

    None
}

fn is_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "and"
            | "as"
            | "bench"
            | "const"
            | "else"
            | "expect"
            | "fail"
            | "fn"
            | "if"
            | "is"
            | "let"
            | "opaque"
            | "or"
            | "pub"
            | "test"
            | "todo"
            | "trace"
            | "type"
            | "use"
            | "validator"
            | "via"
            | "when"
    )
}

fn is_preceded_by_pipe(tokens: &[&LexToken], callee_start: usize) -> bool {
    if callee_start < 2 {
        return false;
    }
    let pipe_tok = tokens[callee_start - 2];
    let gt_tok = tokens[callee_start - 1];
    pipe_tok.kind == LexKind::Other
        && pipe_tok.text == "|"
        && gt_tok.kind == LexKind::RAngle
        && pipe_tok.byte_end == gt_tok.byte_start
}

/// Walk backwards through `tokens` (all strictly before the cursor) to locate the innermost
/// enclosing unclosed `(` that belongs to a function or constructor call.
fn find_enclosing_call<'a>(tokens: &[&'a LexToken]) -> Option<CallContext<'a>> {
    let mut paren_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut comma_count: usize = 0;
    let mut last_comma_idx: Option<usize> = None;

    for i in (0..tokens.len()).rev() {
        match tokens[i].kind {
            LexKind::RParen => paren_depth += 1,
            LexKind::RBracket => bracket_depth += 1,
            LexKind::RBrace => brace_depth += 1,
            LexKind::LBracket => {
                if bracket_depth > 0 {
                    bracket_depth -= 1;
                } else {
                    // Cursor is inside an unclosed `[...]`; discard commas counted inside it.
                    comma_count = 0;
                    last_comma_idx = None;
                }
            }
            LexKind::LBrace => {
                if brace_depth > 0 {
                    brace_depth -= 1;
                } else {
                    // Cursor is inside an unclosed `{...}`; discard commas counted inside it.
                    comma_count = 0;
                    last_comma_idx = None;
                }
            }
            LexKind::Comma => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    comma_count += 1;
                    if last_comma_idx.is_none() {
                        last_comma_idx = Some(i);
                    }
                }
            }
            LexKind::LParen => {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else if bracket_depth == 0 && brace_depth == 0 {
                    if let Some((qualifier, callee, callee_start)) = extract_callee(tokens, i) {
                        let arg_start = last_comma_idx.map(|c| c + 1).unwrap_or(i + 1);
                        let arg_label = if arg_start + 1 < tokens.len()
                            && tokens[arg_start].kind == LexKind::Ident
                            && tokens[arg_start + 1].kind == LexKind::Colon
                        {
                            Some(tokens[arg_start].text.as_str())
                        } else {
                            None
                        };
                        let is_piped = is_preceded_by_pipe(tokens, callee_start);
                        return Some(CallContext {
                            qualifier,
                            callee,
                            comma_count,
                            arg_label,
                            is_piped,
                        });
                    }
                    // Grouping/tuple paren (not a call): keep searching outward for an enclosing call.
                    comma_count = 0;
                    last_comma_idx = None;
                }
            }
            _ => {}
        }
    }

    None
}

/// Inspect tokens immediately before `open_idx` (`(`) to see if they form a call target.
/// Returns `(qualifier, callee_name, callee_start_idx)`.
fn extract_callee<'a>(
    tokens: &[&'a LexToken],
    open_idx: usize,
) -> Option<(Option<&'a str>, &'a str, usize)> {
    if open_idx == 0 {
        return None;
    }
    let name_tok = tokens[open_idx - 1];
    if name_tok.kind != LexKind::Ident || is_keyword(&name_tok.text) {
        return None;
    }

    // Qualified call: `alias.func(`
    if open_idx >= 3
        && tokens[open_idx - 2].kind == LexKind::Dot
        && tokens[open_idx - 3].kind == LexKind::Ident
        && !is_keyword(&tokens[open_idx - 3].text)
    {
        return Some((
            Some(tokens[open_idx - 3].text.as_str()),
            name_tok.text.as_str(),
            open_idx - 3,
        ));
    }

    // Do not treat `expr.name(` where `expr` is not an identifier as a plain unqualified call.
    if open_idx >= 2 && tokens[open_idx - 2].kind == LexKind::Dot {
        return None;
    }

    let callee_start = open_idx - 1;
    // Do not trigger inside `fn name(`, `test name(`, `bench name(`, or `validator name(`.
    if callee_start >= 1 {
        let prev = tokens[callee_start - 1];
        if prev.kind == LexKind::Ident
            && matches!(prev.text.as_str(), "fn" | "test" | "bench" | "validator")
        {
            return None;
        }
    }

    Some((None, name_tok.text.as_str(), callee_start))
}

fn is_callable(item: &ItemInfo) -> bool {
    match item.kind {
        ItemKind::Function | ItemKind::EnumVariant => true,
        ItemKind::Struct => !item.children.is_empty() || !item.params.is_empty(),
        _ => false,
    }
}

fn find_callable_item<'a>(items: &'a [ItemInfo], name: &str) -> Option<&'a ItemInfo> {
    if let Some(found) = find_item_by_name(items, name) {
        if is_callable(found) {
            return Some(found);
        }
        // Handle single-variant enum with the same name as its type, e.g. `type Foo { Foo(Int) }`.
        if found.kind == ItemKind::Enum {
            if let Some(variant) = find_item_by_name(&found.children, name) {
                if is_callable(variant) {
                    return Some(variant);
                }
            }
        }
    }
    find_callable_recursive(items, name)
}

fn find_callable_recursive<'a>(items: &'a [ItemInfo], name: &str) -> Option<&'a ItemInfo> {
    for item in items {
        if item.name == name && is_callable(item) {
            return Some(item);
        }
        if let Some(child) = find_callable_recursive(&item.children, name) {
            return Some(child);
        }
    }
    None
}

fn resolve_callee(
    src: &str,
    call: &CallContext<'_>,
    project_root: Option<&Path>,
    open_buffers: &HashMap<String, String>,
) -> Option<ItemInfo> {
    let imports = parse_imports(src);

    if let Some(alias) = call.qualifier {
        let root = project_root?;
        for imp in &imports {
            if imp.effective_alias == alias {
                if let Some(mod_path) = resolve_module_file(&imp.module_path, root) {
                    if let Some(mod_src) = read_file_or_buffer(&mod_path, open_buffers) {
                        let mod_items = parse_items(&mod_src);
                        if let Some(item) = find_callable_item(&mod_items, call.callee) {
                            return Some(item.clone());
                        }
                    }
                }
            }
        }
        return None;
    }

    // Unqualified call: check current file first.
    let local_items = parse_items(src);
    if let Some(item) = find_callable_item(&local_items, call.callee) {
        return Some(item.clone());
    }

    // Then check unqualified imports.
    let root = project_root?;
    for imp in &imports {
        for unq in &imp.unqualified {
            let local_name = unq.alias.as_deref().unwrap_or(&unq.name);
            if local_name == call.callee {
                if let Some(mod_path) = resolve_module_file(&imp.module_path, root) {
                    if let Some(mod_src) = read_file_or_buffer(&mod_path, open_buffers) {
                        let mod_items = parse_items(&mod_src);
                        if let Some(item) = find_callable_item(&mod_items, &unq.name) {
                            return Some(item.clone());
                        }
                    }
                }
            }
        }
    }

    None
}

fn format_fn_param(p: &FunctionParam) -> ResolvedParam {
    if let Some(ty) = &p.ty {
        let main_part = p.raw.split(" via ").next().unwrap_or(&p.raw).trim();
        let display = if let Some((lhs, _)) = main_part.split_once(':') {
            format!("{}: {}", lhs.trim(), ty)
        } else {
            format!("{}: {}", p.name, ty)
        };
        ResolvedParam {
            name: Some(p.name.clone()),
            display,
        }
    } else {
        let display = p.raw.trim().to_string();
        let name = if p
            .name
            .chars()
            .next()
            .map(|c| c.is_ascii_lowercase() || c == '_')
            .unwrap_or(false)
        {
            Some(p.name.clone())
        } else {
            None
        };
        ResolvedParam { name, display }
    }
}

fn extract_callable_params(item: &ItemInfo) -> Vec<ResolvedParam> {
    if !item.params.is_empty() {
        return item.params.iter().map(format_fn_param).collect();
    }

    // Struct constructors and brace-style enum variants use their `Field` children as parameters.
    if matches!(item.kind, ItemKind::Struct | ItemKind::EnumVariant) && !item.children.is_empty() {
        return item
            .children
            .iter()
            .filter(|c| c.kind == ItemKind::Field)
            .map(|f| {
                let display = match &f.return_type {
                    Some(ty) if !ty.is_empty() => format!("{}: {}", f.name, ty),
                    _ => f.signature.clone(),
                };
                ResolvedParam {
                    name: Some(f.name.clone()),
                    display,
                }
            })
            .collect();
    }

    Vec::new()
}

fn resolve_active_parameter(call: &CallContext<'_>, params: &[ResolvedParam]) -> usize {
    if let Some(label) = call.arg_label {
        if let Some(idx) = params
            .iter()
            .position(|p| p.name.as_deref() == Some(label))
        {
            return idx;
        }
    }
    let pipe_offset = usize::from(call.is_piped);
    call.comma_count + pipe_offset
}

fn build_signature_help(item: &ItemInfo, params: &[ResolvedParam], active_param: usize) -> Value {
    let mut label = match item.kind {
        ItemKind::Function => format!("fn {}(", item.name),
        _ => format!("{}(", item.name),
    };

    let mut utf16_pos: u32 = label.encode_utf16().count() as u32;
    let mut param_json = Vec::with_capacity(params.len());

    for (idx, param) in params.iter().enumerate() {
        if idx > 0 {
            label.push_str(", ");
            utf16_pos += 2;
        }
        let start = utf16_pos;
        let param_len = param.display.encode_utf16().count() as u32;
        label.push_str(&param.display);
        utf16_pos += param_len;
        let end = utf16_pos;
        param_json.push(json!({ "label": [start, end] }));
    }

    label.push(')');
    if item.kind == ItemKind::Function {
        if let Some(ret) = &item.return_type {
            if !ret.is_empty() {
                label.push_str(" -> ");
                label.push_str(ret);
            }
        }
    }

    let mut sig = json!({
        "label": label,
        "parameters": param_json,
    });
    if let Some(doc) = &item.doc {
        if !doc.is_empty() {
            sig["documentation"] = json!({
                "kind": "markdown",
                "value": doc,
            });
        }
    }

    json!({
        "signatures": [sig],
        "activeSignature": 0,
        "activeParameter": active_param,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::path_to_uri;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Helper: find the single `|` cursor marker in `src`, strip it, and return `(clean_src, line, utf16_col)`.
    fn extract_cursor(src_with_cursor: &str) -> (String, u32, u32) {
        let idx = src_with_cursor
            .find('§')
            .expect("test source must contain cursor marker `§`");
        let before = &src_with_cursor[..idx];
        let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
        let last_line = before.rsplit('\n').next().unwrap_or("");
        let col = last_line.encode_utf16().count() as u32;
        let mut clean = String::with_capacity(src_with_cursor.len() - '§'.len_utf8());
        clean.push_str(before);
        clean.push_str(&src_with_cursor[idx + '§'.len_utf8()..]);
        (clean, line, col)
    }

    fn utf16_slice(s: &str, start: u32, end: u32) -> String {
        let units: Vec<u16> = s.encode_utf16().collect();
        String::from_utf16(&units[start as usize..end as usize]).unwrap()
    }

    struct TempProject {
        root: PathBuf,
    }

    impl TempProject {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "aiken_lsp_mux_sig_help_{}_{}_{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("lib")).unwrap();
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

    #[test]
    fn same_file_call_and_utf16_parameter_offsets() {
        let (src, line, col) = extract_cursor(
            r#"
/// Adds two integers together.
pub fn add(x: Int, y: Int) -> Int {
  x + y
}

fn demo() {
  add(1, §)
}
"#,
        );
        let res = signature_help(&src, line, col, None, &HashMap::new()).expect("expected help");
        assert_eq!(res["activeSignature"], 0);
        assert_eq!(res["activeParameter"], 1);

        let sig = &res["signatures"][0];
        let label = sig["label"].as_str().unwrap();
        assert_eq!(label, "fn add(x: Int, y: Int) -> Int");
        assert_eq!(sig["documentation"]["kind"], "markdown");
        assert_eq!(
            sig["documentation"]["value"],
            "Adds two integers together."
        );

        let params = sig["parameters"].as_array().unwrap();
        assert_eq!(params.len(), 2);

        let p0_start = params[0]["label"][0].as_u64().unwrap() as u32;
        let p0_end = params[0]["label"][1].as_u64().unwrap() as u32;
        assert_eq!((p0_start, p0_end), (7, 13));
        assert_eq!(utf16_slice(label, p0_start, p0_end), "x: Int");

        let p1_start = params[1]["label"][0].as_u64().unwrap() as u32;
        let p1_end = params[1]["label"][1].as_u64().unwrap() as u32;
        assert_eq!((p1_start, p1_end), (15, 21));
        assert_eq!(utf16_slice(label, p1_start, p1_end), "y: Int");
    }

    #[test]
    fn nested_calls_resolve_outer_and_inner() {
        let (src_outer, line_o, col_o) = extract_cursor(
            r#"
fn inner(a: Int, b: Int) -> Int { a + b }
fn outer(first: Int, second: ByteArray, third: Bool) -> Bool { third }

fn demo() {
  outer(inner(1, 2), §)
}
"#,
        );
        let res_outer =
            signature_help(&src_outer, line_o, col_o, None, &HashMap::new()).expect("outer help");
        assert_eq!(
            res_outer["signatures"][0]["label"],
            "fn outer(first: Int, second: ByteArray, third: Bool) -> Bool"
        );
        assert_eq!(res_outer["activeParameter"], 1);

        let (src_inner, line_i, col_i) = extract_cursor(
            r#"
fn inner(a: Int, b: Int) -> Int { a + b }
fn outer(first: Int, second: ByteArray, third: Bool) -> Bool { third }

fn demo() {
  outer(inner(1, §), #"aa", True)
}
"#,
        );
        let res_inner =
            signature_help(&src_inner, line_i, col_i, None, &HashMap::new()).expect("inner help");
        assert_eq!(
            res_inner["signatures"][0]["label"],
            "fn inner(a: Int, b: Int) -> Int"
        );
        assert_eq!(res_inner["activeParameter"], 1);
    }

    #[test]
    fn qualified_module_call_and_unqualified_import() {
        let proj = TempProject::new("qualified");
        proj.write(
            "lib/math/ops.ak",
            r#"
/// Adds two numbers.
pub fn add(x: Int, y: Int) -> Int {
  x + y
}

/// Scales a value by a factor.
pub fn scale(value: Int, factor: Int) -> Int {
  value * factor
}
"#,
        );

        let (src_q, line_q, col_q) = extract_cursor(
            r#"
use math/ops as l

fn demo() {
  l.add(1, §)
}
"#,
        );
        let res_q = signature_help(&src_q, line_q, col_q, Some(&proj.root), &HashMap::new())
            .expect("qualified help");
        assert_eq!(
            res_q["signatures"][0]["label"],
            "fn add(x: Int, y: Int) -> Int"
        );
        assert_eq!(res_q["signatures"][0]["documentation"]["value"], "Adds two numbers.");
        assert_eq!(res_q["activeParameter"], 1);

        // Unqualified aliased import
        let (src_u, line_u, col_u) = extract_cursor(
            r#"
use math/ops.{ scale as mul }

fn demo() {
  mul(10, §)
}
"#,
        );
        let res_u = signature_help(&src_u, line_u, col_u, Some(&proj.root), &HashMap::new())
            .expect("unqualified import help");
        assert_eq!(
            res_u["signatures"][0]["label"],
            "fn scale(value: Int, factor: Int) -> Int"
        );
        assert_eq!(res_u["activeParameter"], 1);
    }

    #[test]
    fn open_buffer_overrides_disk_module() {
        let proj = TempProject::new("open_buf");
        let mod_file = proj.write(
            "lib/my/mod.ak",
            "pub fn greet(name: String) -> String { name }\n",
        );
        let mut buffers = HashMap::new();
        buffers.insert(
            path_to_uri(&mod_file).unwrap(),
            "pub fn greet(name: String, loud: Bool) -> String { name }\n".to_string(),
        );

        let (src, line, col) = extract_cursor(
            r#"
use my/mod

fn demo() {
  mod.greet("hi", §)
}
"#,
        );
        let res = signature_help(&src, line, col, Some(&proj.root), &buffers)
            .expect("open buffer help");
        assert_eq!(
            res["signatures"][0]["label"],
            "fn greet(name: String, loud: Bool) -> String"
        );
        assert_eq!(res["activeParameter"], 1);
    }

    #[test]
    fn labeled_arguments_select_named_parameter() {
        let (src1, line1, col1) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }

fn demo() {
  add(y: §)
}
"#,
        );
        let res1 = signature_help(&src1, line1, col1, None, &HashMap::new()).expect("labeled help");
        assert_eq!(res1["activeParameter"], 1);

        let (src2, line2, col2) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }

fn demo() {
  add(y: 1, x: §)
}
"#,
        );
        let res2 =
            signature_help(&src2, line2, col2, None, &HashMap::new()).expect("second labeled help");
        assert_eq!(res2["activeParameter"], 0);
    }

    #[test]
    fn pipeline_operator_shifts_active_parameter() {
        let (src1, line1, col1) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }

fn demo() {
  1 |> add(§)
}
"#,
        );
        let res1 =
            signature_help(&src1, line1, col1, None, &HashMap::new()).expect("piped add help");
        assert_eq!(res1["activeParameter"], 1);

        let (src2, line2, col2) = extract_cursor(
            r#"
pub fn helper(xs: List<Int>, a: Int, b: Bool) -> Bool { b }

fn demo(xs: List<Int>) {
  xs
    |> helper(10, §)
}
"#,
        );
        let res2 =
            signature_help(&src2, line2, col2, None, &HashMap::new()).expect("piped helper help");
        assert_eq!(res2["activeParameter"], 2);

        // Qualified piped call
        let proj = TempProject::new("pipe_qual");
        proj.write(
            "lib/aiken/collection/list.ak",
            "pub fn map(self: List<a>, with: fn(a) -> b) -> List<b> { [] }\n",
        );
        let (src3, line3, col3) = extract_cursor(
            r#"
use aiken/collection/list

fn demo(xs: List<Int>) {
  xs |> list.map(§)
}
"#,
        );
        let res3 = signature_help(&src3, line3, col3, Some(&proj.root), &HashMap::new())
            .expect("piped qualified help");
        assert_eq!(
            res3["signatures"][0]["label"],
            "fn map(self: List<a>, with: fn(a) -> b) -> List<b>"
        );
        assert_eq!(res3["activeParameter"], 1);

        // Labeled argument inside a piped call should use the explicit label, not shift again
        let (src4, line4, col4) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }

fn demo() {
  1 |> add(y: §)
}
"#,
        );
        let res4 =
            signature_help(&src4, line4, col4, None, &HashMap::new()).expect("piped labeled help");
        assert_eq!(res4["activeParameter"], 1);
    }

    #[test]
    fn enum_and_struct_constructors() {
        let (src_enum, line_e, col_e) = extract_cursor(
            r#"
pub type Action {
  /// Mint new tokens.
  Mint(ByteArray, Int)
  Burn
}

fn demo() {
  Mint(#"aa", §)
}
"#,
        );
        let res_e = signature_help(&src_enum, line_e, col_e, None, &HashMap::new())
            .expect("enum variant help");
        let label_e = res_e["signatures"][0]["label"].as_str().unwrap();
        assert_eq!(label_e, "Mint(ByteArray, Int)");
        assert_eq!(res_e["activeParameter"], 1);
        assert_eq!(
            res_e["signatures"][0]["documentation"]["value"],
            "Mint new tokens."
        );
        let params_e = res_e["signatures"][0]["parameters"].as_array().unwrap();
        assert_eq!(
            utf16_slice(
                label_e,
                params_e[0]["label"][0].as_u64().unwrap() as u32,
                params_e[0]["label"][1].as_u64().unwrap() as u32,
            ),
            "ByteArray"
        );
        assert_eq!(
            utf16_slice(
                label_e,
                params_e[1]["label"][0].as_u64().unwrap() as u32,
                params_e[1]["label"][1].as_u64().unwrap() as u32,
            ),
            "Int"
        );

        let (src_struct, line_s, col_s) = extract_cursor(
            r#"
pub type Datum {
  owner: ByteArray,
  amount: Int,
}

fn demo() {
  Datum(amount: §)
}
"#,
        );
        let res_s = signature_help(&src_struct, line_s, col_s, None, &HashMap::new())
            .expect("struct constructor help");
        assert_eq!(
            res_s["signatures"][0]["label"],
            "Datum(owner: ByteArray, amount: Int)"
        );
        assert_eq!(res_s["activeParameter"], 1);
    }

    #[test]
    fn ignores_comments_strings_and_clamps_and_handles_utf16_cursor() {
        // String containing parens and commas should not confuse parser, and emoji shifts UTF-16 col
        let (src_utf16, line_u, col_u) = extract_cursor(
            r#"
pub fn combine(a: String, b: Int) -> Int { b }

fn demo() {
  let _ = "🎉(not, a, call)"; combine("x, y", §)
}
"#,
        );
        let res_u = signature_help(&src_utf16, line_u, col_u, None, &HashMap::new())
            .expect("utf16 help");
        assert_eq!(
            res_u["signatures"][0]["label"],
            "fn combine(a: String, b: Int) -> Int"
        );
        assert_eq!(res_u["activeParameter"], 1);

        // Cursor inside comment returns None
        let (src_comment, line_c, col_c) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }
// add(1, §)
"#,
        );
        assert!(signature_help(&src_comment, line_c, col_c, None, &HashMap::new()).is_none());

        // Cursor inside function definition header returns None
        let (src_def, line_d, col_d) = extract_cursor(
            r#"
pub fn add(x: Int, §) -> Int { x }
"#,
        );
        assert!(signature_help(&src_def, line_d, col_d, None, &HashMap::new()).is_none());

        // Extra arguments clamp activeParameter to last parameter
        let (src_clamp, line_cl, col_cl) = extract_cursor(
            r#"
pub fn add(x: Int, y: Int) -> Int { x + y }

fn demo() {
  add(1, 2, 3, §)
}
"#,
        );
        let res_cl = signature_help(&src_clamp, line_cl, col_cl, None, &HashMap::new())
            .expect("clamped help");
        assert_eq!(res_cl["activeParameter"], 1);

        // Zero-parameter function returns empty parameters and activeParameter = 0
        let (src_zero, line_z, col_z) = extract_cursor(
            r#"
pub fn noop() -> Int { 0 }

fn demo() {
  noop(§)
}
"#,
        );
        let res_z = signature_help(&src_zero, line_z, col_z, None, &HashMap::new())
            .expect("zero param help");
        assert_eq!(res_z["signatures"][0]["label"], "fn noop() -> Int");
        assert_eq!(res_z["signatures"][0]["parameters"], json!([]));
        assert_eq!(res_z["activeParameter"], 0);

        // Unclosed list inside an argument does not inflate outer comma count
        let (src_list, line_l, col_l) = extract_cursor(
            r#"
pub fn take(xs: List<Int>, y: Int) -> Int { y }

fn demo() {
  take([1, 2, §)
}
"#,
        );
        let res_l = signature_help(&src_list, line_l, col_l, None, &HashMap::new())
            .expect("unclosed list help");
        assert_eq!(res_l["activeParameter"], 0);
    }
}
