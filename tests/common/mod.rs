#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub content_type: Option<String>,
    pub body: String,
}

pub struct MockServer {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub delay: Option<Duration>,
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> RecordedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut content_type = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_string());
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    RecordedRequest {
        method,
        path,
        content_type,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

async fn respond(mut stream: tokio::net::TcpStream, response: RawResponse) {
    let mut out = format!("HTTP/1.1 {} TEST\r\n", response.status);
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        response.body.len()
    ));
    out.push_str(&response.body);
    stream.write_all(out.as_bytes()).await.unwrap();
    stream.shutdown().await.ok();
}

async fn start_mock_raw<F>(bind: &str, handler: F) -> MockServer
where
    F: Fn(&RecordedRequest) -> RawResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind(bind).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = requests.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let requests = requests_clone.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut stream = stream;
                let request = read_http_request(&mut stream).await;
                requests.lock().unwrap().push(request.clone());
                let response = handler(&request);
                if let Some(delay) = response.delay {
                    tokio::time::sleep(delay).await;
                }
                respond(stream, response).await;
            });
        }
    });
    MockServer { port, requests }
}

pub async fn start_mock<F>(handler: F) -> MockServer
where
    F: Fn(&RecordedRequest) -> (u16, String, Option<Duration>) + Send + Sync + 'static,
{
    start_mock_raw("127.0.0.1:0", move |request| {
        let (status, body, delay) = handler(request);
        RawResponse {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body,
            delay,
        }
    })
    .await
}

pub async fn start_mock_headers<F>(handler: F) -> MockServer
where
    F: Fn(&RecordedRequest) -> RawResponse + Send + Sync + 'static,
{
    start_mock_raw("127.0.0.1:0", handler).await
}

pub async fn start_mock_on<F>(bind: &str, handler: F) -> MockServer
where
    F: Fn(&RecordedRequest) -> RawResponse + Send + Sync + 'static,
{
    start_mock_raw(bind, handler).await
}
