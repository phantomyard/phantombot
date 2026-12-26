//! Loopback-only OpenAI-compatible fixture for memory contracts.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct MockEmbed {
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl MockEmbed {
    pub fn start(home: &Path) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        std::fs::write(
            home.join("mock-port"),
            listener.local_addr()?.port().to_string(),
        )?;
        let (stop, stopped) = mpsc::channel();
        let worker = thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(Duration::from_millis(5))
            {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let _ = respond(socket);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for MockEmbed {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn respond(mut socket: TcpStream) -> io::Result<()> {
    // Windows and macOS hand the listener's non-blocking mode on to the
    // accepted socket; a request that arrives a moment later was then dropped.
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(&mut socket).take(64 * 1024);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header == "\r\n" {
            break;
        }
        if let Some((_, value)) = header
            .split_once(':')
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        {
            length = value
                .trim()
                .parse::<usize>()
                .unwrap_or_default()
                .min(64 * 1024);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut request = request.split_whitespace();
    let (status, response) = match (request.next(), request.next()) {
        (Some("POST"), Some("/v1/embeddings")) => {
            let input: Value = serde_json::from_slice(&body)?;
            let digest = Sha256::digest(input["input"].as_str().unwrap_or_default());
            let embedding: Vec<_> = digest[..8]
                .iter()
                .map(|&byte| (f64::from(byte) - 128.0) / 128.0)
                .collect();
            ("200 OK", json!({"data": [{"embedding": embedding}]}))
        }
        (Some("POST"), Some("/fail/v1/embeddings")) => (
            "500 Internal Server Error",
            json!({"error": {"message": "mock embedder refused"}}),
        ),
        (Some("POST"), _) => ("404 Not Found", Value::Null),
        _ => ("405 Method Not Allowed", Value::Null),
    };
    let body = response.to_string();
    write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_a_request_that_arrives_after_the_connection() {
        let home = crate::temp_home("mock-embed-late");
        let mock = MockEmbed::start(&home).unwrap();
        let port = std::fs::read_to_string(home.join("mock-port")).unwrap();
        let mut socket = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let request = "POST /fail/v1/embeddings HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        socket.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.contains("mock embedder refused"), "{response}");
        drop(mock);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn serves_embeddings_and_the_recorded_failure() {
        let home = crate::temp_home("mock-embed");
        let mock = MockEmbed::start(&home).unwrap();
        let port = std::fs::read_to_string(home.join("mock-port")).unwrap();
        let post = |path| {
            let mut socket = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let body = r#"{"input":"abc"}"#;
            write!(
                socket,
                "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            response
        };
        let success = post("/v1/embeddings");
        assert!(success.starts_with("HTTP/1.1 200 OK"));
        let (_, body) = success.split_once("\r\n\r\n").unwrap();
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            payload["data"][0]["embedding"],
            json!([
                0.453125, -0.0625, -0.828125, 0.4921875, 0.1171875, -0.9921875, 0.6171875, 0.828125
            ])
        );
        let failure = post("/fail/v1/embeddings");
        assert!(failure.starts_with("HTTP/1.1 500 Internal Server Error"));
        assert!(failure.contains("mock embedder refused"));
        drop(mock);
        std::fs::remove_dir_all(home).unwrap();
    }
}
