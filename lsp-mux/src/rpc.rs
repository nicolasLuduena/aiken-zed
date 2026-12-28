use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

/// Read a single Content-Length framed JSON-RPC message.
/// Returns `Ok(None)` cleanly on EOF.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            // Ignore leading empty lines before headers.
            continue;
        }

        if let Some((name, val)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                let len = val.trim().parse::<usize>().map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Content-Length `{val}`: {e}"),
                    )
                })?;
                content_length = Some(len);
            }
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;

    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;

    let value: Value = serde_json::from_slice(&buf).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON-RPC body: {e}"),
        )
    })?;

    Ok(Some(value))
}

/// Write a Content-Length framed JSON-RPC message and flush immediately.
pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write!(writer, "Content-Length: {}\r\n\r\n", bytes.len())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

pub fn response_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

pub fn response_err(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

pub fn request(id: Value, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_framed_message() {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let mut wire = Vec::new();
        write_message(&mut wire, &msg).unwrap();

        let mut cursor = Cursor::new(wire);
        let decoded = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert!(read_message(&mut cursor).unwrap().is_none());
    }
}
