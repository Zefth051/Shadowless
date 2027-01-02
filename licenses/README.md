# License texts

The root `LICENSE` preserves Captail/Shadowless's GPL-2.0-or-later grant.
These unmodified GNU texts were retrieved from the Free Software Foundation:

- `GPL-3.0.txt`: https://www.gnu.org/licenses/gpl-3.0.txt
- `LGPL-3.0.txt`: https://www.gnu.org/licenses/lgpl-3.0.txt
- `LGPL-2.1.txt`: https://www.gnu.org/licenses/old-licenses/lgpl-2.1.txt

They cover relevant license terms; they do not replace component copyright
notices or exact corresponding source. Linux's GPLv3 dependencies require a
compatible distribution of the combined bundle. Review `docs/DEPENDENCY_AUDIT.md`.

## Linux 0.4 package

`licenses/linux/0.4/` is generated from the real 0.4 AppImage closure by
`tools/release/linux/gen_notices.py` (see its `README.md` and `INVENTORY.tsv`).
The Linux 0.4 package should ship `licenses/linux/0.4` (plus the three GNU texts
above) instead of the whole 0.3 `licenses/` tree. The 0.4 Linux package no longer
needs: `third-party/linux/qt6-*` and `third-party/linux/layer-shell-qt` (Qt and
LayerShellQt are not bundled any more), `third-party/obs`,
`third-party/ffmpeg` (Windows FFmpeg, including `ffmpeg/rust/CRATE_NOTICES.txt`)
and `third-party/mpv` (Windows libmpv). The old tree is kept for the Windows
package and as the source of the preserved AppImage-runtime notices; the owner
decides when to delete it. Technical inventory, not legal advice.
