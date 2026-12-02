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

This base runs on a computer. The rules and the scan are the library a phone shell would call. Android does not give an ordinary app a last-opened time, and another app's cache stays out of reach without root or Shizuku. Kept does not pretend otherwise.

## Release

Tag `v0.1.1` (or the next version) and push the tag. The release workflow tests and builds Linux, macOS, and Windows binaries, writes `SHA256SUMS`, and attaches them to the GitHub release.
