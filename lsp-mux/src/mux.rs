use crate::child::{format_standalone, ChildLsp, MuxEvent};
use crate::project::{
    discover_workspace_projects, extract_text_document_uri, extract_workspace_roots,
    find_project_root, is_dependency_file, normalize_file_uri, normalize_uris_in_value,
    path_to_uri, project_label, uri_to_path,
};
use crate::rpc;
use crate::symbols;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

struct MuxState {
    aiken_bin: String,
    init_params: Value,
    workspace_roots: Vec<PathBuf>,
    discovered_projects: Vec<PathBuf>,
    children: HashMap<PathBuf, ChildLsp>,
    /// Open document contents keyed by normalized file URI.
    open_buffers: HashMap<String, String>,
    /// Tracks recent crash timestamps per project root to prevent tight respawn loops.
    crash_times: HashMap<PathBuf, Vec<Instant>>,
    /// Server-to-client request counter.
    next_server_req_id: i64,
    /// Maps mux server-to-client request id -> (project_root, original_child_request_id).
    forwarded_server_reqs: HashMap<i64, (PathBuf, Value)>,
    event_tx: Sender<MuxEvent>,
    stdout: BufWriter<io::Stdout>,
    shutdown_requested: bool,
}

impl MuxState {
    fn send_client(&mut self, msg: &Value) -> io::Result<()> {
        rpc::write_message(&mut self.stdout, msg)
    }

    fn flush_stdout(&mut self) {
        let _ = self.stdout.flush();
    }

    fn ensure_child(&mut self, root: &PathBuf) -> Option<&mut ChildLsp> {
        if self.children.contains_key(root) {
            return self.children.get_mut(root);
        }

        // Backoff guard: avoid tight restart loops if a project's aiken.toml is fatally broken.
        let now = Instant::now();
        let crashes = self.crash_times.entry(root.clone()).or_default();
        crashes.retain(|t| now.duration_since(*t) < Duration::from_secs(30));
        if crashes.len() >= 3 {
            eprintln!(
                "aiken-lsp-mux: suppressing respawn for {} after repeated crashes",
                root.display()
            );
            return None;
        }

        let label = project_label(root, &self.workspace_roots);
        eprintln!(
            "aiken-lsp-mux: spawning `aiken lsp` for project `{label}` at {}",
            root.display()
        );

        match ChildLsp::spawn(
            &self.aiken_bin,
            root.clone(),
            label,
            &self.init_params,
            self.event_tx.clone(),
        ) {
            Ok(mut child) => {
                // Replay currently open unsaved buffers belonging to this project
                // so formatting and edits work immediately.
                for (uri, text) in &self.open_buffers {
                    if let Some(path) = uri_to_path(uri) {
                        if !is_dependency_file(&path, root)
                            && find_project_root(&path).as_ref() == Some(root)
                        {
                            let _ = child.send_notification(
                                "textDocument/didChange",
                                json!({
                                    "textDocument": { "uri": uri, "version": 1 },
                                    "contentChanges": [{ "text": text }],
                                }),
                            );
                        }
                    }
                }
                self.children.insert(root.clone(), child);
                self.children.get_mut(root)
            }
            Err(err) => {
                eprintln!(
                    "aiken-lsp-mux: failed to spawn `aiken lsp` for {}: {err}",
                    root.display()
                );
                let _ = self.send_client(&rpc::notification(
                    "window/showMessage",
                    json!({
                        "type": 1,
                        "message": format!("Failed to start Aiken LSP for {}: {err}", root.display()),
                    }),
                ));
                None
            }
        }
    }

    fn refresh_projects(&mut self) {
        self.discovered_projects = discover_workspace_projects(&self.workspace_roots);
    }

    fn project_for_uri(&mut self, uri: &str) -> Option<(PathBuf, bool)> {
        let path = uri_to_path(uri)?;
        let root = find_project_root(&path)?;
        if !self.discovered_projects.contains(&root) {
            self.discovered_projects.push(root.clone());
        }
        let canonical_file = fs::canonicalize(&path).unwrap_or(path);
        // `aiken lsp`'s `uri_to_module_name` expects files under a subdirectory (e.g. `lib/...`,
        // `validators/...`, `env/...`) and panics on root-level `.ak` files or `build/packages/*`.
        let shallow_or_dep = is_dependency_file(&canonical_file, &root)
            || canonical_file
                .strip_prefix(&root)
                .map(|rel| rel.components().count() < 2)
                .unwrap_or(true);
        Some((root, shallow_or_dep))
    }

    /// Rewrite `params.textDocument.uri` to its canonical file URI so child `aiken lsp`
    /// never panics when the workspace path contains symlinks.
    fn canonicalize_doc_params(mut params: Value) -> Value {
        if let Some(uri) = extract_text_document_uri(&params) {
            if let Some(path) = uri_to_path(&uri) {
                if let Some(canon_uri) = path_to_uri(&path) {
                    if let Some(td) = params.get_mut("textDocument").and_then(Value::as_object_mut)
                    {
                        td.insert("uri".to_string(), json!(canon_uri));
                    }
                }
            }
        }
        params
    }

    fn read_document_text(&self, uri: &str) -> Option<String> {
        let norm = normalize_file_uri(uri);
        if let Some(buf) = self.open_buffers.get(&norm) {
            return Some(buf.clone());
        }
        let path = uri_to_path(&norm)?;
        fs::read_to_string(path).ok()
    }

    fn register_aiken_toml_watcher(&mut self) {
        let supports_watch = self
            .init_params
            .pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if !supports_watch {
            return;
        }

        let req_id = self.next_server_req_id;
        self.next_server_req_id += 1;

        let req = rpc::request(
            json!(req_id),
            "client/registerCapability",
            json!({
                "registrations": [{
                    "id": "aiken-mux-watch-aiken-toml",
                    "method": "workspace/didChangeWatchedFiles",
                    "registerOptions": {
                        "watchers": [{
                            "globPattern": "**/aiken.toml",
                            "kind": 7
                        }]
                    }
                }]
            }),
        );
        let _ = self.send_client(&req);
    }

    fn handle_client_message(&mut self, msg: Value) -> io::Result<bool> {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = msg.get("id").cloned();

        // Response from Zed to a server-initiated request (e.g. workDoneProgress/create)
        if method.is_none() {
            if let Some(resp_id) = id.as_ref().and_then(Value::as_i64) {
                if let Some((root, child_req_id)) = self.forwarded_server_reqs.remove(&resp_id) {
                    if let Some(child) = self.children.get_mut(&root) {
                        let mut forwarded = msg.clone();
                        if let Some(obj) = forwarded.as_object_mut() {
                            obj.insert("id".to_string(), child_req_id);
                        }
                        let _ = child.send_raw(&forwarded);
                    }
                }
            }
            return Ok(true);
        }

        let method = method.unwrap();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match (id, method.as_str()) {
            (Some(req_id), "initialize") => {
                self.init_params = params;
                self.workspace_roots = extract_workspace_roots(&self.init_params);
                self.refresh_projects();

                let capabilities = json!({
                    "capabilities": {
                        "textDocumentSync": {
                            "openClose": true,
                            "change": 1,
                            "save": { "includeText": false }
                        },
                        "definitionProvider": true,
                        "hoverProvider": true,
                        "documentFormattingProvider": true,
                        "codeActionProvider": true,
                        "documentSymbolProvider": true,
                        "workspaceSymbolProvider": true,
                        "workspace": {
                            "workspaceFolders": {
                                "supported": true,
                                "changeNotifications": true
                            }
                        }
                    },
                    "serverInfo": {
                        "name": "aiken-lsp-mux",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                self.send_client(&rpc::response_ok(req_id, capabilities))?;
            }

            (None, "initialized") => {
                self.register_aiken_toml_watcher();
                // Eagerly start any project whose `aiken.toml` sits directly at a workspace root
                // so diagnostics show up right away for single-project & multi-root workspaces.
                let eager_roots: Vec<PathBuf> = self
                    .workspace_roots
                    .iter()
                    .filter(|ws| ws.join("aiken.toml").is_file())
                    .map(|ws| fs::canonicalize(ws).unwrap_or_else(|_| ws.clone()))
                    .collect();
                for root in eager_roots {
                    let _ = self.ensure_child(&root);
                }
            }

            (Some(req_id), "shutdown") => {
                self.shutdown_requested = true;
                let roots: Vec<PathBuf> = self.children.keys().cloned().collect();
                for root in roots {
                    if let Some(mut child) = self.children.remove(&root) {
                        child.shutdown();
                    }
                }
                self.send_client(&rpc::response_ok(req_id, Value::Null))?;
            }

            (None, "exit") => {
                let roots: Vec<PathBuf> = self.children.keys().cloned().collect();
                for root in roots {
                    if let Some(mut child) = self.children.remove(&root) {
                        child.shutdown();
                    }
                }
                return Ok(false);
            }

            (None, "textDocument/didOpen") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    if let Some(text) = params
                        .pointer("/textDocument/text")
                        .and_then(Value::as_str)
                    {
                        self.open_buffers.insert(uri.clone(), text.to_string());
                    }
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let _ = self.ensure_child(&root);
                        }
                    }
                }
            }

            (None, "textDocument/didChange") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    if let Some(text) = params
                        .pointer("/contentChanges/0/text")
                        .and_then(Value::as_str)
                    {
                        self.open_buffers.insert(uri.clone(), text.to_string());
                    }
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let child_params = Self::canonicalize_doc_params(params);
                            if let Some(child) = self.ensure_child(&root) {
                                let _ = child.send_notification("textDocument/didChange", child_params);
                            }
                        }
                    }
                }
            }

            (None, "textDocument/didSave") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    if let Some(path) = uri_to_path(&uri) {
                        if let Ok(disk_text) = fs::read_to_string(&path) {
                            self.open_buffers.insert(uri.clone(), disk_text);
                        }
                    }
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let child_params = Self::canonicalize_doc_params(params);
                            if let Some(child) = self.ensure_child(&root) {
                                let _ = child.send_notification("textDocument/didSave", child_params);
                            }
                        }
                    }
                }
            }

            (None, "textDocument/didClose") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    self.open_buffers.remove(&uri);
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let child_params = Self::canonicalize_doc_params(params);
                            if let Some(child) = self.children.get_mut(&root) {
                                let _ = child.send_notification("textDocument/didClose", child_params);
                            }
                        }
                    }
                }
            }

            (None, "workspace/didChangeWatchedFiles") => {
                self.refresh_projects();
                let mut affected_roots = HashSet::new();
                if let Some(changes) = params.get("changes").and_then(Value::as_array) {
                    for change in changes {
                        if let Some(uri) = change.get("uri").and_then(Value::as_str) {
                            if let Some(path) = uri_to_path(uri) {
                                if let Some(root) = find_project_root(&path) {
                                    affected_roots.insert(root);
                                }
                            }
                        }
                    }
                }
                for root in affected_roots {
                    if let Some(child) = self.children.get_mut(&root) {
                        let _ = child.send_notification(
                            "workspace/didChangeWatchedFiles",
                            params.clone(),
                        );
                    }
                }
            }

            (None, "workspace/didChangeWorkspaceFolders") => {
                if let Some(added) = params.pointer("/event/added").and_then(Value::as_array) {
                    for folder in added {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                            if let Some(path) = uri_to_path(uri) {
                                if !self.workspace_roots.contains(&path) {
                                    self.workspace_roots.push(path);
                                }
                            }
                        }
                    }
                }
                if let Some(removed) = params.pointer("/event/removed").and_then(Value::as_array) {
                    for folder in removed {
                        if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                            if let Some(path) = uri_to_path(uri) {
                                self.workspace_roots.retain(|p| p != &path);
                            }
                        }
                    }
                }
                self.refresh_projects();
            }

            (Some(req_id), "textDocument/documentSymbol") => {
                let result = extract_text_document_uri(&params)
                    .and_then(|uri| self.read_document_text(&uri))
                    .map(|src| symbols::document_symbols_json(&src))
                    .unwrap_or_else(|| json!([]));
                self.send_client(&rpc::response_ok(req_id, result))?;
            }

            (Some(req_id), "workspace/symbol") => {
                let query = params
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result = symbols::workspace_symbols_json(
                    &self.discovered_projects,
                    &self.workspace_roots,
                    &self.open_buffers,
                    query,
                );
                self.send_client(&rpc::response_ok(req_id, result))?;
            }

            (Some(req_id), "textDocument/definition") => {
                let Some(uri) = extract_text_document_uri(&params) else {
                    self.send_client(&rpc::response_ok(req_id, Value::Null))?;
                    return Ok(true);
                };

                if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                    if !is_dep {
                        let child_params = Self::canonicalize_doc_params(params.clone());
                        if let Some(child) = self.ensure_child(&root) {
                            if child
                                .send_request(
                                    req_id.clone(),
                                    "textDocument/definition",
                                    child_params,
                                )
                                .is_ok()
                            {
                                return Ok(true);
                            }
                        }
                    } else {
                        // Dependency file under `build/packages/*` — resolve locally without crashing `aiken lsp`.
                        let fallback = self.run_fallback_definition(&uri, &params, Some(&root));
                        self.send_client(&rpc::response_ok(
                            req_id,
                            fallback.unwrap_or(Value::Null),
                        ))?;
                        return Ok(true);
                    }
                }

                // Standalone file outside any project: same-file fallback definition.
                let fallback = self.run_fallback_definition(&uri, &params, None);
                self.send_client(&rpc::response_ok(
                    req_id,
                    fallback.unwrap_or(Value::Null),
                ))?;
            }

            (Some(req_id), "textDocument/hover") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let child_params = Self::canonicalize_doc_params(params);
                            if let Some(child) = self.ensure_child(&root) {
                                if child
                                    .send_request(req_id.clone(), "textDocument/hover", child_params)
                                    .is_ok()
                                {
                                    return Ok(true);
                                }
                            }
                        }
                    }
                }
                self.send_client(&rpc::response_ok(req_id, Value::Null))?;
            }

            (Some(req_id), "textDocument/codeAction") => {
                if let Some(uri) = extract_text_document_uri(&params) {
                    if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                        if !is_dep {
                            let child_params = Self::canonicalize_doc_params(params);
                            if let Some(child) = self.ensure_child(&root) {
                                if child
                                    .send_request(
                                        req_id.clone(),
                                        "textDocument/codeAction",
                                        child_params,
                                    )
                                    .is_ok()
                                {
                                    return Ok(true);
                                }
                            }
                        }
                    }
                }
                self.send_client(&rpc::response_ok(req_id, json!([])))?;
            }

            (Some(req_id), "textDocument/formatting") => {
                let Some(uri) = extract_text_document_uri(&params) else {
                    self.send_client(&rpc::response_ok(req_id, Value::Null))?;
                    return Ok(true);
                };

                if let Some((root, is_dep)) = self.project_for_uri(&uri) {
                    if !is_dep {
                        let child_params = Self::canonicalize_doc_params(params);
                        if let Some(child) = self.ensure_child(&root) {
                            if child
                                .send_request(req_id.clone(), "textDocument/formatting", child_params)
                                .is_ok()
                            {
                                return Ok(true);
                            }
                        }
                    }
                }

                // Standalone formatting via `aiken fmt --stdin`
                if let Some(src) = self.read_document_text(&uri) {
                    let cwd = uri_to_path(&uri).and_then(|p| p.parent().map(PathBuf::from));
                    match format_standalone(&self.aiken_bin, &src, cwd.as_deref()) {
                        Ok(formatted) => {
                            let edits = json!([{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": u32::MAX, "character": 0 }
                                },
                                "newText": formatted
                            }]);
                            self.send_client(&rpc::response_ok(req_id, edits))?;
                            return Ok(true);
                        }
                        Err(_) => {
                            self.send_client(&rpc::response_ok(req_id, Value::Null))?;
                            return Ok(true);
                        }
                    }
                }
                self.send_client(&rpc::response_ok(req_id, Value::Null))?;
            }

            (Some(req_id), unsupported) => {
                // MethodNotFound (-32601)
                self.send_client(&rpc::response_err(
                    req_id,
                    -32601,
                    format!("Method not found: {unsupported}"),
                ))?;
            }

            (None, _) => {
                // Ignore unsupported notifications (e.g. `$/cancelRequest`, `$/setTrace`).
            }
        }

        Ok(true)
    }

    fn run_fallback_definition(
        &self,
        uri: &str,
        params: &Value,
        project_root: Option<&std::path::Path>,
    ) -> Option<Value> {
        let src = self.read_document_text(uri)?;
        let line = params.pointer("/position/line")?.as_u64()? as u32;
        let character = params.pointer("/position/character")?.as_u64()? as u32;
        symbols::resolve_fallback_definition(&src, line, character, uri, project_root)
    }

    fn handle_child_message(&mut self, root: PathBuf, mut msg: Value) -> io::Result<()> {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = msg.get("id").cloned();

        // 1. Response to a forwarded client request
        if method.is_none() {
            let Some(child_id) = id.as_ref().and_then(Value::as_i64) else {
                return Ok(());
            };
            let pending = self
                .children
                .get_mut(&root)
                .and_then(|c| c.in_flight.remove(&child_id));
            let Some(pending) = pending else {
                return Ok(());
            };

            if let Some(err) = msg.get("error") {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603) as i32;
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("internal error");
                self.send_client(&rpc::response_err(pending.client_id, code, message))?;
                return Ok(());
            }

            let mut result = msg.get("result").cloned().unwrap_or(Value::Null);
            normalize_uris_in_value(&mut result);

            // If `aiken lsp` returned `null` — or returned a self-location on a `use` import
            // statement — use our fallback resolver to jump straight to the target module/symbol.
            if pending.method == "textDocument/definition" {
                let is_self_location = extract_text_document_uri(&pending.params)
                    .zip(pending.params.pointer("/position/line").and_then(Value::as_u64))
                    .is_some_and(|(req_uri, req_line)| {
                        result.get("uri").and_then(Value::as_str) == Some(req_uri.as_str())
                            && result
                                .pointer("/range/start/line")
                                .and_then(Value::as_u64)
                                == Some(req_line)
                    });

                if result.is_null() || is_self_location {
                    if let Some(uri) = extract_text_document_uri(&pending.params) {
                        if let Some(fallback) =
                            self.run_fallback_definition(&uri, &pending.params, Some(&root))
                        {
                            result = fallback;
                        }
                    }
                }
            }

            self.send_client(&rpc::response_ok(pending.client_id, result))?;
            return Ok(());
        }

        let method = method.unwrap();

        // 2. Server-initiated request from child `aiken lsp`
        if let Some(child_req_id) = id {
            match method.as_str() {
                "client/registerCapability" => {
                    // Mux registers a single `**/aiken.toml` watcher globally; ack the child directly.
                    if let Some(child) = self.children.get_mut(&root) {
                        let _ = child.send_raw(&rpc::response_ok(child_req_id, Value::Null));
                    }
                }
                "window/workDoneProgress/create" => {
                    let namespaced_params = if let Some(child) = self.children.get_mut(&root) {
                        let mut p = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                        if let Some(tok) = p.get("token").cloned() {
                            let mapped = child.namespace_token(&tok);
                            if let Some(obj) = p.as_object_mut() {
                                obj.insert("token".to_string(), mapped);
                            }
                        }
                        p
                    } else {
                        return Ok(());
                    };

                    let server_req_id = self.next_server_req_id;
                    self.next_server_req_id += 1;
                    self.forwarded_server_reqs
                        .insert(server_req_id, (root, child_req_id));
                    self.send_client(&rpc::request(
                        json!(server_req_id),
                        "window/workDoneProgress/create",
                        namespaced_params,
                    ))?;
                }
                _ => {
                    // Acknowledge unknown server-initiated requests so child never stalls.
                    if let Some(child) = self.children.get_mut(&root) {
                        let _ = child.send_raw(&rpc::response_ok(child_req_id, Value::Null));
                    }
                }
            }
            return Ok(());
        }

        // 3. Server-initiated notifications from child `aiken lsp`
        match method.as_str() {
            "textDocument/publishDiagnostics" => {
                if let Some(params) = msg.get_mut("params") {
                    normalize_uris_in_value(params);
                    if let Some(uri) = params.get("uri").and_then(Value::as_str).map(str::to_string)
                    {
                        if let Some(child) = self.children.get_mut(&root) {
                            let is_empty = params
                                .get("diagnostics")
                                .and_then(Value::as_array)
                                .map(Vec::is_empty)
                                .unwrap_or(true);
                            if is_empty {
                                child.published_diagnostics.remove(&uri);
                            } else {
                                child.published_diagnostics.insert(uri);
                            }
                        }
                    }
                }
                self.send_client(&msg)?;
            }

            "$/progress" => {
                let Some(child) = self.children.get_mut(&root) else {
                    return Ok(());
                };
                let label = child.label.clone();
                if let Some(params) = msg.get_mut("params").and_then(Value::as_object_mut) {
                    if let Some(tok) = params.get("token").cloned() {
                        let mapped = child.namespace_token(&tok);
                        params.insert("token".to_string(), mapped);
                    }
                    if let Some(val) = params.get_mut("value").and_then(Value::as_object_mut) {
                        if val.get("kind").and_then(Value::as_str) == Some("begin") {
                            val.insert(
                                "title".to_string(),
                                json!(format!("Compiling Aiken ({label})")),
                            );
                        }
                    }
                }
                self.send_client(&msg)?;
            }

            _ => {
                // Forward `window/showMessage`, `$/logTrace`, etc.
                self.send_client(&msg)?;
            }
        }

        Ok(())
    }

    fn handle_child_exit(&mut self, root: PathBuf) -> io::Result<()> {
        if let Some(mut child) = self.children.remove(&root) {
            if !self.shutdown_requested {
                eprintln!(
                    "aiken-lsp-mux: child `aiken lsp` for {} exited unexpectedly",
                    root.display()
                );
                self.crash_times
                    .entry(root.clone())
                    .or_default()
                    .push(Instant::now());
            }

            // Fail any in-flight requests cleanly so Zed doesn't hang waiting for responses.
            for (_, pending) in child.in_flight.drain() {
                let _ = self.send_client(&rpc::response_ok(pending.client_id, Value::Null));
            }

            // Clear stale diagnostics from the exited child.
            for uri in child.published_diagnostics.drain() {
                let _ = self.send_client(&rpc::notification(
                    "textDocument/publishDiagnostics",
                    json!({ "uri": uri, "diagnostics": [] }),
                ));
            }
        }
        Ok(())
    }
}

pub fn run(aiken_bin: String) -> io::Result<()> {
    let (event_tx, event_rx) = mpsc::channel::<MuxEvent>();

    // Spawn client stdin reader thread.
    let client_tx = event_tx.clone();
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        while let Ok(Some(msg)) = rpc::read_message(&mut reader) {
            if client_tx.send(MuxEvent::ClientMessage(msg)).is_err() {
                return;
            }
        }
        let _ = client_tx.send(MuxEvent::ClientEof);
    });

    let mut state = MuxState {
        aiken_bin,
        init_params: Value::Null,
        workspace_roots: Vec::new(),
        discovered_projects: Vec::new(),
        children: HashMap::new(),
        open_buffers: HashMap::new(),
        crash_times: HashMap::new(),
        next_server_req_id: 1,
        forwarded_server_reqs: HashMap::new(),
        event_tx,
        stdout: BufWriter::new(io::stdout()),
        shutdown_requested: false,
    };

    for event in event_rx {
        match event {
            MuxEvent::ClientMessage(msg) => {
                let keep_going = state.handle_client_message(msg)?;
                state.flush_stdout();
                if !keep_going {
                    break;
                }
            }
            MuxEvent::ClientEof => {
                let roots: Vec<PathBuf> = state.children.keys().cloned().collect();
                for root in roots {
                    if let Some(mut child) = state.children.remove(&root) {
                        child.shutdown();
                    }
                }
                break;
            }
            MuxEvent::ChildMessage { root, msg } => {
                state.handle_child_message(root, msg)?;
                state.flush_stdout();
            }
            MuxEvent::ChildExited { root } => {
                state.handle_child_exit(root)?;
                state.flush_stdout();
            }
        }
    }

    Ok(())
}
