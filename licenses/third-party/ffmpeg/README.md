# FFmpeg Windows source and notice evidence

## FFmpeg 9.1 Windows candidate

The standalone Windows x64 clip tools use `n9.1-70-g8012bd6348`.
[The lock file](../../../tools/deps/ffmpeg.lock.json) records the shared archive
that the Portable and Setup packages carry.
The source pin is [FFmpeg at `8012bd6348d71fba31006a7eb94d8d9c3b877be2`](https://github.com/FFmpeg/FFmpeg/archive/8012bd6348d71fba31006a7eb94d8d9c3b877be2.tar.gz).
The recipe pin is [FFmpeg-Builds at `f9657781b2b015692f7de1cbb54cb5a8301eb323`](https://github.com/FFmpeg-Builds/FFmpeg-Builds/commit/f9657781b2b015692f7de1cbb54cb5a8301eb323).

The [recorded shared configuration](../../../tools/deps/ffmpeg-n9.1-70-g8012bd6348-shared.configuration.txt)
supports LGPL-3.0-or-later for FFmpeg with additional terms for linked
components. The repository carries the [LGPL 3.0](../../LGPL-3.0.txt) and
[GPL 3.0](../../GPL-3.0.txt) texts.

| Component named in the shared build evidence | Upstream source reference | 9.1 revision evidence |
| --- | --- | --- |
| fontconfig | [fontconfig source](https://gitlab.freedesktop.org/fontconfig/fontconfig) | Exact revision pending |
| HarfBuzz | [HarfBuzz source](https://github.com/harfbuzz/harfbuzz) | Exact revision pending |
| libvmaf | [VMAF source](https://github.com/Netflix/vmaf) | Exact revision pending |
| rav1e | [rav1e source at `31435de9d76fddd38f6dcc31d4014574cebb2092`](https://github.com/xiph/rav1e/tree/31435de9d76fddd38f6dcc31d4014574cebb2092) | [Builder recipe pin](https://raw.githubusercontent.com/FFmpeg-Builds/FFmpeg-Builds/f9657781b2b015692f7de1cbb54cb5a8301eb323/scripts.d/50-rav1e.sh). Resolved Cargo inputs and binary match pending. |

### Open distribution obligations

- Inventory the 9.1 shared archive members and match the packaged binaries to the pinned archives.
- Verify exact direct and transitive linked inputs, including resolved dependencies, patches, and build scripts. Collect their applicable license texts and copyright notices for the package.

### Source delivery

The v0.1.0 release carries `ffmpeg-n9.1-70-g8012bd6348-win64-lgpl-shared-sources.tar.xz`: FFmpeg, the build
scripts and every library revision listed in `BUILD_PROVENANCE-0.4.0.json`, with their nested Git trees and locked Rust
crates. Its `SOURCES.tsv` names the commit and origin of each tree.

## Historical FFmpeg 9.0.2 Windows evidence

The evidence below, including `BUILD_PROVENANCE.json`, `SOURCES.json`,
`components/`, and `rust/`, covers the earlier `n9.0.2-49-gc179411bbb`
LGPL-shared Windows archive. All nine executables and DLLs in the reviewed
package matched that upstream archive byte-for-byte.
`BUILD_PROVENANCE.json` records the exact release run, source pins, enabled build
recipes, original cache mount names, binary hashes and source delivery records.

Recovered source inputs comprise the exact FFmpeg source, 82 distinct pinned
top-level dependency trees, 27 nested trees, LAME SVN revision 7113 and 601
checksum-verified Rust crate archives. All 87 crateversions identified in actual
binary paths match the recorded lockfiles. The Rust standard-library source
commit is identified directly by those binaries. Exact upstream patch/build
scripts are supplied with the sources; no bit-for-bit rebuild is claimed.

The AMF recipe only installs headers: source delivery preserves those 58
header/license files unchanged and omits unrelated SDK binaries/docs. The
derivation records original and delivered hashes plus each file's hash.

Original notice texts are preserved byte-for-byte inside combined component
files. SOURCES.json records each original source path/digest and its byte offset
and length in the combined file, allowing independent extraction/verification.
Cargo manifests are preserved for author/SPDX metadata. Several upstream crates
omit license documents: available repository-specific texts were recovered,
and canonical MIT/MPL 2.0 wording is included beside the original package
metadata. No copyright owner or year is invented. Older crates without VCS
metadata are explicitly identified when a current upstream notice is used.

The notice/source set includes optional platform/test/build dependencies as a
superset. General-purpose toolchain acquisition and cargo-update-cc are recorded
reproducibility limits; they are not presented as proof of a native rebuild.
This evidence addresses the standalone BtbN FFmpeg subset and does not certify
the whole product or resolve the separate libmpv audit. Existing uploaded
binaries are unchanged; a reviewed notice/source supplement or rebuild must
accompany distribution.
