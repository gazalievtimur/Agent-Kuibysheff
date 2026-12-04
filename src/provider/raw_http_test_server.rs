//! Minimal raw TCP HTTP server for tests that need a misbehaving peer (hung or truncated
//! responses), which wiremock cannot produce.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the server does after writing its canned bytes.
#[derive(Clone, Copy)]
pub(crate) enum After {
    /// Keep the connection open without sending anything more.
    Hold,
    /// Close the connection.
    Close,
}

/// Starts a server that reads each request, writes `response` verbatim (possibly nothing), and
/// then applies `after`. Returns the base URL (`http://127.0.0.1:PORT`).
pub(crate) async fn spawn(response: Vec<u8>, after: After) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let response = response.clone();
            tokio::spawn(async move {
                serve(stream, response, after).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn serve(mut stream: TcpStream, response: Vec<u8>, after: After) {
    read_request(&mut stream).await;
    if !response.is_empty() {
        let _ = stream.write_all(&response).await;
        let _ = stream.flush().await;
    }
    match after {
        After::Hold => tokio::time::sleep(Duration::from_secs(60)).await,
        After::Close => drop(stream),
    }
}

/// Reads one request (headers plus `Content-Length` body) so closing does not reset the socket.
async fn read_request(stream: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let content_length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if buf.len() >= header_end + 4 + content_length {
            return;
        }
    }
}
