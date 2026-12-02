# Contributing

```bash
cargo test
```

The three cleanup rules live in `src/lib.rs`. The sentences in the app are built from those constants. If you change a number, change it there, and update the test that locks the boundary.

The phone shell is `android/` and `scripts/build-android.sh`. It calls this library. Don't give it a second set of rules.

Say "last changed." Don't say "last used" or "last opened." Kept cannot see opens that happened in other programs.

Cleanup and Files share one Trash. Don't add a second way to delete.

A scan may skip files under 1 MB when a folder is enormous. It still keeps every file of at least 20 MB. Say so in the interface if that cap gets hit. Don't hide it.
