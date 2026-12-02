use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use kept::Kept;

struct Opts {
    root: Option<PathBuf>,
    port: u16,
    port_set: bool,
    open: bool,
    demo: bool,
    data: Option<PathBuf>,
}

fn main() {
    let opts = match parse(env::args().skip(1)) {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("Try `kept --help`.");
            std::process::exit(2);
        }
    };
    if opts.demo {
        let root = make_demo();
        let data = demo_trash(&root);
        println!("Sample files   {}", root.display());
        println!("Sample trash   {}", data.display());
        run(root, data, &opts);
        return;
    }
    let root = opts.root.clone().unwrap_or_else(home_dir);
    let data = opts.data.clone().unwrap_or_else(data_home);
    run(root, data, &opts);
}

fn run(root: PathBuf, data: PathBuf, opts: &Opts) {
    if !root.is_dir() {
        eprintln!("That folder can't be read: {}", root.display());
        std::process::exit(1);
    }
    let folder = root.canonicalize().unwrap_or(root);
    let kept = open_kept(folder.clone(), data.clone());
    let running = match kept.serve_on(&format!("127.0.0.1:{}", opts.port)) {
        Ok(running) => running,
        Err(_error) if !opts.port_set => {
            match open_kept(folder.clone(), data).serve_on("127.0.0.1:0") {
                Ok(running) => running,
                Err(error) => {
                    eprintln!("Couldn't listen on a local port: {error}");
                    std::process::exit(1);
                }
            }
        }
        Err(error) => {
            eprintln!("Couldn't listen on port {}: {error}", opts.port);
            std::process::exit(1);
        }
    };
    let url = format!("http://127.0.0.1:{}", running.port);
    println!("Kept    {url}");
    println!("Folder  {}", folder.display());
    if opts.open {
        open_browser(&url);
    }
    running.block();
}

fn open_kept(folder: PathBuf, data: PathBuf) -> Kept {
    let token = env::var("KEPT_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    Kept::with_gate(folder, data, token)
}

fn parse(args: impl Iterator<Item = String>) -> Result<Opts, String> {
    let mut opts = Opts {
        root: None,
        port: 4731,
        port_set: false,
        open: true,
        demo: false,
        data: None,
    };
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--demo" => opts.demo = true,
            "--no-open" => opts.open = false,
            "--port" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--port needs a number.".to_string())?;
                opts.port = value
                    .parse()
                    .map_err(|_| format!("--port needs a number, not {value}."))?;
                opts.port_set = true;
            }
            "--data" => {
                opts.data = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--data needs a folder.".to_string())?,
                ));
            }
            "--root" => {
                opts.root = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--root needs a folder.".to_string())?,
                ));
            }
            other if other.starts_with('-') => return Err(format!("Unknown option {other}.")),
            other => opts.root = Some(PathBuf::from(other)),
        }
    }
    Ok(opts)
}

fn print_help() {
    println!(
        "\
Kept {version} — rank the files that are heavy, old, or both, then put back anything you still want.

Usage
  kept [--port 4731] [--no-open] [FOLDER]
  kept --demo

--demo      Open sample files so the three rules are visible
--port N    Listen on 127.0.0.1:N (default 4731)
--no-open   Don't open a browser
--data DIR  Where Trash keeps its journal

Cleanup rules
  Heavy            50 MB or more
  Stale            unchanged for 180 days, and at least 1 MB
  Heavy and stale  20 MB or more, and unchanged for 90 days

Kept says \"last changed\". It cannot see when another app opened a file.",
        version = env!("CARGO_PKG_VERSION"),
    );
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn data_home() -> PathBuf {
    if let Some(dir) = env::var_os("KEPT_DATA") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(dir) = env::var_os("XDG_DATA_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("kept");
        }
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/kept");
    }
    if let Some(dir) = env::var_os("APPDATA") {
        return PathBuf::from(dir).join("kept");
    }
    env::temp_dir().join("kept")
}

fn demo_trash(root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("kept-demo");
    root.with_file_name(format!("{name}-trash"))
}

fn make_demo() -> PathBuf {
    let root = env::temp_dir().join(format!("kept-demo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("Camera")).expect("sample folder");
    fs::create_dir_all(root.join("proj/node_modules/pkg")).expect("sample folder");
    write_sized(&root.join("holiday-clip.mp4"), 80 * 1024 * 1024, 200);
    write_sized(&root.join("disk-image.iso"), 120 * 1024 * 1024, 2);
    write_sized(&root.join("old-notes.pdf"), 3 * 1024 * 1024, 400);
    write_sized(&root.join("lecture.mp4"), 30 * 1024 * 1024, 120);
    write_sized(&root.join("Camera/IMG_001.jpg"), 180 * 1024, 10);
    write_sized(&root.join("readme.txt"), 180, 1);
    write_sized(
        &root.join("proj/node_modules/pkg/a.js"),
        20 * 1024 * 1024,
        10,
    );
    write_sized(
        &root.join("proj/node_modules/pkg/b.js"),
        20 * 1024 * 1024,
        10,
    );
    let when = SystemTime::now() - Duration::from_secs(200 * 24 * 60 * 60 + 3600);
    stamp(&root.join("proj/node_modules"), when).expect("sample time");
    root
}

fn write_sized(path: &Path, bytes: u64, days: u64) {
    let file = File::create(path).expect("sample file");
    file.set_len(bytes).expect("sample size");
    let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60 + 3600);
    file.set_modified(when).expect("sample time");
}

fn stamp(path: &Path, when: SystemTime) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        // Opening a directory needs this flag. A normal open is denied.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
            .set_modified(when)
    }
    #[cfg(not(windows))]
    {
        File::open(path)?.set_modified(when)
    }
}

fn open_browser(url: &str) {
    let mut command = Command::new(opener());
    if cfg!(windows) {
        command.args(["/C", "start", "", url]);
    } else {
        command.arg(url);
    }
    let _ = command.spawn();
}

fn opener() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "cmd"
    } else {
        "xdg-open"
    }
}
