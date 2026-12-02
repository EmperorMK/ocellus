use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::util::{base64_encode, sha1, Rng64};

#[allow(dead_code)]
pub fn http_get_local(port: u16, path: &str, timeout: Duration) -> Result<String, String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write http request: {e}"))?;

    let mut raw = Vec::with_capacity(1024);
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read http response: {e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Err("malformed HTTP response".to_string());
    };
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(format!("browser endpoint answered: {status_line}"));
    }
    Ok(body.to_string())
}

pub struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    rng: Rng64,
}

#[derive(Debug)]
pub enum WsError {
    Timeout,
    Closed,
    Io(String),
}

impl WsClient {
    pub fn connect(ws_url: &str, timeout: Duration) -> Result<Self, String> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("unsupported websocket URL: {ws_url}"))?;
        let (host_port, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = host_port
            .rsplit_once(':')
            .ok_or_else(|| format!("missing port in {ws_url}"))?;
        let port_num: u16 = port.parse().map_err(|e| format!("invalid port: {e}"))?;
        let ip: std::net::IpAddr = if host == "localhost" {
            [127, 0, 0, 1].into()
        } else {
            host.parse().map_err(|e| format!("invalid host {host}: {e}"))?
        };
        let addr = SocketAddr::new(ip, port_num);
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("connect {ws_url}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        let mut rng = Rng64::from_time();
        let mut nonce = [0u8; 16];
        for chunk in nonce.chunks_mut(8) {
            let v = rng.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
        let key = base64_encode(&nonce);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("websocket handshake write: {e}"))?;

        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
            let n = stream
                .read(&mut tmp)
                .map_err(|e| format!("websocket handshake read: {e}"))?;
            if n == 0 {
                return Err("websocket handshake closed prematurely".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 64 * 1024 {
                return Err("websocket handshake headers too large".to_string());
            }
        };

        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let first_line = headers.lines().next().unwrap_or("");
        if !first_line.contains("101") {
            return Err(format!("websocket upgrade rejected: {first_line}"));
        }
        let expected_accept = base64_encode(&sha1(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        let accept_ok = headers.lines().any(|line| {
            if let Some((k, v)) = line.split_once(':') {
                k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
            } else {
                false
            }
        });
        if !accept_ok {
            return Err("websocket Sec-WebSocket-Accept mismatch".to_string());
        }

        buf.drain(..header_end + 4);
        Ok(Self { stream, buf, rng })
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let len = payload.len();
        let mut frame = Vec::with_capacity(len + 14);
        frame.push(0x80 | (opcode & 0x0F));
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = (self.rng.next_u64() as u32).to_be_bytes();
        frame.extend_from_slice(&mask);
        let start = frame.len();
        frame.extend_from_slice(payload);
        for (i, b) in frame[start..].iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("websocket write: {e}"))
    }

    pub fn recv_text(&mut self, timeout: Duration) -> Result<String, WsError> {
        let deadline = Instant::now() + timeout;
        let mut message = Vec::new();
        let mut in_fragment = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && !self.has_complete_frame() {
                return Err(WsError::Timeout);
            }
            let (fin, opcode, payload) = self.read_frame(remaining.max(Duration::from_millis(1)))?;
            match opcode {
                0x8 => {
                    let _ = self.send_frame(0x8, &[]);
                    return Err(WsError::Closed);
                }
                0x9 => {
                    let _ = self.send_frame(0xA, &payload);
                }
                0xA => {}
                0x1 | 0x2 => {
                    if !in_fragment {
                        message.clear();
                    }
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message)
                            .map_err(|e| WsError::Io(format!("invalid utf8 frame: {e}")));
                    }
                    in_fragment = true;
                }
                0x0 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message)
                            .map_err(|e| WsError::Io(format!("invalid utf8 frame: {e}")));
                    }
                }
                _ => {}
            }
        }
    }

    fn has_complete_frame(&self) -> bool {
        self.parse_frame_len().is_some()
    }

    fn parse_frame_len(&self) -> Option<(usize, usize, bool, u8, Option<[u8; 4]>)> {
        if self.buf.len() < 2 {
            return None;
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0F;
        let masked = (b1 & 0x80) != 0;
        let mut idx = 2usize;
        let mut len = (b1 & 0x7F) as usize;
        if len == 126 {
            if self.buf.len() < idx + 2 {
                return None;
            }
            len = u16::from_be_bytes([self.buf[idx], self.buf[idx + 1]]) as usize;
            idx += 2;
        } else if len == 127 {
            if self.buf.len() < idx + 8 {
                return None;
            }
            len = u64::from_be_bytes([
                self.buf[idx],
                self.buf[idx + 1],
                self.buf[idx + 2],
                self.buf[idx + 3],
                self.buf[idx + 4],
                self.buf[idx + 5],
                self.buf[idx + 6],
                self.buf[idx + 7],
            ]) as usize;
            idx += 8;
        }
        let mask = if masked {
            if self.buf.len() < idx + 4 {
                return None;
            }
            let m = [
                self.buf[idx],
                self.buf[idx + 1],
                self.buf[idx + 2],
                self.buf[idx + 3],
            ];
            idx += 4;
            Some(m)
        } else {
            None
        };
        if self.buf.len() < idx + len {
            return None;
        }
        Some((idx, len, fin, opcode, mask))
    }

    fn read_frame(&mut self, timeout: Duration) -> Result<(bool, u8, Vec<u8>), WsError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some((hdr_len, payload_len, fin, opcode, mask)) = self.parse_frame_len() {
                let mut payload = self.buf[hdr_len..hdr_len + payload_len].to_vec();
                self.buf.drain(..hdr_len + payload_len);
                if let Some(m) = mask {
                    for (i, b) in payload.iter_mut().enumerate() {
                        *b ^= m[i & 3];
                    }
                }
                return Ok((fin, opcode, payload));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(WsError::Timeout);
            }
            let _ = self.stream.set_read_timeout(Some(rem));
            let mut tmp = [0u8; 8192];
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err(WsError::Closed),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut =>
                {
                    return Err(WsError::Timeout);
                }
                Err(e) => return Err(WsError::Io(e.to_string())),
            }
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
