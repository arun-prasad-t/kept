# Privacy

Kept does not have an account, analytics, or a server of its own.

A scan reads file names, sizes, and the last-changed time. It does not read file contents. The page, including its fonts, is stored inside the app and loaded from your machine.

Trash keeps a local journal of the original paths so files can be put back. That journal lives in the data directory on this computer (`~/.local/share/kept`, or the folder you pass with `--data`). On a phone it lives in the app's own storage, and Android backup is off.
