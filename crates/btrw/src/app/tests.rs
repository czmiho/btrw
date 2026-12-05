use super::*;
use btrw_core::config::TimeTravelHighlight;
use btrw_core::fs_safe::{format_os_display, open_file_safe};
use btrw_core::model::{SnapshotKind, Source};
use btrw_core::restore::RestorePlan;
use btrw_core::timetravel::TimeTravelLineKind;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
    use btrw_core::fs_safe::StatSig;
    use btrw_core::model::SnapshotInfo;
    use btrw_core::timetravel::{FileVersionMeta, TimeTravelHistory, TimeTravelLine};
    use std::time::{Duration, UNIX_EPOCH};

    fn dummy_sig() -> StatSig {
        StatSig {
            dev: 1,
            ino: 2,
            nlink: 1,
            mode: libc::S_IFREG | 0o644,
            uid: 1000,
            gid: 1000,
            size: 10,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
            ctime_sec: 1_700_000_000,
            ctime_nsec: 0,
        }
    }

    #[test]
    fn saveas_utf8_cursor_editing_and_validation() {
        let mut st = SaveAsState {
            source_root: PathBuf::from("/snap"),
            source_label: "s1".to_string(),
            rel_path: PathBuf::from("článek.txt"),
            source_sig: dummy_sig(),
            current_dir: PathBuf::from("/tmp"),
            subdirs: Vec::new(),
            dir_selected: 0,
            filename: "článek.txt".to_string(),
            original_os_name: None,
            filename_edited: false,
            cursor: "článek.txt".chars().count(),
            focus: SaveAsFocus::Filename,
        };

        // Move left 4 chars (before ".txt"), insert "_ř", verify UTF-8 integrity.
        for _ in 0..4 {
            st.cursor_left();
        }
        st.insert_char('_');
        st.insert_char('ř');
        assert_eq!(st.filename, "článek_ř.txt");

        // Reject path separators inside filename.
        st.insert_char('/');
        assert_eq!(st.filename, "článek_ř.txt");

        // Home + Delete removes 'č'.
        st.cursor_home();
        st.delete_char();
        assert_eq!(st.filename, "lánek_ř.txt");

        // End + Backspace removes 't'.
        st.cursor_end();
        st.backspace();
        assert_eq!(st.filename, "lánek_ř.tx");
        assert_eq!(st.full_dest_path(), Some(PathBuf::from("/tmp/lánek_ř.tx")));

        // Invalid names ("..", "") return None.
        st.filename = "..".to_string();
        assert_eq!(st.full_dest_path(), None);
        st.filename = "   ".to_string();
        assert_eq!(st.full_dest_path(), None);
    }

    #[test]
    fn timetravel_space_pinning_and_jump_change() {
        let mk_ver = |idx: usize, label: &str| FileVersionMeta {
            timeline_idx: idx,
            root_path: PathBuf::from(format!("/s{idx}")),
            label: label.to_string(),
            timestamp: None,
            is_live: idx == 3,
            verified_parent: true,
            exists: true,
            size: Some(10),
            error: None,
        };
        let mut tt = TimeTravelState {
            history: TimeTravelHistory {
                rel_path: PathBuf::from("a.txt"),
                total_sources_checked: 10,
                versions: vec![
                    mk_ver(0, "s0"),
                    mk_ver(1, "s1"),
                    mk_ver(2, "s2"),
                    mk_ver(3, "LIVE"),
                ],
                errors: Vec::new(),
            },
            group_idx: None,
            verified_live_target: None,
            active_idx: 2,
            pinned: Vec::new(),
            highlight: TimeTravelHighlight::PreviousVersion,
            content_cache: HashMap::new(),
            rendered: vec![
                TimeTravelLine { line_no: Some(1), kind: TimeTravelLineKind::Context, text: "a".into() },
                TimeTravelLine { line_no: Some(2), kind: TimeTravelLineKind::Context, text: "b".into() },
                TimeTravelLine { line_no: Some(3), kind: TimeTravelLineKind::Context, text: "c".into() },
                TimeTravelLine { line_no: Some(4), kind: TimeTravelLineKind::Context, text: "d".into() },
                TimeTravelLine { line_no: Some(5), kind: TimeTravelLineKind::Added, text: "chg1".into() },
                TimeTravelLine { line_no: Some(6), kind: TimeTravelLineKind::Context, text: "e".into() },
                TimeTravelLine { line_no: Some(7), kind: TimeTravelLineKind::Context, text: "f".into() },
                TimeTravelLine { line_no: Some(8), kind: TimeTravelLineKind::Context, text: "g".into() },
                TimeTravelLine { line_no: Some(9), kind: TimeTravelLineKind::Removed, text: "chg2".into() },
            ],
            scroll_y: 0,
            scroll_x: 0,
        };

        // Pin 2, then 0 -> sorted pair (0, 2).
        tt.toggle_pin();
        assert_eq!(tt.pinned, vec![2]);
        assert_eq!(tt.pinned_pair(), None);
        tt.active_idx = 0;
        tt.toggle_pin();
        assert_eq!(tt.pinned_pair(), Some((0, 2)));

        // Pinning a 3rd replaces oldest of pair -> sorted (2, 3).
        tt.active_idx = 3;
        tt.toggle_pin();
        assert_eq!(tt.pinned_pair(), Some((2, 3)));

        // Unpinning 3 leaves [2].
        tt.toggle_pin();
        assert_eq!(tt.pinned, vec![2]);
        assert_eq!(tt.pinned_pair(), None);

        // Jump forward to first change (index 4 -> scroll_y = 1), then second (index 8 -> scroll_y = 5).
        tt.jump_change(true);
        assert_eq!(tt.scroll_y, 1);
        tt.jump_change(true);
        assert_eq!(tt.scroll_y, 5);
    }

    #[test]
    fn picker_groups_snapshots_by_day_newest_first() {
        let catalog = Catalog::new(Locale::En);
        let day1 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let day2 = day1 + Duration::from_secs(86_400);
        let timeline = vec![
            Source::Snapshot(SnapshotInfo {
                path: PathBuf::from("/snaps/s1"),
                live_target: PathBuf::from("/"),
                label: "s1".into(),
                created_at: Some(day1),
                kind: SnapshotKind::Scheduled,
                read_only: true,
                verified_parent: true,
            }),
            Source::Snapshot(SnapshotInfo {
                path: PathBuf::from("/snaps/s2"),
                live_target: PathBuf::from("/"),
                label: "s2".into(),
                created_at: Some(day2),
                kind: SnapshotKind::Event,
                read_only: true,
                verified_parent: true,
            }),
            Source::Live {
                path: PathBuf::from("/"),
                label: "LIVE (/)".into(),
            },
        ];

        // Collapsed: LIVE + 2 day headers.
        let collapsed = build_picker_entries_from(&timeline, &catalog, &BTreeSet::new());
        assert_eq!(collapsed.len(), 3);
        assert!(matches!(collapsed[0], PickerEntry::Live { .. }));
        assert!(matches!(collapsed[1], PickerEntry::Day { count: 1, expanded: false, .. }));

        // Expand newest day -> 4 items total.
        let newest_day = match &collapsed[1] {
            PickerEntry::Day { day_key, .. } => day_key.clone(),
            _ => unreachable!(),
        };
        let mut expanded_set = BTreeSet::new();
        expanded_set.insert(newest_day);
        let expanded = build_picker_entries_from(&timeline, &catalog, &expanded_set);
        assert_eq!(expanded.len(), 4);
        assert!(matches!(expanded[2], PickerEntry::Snapshot { timeline_idx: 1, .. }));
    }

    #[test]
    fn saveas_and_export_reload_subdirs_with_empty_snapshots_dir() {
        let base = std::env::temp_dir().join(format!("snapshot-diff-subdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("alpha")).unwrap();
        std::fs::create_dir_all(base.join("beta")).unwrap();

        let empty: &[PathBuf] = &[];
        let mut save = SaveAsState {
            source_root: base.clone(),
            source_label: "s".into(),
            rel_path: PathBuf::from("a.txt"),
            source_sig: StatSig::default(),
            current_dir: base.clone(),
            subdirs: Vec::new(),
            dir_selected: 0,
            filename: "a.txt".into(),
            original_os_name: None,
            filename_edited: false,
            cursor: 5,
            focus: SaveAsFocus::DirTree,
        };
        save.reload_subdirs(empty);
        assert_eq!(save.subdirs.len(), 2);

        let mut exp = ExportPatchState {
            scope: ExportScope::CurrentDir,
            selected_row: None,
            custom_roots: None,
            current_dir: base.clone(),
            subdirs: Vec::new(),
            dir_selected: 0,
            filename: "out.patch".into(),
            cursor: 9,
            focus: ExportFocus::DirTree,
        };
        exp.reload_subdirs(empty);
        assert_eq!(exp.subdirs.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stale_timetravel_result_discarded_after_group_switch() {
        let base = std::env::temp_dir().join(format!("snapshot-diff-ttstale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );
        app.active_group = Some(1);
        let (tx, rx) = mpsc::channel();
        tx.send(TimeTravelHistory {
            rel_path: PathBuf::from("f.txt"),
            total_sources_checked: 1,
            versions: vec![FileVersionMeta {
                timeline_idx: 0,
                root_path: base.clone(),
                label: "s0".into(),
                timestamp: None,
                is_live: false,
                verified_parent: true,
                exists: true,
                size: Some(5),
                error: None,
            }],
            errors: Vec::new(),
        })
        .unwrap();
        app.tt_job = Some(TimeTravelJob {
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
            rel_path: PathBuf::from("f.txt"),
            total_sources: 1,
            group_idx: Some(0),
            verified_live_target: Some(base.clone()),
        });

        app.poll_background_jobs();
        assert!(app.tt_job.is_none());
        assert!(
            matches!(app.mode, Mode::Browse),
            "stale TimeTravelHistory from old group must be discarded"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn effective_snapshots_dir_prefers_cli_over_empty_config_and_saveas_preserves_os_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let base = std::env::temp_dir().join(format!("snapshot-diff-cli-snaps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let snaps = base.join("snaps");
        let other = base.join("other");
        std::fs::create_dir_all(&snaps).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let cfg = Config::default();
        assert!(cfg.general.snapshots_dir.as_os_str().is_empty());
        let app = App::new(
            cfg,
            base.join("config.toml"),
            None,
            Some(snaps.clone()),
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );
        assert_eq!(app.effective_snapshots_dir(), snaps.as_path());
        assert!(app.config.general.snapshots_dir.as_os_str().is_empty());

        let raw_os = OsStr::from_bytes(b"raw\xFFname.txt").to_os_string();
        let mut save = SaveAsState {
            source_root: base.clone(),
            source_label: "s".into(),
            rel_path: PathBuf::from(&raw_os),
            source_sig: StatSig::default(),
            current_dir: base.clone(),
            subdirs: Vec::new(),
            dir_selected: 0,
            filename: format_os_display(&raw_os),
            original_os_name: Some(raw_os.clone()),
            filename_edited: false,
            cursor: 0,
            focus: SaveAsFocus::DirTree,
        };
        let protected = app.protected_snapshot_dirs();
        save.reload_subdirs(&protected);
        assert_eq!(save.subdirs.len(), 1);
        assert_eq!(save.subdirs[0], OsStr::new("other"));
        // Unedited SaveAsState must preserve exact raw OsString bytes!
        assert_eq!(save.full_dest_path(), Some(base.join(&raw_os)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn late_timetravel_does_not_overwrite_open_modal() {
        let base = std::env::temp_dir().join(format!("snapshot-diff-ttmodal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );
        app.mode = Mode::Help;
        let (tx, rx) = mpsc::channel();
        tx.send(TimeTravelHistory {
            rel_path: PathBuf::from("f.txt"),
            total_sources_checked: 1,
            versions: vec![FileVersionMeta {
                timeline_idx: 0,
                root_path: base.clone(),
                label: "s0".into(),
                timestamp: None,
                is_live: false,
                verified_parent: true,
                exists: true,
                size: Some(5),
                error: None,
            }],
            errors: Vec::new(),
        })
        .unwrap();
        app.tt_job = Some(TimeTravelJob {
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
            rel_path: PathBuf::from("f.txt"),
            total_sources: 1,
            group_idx: app.active_group,
            verified_live_target: None,
        });

        app.poll_background_jobs();
        assert!(matches!(app.mode, Mode::Help), "open modal must not be overwritten");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn saveas_and_restore_block_auto_discovered_snapshots_when_config_empty() {
        let base = std::env::temp_dir().join(format!(
            "snapshot-diff-auto-protect-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let auto_snaps = base.join("@snapshots");
        let snap = auto_snaps.join("s1");
        let other = base.join("other");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(snap.join("meta-only.txt"), "payload").unwrap();

        let cfg = Config::default();
        assert!(cfg.general.snapshots_dir.as_os_str().is_empty());
        let mut app = App::new(
            cfg,
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(snap.clone()),
            Some(other.clone()),
        );
        app.auto_snapshot_roots = vec![auto_snaps.clone()];
        let protected = app.protected_snapshot_dirs();
        assert!(protected.contains(&auto_snaps));

        // SaveAs directory browser hides auto-discovered `@snapshots`.
        let mut save = SaveAsState {
            source_root: snap.clone(),
            source_label: "s1".into(),
            rel_path: PathBuf::from("meta-only.txt"),
            source_sig: StatSig::default(),
            current_dir: base.clone(),
            subdirs: Vec::new(),
            dir_selected: 0,
            filename: "meta-only.txt".into(),
            original_os_name: None,
            filename_edited: false,
            cursor: 0,
            focus: SaveAsFocus::DirTree,
        };
        save.reload_subdirs(&protected);
        assert_eq!(save.subdirs, vec![OsString::from("other")]);

        // Even if execute_restore is invoked directly with dest inside `@snapshots`, it refuses.
        let (_, src_sig) = open_file_safe(&snap, std::path::Path::new("meta-only.txt")).unwrap();
        let forbidden_dest = auto_snaps.join("meta-only.txt");
        let plan = RestorePlan {
            source_root: snap,
            rel_path: PathBuf::from("meta-only.txt"),
            source_label: "s1".into(),
            dest_path: forbidden_dest.clone(),
            source_sig: src_sig,
            dest_sig: None,
            expected_live_root: None,
            expected_live_root_sig: None,
        };
        app.execute_restore(&plan);
        assert!(
            !forbidden_dest.exists(),
            "F6 restore must refuse writing into auto-discovered @snapshots"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn czech_restore_errors_contain_no_english_leftovers() {
        let base = std::env::temp_dir().join(format!(
            "snapshot-diff-cs-err-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let snap = base.join("snap");
        let bad_dir = base.join("bad-target");
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(snap.join("orig.txt"), "hello").unwrap();
        let (_, src_sig) = open_file_safe(&snap, std::path::Path::new("orig.txt")).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            Some("cs".to_string()),
            None,
            Catalog::new(Locale::Cs),
            Some(snap.clone()),
            Some(base.clone()),
        );
        app.open_restore_confirm_for_path(
            snap,
            "snap".into(),
            PathBuf::from("orig.txt"),
            src_sig,
            bad_dir,
        );
        let notice = app.notice.as_deref().expect("Czech error notice");
        assert!(notice.starts_with("Obnova selhala:"), "got: {notice}");
        assert!(notice.contains("je adresář"), "got: {notice}");
        assert!(
            !notice.contains("cannot inspect") && !notice.contains("not a regular file"),
            "English detail leaked into Czech UI: {notice}"
        );

        let localized_snaps = app.localize_restore_error("refusing to write inside snapshots directory");
        assert!(localized_snaps.contains("snapshotů"));
        assert!(!localized_snaps.contains("refusing"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_stats_queues_multiple_directories_and_completes_all() {
        let base = std::env::temp_dir().join(format!(
            "snapshot-diff-dirstats-q-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        std::fs::create_dir_all(left.join("d1")).unwrap();
        std::fs::create_dir_all(left.join("d2")).unwrap();
        std::fs::create_dir_all(right.join("d1")).unwrap();
        std::fs::create_dir_all(right.join("d2")).unwrap();
        std::fs::write(left.join("d1/a.txt"), "hello").unwrap();
        std::fs::write(right.join("d1/a.txt"), "hello-changed").unwrap();
        std::fs::write(left.join("d2/b.txt"), "one").unwrap();
        std::fs::write(right.join("d2/b.txt"), "two-changed").unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(left),
            Some(right),
        );
        for _ in 0..50 {
            app.poll_background_jobs();
            if app.dir_load_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Rapidly press Space, Down, Space across d1 and d2.
        app.selected = 0;
        app.start_dir_stats_for_selected();
        app.move_selection(1);
        app.start_dir_stats_for_selected();

        for _ in 0..100 {
            app.poll_background_jobs();
            if app.dir_stats_job.is_none() && app.dir_stats_queue.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let s1 = app
            .dir_stats
            .get(&PathBuf::from("d1"))
            .expect("d1 stats computed");
        let s2 = app
            .dir_stats
            .get(&PathBuf::from("d2"))
            .expect("d2 stats computed");
        assert!(s1.done && s1.changed_count == 1, "d1: {s1:?}");
        assert!(s2.done && s2.changed_count == 1, "d2: {s2:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn f10_quits_from_subvolume_picker() {
        let base = std::env::temp_dir().join(format!(
            "snapshot-diff-f10-subvol-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );
        app.mode = Mode::SubvolumePicker {
            selected: 0,
            initial: true,
        };
        crate::input::handle_key(
            &mut app,
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::F(10)),
            40,
        );
        assert!(app.should_quit, "F10 must quit from SubvolumePicker");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn renders_400_snapshots_without_overflow_in_timeline_and_picker() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let base = std::env::temp_dir().join(format!(
            "btrw-400snaps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            Some("cs".to_string()),
            None,
            Catalog::new(Locale::Cs),
            Some(base.clone()),
            Some(base.clone()),
        );

        // Build 400 hourly snapshots (~17 days) + LIVE.
        let start_ts = 1_760_000_000u64;
        let mut sources = Vec::with_capacity(401);
        for i in 0..400u64 {
            let ts = UNIX_EPOCH + Duration::from_secs(start_ts + i * 3600);
            sources.push(Source::Snapshot(SnapshotInfo {
                path: base.join(format!("@home.s{i:03}")),
                live_target: PathBuf::from("/home"),
                label: format!("timed/@home.s{i:03}"),
                created_at: Some(ts),
                kind: if i % 48 == 0 {
                    SnapshotKind::Event
                } else {
                    SnapshotKind::Scheduled
                },
                read_only: true,
                verified_parent: true,
            }));
        }
        sources.push(Source::Live {
            path: PathBuf::from("/home"),
            label: "ŽIVÝ (/home)".to_string(),
        });
        app.timeline = sources;
        app.left_idx = 200;
        app.right_idx = 205;
        app.active_side = PanelSide::Left;

        let render_to_string = |app: &mut App, w: u16, h: u16| -> String {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| crate::ui::draw(f, app)).unwrap();
            let buf = terminal.backend().buffer();
            let mut out = String::new();
            for y in 0..h {
                for x in 0..w {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        };

        let main_view = render_to_string(&mut app, 96, 14);
        let timeline_row = main_view.lines().nth(2).unwrap_or("");
        assert!(
            timeline_row.contains('«') && timeline_row.contains('»'),
            "timeline with 400 snapshots must show both « and » inside border:\n{main_view}"
        );
        assert!(
            timeline_row.ends_with('│'),
            "right border must not be clipped:\n{main_view}"
        );

        app.open_picker(PanelSide::Left);
        let picker_view = render_to_string(&mut app, 96, 20);
        println!("=== MAIN VIEW (400 snapshots, 96x14) ===\n{main_view}");
        println!("=== SOURCE PICKER (400 snapshots, 96x20) ===\n{picker_view}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn du_batch_retries_err_and_partial_and_preserves_stale_on_remeasure_error() {
        let base = std::env::temp_dir().join(format!("btrw-du-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );

        let p_ok = PathBuf::from("/snaps/clean");
        let p_partial = PathBuf::from("/snaps/partial");
        let p_err = PathBuf::from("/snaps/err");
        let p_new = PathBuf::from("/snaps/new");

        app.apply_du_result(
            p_ok.clone(),
            Ok(btrw_core::btrfs_du::SnapshotUsage {
                total_bytes: 1000,
                exclusive_bytes: 200,
                partial: false,
                warning: None,
            }),
        );
        app.apply_du_result(
            p_partial.clone(),
            Ok(btrw_core::btrfs_du::SnapshotUsage {
                total_bytes: 500,
                exclusive_bytes: 100,
                partial: true,
                warning: Some("Permission denied".to_string()),
            }),
        );
        app.apply_du_result(p_err.clone(), Err("io error".to_string()));

        // Batch (`s`, force = false) skips clean Ok, retries partial, err, and unmeasured.
        let targets = app.select_du_targets(
            vec![p_ok.clone(), p_partial.clone(), p_err.clone(), p_new.clone()],
            false,
        );
        assert_eq!(targets, vec![p_partial.clone(), p_err.clone(), p_new.clone()]);

        // Re-measure failure keeps previous usage and records the new error.
        app.apply_du_result(p_ok.clone(), Err("temporary failure".to_string()));
        let entry = app.du_cache.get(&p_ok).expect("cached entry");
        assert_eq!(entry.usage.as_ref().map(|u| u.total_bytes), Some(1000));
        assert_eq!(entry.error.as_deref(), Some("temporary failure"));
        assert!(entry.is_incomplete_or_stale());
        assert!(entry.needs_retry());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn du_cancel_preserves_delivered_results_and_ignores_duplicate_batch() {
        let base = std::env::temp_dir().join(format!("btrw-du-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let p1 = PathBuf::from("/snaps/done_before_cancel");
        tx.send(DuMsg::Result(
            p1.clone(),
            Ok(btrw_core::btrfs_du::SnapshotUsage {
                total_bytes: 4096,
                exclusive_bytes: 1024,
                partial: false,
                warning: None,
            }),
        ))
        .unwrap();

        app.du_job = Some(DuJob {
            cancel: Arc::clone(&cancel),
            rx,
            handle: None,
            total: 2,
            done: 0,
            current: None,
            is_batch: true,
        });

        // Repeated `s` while batch is active must be ignored without cancelling.
        app.start_du_job(vec![PathBuf::from("/snaps/other")], false);
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.du_job.is_some());

        // Cancelling drains queued DuMsg::Result into du_cache.
        assert!(app.cancel_du_job());
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.du_job.is_none());
        let cached = app.du_cache.get(&p1).expect("delivered result preserved");
        assert_eq!(cached.usage.as_ref().map(|u| u.total_bytes), Some(4096));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn du_worker_disconnect_without_finished_sets_error_notice() {
        let base = std::env::temp_dir().join(format!("btrw-du-disc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );

        let (tx, rx) = mpsc::channel::<DuMsg>();
        drop(tx);
        app.du_job = Some(DuJob {
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
            handle: None,
            total: 1,
            done: 0,
            current: None,
            is_batch: false,
        });

        app.poll_background_jobs();
        assert!(app.du_job.is_none());
        assert_eq!(
            app.notice.as_deref(),
            Some(app.catalog.t("status-worker-error").as_str())
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn space_worker_handles_large_stdout_without_deadlock_and_cancels_cleanly() {
        let base = std::env::temp_dir().join(format!("btrw-space-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            None,
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );

        // 1. Emit >100 KiB stdout (4000 SNAP lines, guaranteed > 65 536 B Linux pipe buffer).
        let snap_count = 4000usize;
        let sample_line = "SNAP\t4000\t1234567890\t1234567890\t0\t0\t0\t0\n";
        assert!(
            sample_line.len() * snap_count > 65_536,
            "fixture must exceed 64 KiB pipe buffer"
        );
        let script = r#"
printf 'REPORT\t11111111111111111111111111111111\t42\t4000\t1\t1\t0\t0\t0\t0\t0\t0\t0\t0\t1\t0\t0\t0\t0\t0\t0\t1\n'
i=1
while [ "$i" -le 4000 ]; do
  printf 'SNAP\t%d\t1234567890\t1234567890\t0\t0\t0\t0\n' "$i"
  i=$((i + 1))
done
printf 'END\n'
"#;
        app.mode = Mode::SpaceReport(Box::new(SpaceReportState {
            target_path: base.clone(),
            expected_fsid: Some([0x11; 16]),
            running: true,
            progress_done: 0,
            progress_total: 0,
            current_tree: 0,
            current_is_snap: false,
            retry_attempt: Some((2, 4, "commit".to_string())),
            result: None,
            timeline_snaps: Vec::new(),
            selected_snap_idx: 0,
            scroll: 0,
        }));
        app.spawn_space_worker_cmd(
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), script.into()],
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.space_job.is_some() && std::time::Instant::now() < deadline {
            app.poll_background_jobs();
            std::thread::sleep(Duration::from_millis(10));
        }
        if app.space_job.is_some() {
            app.cancel_space_job();
            panic!("large stdout worker (>64 KiB) deadlocked");
        }
        if let Mode::SpaceReport(st) = &app.mode {
            let rep = st
                .result
                .as_ref()
                .expect("result present")
                .as_ref()
                .expect("report ok");
            assert_eq!(rep.snapshots.len(), 4000);
            assert_eq!(rep.snapshots.last().map(|s| s.tree_id), Some(4000));
            assert!(rep.to_wire_lines().len() > 65_536);
        } else {
            panic!("expected SpaceReport mode");
        }

        // 2. Cancelling a long-running worker reaps child promptly.
        app.spawn_space_worker_cmd(PathBuf::from("/bin/sleep"), vec!["30".into()]);
        let t0 = std::time::Instant::now();
        assert!(app.cancel_space_job());
        assert!(t0.elapsed() < Duration::from_secs(2), "cancel_space_job must reap child promptly");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn space_modal_rejects_mismatched_fsid_and_clears_retry_on_progress() {
        use ratatui::{Terminal, backend::TestBackend};
        let base = std::env::temp_dir().join(format!("btrw-space-fsid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut app = App::new(
            Config::default(),
            base.join("config.toml"),
            Some("en".to_string()),
            None,
            Catalog::new(Locale::En),
            Some(base.clone()),
            Some(base.clone()),
        );

        let rep = btrw_core::btrfs_space::SnapshotSpaceReport {
            fsid: [0xAA; 16],
            generation: 10,
            snapshot_count: 1,
            live_subvol_count: 1,
            device_count: 1,
            live_data_bytes: 0,
            snapshot_data_bytes: 0,
            shared_data_bytes: 0,
            snapshot_only_data_bytes: 0,
            snapshot_only_metadata_bytes: 0,
            snapshot_overhead_logical_bytes: 0,
            snapshot_overhead_physical_bytes: 0,
            total_allocated_data_bytes: 0,
            kernel_space_valid: true,
            kernel_data_total_bytes: 0,
            kernel_data_used_bytes: 0,
            kernel_data_physical_used_bytes: 0,
            kernel_metadata_used_bytes: 0,
            kernel_metadata_physical_bytes: 0,
            kernel_total_device_bytes: 0,
            attempts: 1,
            snapshots: vec![btrw_core::btrfs_space::PerSnapshotSpace {
                tree_id: 257,
                total_data_bytes: 999_999_999,
                shared_with_live_bytes: 999_999_999,
                shared_snaps_only_bytes: 0,
                exclusive_data_bytes: 0,
                exclusive_metadata_bytes: 0,
                exclusive_physical_bytes: 0,
            }],
        };

        // Timeline snapshot has same tree_id (257) but DIFFERENT FSID (0xBB != 0xAA).
        app.mode = Mode::SpaceReport(Box::new(SpaceReportState {
            target_path: base.clone(),
            expected_fsid: Some([0xAA; 16]),
            running: false,
            progress_done: 1,
            progress_total: 1,
            current_tree: 257,
            current_is_snap: true,
            retry_attempt: None,
            result: Some(Ok(rep.clone())),
            timeline_snaps: vec![([0xBB; 16], 257, "other-fs/@snap".to_string())],
            selected_snap_idx: 0,
            scroll: 0,
        }));
        let backend = TestBackend::new(110, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let rendered: String = (0..36)
            .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !rendered.contains("999999999"),
            "mismatched FSID must not display another filesystem's bytes:\n{rendered}"
        );
        assert!(rendered.contains("Not in RO snapshot group"));

        // Progress message must clear active retry banner, and report with wrong FSID must be rejected.
        let (tx, rx) = mpsc::channel();
        tx.send(SpaceScanMsg::Retry {
            attempt: 2,
            max: 4,
            reason: "commit".to_string(),
        })
        .unwrap();
        tx.send(SpaceScanMsg::Progress {
            done: 1,
            total: 10,
            tree_id: 257,
            is_snap: true,
        })
        .unwrap();
        tx.send(SpaceScanMsg::Done(Ok(rep))).unwrap();
        app.space_job = Some(SpaceScanJob {
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
            handle: None,
        });
        if let Mode::SpaceReport(st) = &mut app.mode {
            st.running = true;
            st.expected_fsid = Some([0xCC; 16]); // Differs from rep.fsid (0xAA).
        }
        app.poll_background_jobs();
        if let Mode::SpaceReport(st) = &app.mode {
            assert!(st.retry_attempt.is_none());
            assert_eq!(st.progress_done, 1);
            let err = st
                .result
                .as_ref()
                .expect("result present")
                .as_ref()
                .expect_err("wrong FSID must be rejected");
            assert!(err.contains("FSID mismatch"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
