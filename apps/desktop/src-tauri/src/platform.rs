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

/// A sync folder the cutover forgot, and the local changes from it that never reached Dropbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForgottenFolder {
    pub(crate) path: String,
    pub(crate) unsent: crate::storage::db::UnsentChanges,
}

/// Forgets a sync folder when this build has no pipeline to use it: an install from before the cutover
/// (DBSYNC-98). What the folder pipeline knew goes with it, so nothing synced from the folder is taken
/// for the domain's. The domain's own state stays: the projection, the pins and the delta cursor, which
/// a Mac that ran both before the cutover still needs. The folder itself stays on disk, untouched: no
/// migration or copy (DBSYNC-98).
///
/// The local changes still queued from the folder are dropped with its state, so they are listed in the
/// same transaction and a notice about them is kept until the user dismisses it (DBSYNC-121). The
/// folder's mass-deletion breaker goes on every launch, folder or not, because nothing else clears it
/// without the pipeline; a failure to clear it is logged and does not keep the folder.
pub(crate) fn forget_sync_folder(
    db: &crate::storage::db::Db,
) -> crate::error::AppResult<Option<ForgottenFolder>> {
    if sidecar_pipeline() {
        return Ok(None);
    }
    if let Err(e) = crate::sync_pipeline::forget_sync_folder_breaker(db) {
        tracing::error!(error = %e, "could not clear the sync folder's deletion hold; forgetting the folder anyway");
    }
    Ok(db
        .forget_sync_folder_reporting(unsent_notice)?
        .map(|(path, unsent)| ForgottenFolder { path, unsent }))
}

/// What the user is told after a cutover that dropped local changes, or `None` when nothing was dropped.
pub(crate) fn unsent_notice(
    folder: &str,
    unsent: &crate::storage::db::UnsentChanges,
) -> Option<String> {
    fn plural(n: usize, one: &str, many: &str) -> String {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    }
    fn some(paths: &[String]) -> String {
        const SHOWN: usize = 5;
        let mut listed = paths
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if paths.len() > SHOWN {
            listed.push_str(&format!(" and {} more", paths.len() - SHOWN));
        }
        listed
    }
    // The folder is untouched since the cutover, so whether each file is still there can be looked at
    // rather than claimed.
    let (present, gone): (Vec<String>, Vec<String>) = unsent
        .uploads
        .iter()
        .cloned()
        .partition(|p| std::path::Path::new(folder).join(p).exists());
    let mut parts = Vec::new();
    if !present.is_empty() {
        parts.push(format!(
            "{} in your old sync folder never reached Dropbox ({}). They are still in {folder}: copy them into Dropbox in Finder to upload them.",
            plural(present.len(), "changed file", "changed files"),
            some(&present)
        ));
    }
    if !gone.is_empty() {
        parts.push(format!(
            "{} that never reached Dropbox {} no longer in the folder ({}).",
            plural(gone.len(), "changed file", "changed files"),
            if gone.len() == 1 { "is" } else { "are" },
            some(&gone)
        ));
    }
    if !unsent.deletes_and_moves.is_empty() {
        parts.push(format!(
            "{} made there never reached Dropbox ({}), so Dropbox still has those items as they were.",
            plural(unsent.deletes_and_moves.len(), "delete or move", "deletes or moves"),
            some(&unsent.deletes_and_moves)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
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
    /// dropping `delete_folder_state` keeps the row; calling `reset_sync_state` instead drops the cursor.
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

    /// DBSYNC-121: the local changes the cutover drops are listed before they go: paths whose newest
    /// upload, delete or move is unfinished or failed. Work coming from Dropbox, a job done, a failure a
    /// later job for the same path replaced (of any type), and a failed move the scan settled are not
    /// changes the user lost. A move is named by both paths; an upload whose file is gone says so.
    ///
    /// Proof this test can fail: listing after the forget gives nothing; grouping by job type too lists
    /// `k.txt` and `New`; dropping the settled-move check lists `Old -> New`.
    #[test]
    fn the_cutover_lists_the_local_changes_it_drops_and_keeps_a_notice() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Db::new_at(&tmp.path().join("app.db")).expect("db");
        let folder = tmp.path().join("DropboxSync");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), b"a").unwrap();
        let folder = folder.to_str().unwrap().to_string();
        db.set_sync_folder(&folder).unwrap();
        let newest = |target: &str| {
            db.list_recent_jobs(100)
                .unwrap()
                .into_iter()
                .filter(|j| j.target_path.as_deref() == Some(target))
                .map(|j| j.id)
                .max()
                .unwrap()
        };
        db.enqueue_job("upload", Some("a.txt"), Some("a.txt"))
            .unwrap();
        db.enqueue_job("delete", None, Some("b.txt")).unwrap();
        db.mark_job_failed(newest("b.txt"), 5, Some("gave up"))
            .unwrap();
        db.enqueue_job("move", Some("c.txt"), Some("d.txt"))
            .unwrap();
        db.enqueue_job("download", None, Some("e.txt")).unwrap();
        db.enqueue_job("local_delete", None, Some("h.txt")).unwrap();
        db.enqueue_job("hydrate_cloudsc", None, None).unwrap();
        for _ in 0..2 {
            db.enqueue_job("upload", Some("f.txt"), Some("f.txt"))
                .unwrap();
            db.mark_job_failed(newest("f.txt"), 5, Some("gave up"))
                .unwrap();
        }
        db.enqueue_job("upload", Some("f.txt"), Some("f.txt"))
            .unwrap();
        db.mark_job_completed(newest("f.txt")).unwrap();
        db.enqueue_job("upload", Some("k.txt"), Some("k.txt"))
            .unwrap();
        db.mark_job_failed(newest("k.txt"), 5, Some("gave up"))
            .unwrap();
        db.enqueue_job("delete", None, Some("k.txt")).unwrap();
        db.mark_job_completed(newest("k.txt")).unwrap();
        db.enqueue_job("move", Some("Old"), Some("New")).unwrap();
        db.mark_job_failed(newest("New"), 5, Some("gave up"))
            .unwrap();
        db.enqueue_job("upload", Some("New/x.txt"), Some("New/x.txt"))
            .unwrap();
        db.mark_job_completed(newest("New/x.txt")).unwrap();
        db.enqueue_job("upload", Some("g.txt"), Some("g.txt"))
            .unwrap();

        let forgotten =
            super::without_sidecar_pipeline(|| super::forget_sync_folder(&db).unwrap()).unwrap();

        assert_eq!(forgotten.path, folder);
        assert_eq!(forgotten.unsent.uploads, vec!["a.txt", "g.txt"]);
        assert_eq!(
            forgotten.unsent.deletes_and_moves,
            vec!["b.txt", "c.txt -> d.txt"]
        );
        let notice = db
            .get_app_config(crate::storage::db::CUTOVER_NOTICE_KEY)
            .unwrap()
            .expect("the notice is kept");
        assert!(notice.starts_with("1 changed file in your old sync folder never reached Dropbox (a.txt). They are still in"), "{notice}");
        assert!(
            notice.contains(
                "1 changed file that never reached Dropbox is no longer in the folder (g.txt)."
            ),
            "{notice}"
        );
        assert!(
            notice.contains(
                "2 deletes or moves made there never reached Dropbox (b.txt, c.txt -> d.txt)"
            ),
            "{notice}"
        );
        assert_eq!(db.get_sync_folder().unwrap(), None);
    }

    /// DBSYNC-121: nothing dropped, nothing to tell; and the list is cut short in the notice.
    #[test]
    fn the_notice_is_only_for_dropped_changes_and_stays_short() {
        let mut unsent = crate::storage::db::UnsentChanges::default();
        assert_eq!(super::unsent_notice("/f", &unsent), None);
        unsent.uploads = (1..=7).map(|n| format!("{n}.txt")).collect();
        let notice = super::unsent_notice("/f", &unsent).unwrap();
        assert!(
            notice.contains("(1.txt, 2.txt, 3.txt, 4.txt, 5.txt and 2 more)"),
            "{notice}"
        );
        assert!(!notice.contains("delete"), "{notice}");
    }

    /// DBSYNC-121: one transaction. A failure after the jobs are read leaves the folder, its jobs and
    /// no notice, so the next launch reports them instead of finding nothing.
    ///
    /// Proof this test can fail: committing the forget before the failing write keeps no jobs.
    #[test]
    fn a_failed_forget_keeps_the_folder_and_its_changes_for_the_next_launch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::storage::db::Db::new_at(&tmp.path().join("app.db")).expect("db");
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        db.enqueue_job("upload", Some("a.txt"), Some("a.txt"))
            .unwrap();
        db.make_app_config_deletes_fail_for("sync_folder");

        assert!(super::without_sidecar_pipeline(|| super::forget_sync_folder(&db)).is_err());

        assert!(db.get_sync_folder().unwrap().is_some());
        assert_eq!(db.list_recent_jobs(10).unwrap().len(), 1);
        assert_eq!(
            db.get_app_config(crate::storage::db::CUTOVER_NOTICE_KEY)
                .unwrap(),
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
        db.set_app_config("mass_delete_blocked_remote", "1")
            .unwrap();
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
        assert_eq!(
            db.get_app_config("mass_delete_blocked_remote").unwrap(),
            None,
            "the keys after it are still cleared"
        );
    }

    #[test]
    fn tests_run_the_pipeline_unless_one_turns_it_off_and_it_comes_back_after() {
        assert!(super::sidecar_pipeline());
        super::without_sidecar_pipeline(|| assert!(!super::sidecar_pipeline()));
        assert!(super::sidecar_pipeline());
    }
}
