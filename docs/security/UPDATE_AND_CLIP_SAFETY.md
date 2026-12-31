# Update and clip safety

## Windows selective updates

The selective update helper never requests UAC elevation and refuses to process
a plan in an elevated process, including a manually elevated invocation. A
protected installation falls back to the verified full Setup/Portable package.
The full installer owns any required privileged installation workflow.

Staging uses a fresh directory. Existing staging trees are never deleted or
reused. Before installation, the helper checks absolute directories, rejects
links/reparse points, restricts staged and target paths to their declared trees,
rejects duplicate targets and restricts relaunch to the installed Shadowless.exe.
Windows directory handles prevent directory exchange; verified staged files
remain open without write/delete sharing until copying has completed.

The helper confirms process exit before touching binaries. It does not proceed
after a fixed timeout. Files are created exclusively and partial copies are
included in rollback. Rollback errors are reported and backups are retained
rather than claiming restoration succeeded.

The app reports `prepared` while waiting for shutdown. A terminal receipt in the
installation records success or failure for the next startup; only a receipt
matching the running version/build is displayed as successfully installed. That
completed state still permits a later update check.

The staged plan is user-controlled data, not an independently signed statement of
publisher identity. Refusing elevated processing is the boundary that keeps this
data from being interpreted with administrator privileges.

## Manual clip categorization

Manual moves reject linked game folders and retain directory handles during the
operation. On Linux, moves resolve against pinned directory descriptors and use
`RENAME_NOREPLACE`. On Windows, ancestor directory handles deny delete sharing,
and `MoveFileExW` is called without replacement flags.

The video, marker journal and `<clip>.inputs.json` move together. Orphan
companions reserve their names, racing collisions never overwrite an existing
file, and a failed move rolls transferred files back. The video is published
last. The Core refuses recategorization while an export or restore is editing
the library.

These mechanisms protect the in-app transaction against ordinary errors and
directory redirection. They do not make several filesystem renames crash-atomic;
a system crash between moves can still require recovery of associated files.
