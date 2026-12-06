//! Which sync model this build runs (DBSYNC-98, ADR-0004).
//!
//! On macOS the File Provider domain replaces the sync folder: the system owns the files under
//! `~/Library/CloudStorage`, the extension reports every change through the exchange, and nothing
//! of the folder pipeline may run next to it. That pipeline is the filesystem watcher, the local
//! scan and its rename heuristics, the DBSYNC-111 placeholder folders, `.cloudsc` sidecars and the
//! `hydrate_cloudsc` jobs. Windows keeps it.
//!
//! Each entry point of that pipeline asks [`sidecar_pipeline`] first and returns at once when it is
//! off. The answer is explicit and never inferred from `sync_folder` being unset, so a stray value
//! left by an older build cannot switch any of it back on.
//!
//! Unit tests run on the development Mac and exercise the pipeline there, so under `cfg(test)` it is
//! on unless a test turns it off with [`without_sidecar_pipeline`] to check a gate.

/// What a refused sync-folder operation answers when the pipeline is off.
pub(crate) const NO_SIDECARS: &str = "this build has no sync folder: Finder manages the files";

/// Whether this build runs the sync-folder pipeline. Off in a macOS build, on everywhere else.
pub(crate) fn sidecar_pipeline() -> bool {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        false
    }
    #[cfg(test)]
    {
        !tests::OFF.with(std::cell::Cell::get)
    }
    #[cfg(not(any(target_os = "macos", test)))]
    {
        true
    }
}

/// A sync folder the cutover forgot, and how many of its local changes never reached Dropbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForgottenFolder {
    pub(crate) path: String,
    pub(crate) unsent: u64,
}

/// Forgets a sync folder when this build has no pipeline to use it: an install from before the cutover
/// (DBSYNC-98). What the folder pipeline knew goes with it, so nothing synced from the folder is taken
/// for the domain's. The domain's own state stays: the projection, the pins and the delta cursor, which
/// a Mac that ran both before the cutover still needs. The folder itself stays on disk, untouched: no
/// migration or copy (DBSYNC-98).
///
/// The local changes still queued from the folder are dropped with its state, so they are counted first
/// and returned: the caller tells the user (DBSYNC-121). The folder's mass-deletion breaker goes on every
/// launch, folder or not, because nothing else clears it without the pipeline; a failure to clear it is
/// logged and does not keep the folder.
pub(crate) fn forget_sync_folder(
    db: &crate::storage::db::Db,
) -> crate::error::AppResult<Option<ForgottenFolder>> {
    if sidecar_pipeline() {
        return Ok(None);
    }
    if let Err(e) = crate::sync_pipeline::forget_sync_folder_breaker(db) {
        tracing::error!(error = %e, "could not clear the sync folder's deletion hold; forgetting the folder anyway");
    }
    let Some(path) = db.get_sync_folder()? else {
        return Ok(None);
    };
    let unsent = db.count_unsent_folder_changes()?;
    db.forget_folder_state()?;
    db.clear_sync_folder()?;
    Ok(Some(ForgottenFolder { path, unsent }))
}

/// What the user is told after a cutover that dropped local changes, or `None` when nothing was dropped.
pub(crate) fn unsent_notice(forgotten: &ForgottenFolder) -> Option<(String, String)> {
    if forgotten.unsent == 0 {
        return None;
    }
    let changes = if forgotten.unsent == 1 {
        "1 change".to_string()
    } else {
        format!("{} changes", forgotten.unsent)
    };
    Some((
        "Some changes were not sent to Dropbox".to_string(),
        format!(
            "{changes} in your old sync folder never reached Dropbox. The folder is still at {}: copy those files into Dropbox in Finder to send them.",
            forgotten.path
        ),
    ))
}

/// Runs `f` with the pipeline off on this thread, as a macOS build has it.
#[cfg(test)]
pub(crate) fn without_sidecar_pipeline<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            tests::OFF.with(|off| off.set(self.0));
        }
    }
    let _restore = Restore(tests::OFF.with(|off| off.replace(true)));
    f()
}

#[cfg(test)]
mod tests {
    thread_local! {
        pub(super) static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Proof this test can fail: dropping the `sidecar_pipeline()` check forgets the Windows folder;
    /// dropping `forget_folder_state` keeps the row; calling `reset_sync_state` instead drops the cursor.
    #[test]
    fn a_build_without_the_pipeline_forgets_the_old_folder_and_what_was_synced_from_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Db::new_at(&tmp.path().join("app.db")).expect("db");
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        db.upsert_local_file("a.txt", "h", 1, 0).unwrap();
        db.set_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY, "c")
            .unwrap();

        assert_eq!(
            super::forget_sync_folder(&db).unwrap(),
            None,
            "with the pipeline: kept"
        );
        assert!(db.get_sync_folder().unwrap().is_some());

        super::without_sidecar_pipeline(|| {
            assert!(super::forget_sync_folder(&db).unwrap().is_some());
            assert_eq!(super::forget_sync_folder(&db).unwrap(), None, "once");
        });
        assert_eq!(db.get_sync_folder().unwrap(), None);
        assert!(db.list_local_files().unwrap().is_empty());
        assert_eq!(
            db.get_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY)
                .unwrap()
                .as_deref(),
            Some("c"),
            "the domain's cursor stays"
        );
    }

    /// DBSYNC-121: the local changes the cutover drops are counted before they go, uploads, deletes and
    /// moves alike, whatever their state; a download or one already done is not a change the user lost.
    ///
    /// Proof this test can fail: counting after `forget_folder_state` gives 0; counting every job gives 6.
    #[test]
    fn the_cutover_counts_the_local_changes_it_drops() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Db::new_at(&tmp.path().join("app.db")).expect("db");
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        db.enqueue_job("upload", Some("a.txt"), Some("a.txt"))
            .unwrap();
        db.enqueue_job("delete", None, Some("b.txt")).unwrap();
        db.enqueue_job("move", Some("c.txt"), Some("d.txt"))
            .unwrap();
        db.enqueue_job("download", None, Some("e.txt")).unwrap();
        db.enqueue_job("upload", Some("f.txt"), Some("f.txt"))
            .unwrap();
        let id_of = |target: &str| {
            db.list_recent_jobs(100)
                .unwrap()
                .into_iter()
                .find(|j| j.target_path.as_deref() == Some(target))
                .unwrap()
                .id
        };
        db.mark_job_completed(id_of("f.txt")).unwrap();
        db.mark_job_failed(id_of("b.txt"), 5, Some("gave up"))
            .unwrap();
        db.enqueue_job("upload", Some("g.txt"), Some("g.txt"))
            .unwrap();

        let forgotten =
            super::without_sidecar_pipeline(|| super::forget_sync_folder(&db).unwrap()).unwrap();

        assert_eq!(
            forgotten,
            super::ForgottenFolder {
                path: "/Users/me/DropboxSync".into(),
                unsent: 4
            }
        );
        let (_, body) = super::unsent_notice(&forgotten).unwrap();
        assert!(body.starts_with("4 changes"), "{body}");
        assert!(body.contains("/Users/me/DropboxSync"), "{body}");
        assert_eq!(
            super::unsent_notice(&super::ForgottenFolder {
                unsent: 0,
                ..forgotten
            }),
            None
        );
    }

    /// DBSYNC-121: a breaker clear that fails does not keep the old folder for another launch.
    ///
    /// Proof this test can fail: returning on the clear's error keeps the folder and its state.
    #[test]
    fn a_failing_breaker_clear_still_forgets_the_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Db::new_at(&tmp.path().join("app.db")).expect("db");
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        db.upsert_local_file("a.txt", "h", 1, 0).unwrap();
        db.set_app_config("mass_delete_blocked_scan", "1").unwrap();
        db.make_app_config_deletes_fail_for("mass_delete_blocked_scan");

        let forgotten = super::without_sidecar_pipeline(|| super::forget_sync_folder(&db));

        assert!(forgotten.unwrap().is_some());
        assert_eq!(db.get_sync_folder().unwrap(), None);
        assert!(db.list_local_files().unwrap().is_empty());
        assert_eq!(
            db.get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .as_deref(),
            Some("1"),
            "the sabotaged clear really failed"
        );
    }

    #[test]
    fn tests_run_the_pipeline_unless_one_turns_it_off_and_it_comes_back_after() {
        assert!(super::sidecar_pipeline());
        super::without_sidecar_pipeline(|| assert!(!super::sidecar_pipeline()));
        assert!(super::sidecar_pipeline());
    }
}
