use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server, StatusCode};

use crate::config::{AppConfig, Rules};
use crate::dupes::{find_duplicates, DuplicateReport};
use crate::rvi::{assess_entry, build_smart_report, ClutterArchetype, SmartReport};
use crate::scan::{
    category_page, disk_space, file_name, list_dir_with_sizes, measure, mtime, pile_matches_with,
    pile_page_with, Entry,
};
use crate::trash::TrashStore;
use crate::{
    age_secs, describe_mime, file_extension, is_safe_preview_image, media_kind, now_secs, place,
    reason, safe_media_mime, scan_path, Category, PileId, PILES,
};

const HTML: &str = include_str!("../assets/index.html");
const FONT_400: &[u8] = include_bytes!("../assets/fonts/jakarta-400.ttf");
const FONT_600: &[u8] = include_bytes!("../assets/fonts/jakarta-600.ttf");
const FONT_700: &[u8] = include_bytes!("../assets/fonts/jakarta-700.ttf");
const MAX_PREVIEW_BYTES: u64 = 25 * 1024 * 1024;
const MAX_THUMB_FALLBACK_BYTES: u64 = 15 * 1024 * 1024;
const RANGE_CHUNK_CAP: u64 = 2 * 1024 * 1024;

struct App {
    root: PathBuf,
    trash: TrashStore,
    config: AppConfig,
    scanning: bool,
    scan_gen: u64,
    scan: Option<crate::Scan>,
    scan_error: Option<String>,
    smart: Option<SmartReport>,
    dupes_scanning: bool,
    dupes_gen: u64,
    duplicates: Option<DuplicateReport>,
    disk_total: Option<u64>,
    disk_avail: Option<u64>,
}

#[derive(Clone)]
pub struct Kept {
    app: Arc<Mutex<App>>,
    token: Option<String>,
}

pub struct Running {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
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

struct ListQuery {
    q: String,
    sort: String,
    cat: String,
    ext: String,
    offset: usize,
    limit: usize,
}

impl ListQuery {
    fn parse(query: &str, default_sort: &str, default_limit: usize) -> Self {
        let q = query_param(query, "q")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let sort = query_param(query, "sort")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_sort.to_string());
        let cat = query_param(query, "cat")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "all".to_string());
        let ext = query_param(query, "ext")
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "all")
            .unwrap_or_default();
        let offset = query_param(query, "offset")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let limit = query_param(query, "limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(default_limit)
            .clamp(1, 200);
        Self {
            q,
            sort,
            cat,
            ext,
            offset,
            limit,
        }
    }
}

fn build_ext_facets<T>(items: &[T], get_ext: impl Fn(&T) -> &str, get_bytes: impl Fn(&T) -> u64) -> Vec<Value> {
    let mut map: HashMap<String, (usize, u64)> = HashMap::new();
    for item in items {
        let ext = get_ext(item);
        if ext.is_empty() {
            continue;
        }
        let slot = map.entry(ext.to_string()).or_insert((0, 0));
        slot.0 += 1;
        slot.1 = slot.1.saturating_add(get_bytes(item));
    }
    let mut list: Vec<(String, usize, u64)> = map
        .into_iter()
        .map(|(ext, (count, bytes))| (ext, count, bytes))
        .collect();
    list.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(&b.0)));
    list.truncate(12);
    list.into_iter()
        .map(|(ext, count, bytes)| json!({ "ext": ext, "count": count, "bytes": bytes }))
        .collect()
}

fn relative_path_str(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.display().to_string(),
        _ => file_name(path),
    }
}

impl Kept {
    pub fn new(root: PathBuf, trash_dir: PathBuf) -> Self {
        Self::with_gate(root, trash_dir, None)
    }

    pub fn with_gate(root: PathBuf, trash_dir: PathBuf, token: Option<String>) -> Self {
        let root = root.canonicalize().unwrap_or(root);
        let config_dir = trash_dir.clone();
        let kept = Self {
            app: Arc::new(Mutex::new(App {
                root,
                trash: TrashStore::open(trash_dir),
                config: AppConfig::open(config_dir),
                scanning: false,
                scan_gen: 0,
                scan: None,
                scan_error: None,
                smart: None,
                dupes_scanning: false,
                dupes_gen: 0,
                duplicates: None,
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
                Ok(Some(request)) => {
                    let kept = self.clone();
                    thread::spawn(move || handle(&kept, request));
                }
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
        let (gen, root, skip, protected) = {
            let mut app = self.app.lock().expect("app");
            app.scan_gen += 1;
            app.scanning = true;
            app.scan_error = None;
            (
                app.scan_gen,
                app.root.clone(),
                app.trash.dir.clone(),
                app.config.protected.clone(),
            )
        };
        let kept_after = self.clone();
        thread::spawn(move || {
            let disk = disk_space(&root);
            let outcome = if root.is_dir() {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan_path(&root, &skip)))
            } else {
                Err(Box::new("not a directory") as Box<dyn std::any::Any + Send>)
            };
            let should_scan_dupes = {
                let mut app = kept_after.app.lock().expect("app");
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
                        let smart = build_smart_report(
                            &root,
                            &scan.entries,
                            &protected,
                            None,
                            now_secs(),
                        );
                        app.scan = Some(scan);
                        app.smart = Some(smart);
                        app.scan_error = None;
                        true
                    }
                    Err(_) => {
                        app.scan = None;
                        app.smart = None;
                        app.duplicates = None;
                        app.scan_error = Some("That folder can't be read.".to_string());
                        false
                    }
                }
            };
            if should_scan_dupes {
                kept_after.spawn_duplicates();
            }
        });
    }

    fn spawn_duplicates(&self) {
        let (gen, root, entries, protected) = {
            let mut app = self.app.lock().expect("app");
            let Some(entries) = app.scan.as_ref().map(|scan| scan.entries.clone()) else {
                return;
            };
            app.dupes_gen += 1;
            app.dupes_scanning = true;
            (
                app.dupes_gen,
                app.root.clone(),
                entries,
                app.config.protected.clone(),
            )
        };
        let shared = Arc::clone(&self.app);
        thread::spawn(move || {
            let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                find_duplicates(&root, &entries, &protected)
            }));
            let mut app = shared.lock().expect("app");
            if app.dupes_gen != gen {
                return;
            }
            app.dupes_scanning = false;
            if let Ok(report) = report {
                let smart = build_smart_report(
                    &root,
                    &entries,
                    &app.config.protected,
                    Some(&report),
                    now_secs(),
                );
                app.duplicates = Some(report);
                app.smart = Some(smart);
            }
        });
    }

    fn rebuild_smart_cached(&self) {
        let mut app = self.app.lock().expect("app");
        let Some(entries) = app.scan.as_ref().map(|s| s.entries.clone()) else {
            return;
        };
        let smart = build_smart_report(
            &app.root,
            &entries,
            &app.config.protected,
            app.duplicates.as_ref(),
            now_secs(),
        );
        app.smart = Some(smart);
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
                &[],
            );
        } else {
            respond(
                request,
                403,
                "text/html; charset=utf-8",
                b"<!DOCTYPE html><meta charset=\"utf-8\"><title>Kept</title><p>Open this page from the Kept app.</p>",
                None,
                &[],
            );
        }
        return;
    }
    let cookie = expected
        .filter(|value| query_param(&query, "token").is_some_and(|got| tokens_match(&got, value)));
    let range_header = request
        .headers()
        .iter()
        .find(|h| {
            let field: &str = h.field.as_str().as_ref();
            field.eq_ignore_ascii_case("Range")
        })
        .map(|h| h.value.as_str().to_string());
    let outcome = dispatch(kept, &method, &path, &query, range_header.as_deref(), &mut request);
    match outcome {
        Ok(Done::Html) => respond(
            request,
            200,
            "text/html; charset=utf-8",
            HTML.as_bytes(),
            cookie,
            &[("X-Content-Type-Options", "nosniff")],
        ),
        Ok(Done::Font(bytes)) => respond(
            request,
            200,
            "font/ttf",
            bytes,
            cookie,
            &[("Cache-Control", "public, max-age=3600")],
        ),
        Ok(Done::Bytes(mime, bytes, cache)) => respond(
            request,
            200,
            mime,
            &bytes,
            cookie,
            &[("X-Content-Type-Options", "nosniff"), ("Cache-Control", cache)],
        ),
        Ok(Done::MediaPartial(mime, bytes, start, end, total)) => {
            let content_range = format!("bytes {start}-{end}/{total}");
            respond(
                request,
                206,
                mime,
                &bytes,
                cookie,
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Accept-Ranges", "bytes"),
                    ("Content-Range", &content_range),
                    ("Cache-Control", "private, max-age=60"),
                ],
            );
        }
        Ok(Done::MediaFile(mime, file, total)) => {
            let mut response = Response::from_file(file)
                .with_status_code(StatusCode(200))
                .with_header(header("Content-Type", mime))
                .with_header(header("Accept-Ranges", "bytes"))
                .with_header(header("Content-Length", &total.to_string()))
                .with_header(header("X-Content-Type-Options", "nosniff"))
                .with_header(header("Cache-Control", "private, max-age=60"));
            if let Some(token) = cookie {
                response = response.with_header(header(
                    "Set-Cookie",
                    &format!("kept={token}; HttpOnly; SameSite=Strict; Path=/"),
                ));
            }
            let _ = request.respond(response);
        }
        Ok(Done::RangeError(total)) => {
            let content_range = format!("bytes */{total}");
            respond(
                request,
                416,
                "text/plain; charset=utf-8",
                b"Range not satisfiable",
                cookie,
                &[("Content-Range", &content_range)],
            );
        }
        Ok(Done::NotFound) => respond(
            request,
            404,
            "application/json; charset=utf-8",
            br#"{"error":"Not found."}"#,
            cookie,
            &[("X-Content-Type-Options", "nosniff")],
        ),
        Ok(Done::Json(code, value)) => {
            let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
            respond(
                request,
                code,
                "application/json; charset=utf-8",
                &bytes,
                cookie,
                &[("X-Content-Type-Options", "nosniff")],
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
                &[("X-Content-Type-Options", "nosniff")],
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
    Bytes(&'static str, Vec<u8>, &'static str),
    MediaPartial(&'static str, Vec<u8>, u64, u64, u64),
    MediaFile(&'static str, File, u64),
    RangeError(u64),
    NotFound,
    Json(u16, Value),
}

fn dispatch(
    kept: &Kept,
    method: &str,
    path: &str,
    query: &str,
    range_header: Option<&str>,
    request: &mut Request,
) -> Result<Done, String> {
    match (method, path) {
        ("GET", "/") => Ok(Done::Html),
        ("GET", "/fonts/jakarta-400.ttf") => Ok(Done::Font(FONT_400)),
        ("GET", "/fonts/jakarta-600.ttf") => Ok(Done::Font(FONT_600)),
        ("GET", "/fonts/jakarta-700.ttf") => Ok(Done::Font(FONT_700)),
        ("GET", "/api/status") => Ok(Done::Json(200, status_json(kept))),
        ("GET", "/api/smart") => Ok(Done::Json(200, smart_json(kept, query))),
        ("GET", "/api/list") => {
            let requested = query_param(query, "path");
            Ok(Done::Json(200, list_json(kept, requested.as_deref(), query)?))
        }
        ("GET", "/api/inspect") => {
            let target = query_param(query, "path").ok_or_else(|| "Missing path.".to_string())?;
            Ok(Done::Json(200, inspect_json(kept, &target)?))
        }
        ("GET", "/api/preview") => {
            let target = query_param(query, "path").ok_or_else(|| "Missing path.".to_string())?;
            let (mime, bytes) = preview_bytes(kept, &target, MAX_PREVIEW_BYTES)?;
            Ok(Done::Bytes(mime, bytes, "private, max-age=60"))
        }
        ("GET", "/native/thumb") => {
            let Some(target) = query_param(query, "path") else {
                return Ok(Done::NotFound);
            };
            match preview_bytes(kept, &target, MAX_THUMB_FALLBACK_BYTES) {
                Ok((mime, bytes)) => Ok(Done::Bytes(mime, bytes, "private, max-age=300")),
                Err(_) => Ok(Done::NotFound),
            }
        }
        ("GET", "/api/media") => {
            let target = query_param(query, "path").ok_or_else(|| "Missing path.".to_string())?;
            serve_media(kept, &target, range_header)
        }
        ("GET", "/api/duplicates") => Ok(Done::Json(200, duplicates_json(kept, query))),
        ("POST", "/api/duplicates/scan") => {
            let _ = read_json(request)?;
            kept.spawn_duplicates();
            Ok(Done::Json(200, json!({ "scanning": true })))
        }
        ("GET", "/api/config") => Ok(Done::Json(200, config_json(kept))),
        ("POST", "/api/config/rules") => {
            let body = read_json(request)?;
            let rules = parse_rules(&body)?;
            {
                let mut app = kept.app.lock().expect("app");
                app.config.set_rules(rules)?;
            }
            Ok(Done::Json(200, config_json(kept)))
        }
        ("POST", "/api/config/rules/reset") => {
            let _ = read_json(request)?;
            {
                let mut app = kept.app.lock().expect("app");
                app.config.reset_rules()?;
            }
            Ok(Done::Json(200, config_json(kept)))
        }
        ("POST", "/api/protect") => {
            let body = read_json(request)?;
            let target = body
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "Missing path.".to_string())?;
            let protect = body
                .get("protected")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let value = do_protect(kept, target, protect)?;
            kept.rebuild_smart_cached();
            Ok(Done::Json(200, value))
        }
        ("GET", "/api/export") => Ok(Done::Json(200, export_json(kept))),
        ("GET", "/api/trash") => Ok(Done::Json(200, trash_json(kept, query))),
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
            Ok(Done::Json(200, pile_json(kept, &id, query)?))
        }
        ("GET", other) if other.starts_with("/api/category/") => {
            let id = percent_decode(&other["/api/category/".len()..]);
            Ok(Done::Json(200, category_json(kept, &id, query)?))
        }
        ("GET", other) if other.starts_with("/api/cluster/") => {
            let id = percent_decode(&other["/api/cluster/".len()..]);
            Ok(Done::Json(200, cluster_json(kept, &id, query)?))
        }
        _ => Ok(Done::NotFound),
    }
}

fn parse_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if total == 0 {
        return None;
    }
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        (start.saturating_add(RANGE_CHUNK_CAP - 1)).min(total - 1)
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end.min(start.saturating_add(RANGE_CHUNK_CAP - 1))))
}

fn serve_media(kept: &Kept, requested: &str, range_header: Option<&str>) -> Result<Done, String> {
    let (root, trash_dir) = {
        let app = kept.app.lock().expect("app");
        (app.root.clone(), app.trash.dir.clone())
    };
    let target = jailed_path(&root, &trash_dir, requested)?;
    let mime = safe_media_mime(&target)
        .ok_or_else(|| "Media preview isn't available for this file type.".to_string())?;
    let meta = fs::metadata(&target).map_err(|_| "That file isn't there.".to_string())?;
    if !meta.is_file() {
        return Err("That isn't a file.".into());
    }
    let total = meta.len();
    let mut file = File::open(&target).map_err(|_| "Couldn't open that file.".to_string())?;

    if let Some(range) = range_header {
        let Some((start, end)) = parse_byte_range(range, total) else {
            return Ok(Done::RangeError(total));
        };
        let len = (end - start + 1) as usize;
        file.seek(SeekFrom::Start(start))
            .map_err(|_| "Couldn't seek media.".to_string())?;
        let mut buf = vec![0u8; len];
        let mut read = 0usize;
        while read < len {
            match file.read(&mut buf[read..]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(_) => return Err("Couldn't read media.".to_string()),
            }
        }
        buf.truncate(read);
        let actual_end = if read > 0 { start + (read as u64) - 1 } else { start };
        return Ok(Done::MediaPartial(mime, buf, start, actual_end, total));
    }

    Ok(Done::MediaFile(mime, file, total))
}

#[derive(Clone)]
struct ItemRow {
    path: String,
    relative_path: String,
    name: String,
    place: String,
    bytes: u64,
    modified: u64,
    reason: String,
    is_dir: bool,
    category: &'static str,
    extension: String,
    previewable: bool,
    media_kind: Option<&'static str>,
    protected: bool,
    rvi_score: Option<u8>,
    rvi_confidence: Option<&'static str>,
    rvi_insight: Option<String>,
    burst_group_id: Option<String>,
}

impl ItemRow {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "path": self.path,
            "relativePath": self.relative_path,
            "name": self.name,
            "place": self.place,
            "bytes": self.bytes,
            "modified": self.modified,
            "reason": self.reason,
            "isDir": self.is_dir,
            "category": self.category,
            "extension": self.extension,
            "previewable": self.previewable,
            "mediaKind": self.media_kind,
            "protected": self.protected,
        });
        if let Some(s) = self.rvi_score {
            obj["rviScore"] = json!(s);
        }
        if let Some(c) = self.rvi_confidence {
            obj["rviConfidence"] = json!(c);
        }
        if let Some(ins) = &self.rvi_insight {
            obj["rviInsight"] = json!(ins);
        }
        if let Some(bg) = &self.burst_group_id {
            obj["burstGroupId"] = json!(bg);
        }
        obj
    }
}

fn filter_sort_paginate_rows(mut rows: Vec<ItemRow>, lq: &ListQuery) -> (Vec<Value>, Vec<Value>, Vec<String>, usize, u64, bool) {
    // 1. Category facets (computed before cat/ext filter)
    let mut cat_set: Vec<String> = Vec::new();
    for r in &rows {
        if !cat_set.iter().any(|c| c == r.category) {
            cat_set.push(r.category.to_string());
        }
    }
    // 2. Apply search + category filter
    if !lq.q.is_empty() {
        rows.retain(|r| {
            r.name.to_ascii_lowercase().contains(&lq.q)
                || r.place.to_ascii_lowercase().contains(&lq.q)
                || r.relative_path.to_ascii_lowercase().contains(&lq.q)
                || r.extension.contains(&lq.q)
        });
    }
    if lq.cat != "all" {
        rows.retain(|r| r.category == lq.cat);
    }
    // 3. Extension facets (computed before ext filter)
    let available_exts = build_ext_facets(&rows, |r| r.extension.as_str(), |r| r.bytes);
    // 4. Apply extension filter
    if !lq.ext.is_empty() {
        rows.retain(|r| r.extension == lq.ext);
    }
    // 5. Sort
    match lq.sort.as_str() {
        "size_desc" | "size" => rows.sort_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        }),
        "size_asc" => rows.sort_by(|a, b| {
            a.bytes
                .cmp(&b.bytes)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        }),
        "oldest" => rows.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| b.bytes.cmp(&a.bytes))
        }),
        "newest" => rows.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| b.bytes.cmp(&a.bytes))
        }),
        "name_asc" | "name" => {
            rows.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        }
        "ext" => rows.sort_by(|a, b| {
            a.extension
                .cmp(&b.extension)
                .then_with(|| b.bytes.cmp(&a.bytes))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        }),
        _ => {} // preserve caller's recommended ordering
    }
    let total = rows.len();
    let total_bytes: u64 = rows.iter().map(|r| r.bytes).sum();
    let page_vec: Vec<Value> = rows
        .into_iter()
        .skip(lq.offset)
        .take(lq.limit)
        .map(|r| r.to_json())
        .collect();
    let has_more = lq.offset + page_vec.len() < total;
    (page_vec, available_exts, cat_set, total, total_bytes, has_more)
}

fn smart_item_to_row(root: &Path, item: &crate::rvi::SmartItem) -> ItemRow {
    ItemRow {
        path: item.path.display().to_string(),
        relative_path: relative_path_str(root, &item.path),
        name: item.name.clone(),
        place: item.place.clone(),
        bytes: item.bytes,
        modified: item.modified,
        reason: item.reason.clone(),
        is_dir: item.is_dir,
        category: item.category,
        extension: item.extension.clone(),
        previewable: item.previewable,
        media_kind: item.media_kind,
        protected: false,
        rvi_score: Some(item.rvi_score),
        rvi_confidence: Some(item.rvi_confidence),
        rvi_insight: Some(item.rvi_insight.clone()),
        burst_group_id: item.burst_group_id.clone(),
    }
}

fn status_json(kept: &Kept) -> Value {
    let app = kept.app.lock().expect("app");
    let now = now_secs();
    let rules = &app.config.rules;
    let protected = &app.config.protected;
    let piles = PILES
        .iter()
        .map(|pile| {
            let (count, bytes) = app
                .scan
                .as_ref()
                .map(|scan| pile_matches_with(scan, *pile, now, rules, protected))
                .unwrap_or((0, 0));
            json!({
                "id": pile.as_str(),
                "title": pile.title(),
                "rule": pile.rule_with(rules),
                "count": count,
                "bytes": bytes,
            })
        })
        .collect::<Vec<_>>();
    let categories = app
        .scan
        .as_ref()
        .map(|scan| {
            scan.categories
                .iter()
                .map(|stat| {
                    json!({
                        "id": stat.id,
                        "label": stat.label,
                        "count": stat.count,
                        "bytes": stat.bytes,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let (smart_safe_bytes, smart_safe_count, smart_cluster_count) = app
        .smart
        .as_ref()
        .map(|s| (s.safe_bytes, s.safe_count, s.clusters.len()))
        .unwrap_or((0, 0, 0));
    json!({
        "version": env!("CARGO_PKG_VERSION"),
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
        "reclaimedBytes": app.config.reclaimed_bytes,
        "reclaimedCount": app.config.reclaimed_count,
        "rulesCustom": app.config.rules.is_custom(),
        "protectedCount": app.config.protected.len(),
        "dupesScanning": app.dupes_scanning,
        "dupesWastedBytes": app.duplicates.as_ref().map(|d| d.total_wasted_bytes).unwrap_or(0),
        "dupesGroupCount": app.duplicates.as_ref().map(|d| d.total_groups).unwrap_or(0),
        "smartSafeBytes": smart_safe_bytes,
        "smartSafeCount": smart_safe_count,
        "smartClusterCount": smart_cluster_count,
        "piles": piles,
        "categories": categories,
    })
}

fn smart_json(kept: &Kept, query: &str) -> Value {
    let lq = ListQuery::parse(query, "recommended", 60);
    let app = kept.app.lock().expect("app");
    let Some(report) = app.smart.as_ref() else {
        return json!({
            "safeBytes": 0,
            "safeCount": 0,
            "clusters": [],
            "items": [],
            "availableExts": [],
            "availableCats": [],
            "offset": lq.offset,
            "limit": lq.limit,
            "total": 0,
            "totalBytes": 0,
            "hasMore": false,
        });
    };
    let clusters: Vec<Value> = report
        .clusters
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "title": c.title,
                "subtitle": c.subtitle,
                "count": c.count,
                "bytes": c.bytes,
                "avgScore": c.avg_score,
                "samplePaths": c.items.iter().filter(|i| i.media_kind.is_some()).take(3).map(|i| i.path.display().to_string()).collect::<Vec<_>>(),
            })
        })
        .collect();
    let rows: Vec<ItemRow> = report
        .items
        .iter()
        .map(|i| smart_item_to_row(&app.root, i))
        .collect();
    let (items, exts, cats, total, total_bytes, has_more) = filter_sort_paginate_rows(rows, &lq);
    json!({
        "safeBytes": report.safe_bytes,
        "safeCount": report.safe_count,
        "clusters": clusters,
        "items": items,
        "availableExts": exts,
        "availableCats": cats,
        "offset": lq.offset,
        "limit": lq.limit,
        "total": total,
        "totalBytes": total_bytes,
        "hasMore": has_more,
    })
}

fn cluster_json(kept: &Kept, id: &str, query: &str) -> Result<Value, String> {
    let lq = ListQuery::parse(query, "recommended", 60);
    let app = kept.app.lock().expect("app");
    let (title, subtitle) = ClutterArchetype::radar_meta(id);
    let Some(cluster) = app
        .smart
        .as_ref()
        .and_then(|r| r.clusters.iter().find(|c| c.id == id))
    else {
        return Ok(json!({
            "id": id,
            "title": title,
            "subtitle": subtitle,
            "count": 0,
            "bytes": 0,
            "items": [],
            "availableExts": [],
            "availableCats": [],
            "offset": lq.offset,
            "limit": lq.limit,
            "total": 0,
            "totalBytes": 0,
            "hasMore": false,
        }));
    };
    let rows: Vec<ItemRow> = cluster
        .items
        .iter()
        .map(|i| smart_item_to_row(&app.root, i))
        .collect();
    let (items, exts, cats, total, total_bytes, has_more) = filter_sort_paginate_rows(rows, &lq);
    Ok(json!({
        "id": cluster.id,
        "title": cluster.title,
        "subtitle": cluster.subtitle,
        "count": cluster.count,
        "bytes": cluster.bytes,
        "avgScore": cluster.avg_score,
        "items": items,
        "availableExts": exts,
        "availableCats": cats,
        "offset": lq.offset,
        "limit": lq.limit,
        "total": total,
        "totalBytes": total_bytes,
        "hasMore": has_more,
    }))
}

fn pile_json(kept: &Kept, id: &str, query: &str) -> Result<Value, String> {
    let lq = ListQuery::parse(query, "recommended", 60);
    let pile = PileId::parse(id).ok_or_else(|| "Unknown cleanup rule.".to_string())?;
    let app = kept.app.lock().expect("app");
    let rules = &app.config.rules;
    let protected = &app.config.protected;
    let Some(scan) = app.scan.as_ref() else {
        return Ok(json!({
            "id": pile.as_str(),
            "title": pile.title(),
            "rule": pile.rule_with(rules),
            "order": pile.order(),
            "rulesCustom": rules.is_custom(),
            "total": 0,
            "totalBytes": 0,
            "shown": 0,
            "bytes": 0,
            "files": [],
            "availableExts": [],
            "availableCats": [],
            "offset": lq.offset,
            "limit": lq.limit,
            "hasMore": false,
        }));
    };
    let page = pile_page_with(scan, pile, now_secs(), rules, protected);
    let rows: Vec<ItemRow> = page
        .rows
        .iter()
        .map(|row| ItemRow {
            path: row.path.display().to_string(),
            relative_path: relative_path_str(&app.root, &row.path),
            name: row.name.clone(),
            place: row.place.clone(),
            bytes: row.bytes,
            modified: row.modified,
            reason: row.reason.clone(),
            is_dir: row.is_dir,
            category: row.category,
            extension: file_extension(&row.path, row.is_dir),
            previewable: row.previewable,
            media_kind: if row.is_dir { None } else { media_kind(&row.path) },
            protected: false,
            rvi_score: None,
            rvi_confidence: None,
            rvi_insight: None,
            burst_group_id: None,
        })
        .collect();
    let (files, exts, cats, total, total_bytes, has_more) = filter_sort_paginate_rows(rows, &lq);
    Ok(json!({
        "id": pile.as_str(),
        "title": pile.title(),
        "rule": pile.rule_with(rules),
        "order": pile.order(),
        "rulesCustom": rules.is_custom(),
        "total": total,
        "totalBytes": total_bytes,
        "shown": files.len(),
        "bytes": page.bytes,
        "files": files,
        "availableExts": exts,
        "availableCats": cats,
        "offset": lq.offset,
        "limit": lq.limit,
        "hasMore": has_more,
    }))
}

fn category_json(kept: &Kept, id: &str, query: &str) -> Result<Value, String> {
    let lq = ListQuery::parse(query, "size_desc", 60);
    let cat = Category::parse(id).ok_or_else(|| "Unknown category.".to_string())?;
    let app = kept.app.lock().expect("app");
    let Some(scan) = app.scan.as_ref() else {
        return Ok(json!({
            "id": cat.as_str(),
            "title": cat.label(),
            "rule": "Items largest first",
            "order": "largest first",
            "total": 0,
            "totalBytes": 0,
            "shown": 0,
            "bytes": 0,
            "files": [],
            "availableExts": [],
            "availableCats": [],
            "offset": lq.offset,
            "limit": lq.limit,
            "hasMore": false,
        }));
    };
    let page = category_page(scan, cat, now_secs(), &app.config.protected);
    let rows: Vec<ItemRow> = page
        .rows
        .iter()
        .map(|row| ItemRow {
            path: row.path.display().to_string(),
            relative_path: relative_path_str(&app.root, &row.path),
            name: row.name.clone(),
            place: row.place.clone(),
            bytes: row.bytes,
            modified: row.modified,
            reason: row.reason.clone(),
            is_dir: row.is_dir,
            category: row.category,
            extension: file_extension(&row.path, row.is_dir),
            previewable: row.previewable,
            media_kind: if row.is_dir { None } else { media_kind(&row.path) },
            protected: false,
            rvi_score: None,
            rvi_confidence: None,
            rvi_insight: None,
            burst_group_id: None,
        })
        .collect();
    let (files, exts, cats, total, total_bytes, has_more) = filter_sort_paginate_rows(rows, &lq);
    Ok(json!({
        "id": cat.as_str(),
        "title": cat.label(),
        "rule": "Items largest first",
        "order": "largest first",
        "total": total,
        "totalBytes": total_bytes,
        "shown": files.len(),
        "bytes": page.bytes,
        "files": files,
        "availableExts": exts,
        "availableCats": cats,
        "offset": lq.offset,
        "limit": lq.limit,
        "hasMore": has_more,
    }))
}

fn list_json(kept: &Kept, requested: Option<&str>, query: &str) -> Result<Value, String> {
    let lq = ListQuery::parse(query, "size_desc", 80);
    let (root, dir_sizes, protected) = {
        let app = kept.app.lock().expect("app");
        (
            app.root.clone(),
            app.scan.as_ref().map(|s| s.dir_sizes.clone()),
            app.config.protected.clone(),
        )
    };
    let path = match requested {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => root.clone(),
    };
    let listing = list_dir_with_sizes(&root, &path, dir_sizes.as_ref(), "size")?;
    let dir_total: u64 = listing.entries.iter().map(|e| e.bytes).sum();
    let max_bytes: u64 = listing.entries.iter().map(|e| e.bytes).max().unwrap_or(0);
    let rows: Vec<ItemRow> = listing
        .entries
        .iter()
        .map(|entry| ItemRow {
            path: entry.path.display().to_string(),
            relative_path: relative_path_str(&root, &entry.path),
            name: entry.name.clone(),
            place: if entry.is_dir {
                "Folder".to_string()
            } else {
                String::new()
            },
            bytes: entry.bytes,
            modified: entry.modified,
            reason: entry.reason.clone(),
            is_dir: entry.is_dir,
            category: entry.category.as_str(),
            extension: file_extension(&entry.path, entry.is_dir),
            previewable: entry.previewable,
            media_kind: if entry.is_dir {
                None
            } else {
                media_kind(&entry.path)
            },
            protected: crate::is_path_protected(&entry.path, &protected),
            rvi_score: None,
            rvi_confidence: None,
            rvi_insight: None,
            burst_group_id: None,
        })
        .collect();
    let (entries, exts, _cats, total, _total_bytes, has_more) = filter_sort_paginate_rows(rows, &lq);
    let crumbs = listing
        .crumbs
        .iter()
        .map(|crumb| json!({ "name": crumb.name, "path": crumb.path.display().to_string() }))
        .collect::<Vec<_>>();
    Ok(json!({
        "path": listing.path.display().to_string(),
        "sort": lq.sort,
        "dirTotalBytes": dir_total,
        "maxBytes": max_bytes,
        "truncated": listing.truncated,
        "entries": entries,
        "availableExts": exts,
        "offset": lq.offset,
        "limit": lq.limit,
        "total": total,
        "hasMore": has_more,
        "crumbs": crumbs,
    }))
}

fn jailed_path(root: &Path, trash_dir: &Path, requested: &str) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|_| "The current folder can't be read.".to_string())?;
    let target = Path::new(requested)
        .canonicalize()
        .map_err(|_| "That file isn't there.".to_string())?;
    if !target.starts_with(&root) {
        return Err("That file is outside the folder Kept is using.".into());
    }
    let trash = if trash_dir.exists() {
        trash_dir
            .canonicalize()
            .unwrap_or_else(|_| trash_dir.to_path_buf())
    } else {
        trash_dir.to_path_buf()
    };
    if target.starts_with(&trash) {
        return Err("That's Kept's own trash.".into());
    }
    Ok(target)
}

fn inspect_json(kept: &Kept, requested: &str) -> Result<Value, String> {
    let (root, trash_dir, rules, protected, cached_size, is_dupe_extra, dup_count) = {
        let app = kept.app.lock().expect("app");
        let cached = app
            .scan
            .as_ref()
            .and_then(|s| s.dir_sizes.get(Path::new(requested)).copied());
        let mut dupe_extra = false;
        let mut other_copies = 0usize;
        if let Some(d) = app.duplicates.as_ref() {
            for g in &d.groups {
                if let Some(idx) = g.files.iter().position(|f| f.path == Path::new(requested)) {
                    dupe_extra = idx > 0;
                    other_copies = g.files.len().saturating_sub(1);
                    break;
                }
            }
        }
        (
            app.root.clone(),
            app.trash.dir.clone(),
            app.config.rules.clone(),
            app.config.protected.clone(),
            cached,
            dupe_extra,
            other_copies,
        )
    };
    let target = jailed_path(&root, &trash_dir, requested)?;
    let meta = fs::symlink_metadata(&target).map_err(|_| "That file isn't there.".to_string())?;
    let is_dir = meta.is_dir();
    let bytes = if is_dir {
        cached_size
            .or_else(|| measure(&target).ok().map(|(b, _)| b))
            .unwrap_or(0)
    } else {
        meta.len()
    };
    let modified = mtime(&meta);
    let now = now_secs();
    let age = age_secs(modified, now);
    let category = Category::from_path(&target, is_dir);
    let ext_raw = file_extension(&target, is_dir);
    let ext_label = if is_dir {
        "Folder".to_string()
    } else if ext_raw.is_empty() {
        "None".to_string()
    } else {
        ext_raw.to_ascii_uppercase()
    };
    let name = file_name(&target);
    let previewable =
        !is_dir && is_safe_preview_image(&target).is_some() && bytes <= MAX_PREVIEW_BYTES;
    let kind = if is_dir { None } else { media_kind(&target) };
    let is_prot = crate::is_path_protected(&target, &protected);
    let matched_piles: Vec<&str> = PILES
        .iter()
        .filter(|pile| pile.matches_with(bytes, age, &rules))
        .map(|pile| pile.title())
        .collect();
    let parent_path = target
        .parent()
        .filter(|p| p.starts_with(&root))
        .unwrap_or(&root)
        .display()
        .to_string();
    let child_count = if is_dir {
        fs::read_dir(&target).ok().map(|rd| rd.take(5000).count())
    } else {
        None
    };
    let entry = Entry {
        path: target.clone(),
        bytes,
        modified,
        is_dir,
        category,
    };
    let rvi = assess_entry(&entry, now, is_dupe_extra);
    Ok(json!({
        "name": name,
        "path": target.display().to_string(),
        "fullPath": target.display().to_string(),
        "relativePath": relative_path_str(&root, &target),
        "parentPath": parent_path,
        "place": place(&root, &target),
        "bytes": bytes,
        "bytesExact": bytes,
        "modified": modified,
        "reason": reason(age, is_dir),
        "isDir": is_dir,
        "isHidden": name.starts_with('.'),
        "childCount": child_count,
        "duplicateCount": dup_count,
        "category": category.as_str(),
        "categoryLabel": category.label(),
        "extension": ext_label,
        "extRaw": ext_raw,
        "mimeType": describe_mime(&target, is_dir),
        "previewable": previewable,
        "mediaKind": kind,
        "protected": is_prot,
        "matchedPiles": matched_piles,
        "rviScore": rvi.score,
        "rviConfidence": rvi.confidence,
        "rviInsight": rvi.insight,
    }))
}

fn preview_bytes(
    kept: &Kept,
    requested: &str,
    max_bytes: u64,
) -> Result<(&'static str, Vec<u8>), String> {
    let (root, trash_dir) = {
        let app = kept.app.lock().expect("app");
        (app.root.clone(), app.trash.dir.clone())
    };
    let target = jailed_path(&root, &trash_dir, requested)?;
    let mime = is_safe_preview_image(&target)
        .ok_or_else(|| "Preview isn't available for this file type.".to_string())?;
    let meta = fs::metadata(&target).map_err(|_| "That file isn't there.".to_string())?;
    if !meta.is_file() {
        return Err("That isn't a file.".into());
    }
    if meta.len() > max_bytes {
        return Err("That image is too large to preview.".into());
    }
    let mut file = File::open(&target).map_err(|_| "Couldn't open that image.".to_string())?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut buf)
        .map_err(|_| "Couldn't read that image.".to_string())?;
    Ok((mime, buf))
}

fn duplicates_json(kept: &Kept, query: &str) -> Value {
    let lq = ListQuery::parse(query, "wasted_desc", 25);
    let app = kept.app.lock().expect("app");
    let Some(report) = app.duplicates.as_ref() else {
        return json!({
            "scanning": app.dupes_scanning,
            "totalGroups": 0,
            "totalExtraFiles": 0,
            "totalWastedBytes": 0,
            "elapsedMs": 0,
            "groups": [],
            "availableExts": [],
            "offset": lq.offset,
            "limit": lq.limit,
            "total": 0,
            "hasMore": false,
        });
    };
    let mut groups: Vec<&crate::dupes::DuplicateGroup> = report.groups.iter().collect();
    if !lq.q.is_empty() {
        groups.retain(|g| {
            g.files.iter().any(|f| {
                f.name.to_ascii_lowercase().contains(&lq.q)
                    || f.place.to_ascii_lowercase().contains(&lq.q)
                    || file_extension(&f.path, false).contains(&lq.q)
            })
        });
    }
    let available_exts = build_ext_facets(
        &groups,
        |g| {
            g.files
                .first()
                .and_then(|f| f.path.extension())
                .and_then(|e| e.to_str())
                .unwrap_or("")
        },
        |g| g.wasted_bytes,
    );
    if !lq.ext.is_empty() {
        groups.retain(|g| {
            g.files
                .first()
                .map(|f| file_extension(&f.path, false) == lq.ext)
                .unwrap_or(false)
        });
    }
    match lq.sort.as_str() {
        "size_desc" => groups.sort_by(|a, b| b.bytes.cmp(&a.bytes)),
        "size_asc" => groups.sort_by(|a, b| a.bytes.cmp(&b.bytes)),
        "count_desc" => groups.sort_by(|a, b| b.files.len().cmp(&a.files.len()).then_with(|| b.wasted_bytes.cmp(&a.wasted_bytes))),
        "oldest" => groups.sort_by(|a, b| {
            let am = a.files.first().map(|f| f.modified).unwrap_or(0);
            let bm = b.files.first().map(|f| f.modified).unwrap_or(0);
            am.cmp(&bm)
        }),
        "name_asc" => groups.sort_by(|a, b| {
            let an = a.files.first().map(|f| f.name.to_ascii_lowercase()).unwrap_or_default();
            let bn = b.files.first().map(|f| f.name.to_ascii_lowercase()).unwrap_or_default();
            an.cmp(&bn)
        }),
        "ext" => groups.sort_by(|a, b| {
            let ae = a.files.first().map(|f| file_extension(&f.path, false)).unwrap_or_default();
            let be = b.files.first().map(|f| file_extension(&f.path, false)).unwrap_or_default();
            ae.cmp(&be).then_with(|| b.wasted_bytes.cmp(&a.wasted_bytes))
        }),
        _ => groups.sort_by(|a, b| b.wasted_bytes.cmp(&a.wasted_bytes)),
    }
    let total = groups.len();
    let page_groups = groups
        .into_iter()
        .skip(lq.offset)
        .take(lq.limit)
        .map(|g| {
            let files = g
                .files
                .iter()
                .map(|f| {
                    json!({
                        "path": f.path.display().to_string(),
                        "relativePath": relative_path_str(&app.root, &f.path),
                        "name": f.name,
                        "place": f.place,
                        "bytes": f.bytes,
                        "modified": f.modified,
                        "reason": f.reason,
                        "category": f.category,
                        "extension": file_extension(&f.path, false),
                        "previewable": f.previewable,
                        "mediaKind": media_kind(&f.path),
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "hash": g.hash,
                "bytes": g.bytes,
                "wastedBytes": g.wasted_bytes,
                "files": files,
            })
        })
        .collect::<Vec<_>>();
    let has_more = lq.offset + page_groups.len() < total;
    json!({
        "scanning": app.dupes_scanning,
        "totalGroups": report.total_groups,
        "totalExtraFiles": report.total_extra_files,
        "totalWastedBytes": report.total_wasted_bytes,
        "elapsedMs": report.elapsed_ms,
        "groups": page_groups,
        "availableExts": available_exts,
        "offset": lq.offset,
        "limit": lq.limit,
        "total": total,
        "hasMore": has_more,
    })
}

fn config_json(kept: &Kept) -> Value {
    let app = kept.app.lock().expect("app");
    let protected = app
        .config
        .protected
        .iter()
        .map(|p| {
            json!({
                "path": p.display().to_string(),
                "name": file_name(p),
                "place": place(&app.root, p),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "rules": app.config.rules,
        "defaults": Rules::default(),
        "isCustom": app.config.rules.is_custom(),
        "protected": protected,
        "reclaimedBytes": app.config.reclaimed_bytes,
        "reclaimedCount": app.config.reclaimed_count,
    })
}

fn parse_rules(body: &Value) -> Result<Rules, String> {
    let def = Rules::default();
    let rules = Rules {
        heavy_bytes: body
            .get("heavyBytes")
            .and_then(Value::as_u64)
            .unwrap_or(def.heavy_bytes),
        stale_min_bytes: body
            .get("staleMinBytes")
            .and_then(Value::as_u64)
            .unwrap_or(def.stale_min_bytes),
        stale_days: body
            .get("staleDays")
            .and_then(Value::as_u64)
            .unwrap_or(def.stale_days),
        both_bytes: body
            .get("bothBytes")
            .and_then(Value::as_u64)
            .unwrap_or(def.both_bytes),
        both_days: body
            .get("bothDays")
            .and_then(Value::as_u64)
            .unwrap_or(def.both_days),
    };
    rules.validate()?;
    Ok(rules)
}

fn do_protect(kept: &Kept, requested: &str, protect: bool) -> Result<Value, String> {
    let mut app = kept.app.lock().expect("app");
    let target = if protect {
        jailed_path(&app.root, &app.trash.dir, requested)?
    } else {
        PathBuf::from(requested)
    };
    app.config.set_protected(&target, protect)?;
    let list = app
        .config
        .protected
        .iter()
        .map(|p| {
            json!({
                "path": p.display().to_string(),
                "name": file_name(p),
                "place": place(&app.root, p),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({ "protected": list, "isProtected": protect }))
}

fn export_json(kept: &Kept) -> Value {
    let status = status_json(kept);
    let dupes = duplicates_json(kept, "limit=200");
    let smart = smart_json(kept, "limit=200");
    json!({
        "app": "Kept",
        "version": env!("CARGO_PKG_VERSION"),
        "generatedAt": now_secs(),
        "root": status["root"],
        "diskTotal": status["diskTotal"],
        "diskAvail": status["diskAvail"],
        "totalBytes": status["totalBytes"],
        "fileCount": status["fileCount"],
        "reclaimedBytes": status["reclaimedBytes"],
        "reclaimedCount": status["reclaimedCount"],
        "piles": status["piles"],
        "categories": status["categories"],
        "smartSummary": {
            "safeBytes": smart["safeBytes"],
            "safeCount": smart["safeCount"],
            "clusters": smart["clusters"],
        },
        "duplicatesSummary": {
            "groups": dupes["totalGroups"],
            "extraFiles": dupes["totalExtraFiles"],
            "wastedBytes": dupes["totalWastedBytes"],
        },
    })
}

fn trash_json(kept: &Kept, query: &str) -> Value {
    let lq = ListQuery::parse(query, "newest", 80);
    let app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let mut rows: Vec<(String, String, String, String, String, u64, u64, bool)> = app
        .trash
        .items()
        .iter()
        .map(|item| {
            (
                item.id.clone(),
                item.name.clone(),
                place(&root, &item.original),
                item.original.display().to_string(),
                file_extension(&item.original, item.is_dir),
                item.bytes,
                item.trashed_at,
                item.is_dir,
            )
        })
        .collect();
    if !lq.q.is_empty() {
        rows.retain(|(_, name, place_s, orig, ext, _, _, _)| {
            name.to_ascii_lowercase().contains(&lq.q)
                || place_s.to_ascii_lowercase().contains(&lq.q)
                || orig.to_ascii_lowercase().contains(&lq.q)
                || ext.contains(&lq.q)
        });
    }
    let available_exts = build_ext_facets(&rows, |r| r.4.as_str(), |r| r.5);
    if !lq.ext.is_empty() {
        rows.retain(|r| r.4 == lq.ext);
    }
    match lq.sort.as_str() {
        "oldest" => rows.sort_by(|a, b| a.6.cmp(&b.6)),
        "size_desc" => rows.sort_by(|a, b| b.5.cmp(&a.5)),
        "size_asc" => rows.sort_by(|a, b| a.5.cmp(&b.5)),
        "name_asc" => rows.sort_by(|a, b| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase())),
        "ext" => rows.sort_by(|a, b| a.4.cmp(&b.4).then_with(|| b.5.cmp(&a.5))),
        _ => rows.sort_by(|a, b| b.6.cmp(&a.6)), // newest trashed first
    }
    let total = rows.len();
    let items: Vec<Value> = rows
        .into_iter()
        .skip(lq.offset)
        .take(lq.limit)
        .map(|(id, name, place_s, orig, ext, bytes, trashed_at, is_dir)| {
            json!({
                "id": id,
                "name": name,
                "place": place_s,
                "originalPath": orig,
                "extension": ext,
                "bytes": bytes,
                "trashedAt": trashed_at,
                "isDir": is_dir,
            })
        })
        .collect();
    let has_more = lq.offset + items.len() < total;
    json!({
        "items": items,
        "bytes": app.trash.bytes(),
        "availableExts": available_exts,
        "offset": lq.offset,
        "limit": lq.limit,
        "total": total,
        "hasMore": has_more,
    })
}

fn do_trash(kept: &Kept, paths: &[String]) -> Value {
    let mut app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let protected = app.config.protected.clone();
    let batch = app.trash.trash_paths_checked(&root, paths, &protected);
    let moved_paths: Vec<PathBuf> = batch.moved.iter().map(|i| i.original.clone()).collect();
    if !moved_paths.is_empty() {
        if let Some(scan) = app.scan.as_mut() {
            scan.remove_trashed(&moved_paths);
        }
        if let Some(dupes) = app.duplicates.as_mut() {
            dupes.remove_paths(&moved_paths);
        }
        if let Some(smart) = app.smart.as_mut() {
            smart.remove_paths(&moved_paths);
        }
        if let Some(disk) = disk_space(&root) {
            app.disk_total = Some(disk.total);
            app.disk_avail = Some(disk.avail);
        }
    }
    json!({
        "moved": batch.moved.iter().map(|item| json!({
            "id": item.id,
            "name": item.name,
            "path": item.original.display().to_string(),
            "bytes": item.bytes,
        })).collect::<Vec<_>>(),
        "errors": batch.errors,
    })
}

fn do_restore(kept: &Kept, ids: &[String]) -> Value {
    let (restored_ids, restored_paths, errors, should_rescan) = {
        let mut app = kept.app.lock().expect("app");
        let root = app.root.clone();
        let batch = app.trash.restore(ids);
        let any = !batch.moved.is_empty();
        if any {
            if let Some(disk) = disk_space(&root) {
                app.disk_total = Some(disk.total);
                app.disk_avail = Some(disk.avail);
            }
        }
        (
            batch
                .moved
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            batch
                .moved
                .iter()
                .map(|item| item.original.display().to_string())
                .collect::<Vec<_>>(),
            batch.errors,
            any,
        )
    };
    if should_rescan {
        kept.spawn_scan();
    }
    json!({
        "restored": restored_ids,
        "restoredPaths": restored_paths,
        "errors": errors,
    })
}

fn do_destroy(kept: &Kept, ids: &[String]) -> Value {
    let mut app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let (removed, freed_bytes, errors) = app.trash.destroy_with_bytes(ids);
    if removed > 0 {
        app.config.record_reclaimed(removed as u64, freed_bytes);
        if let Some(disk) = disk_space(&root) {
            app.disk_total = Some(disk.total);
            app.disk_avail = Some(disk.avail);
        }
    }
    json!({ "removed": removed, "freedBytes": freed_bytes, "errors": errors })
}

fn do_empty(kept: &Kept) -> Value {
    let mut app = kept.app.lock().expect("app");
    let root = app.root.clone();
    let (removed, freed_bytes, errors) = app.trash.empty_with_bytes();
    if removed > 0 {
        app.config.record_reclaimed(removed as u64, freed_bytes);
        if let Some(disk) = disk_space(&root) {
            app.disk_total = Some(disk.total);
            app.disk_avail = Some(disk.avail);
        }
    }
    json!({ "removed": removed, "freedBytes": freed_bytes, "errors": errors })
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
        app.smart = None;
        app.duplicates = None;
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

fn respond(
    request: Request,
    code: u16,
    content_type: &str,
    body: &[u8],
    cookie: Option<&str>,
    extra_headers: &[(&str, &str)],
) {
    let mut response = Response::from_data(body.to_vec())
        .with_status_code(StatusCode(code))
        .with_header(header("Content-Type", content_type));
    let has_cache = extra_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Cache-Control"));
    if !has_cache {
        response = response.with_header(header("Cache-Control", "no-store"));
    }
    for (k, v) in extra_headers {
        response = response.with_header(header(k, v));
    }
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

    fn req(port: u16, method: &str, path: &str, body: Option<&[u8]>) -> (u16, String) {
        let (code, _, rest) = exchange(port, method, path, body, "");
        (code, rest)
    }

    #[test]
    fn page_can_rank_trash_and_restore() {
        let root = test_dir("http");
        let data = test_dir("http-data");
        touch(&root.join("holiday-clip.mp4"), 80 * 1024 * 1024, 200);
        touch(&root.join("Downloads/alpha.pdf"), 8 * 1024 * 1024, 200);
        touch(&root.join("Downloads/zeta.apk"), 12 * 1024 * 1024, 45);
        std::fs::create_dir(root.join("Camera")).unwrap();
        std::fs::write(root.join("Camera/IMG_001.jpg"), b"img").unwrap();
        let kept = Kept::new(root.clone(), data.clone());
        let running = kept.serve_on("127.0.0.1:0").unwrap();
        let started = Instant::now();
        let status = loop {
            let (code, body) = req(running.port, "GET", "/api/status", None);
            assert_eq!(code, 200, "{body}");
            let value: Value = serde_json::from_str(&body).unwrap();
            if !value["scanning"].as_bool().unwrap() {
                break value;
            }
            assert!(started.elapsed() < Duration::from_secs(8), "scan hung");
            thread::sleep(Duration::from_millis(30));
        };
        assert!(status["fileCount"].as_u64().unwrap() >= 4);
        assert!(status["categories"].as_array().unwrap().len() == 8);
        assert!(status["smartSafeCount"].as_u64().unwrap() >= 2);

        // Pagination & sorting on /api/smart
        let (code, body) = req(running.port, "GET", "/api/smart?limit=1&offset=0&sort=size_asc", None);
        assert_eq!(code, 200, "{body}");
        let smart_p1: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(smart_p1["items"].as_array().unwrap().len(), 1);
        assert_eq!(smart_p1["hasMore"], true);
        assert!(smart_p1["availableExts"].as_array().unwrap().len() >= 2);

        // Extension filter on /api/smart
        let (code, body) = req(running.port, "GET", "/api/smart?ext=pdf", None);
        assert_eq!(code, 200, "{body}");
        let smart_pdf: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(smart_pdf["total"], 1);
        assert_eq!(smart_pdf["items"][0]["extension"], "pdf");

        let (code, body) = req(running.port, "GET", "/", None);
        assert_eq!(code, 200);
        assert!(body.contains("Kept"));

        let (code, body) = req(running.port, "GET", "/api/pile/heavy", None);
        assert_eq!(code, 200, "{body}");
        let pile: Value = serde_json::from_str(&body).unwrap();
        let clip = pile["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["name"] == "holiday-clip.mp4")
            .unwrap();
        assert!(clip["reason"].as_str().unwrap().contains("last changed"));
        assert_eq!(clip["mediaKind"], "video");
        assert_eq!(clip["extension"], "mp4");
        let clip_path = clip["path"].as_str().unwrap().to_string();

        let (code, body) = req(
            running.port,
            "GET",
            &format!(
                "/api/list?path={}&sort=size_desc",
                urlencoding_min(&root.join("Camera").display().to_string())
            ),
            None,
        );
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("IMG_001.jpg"));

        // Inspect returns rich extension, MIME, exact bytes, relative/full/parent paths
        let (code, body) = req(
            running.port,
            "GET",
            &format!("/api/inspect?path={}", urlencoding_min(&clip_path)),
            None,
        );
        assert_eq!(code, 200, "{body}");
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(info["category"], "video");
        assert_eq!(info["extension"], "MP4");
        assert_eq!(info["mimeType"], "video/mp4");
        assert_eq!(info["bytesExact"], 80 * 1024 * 1024u64);
        assert!(info["fullPath"].as_str().unwrap().ends_with("holiday-clip.mp4"));
        assert!(info["parentPath"].is_string());

        let payload = serde_json::to_vec(&json!({ "paths": [clip_path] })).unwrap();
        let (code, body) = req(running.port, "POST", "/api/trash", Some(&payload));
        assert_eq!(code, 200, "{body}");
        let trashed: Value = serde_json::from_str(&body).unwrap();
        assert!(trashed["errors"].as_array().unwrap().is_empty(), "{body}");
        assert!(!Path::new(&clip_path).exists());
        let id = trashed["moved"][0]["id"].as_str().unwrap().to_string();

        // Status reflects removed item immediately (no stale scan)
        let (_, status_after) = req(running.port, "GET", "/api/status", None);
        let status_after: Value = serde_json::from_str(&status_after).unwrap();
        let heavy_after = status_after["piles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pile| pile["id"] == "heavy")
            .unwrap();
        assert_eq!(heavy_after["count"].as_u64().unwrap(), 0);

        let payload = serde_json::to_vec(&json!({ "ids": [id] })).unwrap();
        let (code, body) = req(running.port, "POST", "/api/restore", Some(&payload));
        assert_eq!(code, 200, "{body}");
        assert!(Path::new(&clip_path).exists());

        // Export works
        let (code, body) = req(running.port, "GET", "/api/export", None);
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("duplicatesSummary"));
        assert!(body.contains("smartSummary"));

        // Protect & unprotect work
        let payload = serde_json::to_vec(&json!({ "path": clip_path, "protected": true })).unwrap();
        let (code, _) = req(running.port, "POST", "/api/protect", Some(&payload));
        assert_eq!(code, 200);
        let payload = serde_json::to_vec(&json!({ "paths": [clip_path] })).unwrap();
        let (_, body) = req(running.port, "POST", "/api/trash", Some(&payload));
        assert!(body.contains("protected"));

        drop(running);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn media_endpoint_supports_http_206_range_and_416() {
        let root = test_dir("range-root");
        let data = test_dir("range-data");
        let video = root.join("clip.mp4");
        std::fs::write(&video, b"0123456789ABCDEF").unwrap();
        let kept = Kept::new(root.clone(), data.clone());
        let running = kept.serve_on("127.0.0.1:0").unwrap();
        let url = format!("/api/media?path={}", urlencoding_min(&video.display().to_string()));
        let (code, headers, body) = exchange(running.port, "GET", &url, None, "Range: bytes=2-7\r\n");
        assert_eq!(code, 206, "{headers}");
        assert_eq!(body, "234567");
        assert!(headers.to_ascii_lowercase().contains("content-range: bytes 2-7/16"));

        let (code, _, _) = exchange(running.port, "GET", &url, None, "Range: bytes=99-120\r\n");
        assert_eq!(code, 416);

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
    fn preview_blocks_outside_and_svg() {
        let root = test_dir("prev-root");
        let other = test_dir("prev-other");
        let data = test_dir("prev-data");
        std::fs::write(root.join("icon.svg"), b"<svg/>").unwrap();
        std::fs::write(other.join("secret.png"), b"\x89PNG").unwrap();
        let kept = Kept::new(root.clone(), data.clone());
        let running = kept.serve_on("127.0.0.1:0").unwrap();
        let (code, _) = req(
            running.port,
            "GET",
            &format!(
                "/api/preview?path={}",
                urlencoding_min(&root.join("icon.svg").display().to_string())
            ),
            None,
        );
        assert_eq!(code, 400);
        let (code, _) = req(
            running.port,
            "GET",
            &format!(
                "/api/preview?path={}",
                urlencoding_min(&other.join("secret.png").display().to_string())
            ),
            None,
        );
        assert_eq!(code, 400);
        drop(running);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&data);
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
