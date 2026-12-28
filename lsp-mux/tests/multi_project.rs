use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

fn write_rpc(writer: &mut BufWriter<ChildStdin>, msg: &Value) {
    let bytes = serde_json::to_vec(msg).unwrap();
    write!(writer, "Content-Length: {}\r\n\r\n", bytes.len()).unwrap();
    writer.write_all(&bytes).unwrap();
    writer.flush().unwrap();
}

fn read_rpc(reader: &mut BufReader<ChildStdout>) -> Option<Value> {
    let mut content_length = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = Some(v.trim().parse::<usize>().unwrap());
            }
        }
    }
    let len = content_length?;
    let mut buf = vec![0u8; len];
    std::io::Read::read_exact(reader, &mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

struct LspHarness {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    notifications: Vec<Value>,
}

impl LspHarness {
    fn spawn() -> Self {
        let bin = env!("CARGO_BIN_EXE_aiken-lsp-mux");
        let mut child = Command::new(bin)
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn aiken-lsp-mux");
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            notifications: Vec::new(),
        }
    }

    fn send(&mut self, msg: &Value) {
        write_rpc(&mut self.stdin, msg);
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        self.wait_for_response(id)
    }

    fn wait_for_response(&mut self, id: i64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let msg = read_rpc(&mut self.stdout).expect("EOF before LSP response");
            if msg.get("id") == Some(&json!(id)) && msg.get("method").is_none() {
                return msg;
            }
            // Reply to server-initiated requests (progress create / registerCapability)
            if msg.get("id").is_some() && msg.get("method").is_some() {
                let srv_id = msg.get("id").unwrap().clone();
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": srv_id,
                    "result": null,
                }));
            } else {
                self.notifications.push(msg);
            }
        }
        panic!("timed out waiting for response id={id}");
    }

    fn shutdown(mut self) {
        let _ = self.request(9999, "shutdown", Value::Null);
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null,
        }));
        let _ = self.child.wait();
    }
}

fn create_aiken_project(dir: &Path, name: &str, lib_name: &str, lib_src: &str, val_src: &str) {
    fs::create_dir_all(dir.join("lib")).unwrap();
    fs::create_dir_all(dir.join("validators")).unwrap();
    fs::write(
        dir.join("aiken.toml"),
        format!(
            "name = \"test/{name}\"\n\
             version = \"0.0.1\"\n\
             compiler = \"v1.1.24\"\n\
             plutus = \"v3\"\n\
             license = \"Apache-2.0\"\n\
             description = \"Test project {name}\"\n\
             dependencies = []\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("lib").join(format!("{lib_name}.ak")), lib_src).unwrap();
    fs::write(dir.join("validators").join("main.ak"), val_src).unwrap();
}

fn file_uri(path: &Path) -> String {
    Url::from_file_path(fs::canonicalize(path).unwrap())
        .unwrap()
        .to_string()
}

fn aiken_available() -> bool {
    Command::new("aiken")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn multi_project_go_to_def_outline_workspace_symbols_and_hover() {
    if !aiken_available() {
        eprintln!("skipping integration test because `aiken` is not on PATH");
        return;
    }

    let tmp_root: PathBuf = std::env::temp_dir().join(format!(
        "aiken-lsp-mux-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_root);
    let alpha_dir = tmp_root.join("packages").join("alpha");
    let beta_dir = tmp_root.join("packages").join("beta");

    create_aiken_project(
        &alpha_dir,
        "alpha",
        "math_alpha",
        "pub fn double_alpha(x: Int) -> Int {\n  x + x\n}\n",
        "use math_alpha.{double_alpha}\n\n\
         pub type AlphaDatum {\n  amount: Int,\n}\n\n\
         validator alpha_vault {\n  spend(_d: Option<AlphaDatum>, _r: Data, _ref: Data, _tx: Data) {\n    let total = double_alpha(21)\n    total == 42\n  }\n}\n\n\
         test alpha_works() {\n  double_alpha(3) == 6\n}\n",
    );

    create_aiken_project(
        &beta_dir,
        "beta",
        "math_beta",
        "pub fn triple_beta(x: Int) -> Int {\n  x + x + x\n}\n",
        "use math_beta.{triple_beta}\n\n\
         pub type BetaAction {\n  Mint\n  Burn\n}\n\n\
         validator beta_policy {\n  mint(_r: BetaAction, _p: ByteArray, _tx: Data) {\n    triple_beta(14) == 42\n  }\n}\n",
    );

    // Also create a standalone .ak file outside any aiken.toml
    let scratch_file = tmp_root.join("scratch.ak");
    fs::write(&scratch_file, "pub fn   unformatted(x:Int)->Int{x+1}\n").unwrap();

    let ws_uri = file_uri(&tmp_root);
    let alpha_val_uri = file_uri(&alpha_dir.join("validators/main.ak"));
    let alpha_lib_uri = file_uri(&alpha_dir.join("lib/math_alpha.ak"));
    let beta_val_uri = file_uri(&beta_dir.join("validators/main.ak"));
    let beta_lib_uri = file_uri(&beta_dir.join("lib/math_beta.ak"));
    let scratch_uri = file_uri(&scratch_file);

    let mut lsp = LspHarness::spawn();

    // 1. Initialize at the monorepo root (which has NO aiken.toml!)
    let init_resp = lsp.request(
        1,
        "initialize",
        json!({
            "processId": null,
            "rootUri": ws_uri,
            "workspaceFolders": [{ "uri": ws_uri, "name": "monorepo" }],
            "capabilities": {
                "workspace": {
                    "didChangeWatchedFiles": { "dynamicRegistration": true }
                }
            }
        }),
    );
    assert_eq!(init_resp["result"]["capabilities"]["definitionProvider"], true);
    assert_eq!(init_resp["result"]["capabilities"]["documentSymbolProvider"], true);
    assert_eq!(init_resp["result"]["capabilities"]["workspaceSymbolProvider"], true);

    lsp.send(&json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    }));

    // 2. Open files in BOTH projects
    let alpha_src = fs::read_to_string(alpha_dir.join("validators/main.ak")).unwrap();
    let beta_src = fs::read_to_string(beta_dir.join("validators/main.ak")).unwrap();

    lsp.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": alpha_val_uri,
                "languageId": "aiken",
                "version": 1,
                "text": alpha_src
            }
        }
    }));
    lsp.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": beta_val_uri,
                "languageId": "aiken",
                "version": 1,
                "text": beta_src
            }
        }
    }));

    // 3. Go-to-Definition in Project ALPHA (`double_alpha` on line 8, char 18)
    let def_alpha = lsp.request(
        2,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 }
        }),
    );
    let def_alpha_uri = def_alpha["result"]["uri"]
        .as_str()
        .expect("alpha goto_definition should return a Location");
    assert!(
        !def_alpha_uri.starts_with("file:////"),
        "quadruple slash URI was not normalized: {def_alpha_uri}"
    );
    assert_eq!(def_alpha_uri, alpha_lib_uri);

    // 4. Go-to-Definition in Project BETA (`triple_beta` on line 9, char 6)
    let def_beta = lsp.request(
        3,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": beta_val_uri },
            "position": { "line": 9, "character": 6 }
        }),
    );
    let def_beta_uri = def_beta["result"]["uri"]
        .as_str()
        .expect("beta goto_definition should return a Location");
    assert!(
        !def_beta_uri.starts_with("file:////"),
        "quadruple slash URI was not normalized: {def_beta_uri}"
    );
    assert_eq!(def_beta_uri, beta_lib_uri);

    // 5. Fallback Go-to-Definition on `use math_alpha.{double_alpha}` line 0
    let def_use = lsp.request(
        4,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 0, "character": 6 }
        }),
    );
    assert_eq!(def_use["result"]["uri"].as_str(), Some(alpha_lib_uri.as_str()));

    // 6. Hover in Project BETA
    let hover_beta = lsp.request(
        5,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": beta_val_uri },
            "position": { "line": 9, "character": 6 }
        }),
    );
    let hover_text = hover_beta["result"]["contents"].as_str().unwrap_or("");
    assert!(
        hover_text.contains("Int"),
        "expected Int type in hover, got: {hover_beta}"
    );

    // 7. Document Symbols (Outline) for Alpha validator
    let doc_syms = lsp.request(
        6,
        "textDocument/documentSymbol",
        json!({
            "textDocument": { "uri": alpha_val_uri }
        }),
    );
    let sym_names: Vec<&str> = doc_syms["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(sym_names, vec!["AlphaDatum", "alpha_vault", "alpha_works"]);

    // 8. Workspace Symbols across BOTH Alpha and Beta projects
    let ws_syms = lsp.request(
        7,
        "workspace/symbol",
        json!({ "query": "beta" }),
    );
    let ws_names: Vec<&str> = ws_syms["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        ws_names.contains(&"triple_beta") && ws_names.contains(&"beta_policy"),
        "expected beta symbols in workspace/symbol, got: {ws_names:?}"
    );

    // 9. Standalone formatting outside any Aiken project (does not crash!)
    let fmt_resp = lsp.request(
        8,
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": scratch_uri },
            "options": { "tabSize": 2, "insertSpaces": true }
        }),
    );
    let formatted = fmt_resp["result"][0]["newText"].as_str().unwrap_or("");
    assert!(
        formatted.contains("pub fn unformatted(x: Int) -> Int"),
        "expected formatted Aiken output, got: {fmt_resp}"
    );

    // 10. End-to-end test of ALL 8 extended LSP features over JSON-RPC stdio!
    // 10a. Autocompletion (import path + unqualified items + qualified member)
    let comp_import = lsp.request(
        10,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 0, "character": 8 }
        }),
    );
    let comp_labels: Vec<&str> = comp_import["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["label"].as_str())
        .collect();
    assert!(
        comp_labels.contains(&"math_alpha"),
        "expected math_alpha in import completions, got: {comp_labels:?}"
    );

    // 10b. Hover fallback on type annotation `AlphaDatum` (line 7, char 22)
    let hover_type = lsp.request(
        11,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 7, "character": 22 }
        }),
    );
    let hover_type_val = hover_type["result"]["contents"]["value"]
        .as_str()
        .or_else(|| hover_type["result"]["contents"].as_str())
        .unwrap_or("");
    assert!(
        hover_type_val.contains("AlphaDatum"),
        "expected AlphaDatum in fallback hover, got: {hover_type}"
    );

    // 10c. Go to Type Definition on `_d` parameter (typed as `Option<AlphaDatum>`, line 7, char 9)
    let typedef_resp = lsp.request(
        12,
        "textDocument/typeDefinition",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 7, "character": 9 }
        }),
    );
    assert_eq!(
        typedef_resp["result"]["uri"].as_str(),
        Some(alpha_val_uri.as_str()),
        "expected typeDefinition to resolve AlphaDatum, got: {typedef_resp}"
    );
    assert_eq!(typedef_resp["result"]["range"]["start"]["line"], 2);

    // 10d. Signature Help inside `let total = double_alpha(21)` (line 8, char 30)
    let sig_resp = lsp.request(
        13,
        "textDocument/signatureHelp",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 30 }
        }),
    );
    let sig_label = sig_resp["result"]["signatures"][0]["label"]
        .as_str()
        .unwrap_or("");
    assert!(
        sig_label.contains("double_alpha") && sig_label.contains("x: Int"),
        "expected double_alpha signature help, got: {sig_resp}"
    );

    // 10e. Document Highlights on `double_alpha` in `validators/main.ak` (line 8, char 18)
    let hl_resp = lsp.request(
        14,
        "textDocument/documentHighlight",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 }
        }),
    );
    assert!(
        hl_resp["result"].as_array().unwrap().len() >= 3,
        "expected >=3 highlights for double_alpha, got: {hl_resp}"
    );

    // 10f. Cross-file Find References on `double_alpha` (finds both lib/math_alpha.ak and validators/main.ak)
    let refs_resp = lsp.request(
        15,
        "textDocument/references",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 },
            "context": { "includeDeclaration": true }
        }),
    );
    let ref_uris: Vec<&str> = refs_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["uri"].as_str())
        .collect();
    assert!(
        ref_uris.contains(&alpha_lib_uri.as_str()) && ref_uris.contains(&alpha_val_uri.as_str()),
        "expected cross-file references in both lib and validators, got: {ref_uris:?}"
    );

    // 10g. Prepare Rename + Rename `double_alpha` -> `twice_alpha` across files
    let prep_resp = lsp.request(
        16,
        "textDocument/prepareRename",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 }
        }),
    );
    assert_eq!(prep_resp["result"]["placeholder"], "double_alpha");

    let rename_resp = lsp.request(
        17,
        "textDocument/rename",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 },
            "newName": "twice_alpha"
        }),
    );
    let changes = rename_resp["result"]["changes"].as_object().unwrap();
    assert!(
        changes.contains_key(&alpha_lib_uri) && changes.contains_key(&alpha_val_uri),
        "expected rename edits in both lib and validators, got: {rename_resp}"
    );

    // 10h. Inlay Hints: BOTH positional param (`x:`) AND compiler-inferred type (`: Int` on `let total = ...`)!
    let inlay_resp = lsp.request(
        18,
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 16, "character": 0 }
            }
        }),
    );
    let inlay_labels: Vec<&str> = inlay_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["label"].as_str())
        .collect();
    assert!(
        inlay_labels.contains(&"x:") && inlay_labels.contains(&": Int"),
        "expected both param hint `x:` and inferred type hint `: Int`, got: {inlay_resp}"
    );

    // 10j. Folding Ranges & Selection Ranges
    let fold_resp = lsp.request(
        21,
        "textDocument/foldingRange",
        json!({ "textDocument": { "uri": alpha_val_uri } }),
    );
    assert!(
        !fold_resp["result"].as_array().unwrap().is_empty(),
        "expected folding ranges for alpha_vault, got: {fold_resp}"
    );

    let sel_resp = lsp.request(
        22,
        "textDocument/selectionRange",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "positions": [{ "line": 8, "character": 20 }]
        }),
    );
    let first_sel = &sel_resp["result"][0];
    assert!(
        first_sel.get("range").is_some() && first_sel.get("parent").is_some(),
        "expected nested selectionRange chain, got: {sel_resp}"
    );

    // 10k. Call Hierarchy: prepare on `double_alpha`, incomingCalls finds `spend` + `alpha_works`, outgoingCalls from `spend` finds `double_alpha`
    let prep_ch = lsp.request(
        23,
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 8, "character": 18 }
        }),
    );
    let ch_item = prep_ch["result"][0].clone();
    assert_eq!(ch_item["name"], "double_alpha");
    assert_eq!(ch_item["uri"], alpha_lib_uri);

    let inc_ch = lsp.request(
        24,
        "callHierarchy/incomingCalls",
        json!({ "item": ch_item }),
    );
    let caller_names: Vec<&str> = inc_ch["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.pointer("/from/name").and_then(Value::as_str))
        .collect();
    assert!(
        caller_names.contains(&"spend") && caller_names.contains(&"alpha_works"),
        "expected spend and alpha_works as incoming callers, got: {inc_ch}"
    );

    let prep_spend = lsp.request(
        25,
        "textDocument/prepareCallHierarchy",
        json!({
            "textDocument": { "uri": alpha_val_uri },
            "position": { "line": 7, "character": 3 }
        }),
    );
    let spend_item = prep_spend["result"][0].clone();
    assert_eq!(spend_item["name"], "spend");

    let out_ch = lsp.request(
        26,
        "callHierarchy/outgoingCalls",
        json!({ "item": spend_item }),
    );
    let callee_names: Vec<&str> = out_ch["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.pointer("/to/name").and_then(Value::as_str))
        .collect();
    assert!(
        callee_names.contains(&"double_alpha"),
        "expected double_alpha as outgoing callee of spend, got: {out_ch}"
    );

    // 10i. Auto-Import Code Action for unresolved `double_alpha` in a new unsaved file
    let unimported_path = alpha_dir.join("lib/caller.ak");
    fs::write(&unimported_path, "pub fn run() -> Int {\n  double_alpha(5)\n}\n").unwrap();
    let unimported_uri = file_uri(&unimported_path);
    lsp.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": unimported_uri,
                "languageId": "aiken",
                "version": 1,
                "text": "pub fn run() -> Int {\n  double_alpha(5)\n}\n"
            }
        }
    }));
    let ca_resp = lsp.request(
        19,
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": unimported_uri },
            "range": {
                "start": { "line": 1, "character": 4 },
                "end": { "line": 1, "character": 14 }
            },
            "context": { "diagnostics": [] }
        }),
    );
    let ca_titles: Vec<&str> = ca_resp["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(
        ca_titles.iter().any(|t| t.contains("Import double_alpha from math_alpha")),
        "expected auto-import quickfix for double_alpha, got: {ca_titles:?}"
    );

    // 11. Live diagnostics on save in Project ALPHA without affecting Project BETA
    let broken_alpha = "pub fn double_alpha(x: Int) -> Int {\n  \"not_an_int\"\n}\n";
    fs::write(alpha_dir.join("lib/math_alpha.ak"), broken_alpha).unwrap();
    lsp.send(&json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didSave",
        "params": {
            "textDocument": { "uri": alpha_lib_uri }
        }
    }));

    // Trigger a harmless request to pump notifications and check publishDiagnostics
    let _ = lsp.request(
        20,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": alpha_lib_uri },
            "position": { "line": 0, "character": 7 }
        }),
    );

    let alpha_diags: Vec<&Value> = lsp
        .notifications
        .iter()
        .filter(|n| {
            n.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && n.pointer("/params/uri").and_then(Value::as_str) == Some(alpha_lib_uri.as_str())
                && n.pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty())
        })
        .collect();
    assert!(
        !alpha_diags.is_empty(),
        "expected non-empty diagnostics for broken alpha file, notifications: {:?}",
        lsp.notifications
    );

    lsp.shutdown();
    let _ = fs::remove_dir_all(&tmp_root);
}
