//! A stand-in HTTP server for the adapter's tests.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One request as received.
#[derive(Debug, Clone, Default)]
pub(crate) struct Received {
    /// The request line and headers.
    pub head: String,
    /// The body.
    pub body: String,
}

/// A running server and what it has been asked.
pub(crate) struct Server {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    seen: Arc<Mutex<Vec<Received>>>,
}

impl Server {
    /// Every request so far, oldest first.
    pub fn requests(&self) -> Vec<Received> {
        self.seen.lock().unwrap().clone()
    }
}

/// Answer every request with what `reply` returns for it: a status, extra
/// header lines (each ending in CRLF), and a JSON body.
pub(crate) async fn serve(
    reply: impl Fn(&Received) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let request = receive(&mut sock).await;
            log.lock().unwrap().push(request.clone());
            let (status, headers, body) = reply(&request);
            let text = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{headers}\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(text.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    Server { url, seen }
}

/// Read the head, then exactly Content-Length more bytes.
async fn receive(sock: &mut tokio::net::TcpStream) -> Received {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.unwrap_or(0);
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let len = text[..end]
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return Received {
                    head: text[..end].to_owned(),
                    body: text[end + 4..end + 4 + len].to_owned(),
                };
            }
        }
        if n == 0 {
            return Received::default();
        }
    }
}
