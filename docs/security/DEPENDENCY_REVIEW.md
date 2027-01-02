# Rust dependency advisory review

The security workflow checks the workspace and all three application/overlay
lockfiles against OSV. Network errors, incomplete responses and new security
findings fail the check. Maintenance notices are printed separately. Dependabot
also covers these four Cargo projects.

The active Linux D-Bus stack is updated to `zbus 5.19.3` and `zvariant 5.15.2`.
These address RUSTSEC-2026-0724, RUSTSEC-2026-0740, RUSTSEC-2026-0741 and
RUSTSEC-2026-0752.

## Residual DeepFilterNet dependencies

The following dependencies remain **unpatched**, with exact package, version,
lockfile and advisory reviews in `tools/ci/rust-advisory-policy.json`:

| Dependency | Advisory | Reachability review |
|---|---|---|
| tract-nnef 0.21.4 | RUSTSEC-2026-0217 / GHSA-x5mv-8wgw-29hg | The C API never accepts model bytes, model paths or tensors. It constructs `DfParams::default()`, which embeds the low-latency model from the locked DeepFilterNet Git revision. |
| tract-onnx 0.21.4 | GHSA-h668-6x6g-f8r5 | ONNX data comes from that embedded model, not from clips, IPC, filenames or imported user models. |
| time 0.3.41 | RUSTSEC-2026-0009 / GHSA-r6v5-fh4h-64xc | Tract's build-only code generator formats a timestamp. The affected RFC2822 parser does not receive untrusted runtime input. Tract constrains this dependency below 0.3.42. |

The gate verifies the exact locked DeepFilterNet source and fingerprints the
wrapper's source and manifest before applying these
reviews, and will reject the same packages appearing in another application
lockfile or with a different advisory/version. It prints reviewed findings as
`REVIEWED (not patched)` so a successful check cannot be confused with eliminating
all vulnerable versions.

Upgrading Tract to 0.21.17 was checked and does not compile with the current
DeepFilterNet source: the upstream backend still uses ndarray 0.15 and
`Graph::symbol_table`, whereas patched Tract uses ndarray 0.16 and `Graph::symbols`.
Blindly changing the pins would break microphone noise suppression. A compatible
backend update or a maintained backport is still required before removing these
reviews. No new third-party fork or vendored inference engine is introduced here.

Any future support for user-supplied models, a changed embedded model source or
new parser entry point must remove/re-evaluate these reviews before shipping.
The gate is a dependency advisory check, not proof of exploitability or a scan of
the bundled FFmpeg/OBS native runtimes.

## Local validation

```text
python -m unittest discover -s tools/ci -p test_check_rust_advisories.py
python tools/ci/check_rust_advisories.py
```
