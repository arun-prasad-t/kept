use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use kept::Kept;

const DEMO_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x40, 0x08, 0x02, 0x00, 0x00, 0x00, 0x6a, 0x56, 0xe5,
    0x59, 0x00, 0x00, 0x01, 0xc4, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0xed, 0xd0, 0x3b, 0x4b, 0x9b,
    0x61, 0x00, 0xc5, 0xf1, 0xf3, 0x0d, 0x2c, 0x9a, 0x1a, 0x53, 0x3a, 0x14, 0x1c, 0x1c, 0x1c, 0x1c,
    0x5c, 0x5c, 0x5c, 0x8a, 0xe6, 0x1e, 0xad, 0x4e, 0x9d, 0x9c, 0xba, 0x09, 0xb9, 0xa8, 0xb9, 0x1a,
    0x73, 0xa9, 0x45, 0x2a, 0xa2, 0x14, 0x2f, 0x58, 0xd4, 0x22, 0x5e, 0x50, 0x24, 0xa5, 0x54, 0x42,
    0xbb, 0x74, 0xec, 0xd8, 0xb5, 0xa3, 0x83, 0x4b, 0x3f, 0x46, 0xa1, 0xc2, 0x3b, 0xf7, 0xbc, 0xf1,
    0xf5, 0x89, 0x3c, 0x2f, 0x1c, 0xf8, 0xed, 0xe7, 0xf0, 0x47, 0x4f, 0xe1, 0xad, 0x10, 0xe8, 0x29,
    0x36, 0x85, 0xc0, 0x93, 0x72, 0x43, 0x08, 0xf4, 0x56, 0x1a, 0x42, 0x20, 0x50, 0xad, 0x0b, 0x81,
    0x60, 0xad, 0x2e, 0x04, 0x42, 0xf5, 0x9a, 0x10, 0x78, 0xde, 0xac, 0x09, 0x81, 0x17, 0xab, 0x2b,
    0x42, 0x60, 0xf0, 0xdd, 0x8a, 0x10, 0x18, 0x5a, 0xab, 0x0a, 0x81, 0xe1, 0xf7, 0x55, 0x21, 0x30,
    0xb2, 0xbe, 0x2c, 0x04, 0x46, 0x37, 0x96, 0x85, 0xc0, 0xd8, 0x66, 0x45, 0x08, 0x8c, 0x6f, 0x55,
    0x84, 0xc0, 0xcb, 0x0f, 0x65, 0x21, 0x10, 0xd9, 0x2e, 0xfb, 0xd4, 0xdf, 0xdb, 0xc3, 0x47, 0x58,
    0x41, 0x6a, 0xa7, 0xe4, 0x23, 0x77, 0x51, 0xfe, 0xa7, 0x4b, 0x8b, 0x98, 0xdd, 0x2b, 0xf9, 0x05,
    0xa9, 0xe3, 0xe8, 0xc6, 0x28, 0x5e, 0xef, 0x17, 0x7d, 0xc1, 0xb5, 0x8e, 0xc3, 0xf8, 0x2e, 0xe6,
    0x3e, 0x16, 0xed, 0xd7, 0x61, 0x1d, 0x87, 0xd9, 0x69, 0xbc, 0x39, 0x28, 0x58, 0xee, 0x5e, 0x75,
    0x1c, 0x06, 0xd7, 0x31, 0x7f, 0x54, 0xb0, 0x9c, 0x87, 0x40, 0x06, 0xd7, 0x91, 0xfb, 0x94, 0xb7,
    0x9c, 0x87, 0x40, 0x06, 0xd7, 0x51, 0x3a, 0xce, 0x5b, 0xce, 0x43, 0x20, 0x83, 0xeb, 0xa8, 0x9f,
    0x2c, 0xd9, 0xcc, 0x43, 0x1d, 0x87, 0xa9, 0x03, 0x58, 0x3b, 0x5d, 0xb2, 0x9c, 0x87, 0x3a, 0x06,
    0xd7, 0xb1, 0x79, 0xbe, 0x68, 0x39, 0x0f, 0x81, 0x0c, 0xae, 0x63, 0xf7, 0x62, 0xd1, 0x72, 0x1e,
    0x02, 0x19, 0x5c, 0xc7, 0xe1, 0xe5, 0x82, 0xe5, 0x3c, 0x04, 0x32, 0xb8, 0x8e, 0xb3, 0xab, 0x05,
    0xfb, 0xdd, 0xab, 0x8e, 0xd9, 0x69, 0xb4, 0x5a, 0x39, 0x5f, 0xe8, 0xb0, 0x8e, 0xf1, 0x5d, 0xb4,
    0x3f, 0xe7, 0xfc, 0xc2, 0xb5, 0x4e, 0x37, 0x46, 0xf1, 0xe3, 0x4b, 0xd6, 0x47, 0x48, 0x9d, 0x2e,
    0x2d, 0xe2, 0xe7, 0xd7, 0xac, 0x4f, 0xdd, 0x45, 0x79, 0x84, 0x15, 0xfc, 0xba, 0xce, 0x08, 0x81,
    0xdf, 0xed, 0x8c, 0x10, 0xb8, 0xf9, 0x96, 0x16, 0x02, 0x7f, 0xbe, 0xa7, 0x85, 0xc0, 0xb3, 0xd9,
    0xa4, 0x10, 0x0a, 0xa4, 0x40, 0x0f, 0x0c, 0x14, 0x9a, 0x49, 0x08, 0xa1, 0x40, 0x6e, 0x81, 0x06,
    0x5e, 0xc5, 0x85, 0x50, 0x20, 0xd7, 0x40, 0xd3, 0x71, 0x21, 0x10, 0x9c, 0x8e, 0x09, 0x81, 0xe0,
    0x54, 0x4c, 0x08, 0xf4, 0x4f, 0x45, 0x85, 0x40, 0x7f, 0x2a, 0x2a, 0x84, 0x02, 0xb9, 0x05, 0x7a,
    0x9a, 0x8c, 0x08, 0xa1, 0x40, 0xae, 0x81, 0x12, 0x11, 0x21, 0x10, 0x48, 0x84, 0x85, 0x40, 0x20,
    0x1e, 0x16, 0x02, 0x7d, 0xf1, 0x49, 0x21, 0xd0, 0x17, 0x9b, 0x14, 0x42, 0x81, 0xdc, 0x02, 0xf5,
    0x46, 0x27, 0x84, 0x50, 0x20, 0x05, 0x7a, 0x98, 0x7f, 0x77, 0x93, 0x64, 0xaf, 0x78, 0x83, 0x56,
    0x4a, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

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

--demo      Open sample files so the rules, categories, and duplicates are visible
--port N    Listen on 127.0.0.1:N (default 4731, use 0 for any free port)
--no-open   Don't open a browser
--data DIR  Where Trash keeps its journal

Default cleanup rules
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
    fs::create_dir_all(root.join("Downloads")).expect("sample folder");
    fs::create_dir_all(root.join("DCIM/.thumbnails")).expect("sample folder");
    fs::create_dir_all(root.join("Documents")).expect("sample folder");
    fs::create_dir_all(root.join("Archives")).expect("sample folder");
    fs::create_dir_all(root.join("proj/node_modules/pkg")).expect("sample folder");

    // Signature piles
    write_sized(&root.join("holiday-clip.mp4"), 80 * 1024 * 1024, 200);
    write_sized(&root.join("disk-image.iso"), 120 * 1024 * 1024, 2);
    write_sized(&root.join("old-notes.pdf"), 3 * 1024 * 1024, 400);
    write_sized(&root.join("lecture.mp4"), 30 * 1024 * 1024, 120);
    write_sized(&root.join("readme.txt"), 180, 1);

    // Real PNG image for live Inspector preview
    write_bytes_stamped(&root.join("Camera/sunset-trip.png"), DEMO_PNG, 10);

    // Realistic Android-style files
    write_sized(
        &root.join("Downloads/old-installer-v1.4.apk"),
        46 * 1024 * 1024,
        220,
    );
    write_sized(
        &root.join("Downloads/project-backup-2024.zip"),
        62 * 1024 * 1024,
        300,
    );

    // Exact duplicate pairs (unique deterministic headers + sparse size so RAM stays tiny)
    write_dup_file(&root.join("Downloads/family-video.mp4"), 12 * 1024 * 1024, 190, 0xA1);
    write_dup_file(&root.join("DCIM/family-video-copy.mp4"), 12 * 1024 * 1024, 45, 0xA1);
    write_dup_file(&root.join("Documents/tax-2024.pdf"), 4 * 1024 * 1024, 280, 0xB2);
    write_dup_file(&root.join("Downloads/tax-2024 (1).pdf"), 4 * 1024 * 1024, 90, 0xB2);
    write_dup_file(&root.join("Archives/notes-copy-1.zip"), 6 * 1024 * 1024, 210, 0xC3);
    write_dup_file(&root.join("Archives/notes-copy-2.zip"), 6 * 1024 * 1024, 15, 0xC3);

    // Generated / cache bundles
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
    let node_when = SystemTime::now() - Duration::from_secs(200 * 24 * 60 * 60 + 3600);
    stamp(&root.join("proj/node_modules"), node_when).expect("sample time");

    write_sized(
        &root.join("DCIM/.thumbnails/thumbdata4-1"),
        28 * 1024 * 1024,
        150,
    );
    let thumb_when = SystemTime::now() - Duration::from_secs(150 * 24 * 60 * 60 + 3600);
    stamp(&root.join("DCIM/.thumbnails"), thumb_when).expect("sample time");

    // Forgotten Clutter Radar demo samples (WhatsApp Sent, Voice Notes, Screenshots, Downloads, Bursts)
    let wa_sent = root.join("Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Video/Sent");
    let wa_voice = root.join("Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Voice Notes");
    let screenshots = root.join("Pictures/Screenshots");
    let camera_dir = root.join("DCIM/Camera");
    fs::create_dir_all(&wa_sent).expect("sample folder");
    fs::create_dir_all(&wa_voice).expect("sample folder");
    fs::create_dir_all(&screenshots).expect("sample folder");
    fs::create_dir_all(&camera_dir).expect("sample folder");

    write_sized(&wa_sent.join("VID-20260712-WA0004.mp4"), 38 * 1024 * 1024, 140);
    write_sized(&wa_voice.join("PTT-20260510-WA0011.opus"), 2560 * 1024, 180);
    write_bytes_stamped(&screenshots.join("Screenshot_20260801-142210_GPay.png"), DEMO_PNG, 65);
    write_bytes_stamped(&screenshots.join("Screenshot_20260715-091022_Amazon.png"), DEMO_PNG, 90);
    write_sized(&root.join("Downloads/boarding-pass (1).pdf"), 3200 * 1024, 75);

    // 4 rapid burst photos taken 2 seconds apart (largest shot is suggested to keep)
    let burst_base = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
    for (idx, pad) in [(1, 0usize), (2, 1800), (3, 300), (4, 150)] {
        let path = camera_dir.join(format!("IMG_20260910_18010{idx}.png"));
        let mut data = DEMO_PNG.to_vec();
        data.resize(DEMO_PNG.len() + pad, 0);
        let mut file = File::create(&path).expect("sample burst");
        file.write_all(&data).expect("sample burst write");
        file.set_modified(burst_base + Duration::from_secs((idx as u64) * 2))
            .expect("sample burst time");
    }
    root
}

fn write_sized(path: &Path, bytes: u64, days: u64) {
    let file = File::create(path).expect("sample file");
    file.set_len(bytes).expect("sample size");
    let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60 + 3600);
    file.set_modified(when).expect("sample time");
}

fn write_bytes_stamped(path: &Path, data: &[u8], days: u64) {
    let mut file = File::create(path).expect("sample file");
    file.write_all(data).expect("sample write");
    let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60 + 3600);
    file.set_modified(when).expect("sample time");
}

fn write_dup_file(path: &Path, bytes: u64, days: u64, seed: u8) {
    let mut file = File::create(path).expect("sample file");
    let header: Vec<u8> = (0..8192).map(|i| seed.wrapping_add((i % 251) as u8)).collect();
    file.write_all(&header).expect("sample write");
    file.set_len(bytes).expect("sample size");
    let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60 + 3600);
    file.set_modified(when).expect("sample time");
}

fn stamp(path: &Path, when: SystemTime) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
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
