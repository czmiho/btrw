use super::{
    App, DirLoadJob, DirStatsJob, DuCacheEntry, DuJob, DuMsg, FlatJob, FlatMsg, Mode,
    SpaceReportState, SpaceScanJob, SpaceScanMsg, TimeTravelJob, TimeTravelState,
};
use btrw_core::btrfs_du::{SnapshotUsage, compute_snapshot_usage};
use btrw_core::btrfs_send::diff_snapshots_via_send;
use btrw_core::btrfs_space::SnapshotSpaceReport;
use btrw_core::compare::{
    DirCompareResult, DirStats, PatchExportSummary, compare_directory_cancellable,
    scan_directory_stats, scan_flat_changes, sort_pane_rows,
};
use btrw_core::config::{LiveDiffStrategy, SortOrder};
use btrw_core::model::Source;
use btrw_core::temp_snapshot::TempRoSnapshot;
use btrw_core::timetravel::{TimeTravelHistory, discover_file_versions};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

impl App {
    pub fn cancel_dir_load_job(&mut self) -> bool {
        if let Some(job) = self.dir_load_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn cancel_export_job(&mut self) -> bool {
        if let Some(job) = self.export_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            // Keep receiver alive so any patch already published to disk is still announced.
            self.pending_exports.push(job);
            true
        } else {
            false
        }
    }

    pub fn reload_dir(&mut self) {
        self.cancel_dir_load_job();
        self.cancel_dir_stats_job();
        self.cancel_flat_job();
        self.flat_mode = None;
        self.dir_stats.clear();
        self.dir_load_gen = self.dir_load_gen.wrapping_add(1);
        let generation = self.dir_load_gen;
        if let (Some(left), Some(right)) = (self.left_source(), self.right_source()) {
            let lpath = left.path().clone();
            let rpath = right.path().clone();
            let rel = self.rel_dir.clone();
            let show_meta = self.config.diff.show_metadata_only;
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_w = Arc::clone(&cancel);
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let res = compare_directory_cancellable(&lpath, &rpath, &rel, show_meta, &cancel_w);
                if !cancel_w.load(Ordering::Relaxed) {
                    let _ = tx.send(res);
                }
            });
            // Wait briefly for fast directories so normal navigation has zero flicker,
            // while slow/hashed directories continue asynchronously without blocking keys.
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(mut res) => {
                    sort_pane_rows(&mut res.rows, self.sort_order);
                    self.compare = res;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.compare = DirCompareResult::default();
                    self.dir_load_job = Some(DirLoadJob {
                        generation,
                        cancel,
                        rx,
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.compare = DirCompareResult::default();
                    self.notice = Some(self.catalog.t("status-worker-error"));
                }
            }
        } else {
            self.compare = DirCompareResult::default();
        }
        self.clamp_selection();
    }


    pub(super) fn apply_du_result(&mut self, path: PathBuf, res: Result<SnapshotUsage, String>) {
        match res {
            Ok(usage) => {
                self.du_cache.insert(
                    path,
                    DuCacheEntry {
                        usage: Some(usage),
                        error: None,
                    },
                );
            }
            Err(err) => {
                let prev_usage = self.du_cache.get(&path).and_then(|e| e.usage.clone());
                self.du_cache.insert(
                    path,
                    DuCacheEntry {
                        usage: prev_usage,
                        error: Some(err),
                    },
                );
            }
        }
    }

    pub(super) fn select_du_targets(&self, paths: Vec<PathBuf>, force: bool) -> Vec<PathBuf> {
        if force {
            paths
        } else {
            paths
                .into_iter()
                .filter(|p| self.du_cache.get(p).is_none_or(DuCacheEntry::needs_retry))
                .collect()
        }
    }

    pub fn start_du_job(&mut self, paths: Vec<PathBuf>, force: bool) {
        // Ignore repeated batch (`s`) requests while a batch job is already active.
        if !force && self.du_job.as_ref().is_some_and(|j| j.is_batch) {
            return;
        }
        let targets = self.select_du_targets(paths, force);
        if targets.is_empty() {
            return;
        }
        self.cancel_du_job();
        let total = targets.len();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            for path in targets {
                if cancel_worker.load(Ordering::Relaxed) {
                    break;
                }
                let _ = tx.send(DuMsg::Started(path.clone()));
                let res = compute_snapshot_usage(&path, &cancel_worker);
                if cancel_worker.load(Ordering::Relaxed) {
                    break;
                }
                let _ = tx.send(DuMsg::Result(path, res));
            }
            let _ = tx.send(DuMsg::Finished);
        });

        self.du_job = Some(DuJob {
            cancel,
            rx,
            handle: Some(handle),
            total,
            done: 0,
            current: None,
            is_batch: !force,
        });
    }

    pub fn cancel_du_job(&mut self) -> bool {
        if let Some(mut job) = self.du_job.take() {
            // Preserve already-delivered results before stopping the worker.
            while let Ok(msg) = job.rx.try_recv() {
                if let DuMsg::Result(p, res) = msg {
                    self.apply_du_result(p, res);
                }
            }
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(handle) = job.handle.take() {
                let _ = handle.join();
            }
            while let Ok(msg) = job.rx.try_recv() {
                if let DuMsg::Result(p, res) = msg {
                    self.apply_du_result(p, res);
                }
            }
            true
        } else {
            false
        }
    }

    pub fn start_dir_stats_for_selected(&mut self) {
        if self.flat_mode.is_some() {
            return;
        }
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if !row.is_dir() {
            return;
        }
        if self.left_source().is_none() || self.right_source().is_none() {
            return;
        }
        let rel = row.rel_path;
        // Avoid duplicating an already active or queued directory scan.
        if self
            .dir_stats_job
            .as_ref()
            .is_some_and(|j| j.active_rel == rel)
            || self.dir_stats_queue.iter().any(|p| p == &rel)
        {
            return;
        }
        self.dir_stats.insert(rel.clone(), DirStats::default());
        self.dir_stats_queue.push_back(rel);
        self.pump_dir_stats_queue();
    }

    pub(super) fn pump_dir_stats_queue(&mut self) {
        if self.dir_stats_job.is_some() {
            return;
        }
        let Some(rel) = self.dir_stats_queue.pop_front() else {
            return;
        };
        let (lpath, rpath) = match (self.left_source(), self.right_source()) {
            (Some(left), Some(right)) => (left.path().clone(), right.path().clone()),
            _ => {
                self.dir_stats_queue.clear();
                return;
            }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let active_rel = rel.clone();

        thread::spawn(move || {
            let rel_send = rel.clone();
            scan_directory_stats(&lpath, &rpath, &rel, &cancel_worker, |stats| {
                let _ = tx.send((rel_send.clone(), stats.clone()));
            });
        });

        self.dir_stats_job = Some(DirStatsJob {
            active_rel,
            cancel,
            rx,
        });
    }

    pub fn cancel_dir_stats_job(&mut self) -> bool {
        let had_queued = !self.dir_stats_queue.is_empty();
        for queued in self.dir_stats_queue.drain(..) {
            if self.dir_stats.get(&queued).is_some_and(|s| !s.done) {
                self.dir_stats.remove(&queued);
            }
        }
        if let Some(job) = self.dir_stats_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            had_queued
        }
    }

    pub fn start_flat_scan(&mut self, scope: PathBuf) {
        let (lpath, rpath, left_ro, right_ro, left_live, right_live) =
            match (self.left_source(), self.right_source()) {
                (Some(left), Some(right)) => (
                    left.path().clone(),
                    right.path().clone(),
                    left.is_read_only(),
                    right.is_read_only(),
                    matches!(left, Source::Live { .. }),
                    matches!(right, Source::Live { .. }),
                ),
                _ => return,
            };
        self.cancel_flat_job();
        self.cancel_dir_stats_job();
        let show_metadata = self.config.diff.show_metadata_only;
        let use_temp_ro = self.config.btrfs.live_strategy == LiveDiffStrategy::TempRoSnapshot;
        let snaps_dir = self.effective_snapshots_dir().to_path_buf();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let scope_worker = scope.clone();

        thread::spawn(move || {
            let mut used_send = false;
            let both_ro = left_ro && right_ro && lpath != rpath;
            let can_temp_ro = use_temp_ro
                && lpath != rpath
                && ((left_ro && right_live) || (right_ro && left_live));

            let send_attempt = if both_ro {
                Some(diff_snapshots_via_send(
                    &lpath,
                    &rpath,
                    &scope_worker,
                    show_metadata,
                    &cancel_worker,
                    |scanned, path| {
                        let _ = tx.send(FlatMsg::Progress(scanned, path.display().to_string()));
                    },
                ))
            } else if can_temp_ro {
                let live_path = if right_live { &rpath } else { &lpath };
                match TempRoSnapshot::create(live_path, &snaps_dir) {
                    Ok(temp_snap) => {
                        let (sl, sr) = if right_live {
                            (lpath.as_path(), temp_snap.path())
                        } else {
                            (temp_snap.path(), rpath.as_path())
                        };
                        let r = diff_snapshots_via_send(
                            sl,
                            sr,
                            &scope_worker,
                            show_metadata,
                            &cancel_worker,
                            |scanned, path| {
                                let _ =
                                    tx.send(FlatMsg::Progress(scanned, path.display().to_string()));
                            },
                        );
                        // Explicit drop ensures immediate deletion before sending results to UI.
                        drop(temp_snap);
                        Some(r)
                    }
                    Err(_) => None,
                }
            } else {
                None
            };

            let res = match send_attempt {
                Some(Ok(r)) => {
                    used_send = true;
                    r
                }
                Some(Err(_)) if cancel_worker.load(Ordering::Relaxed) => return,
                _ => scan_flat_changes(
                    &lpath,
                    &rpath,
                    &scope_worker,
                    show_metadata,
                    &cancel_worker,
                    |scanned, path| {
                        let _ = tx.send(FlatMsg::Progress(scanned, path.display().to_string()));
                    },
                ),
            };
            if !cancel_worker.load(Ordering::Relaxed) {
                let _ = tx.send(FlatMsg::Done(scope_worker, res, used_send));
            }
        });

        self.flat_job = Some(FlatJob {
            cancel,
            rx,
            scanned: 0,
            current_path: String::new(),
        });
    }

    pub fn cancel_flat_job(&mut self) -> bool {
        if let Some(job) = self.flat_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn start_timetravel_for_selected(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.is_dir() || self.timeline.is_empty() {
            return;
        }
        self.cancel_timetravel_job();
        let sources = self.timeline.clone();
        let total_sources = sources.len();
        let rel_path = row.rel_path;
        let rel_worker = rel_path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let hist = discover_file_versions(&sources, &rel_worker, &cancel_worker);
            if !cancel_worker.load(Ordering::Relaxed) {
                let _ = tx.send(hist);
            }
        });

        self.tt_job = Some(TimeTravelJob {
            cancel,
            rx,
            rel_path,
            total_sources,
            group_idx: self.active_group,
            verified_live_target: self.verified_live_target().cloned(),
        });
    }

    pub fn cancel_timetravel_job(&mut self) -> bool {
        if let Some(job) = self.tt_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn start_space_scan(&mut self) {
        let active_panel_path = match self.active_side {
            btrw_core::model::PanelSide::Left => self.left_source().or_else(|| self.right_source()),
            btrw_core::model::PanelSide::Right => self.right_source().or_else(|| self.left_source()),
        }
        .map(|s| s.path().clone());
        let target = self
            .active_group_target()
            .filter(|p| p.is_absolute() && p.is_dir())
            .cloned()
            .or(active_panel_path);
        let Some(target) = target else {
            self.notice = Some(self.catalog.t("space-no-target"));
            return;
        };

        self.cancel_space_job();

        // Capture active subvolume's timeline snapshots with their verified (FSID, tree_id)
        // so `[` / `]` in the Space Report modal only matches snapshots on the scanned Btrfs FS.
        let active_tl_idx = match self.active_side {
            btrw_core::model::PanelSide::Left => self.left_idx,
            btrw_core::model::PanelSide::Right => self.right_idx,
        };
        let other_tl_idx = match self.active_side {
            btrw_core::model::PanelSide::Left => self.right_idx,
            btrw_core::model::PanelSide::Right => self.left_idx,
        };
        let mut timeline_snaps: Vec<([u8; 16], u64, String)> = Vec::new();
        let mut active_snap_pos: Option<usize> = None;
        let mut other_snap_pos: Option<usize> = None;
        for (tl_idx, src) in self.timeline.iter().enumerate() {
            if let Source::Snapshot(info) = src
                && let Ok(fd) = btrw_core::fs_safe::open_dir_safe(&info.path)
            {
                let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&fd);
                if let (Some(fsid), Some(meta)) = (
                    btrw_core::fs_safe::btrfs_fsid(raw_fd),
                    btrw_core::fs_safe::btrfs_subvol_meta(raw_fd),
                ) {
                    let pos = timeline_snaps.len();
                    timeline_snaps.push((fsid, meta.treeid, info.label.clone()));
                    if tl_idx == active_tl_idx {
                        active_snap_pos = Some(pos);
                    } else if tl_idx == other_tl_idx {
                        other_snap_pos = Some(pos);
                    }
                }
            }
        }
        let selected_snap_idx = active_snap_pos
            .or(other_snap_pos)
            .unwrap_or_else(|| timeline_snaps.len().saturating_sub(1));

        let expected_fsid = btrw_core::fs_safe::open_dir_safe(&target)
            .ok()
            .and_then(|fd| btrw_core::fs_safe::btrfs_fsid(std::os::fd::AsRawFd::as_raw_fd(&fd)));

        self.mode = Mode::SpaceReport(Box::new(SpaceReportState {
            target_path: target.clone(),
            expected_fsid,
            running: true,
            progress_done: 0,
            progress_total: 0,
            current_tree: 0,
            current_is_snap: false,
            retry_attempt: None,
            result: None,
            timeline_snaps,
            selected_snap_idx,
            scroll: 0,
        }));

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                if let Mode::SpaceReport(st) = &mut self.mode {
                    st.running = false;
                    st.result = Some(Err(format!("cannot locate btrw binary: {e}")));
                }
                return;
            }
        };
        self.spawn_space_worker_cmd(exe, vec!["--internal-space-scan".into(), target.into()]);
    }

    pub(super) fn spawn_space_worker_cmd(&mut self, exe: PathBuf, args: Vec<std::ffi::OsString>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read};
            use std::process::{Command, Stdio};

            let mut child = match Command::new(&exe)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(SpaceScanMsg::Done(Err(format!(
                        "cannot start space scan worker: {e}"
                    ))));
                    return;
                }
            };

            let Some(stdout_pipe) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                let _ = tx.send(SpaceScanMsg::Done(Err(
                    "space scan stdout unavailable".to_string(),
                )));
                return;
            };
            let Some(stderr_pipe) = child.stderr.take() else {
                let _ = child.kill();
                let _ = child.wait();
                let _ = tx.send(SpaceScanMsg::Done(Err(
                    "space scan stderr unavailable".to_string(),
                )));
                return;
            };

            // Drain stdout concurrently with stderr & wait loop to avoid pipe deadlocks on large reports.
            let out_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
                let mut buf = Vec::new();
                let mut r = stdout_pipe;
                r.read_to_end(&mut buf)?;
                Ok(buf)
            });

            let tx_err = tx.clone();
            let err_handle = thread::spawn(move || -> Option<String> {
                let mut last_err = None;
                let reader = BufReader::new(stderr_pipe);
                for line in reader.lines().map_while(Result::ok) {
                    let parts: Vec<&str> = line.split('\t').collect();
                    match parts.first().copied() {
                        Some("PROGRESS") if parts.len() >= 5 => {
                            if let (Ok(done), Ok(total), Ok(tree_id)) = (
                                parts[1].parse::<usize>(),
                                parts[2].parse::<usize>(),
                                parts[3].parse::<u64>(),
                            ) {
                                let is_snap = parts[4] == "snap";
                                let _ = tx_err.send(SpaceScanMsg::Progress {
                                    done,
                                    total,
                                    tree_id,
                                    is_snap,
                                });
                            }
                        }
                        Some("RETRY") if parts.len() >= 3 => {
                            if let (Ok(attempt), Ok(max)) =
                                (parts[1].parse::<u32>(), parts[2].parse::<u32>())
                            {
                                let reason = if parts.len() >= 4 {
                                    parts[3..].join("\t")
                                } else {
                                    String::new()
                                };
                                let _ = tx_err.send(SpaceScanMsg::Retry {
                                    attempt,
                                    max,
                                    reason,
                                });
                            }
                        }
                        Some("ERROR") if parts.len() >= 2 => {
                            last_err = Some(parts[1..].join("\t"));
                        }
                        _ if !line.trim().is_empty() => {
                            last_err = Some(line);
                        }
                        _ => {}
                    }
                }
                last_err
            });

            let exit_status = loop {
                if cancel_worker.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return;
                }
                match child.try_wait() {
                    Ok(Some(st)) => break st,
                    Ok(None) => thread::sleep(Duration::from_millis(20)),
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        if !cancel_worker.load(Ordering::Relaxed) {
                            let _ = tx.send(SpaceScanMsg::Done(Err(format!(
                                "space scan wait failed: {e}"
                            ))));
                        }
                        return;
                    }
                }
            };

            let stdout_res = out_handle
                .join()
                .map_err(|_| "space scan stdout reader panicked".to_string())
                .and_then(|r| r.map_err(|e| format!("space scan stdout read failed: {e}")));
            let last_err = err_handle.join().ok().flatten();

            if cancel_worker.load(Ordering::Relaxed) {
                return;
            }

            if exit_status.success() {
                match stdout_res {
                    Ok(bytes) => {
                        let stdout_str = String::from_utf8_lossy(&bytes);
                        match SnapshotSpaceReport::from_wire_output(&stdout_str) {
                            Some(rep) => {
                                let _ = tx.send(SpaceScanMsg::Done(Ok(rep)));
                            }
                            None => {
                                let _ = tx.send(SpaceScanMsg::Done(Err(
                                    "worker exited without valid space report".to_string(),
                                )));
                            }
                        }
                    }
                    Err(msg) => {
                        let _ = tx.send(SpaceScanMsg::Done(Err(msg)));
                    }
                }
            } else {
                let msg = last_err
                    .unwrap_or_else(|| format!("snapshot space scan failed ({exit_status})"));
                let _ = tx.send(SpaceScanMsg::Done(Err(msg)));
            }
        });

        self.space_job = Some(SpaceScanJob {
            cancel,
            rx,
            handle: Some(handle),
        });
    }

    pub fn cancel_space_job(&mut self) -> bool {
        if let Some(mut job) = self.space_job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            if let Some(handle) = job.handle.take() {
                let _ = handle.join();
            }
            true
        } else {
            false
        }
    }

    pub fn cancel_all_jobs(&mut self) {
        self.cancel_du_job();
        self.cancel_dir_load_job();
        self.cancel_dir_stats_job();
        self.cancel_export_job();
        self.cancel_flat_job();
        self.cancel_timetravel_job();
        self.cancel_space_job();
    }

    pub fn poll_background_jobs(&mut self) {
        let mut dir_load_result: Option<(u64, DirCompareResult)> = None;
        let mut dir_load_disconnected = false;
        if let Some(job) = &self.dir_load_job {
            match job.rx.try_recv() {
                Ok(res) => dir_load_result = Some((job.generation, res)),
                Err(mpsc::TryRecvError::Disconnected) => dir_load_disconnected = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((generation, mut res)) = dir_load_result {
            self.dir_load_job = None;
            if generation == self.dir_load_gen && self.flat_mode.is_none() {
                sort_pane_rows(&mut res.rows, self.sort_order);
                self.compare = res;
                self.clamp_selection();
            }
        } else if dir_load_disconnected {
            self.dir_load_job = None;
            self.notice = Some(self.catalog.t("status-worker-error"));
        }

        let mut export_result: Option<Result<(PatchExportSummary, PathBuf), String>> = None;
        let mut export_disconnected = false;
        if let Some(job) = &self.export_job {
            match job.rx.try_recv() {
                Ok(res) => export_result = Some(res),
                Err(mpsc::TryRecvError::Disconnected) => export_disconnected = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(res) = export_result {
            self.export_job = None;
            match res {
                Ok((summary, output_path)) => {
                    self.notice = Some(self.catalog.t_args(
                        "export-ok",
                        &[
                            ("exported", (summary.files_exported as i64).into()),
                            ("path", output_path.display().to_string().into()),
                            ("skipped", (summary.files_skipped as i64).into()),
                        ],
                    ));
                }
                Err(detail) => {
                    self.notice = Some(
                        self.catalog
                            .t_args("export-err", &[("detail", detail.into())]),
                    );
                }
            }
        } else if export_disconnected {
            self.export_job = None;
            self.notice = Some(self.catalog.t("status-worker-error"));
        }

        // Poll cancelled/superseded export jobs so any file already published to disk is still announced.
        if !self.pending_exports.is_empty() {
            let mut still_pending = Vec::new();
            let mut announced: Option<(PatchExportSummary, PathBuf)> = None;
            for job in self.pending_exports.drain(..) {
                match job.rx.try_recv() {
                    Ok(Ok((summary, output_path))) => announced = Some((summary, output_path)),
                    Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {}
                    Err(mpsc::TryRecvError::Empty) => still_pending.push(job),
                }
            }
            self.pending_exports = still_pending;
            if let Some((summary, output_path)) = announced {
                self.notice = Some(self.catalog.t_args(
                    "export-ok",
                    &[
                        ("exported", (summary.files_exported as i64).into()),
                        ("path", output_path.display().to_string().into()),
                        ("skipped", (summary.files_skipped as i64).into()),
                    ],
                ));
            }
        }
        let mut du_finished = false;
        let mut du_disconnected = false;
        let mut du_results = Vec::new();
        if let Some(job) = &mut self.du_job {
            loop {
                match job.rx.try_recv() {
                    Ok(DuMsg::Started(p)) => job.current = Some(p),
                    Ok(DuMsg::Result(p, res)) => {
                        du_results.push((p, res));
                        job.done += 1;
                        job.current = None;
                    }
                    Ok(DuMsg::Finished) => {
                        du_finished = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        du_disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        for (p, res) in du_results {
            self.apply_du_result(p, res);
        }
        if du_finished || du_disconnected {
            if let Some(mut job) = self.du_job.take()
                && let Some(handle) = job.handle.take()
            {
                let _ = handle.join();
            }
            if du_disconnected && !du_finished {
                self.notice = Some(self.catalog.t("status-worker-error"));
            }
        }

        let mut dir_done = false;
        if let Some(job) = &mut self.dir_stats_job {
            loop {
                match job.rx.try_recv() {
                    Ok((rel, stats)) => {
                        if stats.done {
                            dir_done = true;
                        }
                        self.dir_stats.insert(rel, stats);
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        dir_done = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        if dir_done {
            self.dir_stats_job = None;
            self.pump_dir_stats_queue();
        }

        let mut flat_result: Option<(PathBuf, DirCompareResult, bool)> = None;
        let mut flat_disconnected = false;
        if let Some(job) = &mut self.flat_job {
            loop {
                match job.rx.try_recv() {
                    Ok(FlatMsg::Progress(n, p)) => {
                        job.scanned = n;
                        job.current_path = p;
                    }
                    Ok(FlatMsg::Done(scope, res, used_send)) => {
                        flat_result = Some((scope, res, used_send));
                        break;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        flat_disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        if let Some((scope, mut res, used_send)) = flat_result {
            self.flat_job = None;
            self.flat_mode = Some((scope, used_send));
            self.sort_order = SortOrder::DeltaDesc;
            sort_pane_rows(&mut res.rows, self.sort_order);
            self.compare = res;
            self.selected = 0;
            self.scroll = 0;
            self.filter.clear();
        } else if flat_disconnected {
            self.flat_job = None;
            self.notice = Some(self.catalog.t("status-worker-error"));
        }

        let mut tt_done: Option<(TimeTravelHistory, Option<usize>, Option<PathBuf>)> = None;
        let mut tt_disconnected = false;
        if let Some(job) = &self.tt_job {
            match job.rx.try_recv() {
                Ok(hist) => {
                    tt_done = Some((hist, job.group_idx, job.verified_live_target.clone()));
                }
                Err(mpsc::TryRecvError::Disconnected) => tt_disconnected = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((history, group_idx, verified_live_target)) = tt_done {
            self.tt_job = None;
            // Discard stale Time Travel result if user switched groups OR opened another modal.
            if group_idx != self.active_group || !matches!(self.mode, Mode::Browse) {
                return;
            }
            if !history.errors.is_empty() {
                self.notice = Some(format!(
                    "Time Travel partial: {} read error(s) ({})",
                    history.errors.len(),
                    history.errors[0]
                ));
            }
            if history.versions.is_empty() {
                self.notice = Some(self.catalog.t("tt-empty"));
            } else {
                let active_idx = history.versions.len() - 1;
                let mut state = TimeTravelState {
                    history,
                    group_idx,
                    verified_live_target,
                    active_idx,
                    pinned: Vec::new(),
                    highlight: self.config.diff.timetravel_highlight,
                    content_cache: HashMap::new(),
                    rendered: Vec::new(),
                    scroll_y: 0,
                    scroll_x: 0,
                };
                state.rebuild_lines(
                    self.config.diff.max_file_bytes,
                    self.config.diff.max_lines,
                    true,
                );
                self.mode = Mode::TimeTravel(Box::new(state));
            }
        } else if tt_disconnected {
            self.tt_job = None;
            self.notice = Some(self.catalog.t("status-worker-error"));
        }

        let mut space_finished = false;
        let mut space_msgs = Vec::new();
        if let Some(job) = &self.space_job {
            loop {
                match job.rx.try_recv() {
                    Ok(msg) => {
                        if matches!(msg, SpaceScanMsg::Done(_)) {
                            space_finished = true;
                        }
                        space_msgs.push(msg);
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        space_finished = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
        if space_finished
            && let Some(mut job) = self.space_job.take()
            && let Some(handle) = job.handle.take()
        {
            let _ = handle.join();
        }
        if let Mode::SpaceReport(state) = &mut self.mode {
            for msg in space_msgs {
                match msg {
                    SpaceScanMsg::Progress {
                        done,
                        total,
                        tree_id,
                        is_snap,
                    } => {
                        state.retry_attempt = None;
                        state.progress_done = done;
                        state.progress_total = total;
                        state.current_tree = tree_id;
                        state.current_is_snap = is_snap;
                    }
                    SpaceScanMsg::Retry {
                        attempt,
                        max,
                        reason,
                    } => {
                        state.retry_attempt = Some((attempt, max, reason));
                        state.progress_done = 0;
                    }
                    SpaceScanMsg::Done(res) => {
                        state.running = false;
                        state.retry_attempt = None;
                        state.result = Some(match res {
                            Ok(rep)
                                if state
                                    .expected_fsid
                                    .is_some_and(|exp| exp != rep.fsid) =>
                            {
                                Err("target filesystem changed during scan (FSID mismatch)"
                                    .to_string())
                            }
                            other => other,
                        });
                    }
                }
            }
            if space_finished && state.running {
                state.running = false;
                state.result = Some(Err(self.catalog.t("status-worker-error")));
            }
        }
    }
}
