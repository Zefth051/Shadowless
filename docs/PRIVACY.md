# Shadowless Privacy Policy

Effective date: August 3, 2026

This policy applies to the Shadowless desktop application and its official
Microsoft Store and GitHub distributions.

## Summary

Shadowless records instant replays locally on Windows and Linux. Shadowless does not
sell personal information, include advertising or analytics, automatically
upload recordings, or provide the developer with access to your captures.

## Information processed locally

Depending on the features you enable, Shadowless may process:

- desktop, application, or game video frames;
- desktop or game audio;
- microphone audio;
- monitor, audio-device, GPU, codec, and game-process information needed to
  configure capture;
- replay files and their technical metadata;
- settings such as hotkeys, selected devices, and output folders.

On Linux, enabling the optional input overlay also processes events from the
selected keyboard, mouse or controller devices. Saving input events writes a
`<clip>.inputs.json` companion next to a clip. The full-keyboard layout can record
anything typed while capture is active, including passwords and messages. Input
capture is off by default; device access requires an explicit grant, and saved
events have a separate opt-in control. Disable this feature before typing
sensitive information. The overlay does not generally identify password fields
in other applications.

This information is processed on your device to maintain the replay buffer,
save clips, organize recordings, show previews, and trim saved videos. Shadowless
does not transmit captured video or audio to the developer or to a Shadowless
cloud service.

Shadowless does not attempt to bypass DRM or protected-media restrictions.
Protected content may appear black or unavailable in recordings.

## Local storage

Saved replays are written to the folder you select. Replay buffers and recording
stems remain local and may use memory or temporary disk files, depending on the
capture engine. Recovery can retain earlier clip versions and unfinished
recordings; deleting an exported clip does not necessarily erase those copies.
Use the recovery controls and retention settings to manage them.

Shadowless stores configuration and diagnostic logs under its local application
data. Current production profiles use these directories:

```text
Windows settings: %APPDATA%\Shadowless
Windows state/logs: %LOCALAPPDATA%\Shadowless\state\logs
Linux settings: $XDG_CONFIG_HOME/Shadowless (default ~/.config/Shadowless)
Linux state/logs: $XDG_STATE_HOME/Shadowless/logs (default ~/.local/state/Shadowless/logs)
```

Windows may map Store-package application data to a package-specific location.
Logs can contain technical errors, device and GPU names, codec settings, game
or process names, and local file paths. Logs do not intentionally contain raw
video frames or recorded audio. Logs are not uploaded automatically. Review
them and remove sensitive paths or names before attaching them to a public bug
report.

## Network access

Shadowless has no telemetry, analytics, advertising, account, or cloud-storage
service.

The Microsoft Store build relies on Microsoft Store for application updates
and does not check GitHub Releases for updates. Microsoft Store may process
installation, licensing, update, and diagnostic information under Microsoft's
own privacy terms.

Installer and Portable builds distributed through GitHub may contact the
GitHub Releases API, the project's static update manifest on GitHub's raw-content
or Pages hosts, and release download hosts to check for and download updates. Those requests identify
the Shadowless version and necessarily expose network information such as the IP
address to GitHub. GitHub processes that information under the
[GitHub Privacy Statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).

Opening a GitHub, support, or repository link from Shadowless launches your
default web browser. The destination website then applies its own privacy
policy.

If you enable Discord Rich Presence, Shadowless sends the detected game's name
to the local Discord client. Discord may publish or transmit this activity under
your Discord account settings and privacy policy. Disable Rich Presence in
Shadowless to stop this integration. Recorded video, audio and input-event files
are not included in presence updates.

When you click **Report bug**, Shadowless adds its version, distribution channel,
Windows version and build, GPU and driver version when available, and current
recording configuration to the GitHub URL so the bug form opens prefilled. It
also includes a short recent diagnostic excerpt after removing paths, network
addresses, identifiers, window titles, device names, secrets, and uncontrolled
third-party library output. Shadowless does not include the complete log,
usernames, recorded content, or files. Opening the link sends those prefilled
values to GitHub; nothing is published until you review the form and submit the
issue yourself.

## Permissions

Shadowless uses only permissions needed for its recording workflow, including:

- screen and game capture;
- system-audio and optional microphone capture;
- global replay hotkeys;
- access to folders selected for replay storage;
- hardware encoder detection;
- optional startup with Windows.

Microphone recording and startup with Windows can be disabled in Shadowless's
settings. Capture can be stopped at any time by turning Instant Replay off or
exiting Shadowless.

## Sharing and disclosure

Shadowless does not sell or share local recordings, settings, or diagnostic logs.
Information can leave your device when you choose to share a replay or log,
when a non-Store build performs the update requests described above, or through
Discord when its optional presence integration is enabled.

## Retention and deletion

You control saved replay retention. Replays can be deleted from Shadowless or
Windows File Explorer. Configuration and logs remain locally until you delete
them or Windows removes the application's data. Uninstalling Shadowless does not
guarantee removal of replay files stored in your chosen output folder.

## Children's privacy

Shadowless is a general-purpose recording utility and is not directed to children.
The developer does not knowingly collect personal information from children.

## Changes to this policy

Material changes will be published in this file and recorded in the
repository's Git history. The effective date above will be updated when the
policy changes.

## Contact

For privacy questions, open an issue in the
[Shadowless repository](https://github.com/Zefth051/Shadowless/issues). Do not include
recordings, logs, local paths, or other sensitive information in a public
issue.
