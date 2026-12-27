//! Zero-dependency HTTP/1.1 server and client built on `std::net`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::json::JsonValue;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn json(status: u16, value: &JsonValue) -> Self {
        let body = value.to_compact_string().into_bytes();
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

pub struct ServerHandle {
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl ServerHandle {
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start a multithreaded HTTP/1.1 server on `bind_addr` in a background thread.
pub fn spawn_server<F>(bind_addr: &str, handler: F) -> std::io::Result<ServerHandle>
where
    F: Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind(bind_addr)?;
    let addr = listener.local_addr()?;
    let handler = Arc::new(handler);
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);

    thread::spawn(move || {
        for stream_res in listener.incoming() {
            if shutdown_loop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream_res else {
                continue;
            };
            let h = Arc::clone(&handler);
            thread::spawn(move || {
                let _ = handle_connection(stream, &*h);
            });
        }
    });

    Ok(ServerHandle { addr, shutdown })
}

/// Run a blocking HTTP/1.1 server on `bind_addr`.
pub fn serve_blocking<F>(bind_addr: &str, handler: F) -> std::io::Result<()>
where
    F: Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind(bind_addr)?;
    let handler = Arc::new(handler);
    for stream_res in listener.incoming() {
        let Ok(stream) = stream_res else {
            continue;
        };
        let h = Arc::clone(&handler);
        thread::spawn(move || {
            let _ = handle_connection(stream, &*h);
        });
    }
    Ok(())
}

fn handle_connection<F>(mut stream: TcpStream, handler: &F) -> std::io::Result<()>
where
    F: Fn(&HttpRequest) -> HttpResponse,
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = match read_http_request(&stream) {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(()),
        Err(status) => {
            let resp = HttpResponse::json(
                status,
                &JsonValue::obj(vec![("detail", JsonValue::String(reason_phrase(status).to_string()))]),
            );
            return write_http_response(&mut stream, &resp);
        }
    };

    let resp = handler(&req);
    write_http_response(&mut stream, &resp)
}

fn read_http_request(stream: &TcpStream) -> Result<Option<HttpRequest>, u16> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    match reader.read_line(&mut request_line) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(_) => return Err(400),
    }
    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let method = parts.next().ok_or(400u16)?.to_string();
    let raw_target = parts.next().ok_or(400u16)?;
    let path = raw_target.split('?').next().unwrap_or(raw_target).to_string();

    let mut headers = HashMap::new();
    let mut total_header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|_| 400u16)?;
        if n == 0 {
            break;
        }
        total_header_bytes += n;
        if total_header_bytes > MAX_HEADER_BYTES {
            return Err(413);
        }
        let line_trimmed = line.trim_end_matches(['\r', '\n']);
        if line_trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = line_trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let body = read_body(&mut reader, &headers)?;
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn read_body<R: BufRead>(reader: &mut R, headers: &HashMap<String, String>) -> Result<Vec<u8>, u16> {
    if let Some(te) = headers.get("transfer-encoding") {
        if te.to_ascii_lowercase().contains("chunked") {
            return read_chunked_body(reader);
        }
    }
    if let Some(cl) = headers.get("content-length") {
        let len: usize = cl.trim().parse().map_err(|_| 400u16)?;
        if len > MAX_BODY_BYTES {
            return Err(413);
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).map_err(|_| 400u16)?;
        return Ok(buf);
    }
    Ok(Vec::new())
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, u16> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line).map_err(|_| 400u16)?;
        let hex = size_line.trim().split(';').next().unwrap_or("");
        let chunk_size = usize::from_str_radix(hex, 16).map_err(|_| 400u16)?;
        if chunk_size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        if out.len() + chunk_size > MAX_BODY_BYTES {
            return Err(413);
        }
        let mut chunk = vec![0u8; chunk_size];
        reader.read_exact(&mut chunk).map_err(|_| 400u16)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|_| 400u16)?;
    }
    Ok(out)
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        reason_phrase(resp.status),
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        head.push_str(&format!("{}: {}\r\n", k, v));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()
}

#[derive(Debug)]
pub enum ClientError {
    InvalidUrl(String),
    Timeout(String),
    Connect(String),
    Io(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::InvalidUrl(m) => write!(f, "Invalid URL: {}", m),
            ClientError::Timeout(m) => write!(f, "Timed out: {}", m),
            ClientError::Connect(m) => write!(f, "ConnectError: {}", m),
            ClientError::Io(m) => write!(f, "IO error: {}", m),
        }
    }
}

pub fn http_request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<HttpResponse, ClientError> {
    let stripped = url
        .strip_prefix("http://")
        .ok_or_else(|| ClientError::InvalidUrl(format!("Only http:// URLs are supported (got '{}')", url)))?;

    let (host_port, path) = match stripped.find('/') {
        Some(idx) => (&stripped[..idx], &stripped[idx..]),
        None => (stripped, "/"),
    };

    let addr_str = if host_port.contains(':') {
        host_port.to_string()
    } else {
        format!("{}:80", host_port)
    };

    let sock_addr = addr_str
        .to_socket_addrs()
        .map_err(|e| ClientError::Connect(e.to_string()))?
        .next()
        .ok_or_else(|| ClientError::Connect("Could not resolve host".to_string()))?;

    let mut stream = TcpStream::connect_timeout(&sock_addr, timeout).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            ClientError::Timeout(e.to_string())
        } else {
            ClientError::Connect(e.to_string())
        }
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req_head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        method,
        path,
        host_port,
        body.len()
    );
    for (k, v) in headers {
        req_head.push_str(&format!("{}: {}\r\n", k, v));
    }
    req_head.push_str("\r\n");

    stream
        .write_all(req_head.as_bytes())
        .map_err(|e| map_io_err(e))?;
    if !body.is_empty() {
        stream.write_all(body).map_err(|e| map_io_err(e))?;
    }
    stream.flush().map_err(|e| map_io_err(e))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).map_err(|e| map_io_err(e))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ClientError::Io(format!("Invalid HTTP status line: {}", status_line.trim())))?;

    let mut resp_headers_map = HashMap::new();
    let mut resp_headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| map_io_err(e))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            resp_headers.push((k.trim().to_string(), v.trim().to_string()));
            resp_headers_map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let resp_body = if resp_headers_map.contains_key("content-length")
        || resp_headers_map
            .get("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
    {
        read_body(&mut reader, &resp_headers_map)
            .map_err(|code| ClientError::Io(format!("Response body error ({})", code)))?
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).map_err(|e| map_io_err(e))?;
        buf
    };

    Ok(HttpResponse {
        status,
        headers: resp_headers,
        body: resp_body,
    })
}

fn map_io_err(e: std::io::Error) -> ClientError {
    if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock {
        ClientError::Timeout(e.to_string())
    } else {
        ClientError::Io(e.to_string())
    }
}
