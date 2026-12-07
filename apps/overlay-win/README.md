# overlay-win (skeleton, untested on a real desktop)
Windows counterpart of the Linux overlay process: borderless, layered, topmost, click-through, non-activating window rendered with per-pixel alpha; same JSON-lines protocol as the Core.
CI builds it and runs `--selftest` (window API readback only: not a visibility test).

## Design
| Concern | Decision |
|---|---|
| Process | `shadowless-overlay.exe`, started/supervised by the Core; survives UI close. One instance per user session (named mutex). |
| Rendering | Slint **software renderer** (`MinimalSoftwareWindow`, same as Linux) into a premultiplied BGRA DIB; present with `UpdateLayeredWindow(ULW_ALPHA)` (per-pixel alpha, no GPU context, no DWM composition dependency beyond layered windows). Zero redraw when idle (render only on dirty). |
| Window | Layered popup, `WS_EX_LAYERED|TOPMOST|TOOLWINDOW|NOACTIVATE|TRANSPARENT`; `SW_SHOWNOACTIVATE`; DPI: per-monitor-v2 manifest, size scaled by `GetDpiForWindow`. |
| Interactive mode (`interactive` event: hotkey-driven clip actions) | drop `WS_EX_TRANSPARENT` and `WS_EX_NOACTIVATE`, `SetForegroundWindow` on request; restore on `interactive:false`. Keyboard via the game-safe path already used by `HotkeyManager` (RegisterHotKey), not by overlay focus. |
| Z-order vs fullscreen | keep the 250 ms re-assert **but** back it off to 1 s when nothing is visible; verify against exclusive fullscreen (known limit: true exclusive D3D fullscreen may hide any overlay — fullscreen-optimisations/borderless is the supported path; reuse `tools/TestFullscreenOverlayHotkeys.ps1` as the acceptance test). |
| IPC | Same JSON-lines protocol (`replay`, `recording`, `clip-saved`, `interactive`, `overlay-action`, `overlay-closed`). Transport on Windows: **named pipe** `\\.\pipe\shadowless-<user SID>-overlay`, created by the Core with a DACL granting only the current user (+ `PIPE_REJECT_REMOTE_CLIENTS`). Avoid loopback TCP (loopback TCP is avoided on Windows 10). AF_UNIX exists on Win10 1803+ but is not used (ACL story is weaker). |
| Reconnect | overlay retries with 250 ms→2 s backoff; Core replays current state on connect (already true for the Linux IPC, `crates/core/src/ipc/overlay.rs`). |
| Anti-cheat | a layered topmost window in another process is the safest shape (no injection, no hooks); do not use game-capture hooks for the overlay. Record as a validation item for protected titles. |

## Open questions (need a Windows host)
1. Does a layered `UpdateLayeredWindow` toast stay visible over the user's borderless-fullscreen titles at 144/240 Hz without tearing artefacts?
2. Cost of idle (should be 0 wakeups) and of a 5 s toast (CPU %, memory) vs the WPF windows.
3. HiDPI mixed-monitor behaviour (125 %/150 % + 100 %).
4. Named-pipe DACL creation from the Rust Core (`windows-sys` `SECURITY_ATTRIBUTES`/SDDL `D:P(A;;GA;;;<SID>)`).
