use crate::project::path_to_uri;
use crate::rpc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;

#[derive(Debug)]
pub enum MuxEvent {
    ClientMessage(Value),
    ClientEof,
    ChildMessage { root: PathBuf, msg: Value },
    ChildExited { root: PathBuf },
}

#[derive(Debug, Clone)]
pub struct PendingRequest {
    pub client_id: Value,
    pub method: String,
    pub params: Value,
}

pub struct ChildLsp {
    pub label: String,
    pub progress_prefix: String,
    child: Child,
    stdin: BufWriter<ChildStdin>,
    next_id: i64,
    pub in_flight: HashMap<i64, PendingRequest>,
    pub published_diagnostics: HashSet<String>,
    /// Tracks child progress tokens mapped to namespaced tokens sent to Zed.
    pub token_map: HashMap<String, String>,
}

impl ChildLsp {
    pub fn spawn(
        aiken_bin: &str,
        root: PathBuf,
        label: String,
        client_init_params: &Value,
        event_tx: Sender<MuxEvent>,
    ) -> io::Result<Self> {
        let mut child = Command::new(aiken_bin)
            .arg("lsp")
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("failed to capture child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("failed to capture child stderr"))?;

        // Drain child stderr so it never blocks and remains visible in Zed's LSP log.
        let err_label = label.clone();
        thread::spawn(move || {
            use std::io::BufRead;
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                eprintln!("[aiken-lsp:{err_label}] {line}");
            }
        });

        let mut writer = BufWriter::new(stdin);
        let mut reader = BufReader::new(stdout);

        // Perform synchronous `initialize` + `initialized` handshake with this project root.
        let mut child_init = client_init_params.clone();
        if let Some(root_uri) = path_to_uri(&root) {
            if let Some(obj) = child_init.as_object_mut() {
                obj.insert("rootUri".to_string(), json!(root_uri));
                obj.insert(
                    "rootPath".to_string(),
                    json!(root.to_string_lossy().to_string()),
                );
                obj.insert(
                    "workspaceFolders".to_string(),
                    json!([{ "uri": root_uri, "name": label }]),
                );
            }
        }

        let init_req = rpc::request(json!(1), "initialize", child_init);
        rpc::write_message(&mut writer, &init_req)?;

        // Wait for the matching initialize response (id == 1).
        loop {
            match rpc::read_message(&mut reader)? {
                Some(msg) => {
                    if msg.get("id") == Some(&json!(1)) {
                        if let Some(err) = msg.get("error") {
                            return Err(io::Error::other(format!(
                                "child initialize error for {}: {err}",
                                root.display()
                            )));
                        }
                        break;
                    }
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("child aiken lsp exited during initialize for {}", root.display()),
                    ));
                }
            }
        }

        // Send `initialized` notification.
        let initialized_notif = rpc::notification("initialized", json!({}));
        rpc::write_message(&mut writer, &initialized_notif)?;

        // Spawn stdout reader thread feeding the central multiplexer event loop.
        let reader_root = root.clone();
        thread::spawn(move || {
            while let Ok(Some(msg)) = rpc::read_message(&mut reader) {
                if event_tx
                    .send(MuxEvent::ChildMessage {
                        root: reader_root.clone(),
                        msg,
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = event_tx.send(MuxEvent::ChildExited { root: reader_root });
        });

        let progress_prefix = format!(
            "aiken-mux:{}:",
            label
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );

        Ok(Self {
            label,
            progress_prefix,
            child,
            stdin: writer,
            next_id: 2,
            in_flight: HashMap::new(),
            published_diagnostics: HashSet::new(),
            token_map: HashMap::new(),
        })
    }

    pub fn send_request(
        &mut self,
        client_id: Value,
        method: &str,
        params: Value,
    ) -> io::Result<i64> {
        self.send_request_as(client_id, method, method, params)
    }

    pub fn send_request_as(
        &mut self,
        client_id: Value,
        wire_method: &str,
        logical_method: &str,
        params: Value,
    ) -> io::Result<i64> {
        let child_id = self.next_id;
        self.next_id += 1;

        let req = rpc::request(json!(child_id), wire_method, params.clone());
        rpc::write_message(&mut self.stdin, &req)?;

        self.in_flight.insert(
            child_id,
            PendingRequest {
                client_id,
                method: logical_method.to_string(),
                params,
            },
        );
        Ok(child_id)
    }

    pub fn send_notification(&mut self, method: &str, params: Value) -> io::Result<()> {
        let notif = rpc::notification(method, params);
        rpc::write_message(&mut self.stdin, &notif)
    }

    pub fn send_raw(&mut self, msg: &Value) -> io::Result<()> {
        rpc::write_message(&mut self.stdin, msg)
    }

    pub fn namespace_token(&mut self, child_token: &Value) -> Value {
        let key = match child_token {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        let mapped = self
            .token_map
            .entry(key.clone())
            .or_insert_with(|| format!("{}{}", self.progress_prefix, key));
        Value::String(mapped.clone())
    }

    pub fn shutdown(&mut self) {
        let shutdown_id = self.next_id;
        self.next_id += 1;
        let _ = rpc::write_message(
            &mut self.stdin,
            &rpc::request(json!(shutdown_id), "shutdown", Value::Null),
        );
        let _ = rpc::write_message(&mut self.stdin, &rpc::notification("exit", Value::Null));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildLsp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Format standalone `.ak` source using `aiken fmt --stdin` when a file is outside any Aiken project.
pub fn format_standalone(aiken_bin: &str, src: &str, cwd: Option<&Path>) -> io::Result<String> {
    let mut cmd = Command::new(aiken_bin);
    cmd.arg("fmt")
        .arg("--stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(src.as_bytes())?;
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("aiken fmt failed: {stderr}")));
    }

    String::from_utf8(output.stdout)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}
