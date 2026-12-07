# GPU Screen Recorder adapter prototype

This Linux control adapter uses Rust's standard library and follows the
[GSR control research](../../docs/migration/research/GSR_CONTROL.md).
The caller supplies the recorder command, capture mode and existing output
directory. Use absolute output paths in the launch arguments. The adapter adds
`-ipc` and owns the child and its private socket directory under `/tmp`.

`wait_for_listener` reports socket connectivity. Capture readiness and usable
replay data depend on the recorder. `send` runs one mutation at a time, keeps
its connection open through the LF-terminated reply, and applies one I/O
deadline after connection. Start and pause acknowledgements confirm queueing.
`poll_events` reads applied-state markers and reports unexpected exits.

`GsrBackend` implements the shared capture contract. Its command factory
receives the capture mode and resolved audio plan on each launch. It waits
for a correlated IPC reply before reporting startup and forwards clip and
exit events to the supervisor. For a portal session, Core's `PortalBackend`
supplies the source and restore flags and holds the per-user token-store
lease until the recorder exits. The factory leaves those flags unset.

An incomplete, invalid or timed-out reply leaves the mutation's outcome
unknown. The adapter disables further mutations on that session because GSR
can deliver a previous operation's completion to a new request. Any files
left by the operation remain on disk. A clip event requires a matching success
reply and a nonempty regular file whose canonical path is inside the configured
output directory. A standalone stop also requires a clean child exit and
drained logs with no recording finalization error. The file check establishes
presence and size. Media playability requires separate validation.

Use `Request::Stop` for normal shutdown. Dropping the adapter kills and reaps
the direct child and removes its private socket directory.

## Verification

Run from this crate:

```sh
RUSTUP_TOOLCHAIN=stable cargo test --offline
```

- **Fake GSR coverage.** Request framing and size, split and deferred replies,
  explicit errors, a missing keyframe, mid-request disconnect, timeout, a
  mismatched reply ID and nonzero child exit. Tests also cover stdout/stderr
  markers, clip path validation, stop finalization and socket-directory cleanup.
- **Transport in this run.** The sandbox returned `EPERM` on Unix socket bind
  and connect. The suite exercised the fake child and shared framing code over
  a test-only file transport, including simulated EOF and timeouts. Where
  local Unix sockets are allowed the same cases use the Unix socket client.
  Set `GSR_ADAPTER_REQUIRE_UNIX=1` to require that path.
- **Real GSR.** Nothing has been verified against the real executable. Live
  capture, readiness, actual reply and marker timing, audio, KMS and portal
  permissions, remuxing, and playable media remain unverified. The prototype
  makes no compatibility claim for Arch Linux or CachyOS. Windows 10 and 11
  are outside this Linux adapter's scope.
