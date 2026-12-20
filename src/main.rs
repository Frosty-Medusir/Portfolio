use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const ONLINE_WINDOW_SECONDS: u64 = 120;

struct VisitorState {
    visits: BTreeSet<String>,
    active: BTreeMap<String, u64>,
    state_path: PathBuf,
}

impl VisitorState {
    fn load(state_path: PathBuf) -> Self {
        let mut visits = BTreeSet::new();
        let mut active = BTreeMap::new();
        let mut in_active = false;

        if let Ok(contents) = fs::read_to_string(&state_path) {
            for line in contents.lines() {
                match line {
                    "[visits]" => in_active = false,
                    "[active]" => in_active = true,
                    "" => {}
                    value if in_active => {
                        if let Some((id, timestamp)) = value.rsplit_once(' ') {
                            if let Ok(timestamp) = timestamp.parse::<u64>() {
                                active.insert(id.to_owned(), timestamp);
                            }
                        }
                    }
                    value => {
                        visits.insert(value.to_owned());
                    }
                }
            }
        }

        Self { visits, active, state_path }
    }

    fn save(&self) {
        if let Some(parent) = self.state_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut output = String::from("[visits]\n");
        for visit_id in &self.visits {
            output.push_str(visit_id);
            output.push('\n');
        }
        output.push_str("[active]\n");
        for (visitor_id, timestamp) in &self.active {
            output.push_str(&format!("{visitor_id} {timestamp}\n"));
        }
        let _ = fs::write(&self.state_path, output);
    }

    fn heartbeat(&mut self, visitor_id: String, visit_id: String) -> (usize, usize) {
        let now = unix_now();
        self.visits.insert(visit_id);
        self.active.insert(visitor_id, now);
        self.active.retain(|_, seen| now.saturating_sub(*seen) < ONLINE_WINDOW_SECONDS);
        self.save();
        (self.visits.len(), self.active.len())
    }

    fn counts(&mut self) -> (usize, usize) {
        let now = unix_now();
        self.active.retain(|_, seen| now.saturating_sub(*seen) < ONLINE_WINDOW_SECONDS);
        (self.visits.len(), self.active.len())
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn valid_uuid(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(parts.iter()).all(|(length, part)| {
            part.len() == *length
                && part.chars().all(|character| character.is_ascii_hexdigit())
        })
}

fn json_string(body: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let rest = &body[body.find(&needle)? + needle.len()..];
    let rest = rest[rest.find(':')? + 1..].trim_start();
    let end = rest[1..].find('"')?;
    rest.starts_with('"').then(|| rest[1..end + 1].to_owned())
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    }
}

fn send_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(headers.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 2048];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > 65536 {
            return None;
        }
        if let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = header_end + 4;
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= header_end + length {
                let body = buffer[header_end..header_end + length].to_vec();
                let head = String::from_utf8(buffer[..header_end].to_vec()).ok()?;
                let mut lines = head.lines();
                let request = lines.next()?.split_whitespace().collect::<Vec<_>>();
                if request.len() < 2 {
                    return None;
                }
                return Some((request[0].to_owned(), request[1].to_owned(), body));
            }
        }
    }
    None
}

fn handle_connection(
    mut stream: TcpStream,
    root: &Path,
    visitor_state: &Arc<Mutex<VisitorState>>,
) {
    let Some((method, target, body)) = read_request(&mut stream) else {
        send_response(&mut stream, "400 Bad Request", "text/plain; charset=utf-8", b"Bad Request");
        return;
    };
    let path = target.split('?').next().unwrap_or("/");

    match (method.as_str(), path) {
        ("GET" | "HEAD", "/api/status") => {
            let mut state = visitor_state.lock().unwrap();
            let (visits, here_now) = state.counts();
            let body = format!("{{\"ok\":true,\"visits\":{visits},\"hereNow\":{here_now}}}");
            send_response(&mut stream, "200 OK", "application/json", body.as_bytes());
        }
        ("POST", "/api/heartbeat") => {
            let body = String::from_utf8(body).unwrap_or_default();
            let Some(visitor_id) = json_string(&body, "visitorId") else {
                send_response(&mut stream, "400 Bad Request", "application/json", br#"{"error":"Invalid visitor ID"}"#);
                return;
            };
            let Some(visit_id) = json_string(&body, "visitId") else {
                send_response(&mut stream, "400 Bad Request", "application/json", br#"{"error":"Invalid visit ID"}"#);
                return;
            };
            if !valid_uuid(&visitor_id) || !valid_uuid(&visit_id) {
                send_response(&mut stream, "400 Bad Request", "application/json", br#"{"error":"Valid IDs are required"}"#);
                return;
            }
            let mut state = visitor_state.lock().unwrap();
            let (visits, here_now) = state.heartbeat(visitor_id, visit_id);
            let body = format!("{{\"visits\":{visits},\"hereNow\":{here_now}}}");
            send_response(&mut stream, "200 OK", "application/json", body.as_bytes());
        }
        ("GET" | "HEAD", _) => {
            let relative = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
            let safe = Path::new(relative)
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
            let candidate = root.join(relative);
            let contents = if safe { fs::read(&candidate).ok() } else { None };
            match contents {
                Some(contents) => send_response(
                    &mut stream,
                    "200 OK",
                    content_type(&candidate),
                    if method == "HEAD" { b"" } else { &contents },
                ),
                None => send_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    b"Not Found",
                ),
            }
        }
        _ => send_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", b"Not Found"),
    }
}

fn main() -> std::io::Result<()> {
    let root = env::current_dir()?;
    let port = env::var("PORT").ok().and_then(|value| value.parse().ok()).unwrap_or(4173);
    let state_path = env::var("VISITOR_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join(".portfolio-data"))
        .join("visitors.txt");
    let visitor_state = Arc::new(Mutex::new(VisitorState::load(state_path)));
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    println!("Rust portfolio server listening on http://0.0.0.0:{port}");

    for connection in listener.incoming().flatten() {
        let root = root.clone();
        let state = Arc::clone(&visitor_state);
        std::thread::spawn(move || handle_connection(connection, &root, &state));
    }
    Ok(())
}
