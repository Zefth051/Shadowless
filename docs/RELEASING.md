# Releasing Shadowless

See [current release status](RELEASE_STATUS.md) before building or publishing.
Real in-app upgrades on Windows Setup, Windows Portable and Linux AppImage
remain untested. Complete and record those checks before claiming verified
update support; automated updater QA alone is insufficient.

Windows releases are built by GitHub Actions, or locally, with the same script:
`tools/release/windows/Build-Release.ps1`. Each release contains:

- Portable ZIP
- Windows installer with uninstaller
- SHA-256 checksum file
- GitHub build-provenance attestations (only from Actions on the public repository)

Complete [GITHUB.md](GITHUB.md) and [DEPENDENCY_AUDIT.md](DEPENDENCY_AUDIT.md)
before sharing packages. The Linux AppImage uses the separate `linux-vX.Y.Z`
release channel described there.

## The version

`version.env` at the repository root is the only place with the version. The Cargo
builds, both packages, the installer and the updater read it. Raise
`SHADOWLESS_BUILD_NUMBER` for every new build of the same version, and change
`SHADOWLESS_RUNTIME_EPOCH` when FFmpeg, libmpv or another bundled file that is
not ours changes.

## Linux download buttons

When a new Linux candidate becomes available, update the Linux download links in
`README.md` to its release page. Use the URL returned by
`gh release view linux-vX.Y.Z --json url --jq .url`: draft releases have a
temporary URL and require repository access. Refresh the links after publication.
Keep Linux releases out of the Windows latest channel.

## Create a release

1. Review changes since the previous tag.
2. Set the version in `version.env` and describe it in a dated section of `CHANGELOG.md`.
3. Follow [RELEASE_NOTES.md](RELEASE_NOTES.md) for categories, wording, and required upgrade notices.
4. Refresh the README screenshots from the release candidate by following [SCREENSHOTS.md](SCREENSHOTS.md).
5. Preview the release description:

```powershell
.\tools\New-ReleaseNotes.ps1 -Version 0.1.0 -OutputPath "$env:TEMP\shadowless-release-notes.md"
```

Merge, then run **Actions > Build release**. It takes the version from
`version.env`, and stops if that version already has a release or has no changelog
section. It builds and checks both packages, installs and uninstalls Setup on a
clean runner, and creates a draft unless **Publish** is on. The updater never
offers releases marked as pre-release.

After publishing, check the title, the assets (Setup, Portable ZIP and
`SHA256SUMS.txt`), the notes, the screenshots and the attestations.

## Local package build

Install PowerShell 7, Rust, Python 3.11, the Visual Studio 2022 Build Tools with
C++ and Inno Setup 7.1 or newer, then run:

```powershell
pwsh tools/release/windows/Build-Release.ps1
```

It downloads FFmpeg and libmpv at their pinned versions, checks their SHA-256,
builds and checks everything, and writes to `artifacts/release/<version>/windows`.
Build from a clean checkout: `BUILD.txt` records the commit and whether the tree
had uncommitted changes.

## Version rules

- Patch: compatible bug fix (`0.1.0` → `0.1.1`)
- Minor: compatible feature (`0.1.x` → `0.2.0`)
- Major: breaking change (`0.x` → `1.0.0`)

Never replace published binaries under an existing tag. Publish a new version.
