//! A fake tailscaled, which answers whois on a unix socket as the real one does. It knows
//! 127.0.0.1 and nobody else.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub struct Tailscaled {
    answer: Arc<Mutex<(u16, String)>>,
}

impl Tailscaled {
    pub fn start(socket: &Path) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        let answer = Arc::new(Mutex::new((404, String::new())));
        let answers = Arc::clone(&answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    request.push(byte[0]);
                }
                let known = request.starts_with(b"GET /localapi/v0/whois?addr=127.0.0.1 ");
                let (status, body) = match known {
                    true => answers.lock().unwrap().clone(),
                    false => (404, "no match for IP:port".to_owned()),
                };
                let reply =
                    format!("HTTP/1.0 {status} X\r\nContent-Type: application/json\r\n\r\n{body}");
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let tailscaled = Self { answer };
        tailscaled.knows("laptop", &["tag:fleet"], &[]);
        tailscaled
    }

    /// 127.0.0.1 is the tagged node `name` from now on, seen at `endpoints`.
    pub fn knows(&self, name: &str, tags: &[&str], endpoints: &[&str]) {
        let body = serde_json::json!({
            "Node": {
                "ID": 1,
                "Name": format!("{name}.tail0000.ts.net."),
                "Tags": tags,
                "Endpoints": endpoints,
            },
            "UserProfile": {"ID": 2, "LoginName": "tagged-devices"},
        });
        self.answers(200, &body.to_string());
    }

    pub fn answers(&self, status: u16, body: &str) {
        *self.answer.lock().unwrap() = (status, body.to_owned());
    }
}
