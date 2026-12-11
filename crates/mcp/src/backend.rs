//! Where MCP tool calls end up: a control-channel method call.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::{Value, json};

/// Something that answers control-channel methods (`engine.execute`, `document.inspect`,
/// `ui.pointer`, `ui.render`, …). See `designcraft_ui_egui::control` for the full list.
pub trait Backend {
    /// Call one method. `Ok` carries the `result`, `Err` the error message.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String>;
    /// True when a real UI is attached (`ui.screenshot`, `ui.click`, dialogs… work).
    fn has_ui(&self) -> bool;
    /// Short human description ("headless", "connected to 127.0.0.1:7979").
    fn describe(&self) -> String;
}

/// Seconds to wait for the challenge-response handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// A running DesignCraft app, reached through its loopback control port.
pub struct Remote {
    addr: String,
    conn: Option<Connection>,
    next_id: u64,
}

/// A live TCP connection after the challenge-response handshake.
struct Connection {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Remote {
    /// Connect to `addr` (`127.0.0.1:7979`), failing fast when nothing is listening.
    pub fn connect(addr: &str) -> std::io::Result<Self> {
        let mut r = Self { addr: addr.to_string(), conn: None, next_id: 1 };
        r.reconnect()?;
        Ok(r)
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    fn reconnect(&mut self) -> std::io::Result<()> {
        self.conn = None;
        let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, format!("cannot resolve {}", self.addr));
        for sa in self.addr.to_socket_addrs()? {
            match TcpStream::connect_timeout(&sa, Duration::from_millis(800)) {
                Ok(s) => {
                    s.set_nodelay(true).ok();
                    // The app answers within 60 s (its own timeout); leave headroom.
                    s.set_read_timeout(Some(Duration::from_secs(90))).ok();
                    let read = s.try_clone().map_err(|e| {
                        std::io::Error::new(e.kind(), format!("control channel clone error: {e}"))
                    })?;
                    // --- challenge-response handshake ---
                    // After connecting, the server sends a nonce.  We must echo it back before
                    // we can issue commands.  This proves we are a proper client that can read.
                    let mut reader = BufReader::new(read);
                    s.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
                    let mut challenge_line = String::new();
                    if reader.read_line(&mut challenge_line)? == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "control channel closed before handshake",
                        ));
                    }
                    // Parse the challenge: {"challenge":"<hex>"}
                    let nonce = serde_json::from_str::<Value>(challenge_line.trim())
                        .ok()
                        .and_then(|v| v.get("challenge").and_then(Value::as_str).map(str::to_string))
                        .ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "no challenge received from control server",
                            )
                        })?;
                    // Send the token back using the JSON form for forward compatibility.
                    let token_line = format!("{{\"token\":\"{nonce}\"}}\n");
                    s.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
                    s.write_all(token_line.as_bytes())?;
                    s.flush()?;
                    // Restore the longer read timeout for normal operation.
                    s.set_read_timeout(Some(Duration::from_secs(90))).ok();
                    self.conn = Some(Connection { reader, writer: s });
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn roundtrip(&mut self, line: &str) -> std::io::Result<String> {
        if self.conn.is_none() {
            self.reconnect()?;
        }
        let Some(conn) = self.conn.as_mut() else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotConnected, "not connected"));
        };
        conn.writer.write_all(line.as_bytes())?;
        conn.writer.write_all(b"\n")?;
        conn.writer.flush()?;
        let mut reply = String::new();
        if conn.reader.read_line(&mut reply)? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "control channel closed"));
        }
        Ok(reply)
    }
}

impl Backend for Remote {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method, "params": params}).to_string();
        // One retry with a fresh connection (the app may have restarted).
        let reply = match self.roundtrip(&line) {
            Ok(r) => r,
            Err(_) => {
                self.conn = None;
                self.roundtrip(&line).map_err(|e| {
                    self.conn = None;
                    format!("DesignCraft app at {} is not reachable: {e}", self.addr)
                })?
            }
        };
        let v: Value = serde_json::from_str(reply.trim()).map_err(|e| format!("bad reply from app: {e}"))?;
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(v.get("result").cloned().unwrap_or(Value::Null))
        } else {
            Err(v.get("error").and_then(Value::as_str).unwrap_or("unknown error").to_string())
        }
    }

    fn has_ui(&self) -> bool {
        true
    }

    fn describe(&self) -> String {
        format!("connected to the DesignCraft app at {}", self.addr)
    }
}
