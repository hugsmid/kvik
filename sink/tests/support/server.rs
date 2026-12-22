//! A fake bucket served over HTTP/1.1 on the loopback interface, for the tests of this crate and of the tool.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use kvik_sink::fake::FakeBucket;
use kvik_sink::transport::{Method, Request, Transport};

/// What the server does with a connection.
#[derive(Clone, Copy)]
pub enum Mode {
    /// Serve every request.
    Serve,
    /// Serve, sending `GET` bodies chunked, with no `Content-Length`.
    Chunked,
    /// Read the request, then never answer.
    Silent,
}

/// Serves `bucket` on 127.0.0.1 until the process ends; returns the port.
pub fn serve(bucket: FakeBucket, mode: Mode) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let bucket = bucket.clone();
            std::thread::spawn(move || {
                let _ = connection(stream, &bucket, mode);
            });
        }
    });
    port
}

fn connection(stream: TcpStream, bucket: &FakeBucket, mode: Mode) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Ok(());
        };
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            reader.read_line(&mut h)?;
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            let (k, v) = h.split_once(':').unwrap();
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        if let Mode::Silent = mode {
            std::thread::sleep(Duration::from_secs(30));
            return Ok(());
        }
        let method = match method {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            "PUT" => Method::Put,
            _ => return Ok(()),
        };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let query = query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (decode(k), decode(v))
            })
            .collect();
        let request = request(method, path, query, headers, body);
        let response = bucket.send(&request).unwrap();
        let chunked = matches!(mode, Mode::Chunked) && method == Method::Get;
        let mut head = format!("HTTP/1.1 {} X\r\n", response.status);
        let mut has_length = false;
        for (k, v) in &response.headers {
            if chunked && k == "content-length" {
                continue;
            }
            has_length |= k == "content-length";
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if chunked {
            head.push_str("transfer-encoding: chunked\r\n");
        } else if !has_length {
            head.push_str(&format!("content-length: {}\r\n", response.body.len()));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        if chunked {
            for part in response.body.chunks(3) {
                stream.write_all(format!("{:x}\r\n", part.len()).as_bytes())?;
                stream.write_all(part)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")?;
        } else if method != Method::Head {
            stream.write_all(&response.body)?;
        }
        stream.flush()?;
    }
}

fn request(
    method: Method,
    path: &str,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Request {
    let body = (method == Method::Put).then(|| Arc::from(body));
    Request::new(method, "http://loopback", path, query, headers, body)
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}
