use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server, StatusCode};

use crate::config::{AppConfig, Rules};
use crate::dupes::{find_duplicates, DuplicateReport};
use crate::scan::{
    category_page, disk_space, file_name, list_dir_with_sizes, measure, mtime, pile_matches_with,
    pile_page_with,
};
use crate::trash::TrashStore;
use crate::{
    age_secs, is_safe_preview_image, now_secs, place, reason, scan_path, Category, PileId,
    PILES,
};

const HTML: &str = include_str!("../assets/index.html");
const FONT_400: &[u8] = include_bytes!("../assets/fonts/jakarta-400.ttf");
const FONT_600: &[u8] = include_bytes!("../assets/fonts/jakarta-600.ttf");
const FONT_700: &[u8] = include_bytes!("../assets/fonts/jakarta-700.ttf");
const MAX_PREVIEW_BYTES: u64 = 25 * 1024 * 1024;

struct App {
    root: PathBuf,
    trash: TrashStore,
    config: AppConfig,
    scanning: bool,
    scan_gen: u64,
    scan: Option<crate::Scan>,
    scan_error: Option<String>,
    dupes_scanning: bool,
    dupes_gen: u64,
    duplicates: Option<DuplicateReport>,
    disk_total: Option<u64>,
    disk_avail: Option<u64>,
}

#[derive(Clone)]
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
        let (gen, root, skip) = {
            let mut app = self.app.lock().expect("app");
            app.scan_gen += 1;
            app.scanning = true;
            app.scan_error = None;
            (app.scan_gen, app.root.clone(), app.trash.dir.clone())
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
                        app.scan = Some(scan);
                        app.scan_error = None;
                        true
                    }
                    Err(_) => {
                        app.scan = None;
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
                app.duplicates = Some(report);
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
    let outcome = dispatch(kept, &method, &path, &query, &mut request);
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
        Ok(Done::Bytes(mime, bytes)) => respond(
            request,
            200,
            mime,
            &bytes,
            cookie,
            &[
                ("X-Content-Type-Options", "nosniff"),
                ("Cache-Control", "private, max-age=60"),
            ],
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
    Bytes(&'static str, Vec<u8>),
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
            let sort = query_param(query, "sort").unwrap_or_else(|| "size".to_string());
            Ok(Done::Json(200, list_json(kept, requested.as_deref(), &sort)?))
        }
        ("GET", "/api/inspect") => {
            let target = query_param(query, "path").ok_or_else(|| "Missing path.".to_string())?;
            Ok(Done::Json(200, inspect_json(kept, &target)?))
        }
        ("GET", "/api/preview") => {
            let target = query_param(query, "path").ok_or_else(|| "Missing path.".to_string())?;
            let (mime, bytes) = preview_bytes(kept, &target)?;
            Ok(Done::Bytes(mime, bytes))
        }
        ("GET", "/api/duplicates") => Ok(Done::Json(200, duplicates_json(kept))),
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
            Ok(Done::Json(200, value))
        }
        ("GET", "/api/export") => Ok(Done::Json(200, export_json(kept))),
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
        ("GET", other) if other.starts_with("/api/category/") => {
            let id = percent_decode(&other["/api/category/".len()..]);
            Ok(Done::Json(200, category_json(kept, &id)?))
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
        "piles": piles,
        "categories": categories,
    })
}

fn pile_json(kept: &Kept, id: &str) -> Result<Value, String> {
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
            "shown": 0,
            "bytes": 0,
            "files": [],
        }));
    };
    let page = pile_page_with(scan, pile, now_secs(), rules, protected);
    let files = page
        .rows
        .iter()
        .map(|row| {
            json!({
                "path": row.path.display().to_string(),
                "name": row.name,
                "place": row.place,
                "bytes": row.bytes,
                "modified": row.modified,
                "reason": row.reason,
                "isDir": row.is_dir,
                "category": row.category,
                "previewable": row.previewable,
                "protected": false,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "id": pile.as_str(),
        "title": pile.title(),
        "rule": pile.rule_with(rules),
        "order": pile.order(),
        "rulesCustom": rules.is_custom(),
        "total": page.total,
        "shown": page.shown,
        "bytes": page.bytes,
        "files": files,
    }))
}

fn category_json(kept: &Kept, id: &str) -> Result<Value, String> {
    let cat = Category::parse(id).ok_or_else(|| "Unknown category.".to_string())?;
    let app = kept.app.lock().expect("app");
    let Some(scan) = app.scan.as_ref() else {
        return Ok(json!({
            "id": cat.as_str(),
            "title": cat.label(),
            "rule": "256 KB or larger, largest first",
            "order": "largest first",
            "total": 0,
            "shown": 0,
            "bytes": 0,
            "files": [],
        }));
    };
    let page = category_page(scan, cat, now_secs(), &app.config.protected);
    let files = page
        .rows
        .iter()
        .map(|row| {
            json!({
                "path": row.path.display().to_string(),
                "name": row.name,
                "place": row.place,
                "bytes": row.bytes,
                "modified": row.modified,
                "reason": row.reason,
                "isDir": row.is_dir,
                "category": row.category,
                "previewable": row.previewable,
                "protected": false,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "id": cat.as_str(),
        "title": cat.label(),
        "rule": "Items 256 KB or larger, largest first",
        "order": "largest first",
        "total": page.total,
        "shown": page.shown,
        "bytes": page.bytes,
        "files": files,
    }))
}

fn list_json(kept: &Kept, requested: Option<&str>, sort: &str) -> Result<Value, String> {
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
    let listing = list_dir_with_sizes(&root, &path, dir_sizes.as_ref(), sort)?;
    let dir_total: u64 = listing.entries.iter().map(|e| e.bytes).sum();
    let max_bytes: u64 = listing.entries.iter().map(|e| e.bytes).max().unwrap_or(0);
    let entries = listing
        .entries
        .iter()
        .map(|entry| {
            let is_prot = crate::is_path_protected(&entry.path, &protected);
            json!({
                "path": entry.path.display().to_string(),
                "name": entry.name,
                "bytes": entry.bytes,
                "modified": entry.modified,
                "reason": entry.reason,
                "isDir": entry.is_dir,
                "category": entry.category.as_str(),
                "previewable": entry.previewable,
                "protected": is_prot,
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
        "sort": sort,
        "dirTotalBytes": dir_total,
        "maxBytes": max_bytes,
        "truncated": listing.truncated,
        "entries": entries,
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
    let (root, trash_dir, rules, protected, cached_size) = {
        let app = kept.app.lock().expect("app");
        let cached = app
            .scan
            .as_ref()
            .and_then(|s| s.dir_sizes.get(Path::new(requested)).copied());
        (
            app.root.clone(),
            app.trash.dir.clone(),
            app.config.rules.clone(),
            app.config.protected.clone(),
            cached,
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
    let age = age_secs(modified, now_secs());
    let category = Category::from_path(&target, is_dir);
    let previewable = !is_dir && is_safe_preview_image(&target).is_some() && bytes <= MAX_PREVIEW_BYTES;
    let is_prot = crate::is_path_protected(&target, &protected);
    let matched_piles: Vec<&str> = PILES
        .iter()
        .filter(|pile| pile.matches_with(bytes, age, &rules))
        .map(|pile| pile.title())
        .collect();
    Ok(json!({
        "name": file_name(&target),
        "path": target.display().to_string(),
        "place": place(&root, &target),
        "bytes": bytes,
        "modified": modified,
        "reason": reason(age, is_dir),
        "isDir": is_dir,
        "category": category.as_str(),
        "categoryLabel": category.label(),
        "previewable": previewable,
        "protected": is_prot,
        "matchedPiles": matched_piles,
    }))
}

fn preview_bytes(kept: &Kept, requested: &str) -> Result<(&'static str, Vec<u8>), String> {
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
    if meta.len() > MAX_PREVIEW_BYTES {
        return Err("That image is too large to preview.".into());
    }
    let mut file = File::open(&target).map_err(|_| "Couldn't open that image.".to_string())?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut buf)
        .map_err(|_| "Couldn't read that image.".to_string())?;
    Ok((mime, buf))
}

fn duplicates_json(kept: &Kept) -> Value {
    let app = kept.app.lock().expect("app");
    let Some(report) = app.duplicates.as_ref() else {
        return json!({
            "scanning": app.dupes_scanning,
            "totalGroups": 0,
            "totalExtraFiles": 0,
            "totalWastedBytes": 0,
            "elapsedMs": 0,
            "groups": [],
        });
    };
    let groups = report
        .groups
        .iter()
        .map(|g| {
            let files = g
                .files
                .iter()
                .map(|f| {
                    json!({
                        "path": f.path.display().to_string(),
                        "name": f.name,
                        "place": f.place,
                        "bytes": f.bytes,
                        "modified": f.modified,
                        "reason": f.reason,
                        "category": f.category,
                        "previewable": f.previewable,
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
    json!({
        "scanning": app.dupes_scanning,
        "totalGroups": report.total_groups,
        "totalExtraFiles": report.total_extra_files,
        "totalWastedBytes": report.total_wasted_bytes,
        "elapsedMs": report.elapsed_ms,
        "groups": groups,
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
    let dupes = duplicates_json(kept);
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
        "duplicatesSummary": {
            "groups": dupes["totalGroups"],
            "extraFiles": dupes["totalExtraFiles"],
            "wastedBytes": dupes["totalWastedBytes"],
        },
    })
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
        if let Some(disk) = disk_space(&root) {
            app.disk_total = Some(disk.total);
            app.disk_avail = Some(disk.avail);
        }
    }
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
    let (restored_ids, errors, should_rescan) = {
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
            batch.errors,
            any,
        )
    };
    if should_rescan {
        kept.spawn_scan();
    }
    json!({
        "restored": restored_ids,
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
        assert!(status["fileCount"].as_u64().unwrap() >= 2);
        assert!(status["categories"].as_array().unwrap().len() == 8);
        let heavy = status["piles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pile| pile["id"] == "heavy")
            .unwrap();
        assert!(heavy["count"].as_u64().unwrap() >= 1);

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
        let clip_path = clip["path"].as_str().unwrap().to_string();

        let (code, body) = req(
            running.port,
            "GET",
            &format!(
                "/api/list?path={}&sort=size",
                urlencoding_min(&root.join("Camera").display().to_string())
            ),
            None,
        );
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("IMG_001.jpg"));

        // Inspect works and preview rejects SVG/outside paths
        let (code, body) = req(
            running.port,
            "GET",
            &format!("/api/inspect?path={}", urlencoding_min(&clip_path)),
            None,
        );
        assert_eq!(code, 200, "{body}");
        let info: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(info["category"], "video");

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
