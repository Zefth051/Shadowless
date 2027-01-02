# Windows overlay

Start the overlay with the local named-pipe path provided by Shadowless Core.

```powershell
.\overlay-win.exe '<Core overlay pipe>' --no-menu --exit-with-core
```

The overlay reads Core's JSON-lines feed and uses the same indicator, toast
styles, and notification timings as Linux. Both overlays build
[the same Slint UI](../overlay-layer/ui/overlay.slint) and use the same
[feed state](../overlay-common/state.rs). Saved clips, capture changes
and errors each play a sound through WinMM when the sound setting is enabled.

Windows places the active indicator and toast stack at their configured
corners on each monitor. The process uses per-monitor DPI awareness and renders
Slint in software. It passes premultiplied BGRA pixels to DirectComposition.
The windows have no redirection bitmap, stay topmost, pass clicks through, and
leave focus with the foreground application. They are left out of clips and of
every other screen capture (Windows 10 2004 or later). The quick menu is
handled by the app.

Over a game, every update of the picture or of the window order makes the
desktop compositor work again, and can blink. So nothing runs while the state
stays the same:

- The Instant Replay ring does not turn on Windows (`still` in the Slint UI).
- The windows are raised only after a foreground or window-order event, at most
  every 250 ms, and only if another window covers them.
- A system setting change makes new windows only if a display really changed.

With `--exit-with-core`, the overlay exits when the pipe closes. Without it,
the overlay clears its state on disconnect and retries the pipe. A Core
`quit` frame ends the overlay in either mode.

## Validation

- `cargo +stable check -q --target x86_64-pc-windows-msvc` cross-checks the Win32 backend.
- `cargo +stable test -q` runs shared feed and timing tests on Linux.
- `overlay-win.exe --selftest` renders an indicator and checks the
  DirectComposition result, style, visibility flag, and dimensions. Run it on a Windows desktop
  or a Windows CI session with a display.

A physical Windows check is still needed for Core pipe and audio behavior,
visibility over real borderless and exclusive-fullscreen games, click-through,
and mixed-DPI or changing monitor setups. Exclusive fullscreen can hide
desktop overlay windows.
