use super::*;

/// Windows runners hand out 8.3 short temp paths (`RUNNER~1`) while the store works on canonical roots;
/// absolute paths in these tests must live under the canonical form.
fn canonical_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new().tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap()
}

#[test]
fn interrupted_replace_moves_original_back_on_next_access() {
    let clips = canonical_tempdir();
    let original = clips.path().join("clip.mp4");
    fs::write(&original, b"untouched").unwrap();
    let store = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let mut replacement = store.begin_replace(&original, 1024).unwrap();
    fs::write(replacement.path(), b"staged output").unwrap();
    let staged = file_stamp(replacement.path()).unwrap();
    let pending = replacement.store.index.pending.as_mut().unwrap();
    pending.staged = staged;
    let backup = pending.backup.as_ref().unwrap().entry.version_id.clone();
    replacement.store.save().unwrap();
    platform::rename(
        &original,
        &replacement.store.data_path(&backup).unwrap(),
        false,
    )
    .unwrap();
    let stage = replacement.path().to_owned();
    assert!(!original.exists());
    assert!(stage.exists());
    // Model process death without running the transaction's rollback destructor.
    replacement.committed = true;
    drop(replacement);
    let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    assert_eq!(restarted.sweep().unwrap(), 0);
    assert_eq!(fs::read(&original).unwrap(), b"untouched");
    assert!(!stage.exists());
    assert_eq!(restarted.sweep().unwrap(), 0);
    assert!(restarted.list().unwrap().is_empty());
}

fn fixture() -> (tempfile::TempDir, PathBuf, RecoveryStore) {
    let clips = canonical_tempdir();
    let original = clips.path().join("clip.mp4");
    fs::write(&original, b"first").unwrap();
    let mut store = RecoveryStore::new(clips.path(), None, Retention::Manual)
        .unwrap()
        .with_session(RecoverySession::default());
    store.now = || 100;
    (clips, original, store)
}

fn replace(store: &RecoveryStore, original: &Path, bytes: &[u8]) {
    let replacement = store.begin_replace(original, bytes.len() as u64).unwrap();
    fs::write(replacement.path(), bytes).unwrap();
    replacement.publish(&CancellationToken::new()).unwrap();
}

#[test]
fn atomic_replace_and_restore_keep_the_original_name_at_every_boundary() {
    use PublicationStep::*;
    for stop_at in [StageDurable, JournalDurable, BackupPrepared, BackupNamed, BackupDurable, Replaced] {
        for restoring in [false, true] {
            let (clips, original, store) = fixture();
            let cancel = CancellationToken::new();
            let mut reached = false;
            let mut checkpoint = |step, transaction: &mut Replacement<'_>| {
                let expected = match (restoring, step == Replaced) {
                    (false, false) | (true, true) => b"first".as_slice(),
                    _ => b"second".as_slice(),
                };
                assert_eq!(fs::read(&original).unwrap(), expected, "{step:?}");
                if step == stop_at {
                    reached = true;
                    // Simulate process death: release the lock without rollback.
                    transaction.committed = true;
                    return Err(MediaError::Cancelled);
                }
                Ok(())
            };
            let result = if restoring {
                replace(&store, &original, b"second");
                let entry = store.list().unwrap().remove(0);
                store.restore_at_boundaries(&entry.version_id, None, &cancel, &mut checkpoint)
            } else {
                let replacement = store.begin_replace(&original, 1024).unwrap();
                fs::write(replacement.path(), b"second").unwrap();
                replacement.publish_at_boundaries(&cancel, copy_data, &mut checkpoint)
            };
            assert!(matches!(result, Err(MediaError::Cancelled)) && reached, "{stop_at:?}");
            let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
            let entries = restarted.list().unwrap();
            if restoring == (stop_at == Replaced) {
                assert_eq!(fs::read(&original).unwrap(), b"first");
            } else {
                assert_eq!(fs::read(&original).unwrap(), b"second");
            }
            if restoring || stop_at == Replaced {
                assert_eq!(entries.len(), 1);
                let data = store.dir.join(format!("{}.clip", entries[0].version_id));
                let expected = if restoring && stop_at == Replaced { b"second".as_slice() } else { b"first" };
                assert_eq!(fs::read(data).unwrap(), expected);
            } else {
                assert!(entries.is_empty());
            }
            assert_eq!(restarted.list().unwrap().len(), entries.len(), "{stop_at:?}");
            assert_eq!(fs::read_dir(clips.path()).unwrap().count(), 2);
        }
    }
}

#[test]
fn interrupted_restore_after_consuming_the_version_finishes_on_restart() {
    let (clips, original, store) = fixture();
    replace(&store, &original, b"second");
    let entry = store.list().unwrap().remove(0);
    let result = store.restore_at_boundaries(&entry.version_id, None, &Default::default(), |step, transaction| {
        if step == PublicationStep::Replaced {
            let source = transaction.store.data_path(&entry.version_id).unwrap();
            transaction.store.unlink_data(&source).unwrap();
            platform::sync_dir(&transaction.store.dir).unwrap();
            return Err(MediaError::Cancelled);
        }
        Ok(())
    });
    assert!(matches!(result, Err(MediaError::Cancelled)));
    assert_eq!(fs::read(&original).unwrap(), b"first");
    let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let versions = restarted.list().unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(fs::read(store.dir.join(format!("{}.clip", versions[0].version_id))).unwrap(), b"second");
}

#[test]
fn recovery_recreates_a_missing_name_from_a_durable_atomic_backup() {
    let (clips, original, store) = fixture();
    let replacement = store.begin_replace(&original, 1024).unwrap();
    fs::write(replacement.path(), b"second").unwrap();
    let result = replacement.publish_at_boundaries(&Default::default(), copy_data, |step, transaction| {
        if step == PublicationStep::BackupDurable {
            assert_eq!(fs::read(&original).unwrap(), b"first");
            transaction.committed = true;
            return Err(MediaError::Cancelled);
        }
        Ok(())
    });
    assert!(matches!(result, Err(MediaError::Cancelled)));
    // Model a filesystem that loses the target name before transaction recovery.
    fs::remove_file(&original).unwrap();
    let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let version = restarted.list().unwrap().remove(0);
    assert!(restarted.repaired_clip());
    assert_eq!(fs::read(&original).unwrap(), b"first");
    restarted.restore(&version.version_id, None, &Default::default()).unwrap();
    assert_eq!(fs::read(&original).unwrap(), b"first");
    assert_eq!(fs::read_dir(clips.path()).unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn directory_swap_keeps_two_workers_on_separate_indexes() {
    let (clips, original, store) = fixture();
    let first = store.begin_replace(&original, 1024).unwrap();
    fs::write(first.path(), b"first export").unwrap();
    let old_dir = clips.path().join("old-store");
    fs::rename(&store.dir, &old_dir).unwrap();

    let other = clips.path().join("other.mp4");
    fs::write(&other, b"other original").unwrap();
    let worker = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let second = worker.begin_replace(&other, 1024).unwrap();
    fs::write(second.path(), b"other export").unwrap();
    let new_index = fs::read(store.dir.join(INDEX_NAME)).unwrap();
    let result = first.publish(&CancellationToken::new());
    assert!(
        fs::read(store.dir.join(INDEX_NAME)).unwrap() == new_index,
        "the first worker must not overwrite the second worker's journal"
    );
    second.publish(&CancellationToken::new()).unwrap();
    let entries = worker.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].original_path, other);
    assert_eq!(fs::read(&other).unwrap(), b"other export");
    let original_bytes = if result.is_ok() {
        assert_eq!(fs::read(&original).unwrap(), b"first export");
        let old = RecoveryStore::new(clips.path(), Some(&old_dir), Retention::Manual).unwrap();
        let entry = old.list().unwrap().remove(0);
        fs::read(old_dir.join(format!("{}.clip", entry.version_id))).unwrap()
    } else {
        fs::read(&original).unwrap()
    };
    assert_eq!(original_bytes, b"first");
}

#[test]
fn renamed_pending_parent_does_not_block_unrelated_entries() {
    let (clips, original, store) = fixture();
    replace(&store, &original, b"second");
    replace(&store, &original, b"third");
    let existing = store.list().unwrap();

    let parent = clips.path().join("game");
    fs::create_dir(&parent).unwrap();
    let source = parent.join("pending.mp4");
    fs::write(&source, b"pending original").unwrap();
    let mut interrupted = store.begin_replace(&source, 1024).unwrap();
    fs::write(interrupted.path(), b"unfinished").unwrap();
    let backup = interrupted
        .store
        .index
        .pending
        .as_ref()
        .unwrap()
        .backup
        .as_ref()
        .unwrap()
        .entry
        .version_id
        .clone();
    let data = interrupted.store.data_path(&backup).unwrap();
    fs::rename(&source, data).unwrap();
    interrupted.committed = true;
    drop(interrupted);
    let renamed = clips.path().join("renamed");
    fs::rename(&parent, &renamed).unwrap();

    let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let entries = restarted.list().unwrap();
    assert_eq!(entries.len(), 3);
    let entry = entries
        .iter()
        .find(|entry| entry.version_id == backup)
        .unwrap();
    assert_eq!(serde_json::to_value(entry).unwrap()["pending"], true);
    assert!(restarted.delete(&backup).is_err());
    assert!(restarted
        .restore(&backup, None, &CancellationToken::new())
        .is_err());
    restarted.delete(&existing[0].version_id).unwrap();
    restarted
        .restore(&existing[1].version_id, None, &CancellationToken::new())
        .unwrap();
    assert_eq!(fs::read(&original).unwrap(), b"first");
    assert_eq!(
        fs::read(store.dir.join(format!("{backup}.clip"))).unwrap(),
        b"pending original"
    );

    // A newly created folder at the old path is not the journal's clip parent.
    fs::create_dir(&parent).unwrap();
    assert!(restarted
        .list()
        .unwrap()
        .iter()
        .any(|entry| entry.version_id == backup));
    assert!(!source.exists());
    fs::remove_dir(&parent).unwrap();
    fs::rename(&renamed, &parent).unwrap();
    assert!(restarted
        .list()
        .unwrap()
        .iter()
        .all(|entry| entry.version_id != backup));
    assert_eq!(fs::read(&source).unwrap(), b"pending original");
}

#[test]
fn cross_device_copy_rejects_a_source_changed_during_copy() {
    let (_clips, original, store) = fixture();
    let mut replacement = store.begin_replace(&original, 1024).unwrap();
    fs::write(replacement.path(), b"export").unwrap();
    // Exercise the copy and local rename paths on any test filesystem.
    replacement
        .store
        .index
        .pending
        .as_mut()
        .unwrap()
        .cross_device = true;
    let result =
        replacement.publish_with_copy(&CancellationToken::new(), |source, mut output, _| {
            use std::io::Write;
            let bytes = fs::read(source)?;
            output.write_all(&bytes[..2])?;
            fs::write(source, b"changed while copying")?;
            output.write_all(&bytes[2..])?;
            output.sync_all()?;
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(fs::read(&original).unwrap(), b"changed while copying");
    assert!(store.list().unwrap().is_empty());
    let files: HashSet<_> = fs::read_dir(&store.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        files,
        ["index.json".into(), "lock".into()].into_iter().collect()
    );
    assert_eq!(fs::read_dir(original.parent().unwrap()).unwrap().count(), 2);
}

#[test]
fn cross_device_rollback_resumes_after_removing_a_verified_displacement() {
    let (clips, original, store) = fixture();
    let mut interrupted = store.begin_replace(&original, 1024).unwrap();
    let pending = interrupted.store.index.pending.as_mut().unwrap();
    pending.cross_device = true;
    let pending = pending.clone();
    interrupted.store.save().unwrap();
    let backup = pending.backup.as_ref().unwrap();
    let id = &backup.entry.version_id;
    let data = interrupted.store.data_path(id).unwrap();
    copy_data(
        &original,
        &open_new(&data).unwrap(),
        &CancellationToken::new(),
    )
    .unwrap();
    fs::rename(&original, pending.displaced()).unwrap();
    fs::write(&original, b"external writer").unwrap();
    assert!(interrupted
        .store
        .abort_cross_device(&pending, backup, &data)
        .unwrap());
    interrupted.committed = true;
    drop(interrupted);

    let restarted = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
    let entries = restarted.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(&entries[0].version_id, id);
    assert_eq!(
        fs::read(store.dir.join(format!("{id}.clip"))).unwrap(),
        b"first"
    );
    assert_eq!(fs::read(&original).unwrap(), b"external writer");
}

#[test]
fn successful_publication_is_finalized_idempotently_after_a_crash() {
    let (_clips, original, store) = fixture();
    let mut replacement = store.begin_replace(&original, 1024).unwrap();
    fs::write(replacement.path(), b"new export").unwrap();
    let staged = file_stamp(replacement.path()).unwrap();
    let pending = replacement.store.index.pending.as_mut().unwrap();
    pending.staged = staged;
    let id = pending.backup.as_ref().unwrap().entry.version_id.clone();
    replacement.store.save().unwrap();
    let backup = replacement.store.data_path(&id).unwrap();
    platform::rename(&original, &backup, false).unwrap();
    platform::rename(replacement.path(), &original, false).unwrap();
    replacement.committed = true;
    drop(replacement);
    assert_eq!(store.list().unwrap()[0].version_id, id);
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(
        fs::read(store.dir.join(format!("{id}.clip"))).unwrap(),
        b"first"
    );
    assert_eq!(fs::read(&original).unwrap(), b"new export");
}

#[test]
fn restore_and_copy_preserve_all_unselected_versions_and_current_clip() {
    let (clips, original, store) = fixture();
    replace(&store, &original, b"second");
    replace(&store, &original, b"third");
    let list = store.list().unwrap();
    assert_eq!(list.len(), 2);
    assert_ne!(list[0].version_id, list[1].version_id);
    assert_eq!(
        store.usage().unwrap(),
        RecoveryUsage {
            bytes: 11,
            count: 2
        }
    );
    let cancel = CancellationToken::new();
    let older = &list[1].version_id;
    let copy_dir = tempfile::tempdir().unwrap();
    let copy = copy_dir.path().join("saved copy.mp4");
    store.restore(older, Some(&copy), &cancel).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"first");
    fs::write(&copy, b"independent").unwrap();
    assert!(store.restore(older, Some(&copy), &cancel).is_err());
    assert!(store
        .restore(older, Some(Path::new("../escaped.mp4")), &cancel)
        .is_err());
    let store_copy = clips.path().join(STORE_NAME).join("hidden copy.mp4");
    assert!(store.restore(older, Some(&store_copy), &cancel).is_err());
    assert_eq!(fs::read(&original).unwrap(), b"third");
    store.restore(older, None, &cancel).unwrap();
    assert_eq!(fs::read(&original).unwrap(), b"first");
    let after = store.list().unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].reason, "restore");
    assert_eq!(
        fs::read(store.dir.join(format!("{}.clip", after[0].version_id))).unwrap(),
        b"third"
    );
    assert_eq!(after[1].version_id, list[0].version_id);
    fs::remove_file(&original).unwrap();
    store.restore(&after[1].version_id, None, &cancel).unwrap();
    assert_eq!(fs::read(&original).unwrap(), b"second");
    assert_eq!(store.usage().unwrap().count, 1);
    assert!(store.empty("").is_err());
    assert_eq!(store.usage().unwrap().count, 1);
    store.empty("confirm=EMPTY").unwrap();
    assert_eq!(store.usage().unwrap(), RecoveryUsage::default());
    assert_eq!(fs::read(&original).unwrap(), b"second");
}

#[test]
fn restore_recreates_a_missing_game_folder() {
    let (clips, _original, store) = fixture();
    let folder = clips.path().join("Game");
    fs::create_dir(&folder).unwrap();
    let source = folder.join("clip.mp4");
    fs::write(&source, b"first").unwrap();
    replace(&store, &source, b"second");
    fs::remove_file(&source).unwrap();
    fs::remove_dir(&folder).unwrap();
    let id = store.list().unwrap().remove(0).version_id;
    assert_eq!(
        store.restore(&id, None, &CancellationToken::new()).unwrap(),
        fs::canonicalize(source).unwrap()
    );
    assert_eq!(fs::read(folder.join("clip.mp4")).unwrap(), b"first");
}

#[test]
fn timed_policies_expire_at_the_deadline_and_manual_is_indefinite() {
    let (_clips, original, mut store) = fixture();
    for (policy, seconds) in [
        (Retention::Day, 86_400),
        (Retention::ThreeDays, 259_200),
        (Retention::Week, 604_800),
    ] {
        store.retention = policy;
        replace(&store, &original, b"next");
        let entry = store.list().unwrap().remove(0);
        assert_eq!(entry.expires_at, Some(100 + seconds));
    }
    store.retention = Retention::Manual;
    replace(&store, &original, b"manual");
    store.now = || 86_499;
    assert_eq!(store.sweep().unwrap(), 0);
    store.now = || 86_500;
    assert_eq!(store.sweep().unwrap(), 1);
    store.now = || u64::MAX;
    assert_eq!(store.sweep().unwrap(), 2);
    assert_eq!(store.list().unwrap()[0].expires_at, None);
}

#[test]
fn boot_and_session_expiry_require_explicit_policies() {
    let (_clips, original, mut store) = fixture();
    store.retention = Retention::Boot;
    store.boot_id = Some("boot-a".into());
    replace(&store, &original, b"boot");
    store.retention = Retention::Session;
    replace(&store, &original, b"session");
    store.retention = Retention::Manual;
    replace(&store, &original, b"manual");
    assert_eq!(store.sweep().unwrap(), 0);
    let mut next = store.clone().with_session(RecoverySession::default());
    assert_eq!(
        next.sweep().unwrap(),
        0,
        "a parallel Core must preserve the live session"
    );
    drop(store);
    assert_eq!(next.sweep().unwrap(), 1);
    next.boot_id = None;
    assert_eq!(
        next.sweep().unwrap(),
        0,
        "an unknown boot id is not proof of reboot"
    );
    next.boot_id = Some("boot-b".into());
    assert_eq!(next.sweep().unwrap(), 1);
    next.retention = Retention::Session;
    replace(&next, &original, b"closing");
    assert_eq!(next.end_session().unwrap(), 1);
    assert_eq!(next.usage().unwrap().count, 1);
}

#[cfg(unix)]
#[test]
fn sweeping_rejects_symlinks_and_traversal_and_ignores_unindexed_files() {
    let (clips, original, mut store) = fixture();
    store.retention = Retention::Day;
    replace(&store, &original, b"current");
    let id = store.list().unwrap().remove(0).version_id;
    let data = store.dir.join(format!("{id}.clip"));
    let outside = clips.path().join("outside.clip");
    fs::write(&outside, b"never delete").unwrap();
    let unindexed = store.dir.join("unindexed.clip");
    fs::write(&unindexed, b"keep").unwrap();
    fs::remove_file(&data).unwrap();
    std::os::unix::fs::symlink(&outside, &data).unwrap();
    store.now = || 90_000;
    assert!(store.sweep().is_err());
    assert!(data.is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"never delete");

    fs::remove_file(&data).unwrap();
    fs::write(&data, b"first").unwrap();
    let index = store.dir.join(INDEX_NAME);
    let index_bytes = fs::read(&index).unwrap();
    let mut document: serde_json::Value = serde_json::from_slice(&index_bytes).unwrap();
    document["entries"][0]["version_id"] = serde_json::json!("../outside");
    fs::write(&index, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(store.sweep().is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"never delete");
    fs::write(&index, index_bytes).unwrap();
    assert_eq!(store.sweep().unwrap(), 1);
    assert!(!data.exists());
    assert_eq!(fs::read(unindexed).unwrap(), b"keep");
}

#[test]
fn cancellation_after_staging_releases_the_lock_and_removes_the_stage() {
    let (_clips, original, store) = fixture();
    let replacement = store.begin_replace(&original, 1024).unwrap();
    let stage = replacement.path().to_owned();
    fs::write(&stage, b"new export").unwrap();
    assert!(
        store.sweep().is_err(),
        "a second operation cannot repair a live journal"
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        replacement.publish(&cancel),
        Err(MediaError::Cancelled)
    ));
    assert!(!stage.exists());
    assert_eq!(fs::read(original).unwrap(), b"first");
    assert_eq!(store.usage().unwrap(), RecoveryUsage::default());
}

#[test]
fn space_is_checked_before_creating_the_store_or_staging() {
    let (clips, original, store) = fixture();
    let store = store.with_free_space(|_| Ok(0));
    assert!(matches!(
        store.begin_replace(&original, 4096),
        Err(MediaError::InsufficientSpace { available: 0, .. })
    ));
    assert_eq!(fs::read(&original).unwrap(), b"first");
    assert_eq!(fs::read_dir(clips.path()).unwrap().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn cross_device_replace_and_restore_preserve_bytes_and_check_both_volumes() {
    // CI and the local sandbox allow writes here and to the system temporary directory.
    let clips = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let archive = tempfile::tempdir().unwrap();
    if platform::same_filesystem(clips.path(), archive.path()).unwrap() {
        eprintln!("Skipping cross-device test: this runner places both temporary directories on one mount");
        return;
    }
    let source = clips.path().join("recording.mp4");
    let configured = archive.path().join("archive");
    fs::write(&source, b"a complete original").unwrap();
    let store = RecoveryStore::new(clips.path(), Some(&configured), Retention::Manual).unwrap();
    let full = store.clone().with_free_space(|path| {
        Ok(if path.starts_with(std::env::temp_dir()) {
            0
        } else {
            u64::MAX
        })
    });
    assert!(matches!(
        full.begin_replace(&source, 4096),
        Err(MediaError::InsufficientSpace { available: 0, .. })
    ));
    assert!(!configured.exists());
    assert_eq!(fs::read(&source).unwrap(), b"a complete original");

    // Crash after the fsynced archive copy and local displacement, before publication.
    let mut interrupted = store.begin_replace(&source, 1024).unwrap();
    fs::write(interrupted.path(), b"unfinished export").unwrap();
    let staged = file_stamp(interrupted.path()).unwrap();
    let pending = interrupted.store.index.pending.as_mut().unwrap();
    assert!(pending.cross_device);
    pending.staged = staged;
    let pending = pending.clone();
    interrupted.store.save().unwrap();
    let id = &pending.backup.as_ref().unwrap().entry.version_id;
    let data = interrupted.store.data_path(id).unwrap();
    copy_data(
        &source,
        &open_new(&data).unwrap(),
        &CancellationToken::new(),
    )
    .unwrap();
    platform::rename(&source, &pending.displaced(), false).unwrap();
    interrupted.committed = true;
    drop(interrupted);
    assert!(!source.exists());
    assert_eq!(store.sweep().unwrap(), 0);
    assert_eq!(store.sweep().unwrap(), 0);
    assert_eq!(fs::read(&source).unwrap(), b"a complete original");
    assert!(!pending.displaced().exists() && !pending.stage().exists() && !data.exists());

    replace(&store, &source, b"trimmed");
    assert_eq!(fs::read(&source).unwrap(), b"trimmed");
    let first = store.list().unwrap().remove(0);
    let stored = configured.join(format!("{}.clip", first.version_id));
    assert_eq!(fs::read(stored).unwrap(), b"a complete original");
    store
        .restore(&first.version_id, None, &CancellationToken::new())
        .unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"a complete original");
    let displaced = store.list().unwrap().remove(0);
    assert_eq!(
        fs::read(configured.join(format!("{}.clip", displaced.version_id))).unwrap(),
        b"trimmed"
    );
    assert_eq!(fs::read_dir(clips.path()).unwrap().count(), 1);
}

/// Opens like libmpv and ffmpeg do: others may read and write, nobody may replace.
#[cfg(windows)]
fn hold(path: &Path) -> File {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().read(true).share_mode(1 | 2).open(path).unwrap()
}

#[test]
#[cfg(windows)]
fn replace_waits_for_a_clip_that_is_being_closed() {
    let (_clips, original, store) = fixture();
    let held = hold(&original);
    let closing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        drop(held);
    });
    replace(&store, &original, b"second");
    closing.join().unwrap();
    assert_eq!(fs::read(&original).unwrap(), b"second");
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
#[cfg(windows)]
fn a_clip_that_stays_open_is_left_untouched_and_can_be_replaced_later() {
    let (clips, original, store) = fixture();
    let held = hold(&original);
    let replacement = store.begin_replace(&original, 1024).unwrap();
    fs::write(replacement.path(), b"second").unwrap();
    assert!(matches!(replacement.publish(&CancellationToken::new()), Err(MediaError::InUse)));
    assert_eq!(fs::read(&original).unwrap(), b"first");
    drop(held);
    replace(&store, &original, b"third");
    assert_eq!(fs::read(&original).unwrap(), b"third");
    assert_eq!(store.list().unwrap().len(), 1);
    let left: Vec<_> = clips.path().read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left.len(), 2, "only the clip and the store: {left:?}");
}
