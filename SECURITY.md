# Security

Kept listens only on `127.0.0.1`. Do not expose that port. Anyone who can open it can move and delete files the process can reach.

Trash moves files. Delete forever uses ordinary filesystem removal. It does not shred them.

The page is served by the same process. It does not load scripts from the network. File names are written as text, not as HTML.

Report a vulnerability through a private security advisory on this repository. Please don't open a public issue for an unfixed security bug.
