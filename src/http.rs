use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server, StatusCode};

use crate::scan::{disk_space, list_dir, pile_matches, pile_page};
use crate::trash::TrashStore;
use crate::{now_secs, scan_path, PileId, PILES};

const HTML: &str = include_str!("../assets/index.html");
const FONT_400: &[u8] = include_bytes!("../assets/fonts/jakarta-400.ttf");
const FONT_600: &[u8] = include_bytes!("../assets/fonts/jakarta-600.ttf");
const FONT_700: &[u8] = include_bytes!("../assets/fonts/jakarta-700.ttf");

struct App {
    root: PathBuf,
    trash: TrashStore,
    scanning: bool,
    scan_gen: u64,
    scan: Option<crate::Scan>,
    scan_error: Option<String>,
    disk_total: Option<u64>,
    disk_avail: Option<u64>,
}

pub struct Kept {
    app: Arc<Mutex<App>>,
    /// Set on the phone. Loopback is shared by every app, so the page
    /// has to prove it belongs to this launch.
    token: Option<String>,
}

pub struct Running {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Block until the process is stopped. The listener stays up for the life of the app.
    pub fn block(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Kept {
    pub fn new(root: PathBuf, trash_dir: PathBuf) -> Self {
        Self::with_gate(root, trash_dir, None)
    }

    pub fn with_gate(root: PathBuf, trash_dir: PathBuf, token: Option<String>) -> Self {
        let root = root.canonicalize().unwrap_or(root);
        let kept = Self {
            app: Arc::new(Mutex::new(App {
                root,
                trash: TrashStore::open(trash_dir),
                scanning: false,
                scan_gen: 0,
                scan: None,
                scan_error: None,
                disk_total: None,
                disk_avail: None,
            })),
            token: token.filter(|value| !value.is_empty()),
        };
        kept.spawn_scan();
        kept
    }

    pub fn root(&self) -> PathBuf {
        self.app.lock().expect("app").root.clone()
    }

    pub fn serve_on(self, addr: &str) -> Result<Running, Box<dyn std::error::Error + Send + Sync>> {
        let server = Server::http(addr)?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|socket| socket.port())
            .ok_or("Kept only listens on an IP address.")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = thread::spawn(move || loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            match server.recv_timeout(Duration::from_millis(200)) {
                Ok(Some(request)) => handle(&self, request),
                Ok(None) => continue,
                Err(_) => break,
            }
        });
        Ok(Running {
            port,
            stop,
            thread: Some(thread),
        })
    }

    fn spawn_scan(&self) {
        let (gen, root, skip) = {
            let mut app = self.app.lock().expect("app");
            app.scan_gen += 1;
            app.scanning = true;
            app.scan_error = None;
            (app.scan_gen, app.root.clone(), app.trash.dir.clone())
        };
        let shared = Arc::clone(&self.app);
        thread::spawn(move || {
            let disk = disk_space(&root);
            let outcome = if root.is_dir() {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_path(&root, &skip)))
            } else {
                Err(Box::new("not a directory") as Box<dyn std::any::Any + Send>)
            };
            let mut app = shared.lock().expect("app");
            if app.scan_gen != gen {
                return;
            }
            app.scanning = false;
            if let Some(disk) = disk {
                app.disk_total = Some(disk.total);
                app.disk_avail = Some(disk.avail);
            }
            match outcome {
                Ok(scan) => {
                    app.scan = Some(scan);
                    app.scan_error = None;
                }
                Err(_) => {
                    app.scan = None;
                    app.scan_error = Some("That folder can't be read.".to_string());
                }
            }
        });
    }
}

fn handle(kept: &Kept, mut request: Request) {
    let method = request.method().as_str().to_string();
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let path = path.to_string();
    let query = query.to_string();
    let expected = kept.token.as_deref();
    if !allowed(&request, &query, expected) {
        if path.starts_with("/api/") {
            respond(
                request,
                403,
                "application/json; charset=utf-8",
                br#"{"error":"Open this page from the Kept app."}"#,
                None,
            );
        } else {
            respond(
                request,
                403,
                "text/html; charset=utf-8",
                b"<!DOCTYPE html><meta charset=\"utf-8\"><title>Kept</title><p>Open this page from the Kept app.</p>",
                None,
            );
        }
        return;
    }
    // Plant the cookie on the first page load so fonts and fetch() can
    // follow without putting the token in every address.
    let cookie = expected
        .filter(|value| query_param(&query, "token").is_some_and(|got| tokens_match(&got, value)));
    let outcome = dispatch(kept, &method, &path, &query, &mut request);
    match outcome {
        Ok(Done::Html) => respond(
            request,
            200,
            "text/html; charset=utf-8",
            HTML.as_bytes(),
            cookie,
        ),
        Ok(Done::Font(bytes)) => respond(request, 200, "font/ttf", bytes, cookie),
        Ok(Done::Json(code, value)) => {
            let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
            respond(
                request,
                code,
                "application/json; charset=utf-8",
                &bytes,
                cookie,
            );
        }
        Err(error) => {
            let bytes = serde_json::to_vec(&json!({ "error": error })).unwrap_or_default();
            respond(
                request,
                400,
                "application/json; charset=utf-8",
                &bytes,
                cookie,
            );
        }
    }
}

fn allowed(request: &Request, query: &str, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    if query_param(query, "token").is_some_and(|got| tokens_match(&got, expected)) {
        return true;
    }
    if header_matches(request, "X-Kept-Token", expected) {
        return true;
    }
    cookie_matches(request, expected)
}

fn header_matches(request: &Request, name: &str, expected: &str) -> bool {
    request.headers().iter().any(|header| {
        let field: &str = header.field.as_str().as_ref();
        let value: &str = header.value.as_str().as_ref();
        field.eq_ignore_ascii_case(name) && tokens_match(value.trim(), expected)
    })
}

fn cookie_matches(request: &Request, expected: &str) -> bool {
    request.headers().iter().any(|header| {
        let field: &str = header.field.as_str().as_ref();
        if !field.eq_ignore_ascii_case("Cookie") {
            return false;
        }
        let value: &str = header.value.as_str().as_ref();
        value.split(';').any(|part| {
            let part = part.trim();
            let (name, value) = part.split_once('=').unwrap_or((part, ""));
            name == "kept" && tokens_match(value.trim(), expected)
        })
    })
}

fn tokens_match(got: &str, expected: &str) -> bool {
    let got = got.as_bytes();
    let expected = expected.as_bytes();
    if got.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in got.iter().zip(expected) {
        diff |= left ^ right;
    }
    diff == 0
}

enum Done {
    Html,
    Font(&'static [u8]),
    Json(u16, Value),
}

fn dispatch(
    kept: &Kept,
    method: &str,
    path: &str,
    query: &str,
    request: &mut Request,
) -> Result<Done, String> {
    match (method, path) {
        ("GET", "/") => Ok(Done::Html),
        ("GET", "/fonts/jakarta-400.ttf") => Ok(Done::Font(FONT_400)),
        ("GET", "/fonts/jakarta-600.ttf") => Ok(Done::Font(FONT_600)),
        ("GET", "/fonts/jakarta-700.ttf") => Ok(Done::Font(FONT_700)),
        ("GET", "/api/status") => Ok(Done::Json(200, status_json(kept))),
        ("GET", "/api/list") => {
            let requested = query_param(query, "path");
            Ok(Done::Json(200, list_json(kept, requested.as_deref())?))
        }
        ("GET", "/api/trash") => Ok(Done::Json(200, trash_json(kept))),
        ("POST", "/api/trash") => {
            let body = read_json(request)?;
            let paths = string_list(&body, "paths")?;
            Ok(Done::Json(200, do_trash(kept, &paths)))
        }
        ("POST", "/api/restore") => {
            let body = read_json(request)?;
            let ids = string_list(&body, "ids")?;
            Ok(Done::Json(200, do_restore(kept, &ids)))
        }
        ("POST", "/api/trash/delete") => {
            let body = read_json(request)?;
            let ids = string_list(&body, "ids")?;
            Ok(Done::Json(200, do_destroy(kept, &ids)))
        }
        ("POST", "/api/trash/empty") => {
            let _ = read_json(request)?;
            Ok(Done::Json(200, do_empty(kept)))
        }
        ("POST", "/api/rescan") => {
            let _ = read_json(request)?;
            kept.spawn_scan();
            Ok(Done::Json(200, json!({ "scanning": true })))
        }
        ("POST", "/api/root") => {
            let body = read_json(request)?;
            let path = body
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Choose a folder.".to_string())?;
            set_root(kept, path)?;
            Ok(Done::Json(
                200,
                json!({ "root": kept.root().display().to_string(), "scanning": true }),
            ))
        }
        ("GET", other) if other.starts_with("/api/pile/") => {
            let id = percent_decode(&other["/api/pile/".len()..]);
            Ok(Done::Json(200, pile_json(kept, &id)?))
        }
        _ => Ok(Done::Json(
            404,
            json!({ "error": "That page isn't in Kept." }),
        )),
    }
}

fn status_json(kept: &Kept) -> Value {
    let app = kept.app.lock().expect("app");
    let now = now_secs();
    let piles = PILES
        .iter()
        .map(|pile| {
            let (count, bytes) = app
                .scan
                .as_ref()
                .map(|scan| pile_matches(scan, *pile, now))
                .unwrap_or((0, 0));
            json!({
                "id": pile.as_str(),
                "title": pile.title(),
                "rule": pile.rule(),
                "count": count,
                "bytes": bytes,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "root": app.root.display().to_string(),
        "scanning": app.scanning,
        "error": app.scan_error,
        "elapsedMs": app.scan.as_ref().map(|s| s.elapsed_ms).unwrap_or(0),
        "fileCount": app.scan.as_ref().map(|s| s.file_count).unwrap_or(0),
        "dirErrors": app.scan.as_ref().map(|s| s.errors).unwrap_or(0),
        "totalBytes": app.scan.as_ref().map(|s| s.total_bytes).unwrap_or(0),
        "truncated": app.scan.as_ref().map(|s| s.truncated).unwrap_or(false),
        "diskTotal": app.disk_total,
        "diskAvail": app.disk_avail,
        "trashCount": app.trash.items().len(),
        "trashBytes": app.trash.bytes(),
        "piles": piles,
    })
}

fn pile_json(kept: &Kept, id: &str) -> Result<Value, String> {
    let pile = PileId::parse(id).ok_or_else(|| "Unknown cleanup rule.".to_string())?;
    let app = kept.app.lock().expect("app");
    let Some(scan) = app.scan.as_ref() else {
        return Ok(json!({
            "id": pile.as_str(),
            "title": pile.title(),
            "rule": pile.rule(),
            "order": pile.order(),
            "total": 0,
            "shown": 0,
            "bytes": 0,
            "files": [],
        }));
    };
    let page = pile_page(scan, pile, now_secs());
    let files = page
        .rows
        .iter()
        .map(|row| {
            json!({
                "path": row.path.display().to_string(),
                "name": row.name,
                "place": row.place,
                "bytes": row.bytes,
                "reason": row.reason,
                "isDir": row.is_dir,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "id": pile.as_str(),
        "title": pile.title(),
        "rule": pile.rule(),
        "order": pile.order(),
        "total": page.total,
        "shown": page.shown,
        "bytes": page.bytes,
        "files": files,
    }))
}

fn list_json(kept: &Kept, requested: Option<&str>) -> Result<Value, String> {
    let root = kept.app.lock().expect("app").root.clone();
    let path = match requested {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => root.clone(),
    };
    let listing = list_dir(&root, &path)?;
    let entries = listing
        .entries
        .iter()
        .map(|entry| {
            json!({
                "path": entry.path.display().to_string(),
                "name": entry.name,
                "bytes": entry.bytes,
                "reason": entry.reason,
                "isDir": entry.is_dir,
            })
        })
        .collect::<Vec<_>>();
    let crumbs = listing
        .crumbs
        .iter()
        .map(|crumb| json!({ "name": crumb.name, "path": crumb.path.display().to_string() }))
        .collect::<Vec<_>>();
    Ok(json!({
        "path": listing.path.display().to_string(),
        "truncated": listing.truncated,
        "entries": entries,
        "crumbs": crumbs,
    }))
}

fn trash_json(kept: &Kept) -> Value {
    let app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let items = app
        .trash
        .items()
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "name": item.name,
                "place": crate::place(&root, &item.original),
                "bytes": item.bytes,
                "isDir": item.is_dir,
            })
        })
        .collect::<Vec<_>>();
    json!({ "items": items, "bytes": app.trash.bytes() })
}

fn do_trash(kept: &Kept, paths: &[String]) -> Value {
    let mut app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let batch = app.trash.trash_paths(&root, paths);
    json!({
        "moved": batch.moved.iter().map(|item| json!({
            "id": item.id,
            "name": item.name,
            "bytes": item.bytes,
        })).collect::<Vec<_>>(),
        "errors": batch.errors,
    })
}

fn do_restore(kept: &Kept, ids: &[String]) -> Value {
    let mut app = kept.app.lock().expect("app");
    let batch = app.trash.restore(ids);
    json!({
        "restored": batch.moved.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
        "errors": batch.errors,
    })
}

fn do_destroy(kept: &Kept, ids: &[String]) -> Value {
    let mut app = kept.app.lock().expect("app");
    let (removed, errors) = app.trash.destroy(ids);
    json!({ "removed": removed, "errors": errors })
}

fn do_empty(kept: &Kept) -> Value {
    let mut app = kept.app.lock().expect("app");
    let (removed, errors) = app.trash.empty();
    json!({ "removed": removed, "errors": errors })
}

fn set_root(kept: &Kept, path: &str) -> Result<(), String> {
    let path = PathBuf::from(path);
    if !path.is_dir() {
        return Err("That folder can't be read.".into());
    }
    let path = path
        .canonicalize()
        .map_err(|_| "That folder can't be read.".to_string())?;
    {
        let mut app = kept.app.lock().expect("app");
        app.root = path;
        app.scan = None;
        app.scan_error = None;
    }
    kept.spawn_scan();
    Ok(())
}

fn read_json(request: &mut Request) -> Result<Value, String> {
    let len = request.body_length().unwrap_or(0);
    if len > 1_048_576 {
        return Err("That request is too large.".into());
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        request
            .as_reader()
            .read_exact(&mut buf)
            .map_err(|_| "Couldn't read the request.".to_string())?;
    }
    if buf.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&buf).map_err(|_| "That request wasn't valid JSON.".to_string())
}

fn string_list(value: &Value, key: &str) -> Result<Vec<String>, String> {
    let list = value
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| "Missing a list of files.".to_string())?;
    Ok(list
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(name) == key {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                16,
            ) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(request: Request, code: u16, content_type: &str, body: &[u8], cookie: Option<&str>) {
    let mut response = Response::from_data(body.to_vec())
        .with_status_code(StatusCode(code))
        .with_header(header("Content-Type", content_type))
        .with_header(header("Cache-Control", "no-store"));
    if let Some(token) = cookie {
        response = response.with_header(header(
            "Set-Cookie",
            &format!("kept={token}; HttpOnly; SameSite=Strict; Path=/"),
        ));
    }
    let _ = request.respond(response);
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("header")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;
    use serde_json::Value;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime};

    fn touch(path: &Path, bytes: u64, days: u64) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = File::create(path).unwrap();
        file.set_len(bytes).unwrap();
        let when = SystemTime::now() - Duration::from_secs(days * crate::DAY_SECS + 3600);
        file.set_modified(when).unwrap();
    }

    fn http(port: u16, method: &str, path: &str, body: Option<&[u8]>) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body = body.unwrap_or(b"");
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let (head, rest) = text.split_once("\r\n\r\n").expect("response headers");
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, rest.to_string())
    }

    #[test]
    fn page_can_rank_trash_and_restore() {
        let root = test_dir("http");
        let data = test_dir("http-data");
        touch(&root.join("holiday-clip.mp4"), 80 * 1024 * 1024, 200);
        std::fs::create_dir(root.join("Camera")).unwrap();
        std::fs::write(root.join("Camera/IMG_001.jpg"), b"img").unwrap();
        let kept = Kept::new(root.clone(), data.clone());
        let running = kept.serve_on("127.0.0.1:0").unwrap();
        let started = Instant::now();
        let status = loop {
            let (code, body) = http(running.port, "GET", "/api/status", None);
            assert_eq!(code, 200, "{body}");
            let value: Value = serde_json::from_str(&body).unwrap();
            if !value["scanning"].as_bool().unwrap() {
                break value;
            }
            assert!(started.elapsed() < Duration::from_secs(8), "scan hung");
            thread::sleep(Duration::from_millis(30));
        };
        assert!(status["fileCount"].as_u64().unwrap() >= 2);
        let heavy = status["piles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pile| pile["id"] == "heavy")
            .unwrap();
        assert!(heavy["count"].as_u64().unwrap() >= 1);

        let (code, body) = http(running.port, "GET", "/", None);
        assert_eq!(code, 200);
        assert!(body.contains("Kept"));

        let (code, body) = http(running.port, "GET", "/api/pile/heavy", None);
        assert_eq!(code, 200, "{body}");
        let pile: Value = serde_json::from_str(&body).unwrap();
        let clip = pile["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == "holiday-clip.mp4")
            .unwrap();
        assert!(clip["reason"].as_str().unwrap().contains("last changed"));
        let clip_path = clip["path"].as_str().unwrap();

        let (code, body) = http(
            running.port,
            "GET",
            &format!(
                "/api/list?path={}",
                urlencoding_min(&root.join("Camera").display().to_string())
            ),
            None,
        );
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("IMG_001.jpg"));

        let payload = serde_json::to_vec(&json!({ "paths": [clip_path] })).unwrap();
        let (code, body) = http(running.port, "POST", "/api/trash", Some(&payload));
        assert_eq!(code, 200, "{body}");
        let trashed: Value = serde_json::from_str(&body).unwrap();
        assert!(trashed["errors"].as_array().unwrap().is_empty(), "{body}");
        assert!(!Path::new(clip_path).exists());
        let id = trashed["moved"][0]["id"].as_str().unwrap();

        let payload = serde_json::to_vec(&json!({ "ids": [id] })).unwrap();
        let (code, body) = http(running.port, "POST", "/api/restore", Some(&payload));
        assert_eq!(code, 200, "{body}");
        assert!(Path::new(clip_path).exists());

        drop(running);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn urlencoding_min(value: &str) -> String {
        let mut out = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    #[test]
    fn percent_decoding_round_trip() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%2F"), "/");
    }

    #[test]
    fn phone_token_is_required_on_loopback() {
        let root = test_dir("gate");
        let data = test_dir("gate-data");
        std::fs::write(root.join("note.txt"), b"hi").unwrap();
        let kept = Kept::with_gate(root.clone(), data.clone(), Some("launch-token".into()));
        let running = kept.serve_on("127.0.0.1:0").unwrap();
        let (code, _, _) = exchange(running.port, "GET", "/api/status", None, "");
        assert_eq!(code, 403);
        let (code, headers, body) = exchange(running.port, "GET", "/?token=launch-token", None, "");
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("Kept"));
        assert!(headers.to_ascii_lowercase().contains("set-cookie:"));
        assert!(headers.contains("launch-token"));
        let (code, _, body) = exchange(
            running.port,
            "GET",
            "/api/status",
            None,
            "Cookie: kept=launch-token\r\n",
        );
        assert_eq!(code, 200, "{body}");
        let (code, _, _) = exchange(
            running.port,
            "GET",
            "/api/status",
            None,
            "Cookie: kept=other-token\r\n",
        );
        assert_eq!(code, 403);
        drop(running);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn exchange(
        port: u16,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        extra: &str,
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body = body.unwrap_or(b"");
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let (head, rest) = text.split_once("\r\n\r\n").expect("response headers");
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, head.to_string(), rest.to_string())
    }
}
