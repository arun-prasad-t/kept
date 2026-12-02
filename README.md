# Kept

Kept is a file manager that ranks what is filling a drive and lets you put it back.

It measures file size and the last time a file was changed. It does not know when another app opened a file, and it never calls a file "last used." Three rules, the same on every screen:

| Pile | Rule |
| --- | --- |
| Heavy | 50 MB or more |
| Stale | Unchanged for 180 days, and at least 1 MB |
| Heavy and stale | 20 MB or more, and unchanged for 90 days |

Generated folders such as `node_modules`, `target`, and `.cache` show up as one row, with the size of everything inside. Nothing is deleted until you move it to Trash. Trash is a move. Put it back, or delete it forever as a second step.

The scan is Rust. It reads names, sizes, and timestamps. It does not open file contents, and it does not use the network.

## Run it

```bash
cargo run --release -- --demo
```

`--demo` builds a sample folder so the three rules are visible. Trash for that sample stays next to the sample, not in your home directory.

Point it at a real folder when you want your own files:

```bash
cargo run --release -- ~/Downloads
```

Kept listens on `127.0.0.1:4731` and opens a browser. It does not listen on the network. Don't put it behind a public port: anyone who could reach it could move your files.

```text
Click a row to select it. Shift+click selects a range.
Delete moves the selection to Trash. Ctrl+Z puts the last batch back.
In Files, click a folder to open it. Backspace goes up.
```

Trash is stored in `$XDG_DATA_HOME/kept` or `~/.local/share/kept`, unless you pass `--data`.

## Build

Rust 1.83 or newer.

```bash
cargo test
cargo build --release
```

The release binary is `target/release/kept`.

## Phone

The Android app is `kept-android-arm64.apk` on the GitHub release. It runs on ARM64 phones. Install that file from the release (Android asks you to allow this source). Every release is signed with the same debug key, so a newer APK installs over the older one. That key is in this repository and uses the public Android debug passwords. It is not a Play Store key.

The app uses the same three rules. It says "last changed." Android does not tell an app when another app opened a file, and another app's private folders stay out of reach.

The first screen can open a sample folder, or ask for access to shared storage: Downloads, photos, and the other files on the phone. Trash stays in the app's own folder on that same storage, so a file can be moved back. Nothing is deleted until you move it to Trash. The page listens on `127.0.0.1` and only answers the Kept app that started it.

## Release

Tag `v0.1.2` (or the next version) and push the tag. The release workflow tests and builds Linux, macOS, and Windows binaries and the ARM64 Android APK, writes `SHA256SUMS`, and attaches them to the GitHub release.
