# Installing, upgrading and rolling back Shadowless 0.4.0

## Linux (AppImage, x86-64)

**New install**
1. Download `Shadowless-0.4.0-linux-x86_64.AppImage` and `SHA256SUMS.txt`, then run `sha256sum -c SHA256SUMS.txt`.
2. Move the AppImage to a permanent place, for example `~/Applications`. Make it executable with `chmod +x`, then start it.
3. Capture goes through your desktop's screen-sharing portal. The first time, choose the screen to record.

**Upgrading from 0.3**
- **Automatic.** The 0.3 updater replaces your AppImage in place and keeps its old filename. Your login entry keeps working.
- **Manual.**
  1. Quit 0.3 from the tray.
  2. Replace the old file with the 0.4.0 AppImage, keeping the same path if you use launch at login.
  3. Start it.

On first start, 0.4.0 copies your 0.3 settings into its own settings. It never changes the 0.3 file `~/.config/Shadowless/Shadowless.conf`. Your clips stay in their folder.

**Rolling back to 0.3**
1. Run `Shadowless --quit`.
2. Download `Shadowless-0.3.7-linux-x86_64.AppImage` from the `linux-v0.3.7` release and put it at the same path.
3. Start it. 0.3 reads its unchanged settings, and clips recorded with 0.4 stay in the folder.

## Windows 10 22H2 / Windows 11 (x64)

**Requirement:** Microsoft Visual C++ 2015-2022 Redistributable (x64), 14.44 or later.
- **Setup:** when the runtime is missing, Setup offers to download it from Microsoft (`https://aka.ms/vc14/vc_redist.x64.exe`), checks Microsoft's signature and installs it.
- **Portable:** install the runtime yourself from the same link. `Shadowless.exe` tells you if it is missing.

**New install with Setup**
1. Check the download: `Get-FileHash .\Shadowless-0.4.0-Setup-win-x64.exe -Algorithm SHA256`, then compare the result with `SHA256SUMS.txt`.
2. Run Setup. No administrator rights are needed; it installs for your account.
3. Start Shadowless from Start.

**Portable**
1. Extract `Shadowless-0.4.0-Portable-win-x64.zip`.
2. Run `Shadowless-0.4.0\Shadowless.exe`.

Settings and clips are kept outside the folder.

**Upgrading from 0.3**
- **0.3 installed with Setup.**
  1. Quit 0.3 from the tray, or run `Shadowless --quit`.
  2. Run the 0.4.0 Setup. It installs into the same folder and removes the old 0.3 program files and shortcuts.
  
  The 0.3 updater can also do this for you, since it runs the same Setup.
- **0.3 portable.** The 0.3 updater copies the new files over the old folder. Old 0.3-only files stay there but are not used. For a clean folder, extract the 0.4.0 zip to a new folder instead.

On first start, 0.4.0 imports `%APPDATA%\Shadowless\config.json` and only reads it.

**Rolling back to 0.3.3**
- **Setup:**
  1. Quit 0.4.0.
  2. Uninstall it in Settings → Apps.
  3. Install 0.3.3 again with its Setup.

  Your clips and `config.json` are kept.
- **Portable:** delete the 0.4.0 folder and extract the 0.3.3 zip again.

**Uninstall**
- Settings → Apps → Shadowless → Uninstall. Clips and settings are kept.
- To also remove the settings, delete `%APPDATA%\Shadowless` and `%LOCALAPPDATA%\Shadowless` by hand.

## Reporting a problem
- **Windows:** run `powershell -ExecutionPolicy Bypass -File Collect-Diagnostics.ps1`. It is read-only. It writes a zip on the Desktop with no clips and no account name in it.
- **Linux:** use Settings → About → Export diagnostics.
