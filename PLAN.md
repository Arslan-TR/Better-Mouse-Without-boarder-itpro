# MouseWithoutBorders-rs — plan

Fork of feschber/lan-mouse (GPL-3.0-or-later), branch `main`. Remote `upstream` = feschber/lan-mouse.
Baseline verified: `cargo build --release --no-default-features` builds on Windows (3 min, no GTK needed).

## Goals
1. Share mouse + keyboard between two PCs in one office (lan-mouse core, DTLS-encrypted).
2. Shared clipboard: text, images, files (feature parity with lucgray/mouskip).
3. File transfer lands in `%USERPROFILE%\Desktop\MouseWithoutBorders` by default (`download_dir` override).
4. "More advanced" than mouskip: true drag-and-drop between screens, transfer progress, per-peer
   settings, tray UI without GTK on Windows.

## Phases
- P1 clipboard text + image: done (`mwb-share/src/board.rs`, `engine.rs`). Input events stay on DTLS/UDP,
  everything else uses a separate TCP connection with mutual TLS pinned to the authorized fingerprints.
- P2 file transfer: done. Copied files are sent when the pointer moves over to the other computer.
  Not yet: cancelling a running transfer when its sender is revoked.
- P3 drag-and-drop (new, not in mouskip): while the pointer is on the remote screen and a drag with files is
  active on the sender, create a transparent drop-target/drag-source window (Windows OLE `IDropTarget` /
  `DoDragDrop`) so a drag started on PC A can be dropped on PC B.
- P4 UI: done (`mwb-tray`): tray icon, notifications, settings window (egui), autostart. The window is a separate
  process, both talk to the service with `lan-mouse-ipc` (port 5253, upstream uses 5252).
- P5 hardening: tests, firewall rule + service install, installer, signed-hash release notes.

## Rules
- Never overwrite files on receive; reject traversal; size and count limits; only authorised peers.
- Clipboard/file features default ON only for authorised fingerprints.
- Upstream sync: `git fetch upstream` periodically; keep changes in separate modules to ease rebases.
