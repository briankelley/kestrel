//! A tiny archive with two adjacent groups, one event and one unknown camera.
use kestrel_wall::model::{Archive, Config, DesktopFilter, Moment};
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    path::Path,
};
use tempfile::TempDir;

fn fixture() -> (TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::load(Path::new("cameras.example.toml")).unwrap();
    let root = dir.path().join("video");
    let thumbs = dir.path().join("thumbs");
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(thumbs.join("gate")).unwrap();
    fs::write(thumbs.join("gate/event1.webp"), []).unwrap();
    fs::write(root.join("first.mp4"), b"original").unwrap();
    fs::write(root.join("second.mp4"), b"second").unwrap();
    let index = root.join("index.db");
    let db = Connection::open(&index).unwrap();
    db.execute_batch(
        "CREATE TABLE recordings(camera,path,start_time,end_time);
         CREATE TABLE event(id,camera,label,start_time,end_time);
         INSERT INTO recordings VALUES
           ('gate','/media/frigate/recordings/first.mp4',292.0,302.1),
           ('gate','second.mp4',302.1,312.1),
           ('other','second.mp4',320,330);
         INSERT INTO event VALUES
           ('event1','gate','car',301,NULL),
           ('event2','other','person',333,336);",
    )
    .unwrap();
    cfg.store = Some(root.clone());
    cfg.recordings = Some(root);
    cfg.thumbnails = Some(thumbs);
    cfg.archive_db = Some(index);
    (dir, cfg)
}

#[test]
fn offline_alias_remap_keeps_imported_playback_beneath_the_pinned_directory() -> anyhow::Result<()>
{
    use std::process::Command;
    let (dir, mut cfg) = fixture();
    let root = cfg.recordings.as_ref().unwrap();
    let alias = dir.path().join("old");
    symlink(root, &alias)?;
    let outside = dir.path().join("outside.mp4");
    fs::write(&outside, b"outside")?;
    symlink(&outside, root.join("escape.mp4"))?;
    let source = cfg.archive_db.as_ref().unwrap();
    let db = Connection::open(source)?;
    db.execute_batch("DELETE FROM recordings")?;
    for name in ["second.mp4", "escape.mp4", "../outside.mp4"] {
        db.execute(
            "INSERT INTO recordings VALUES('gate', ?1, 10, 20)",
            [alias.join(name).to_str().unwrap()],
        )?;
    }
    drop(db);
    let original = dir.path().join("original.db");
    let refreshed = dir.path().join("refreshed.db");
    let import = |src: &Path, dest: &Path| {
        let mut command = Command::new("python3");
        command.arg("tools/import-frigate.py").arg(src).arg(dest);
        command
    };
    assert!(import(source, &original).status()?.success());
    cfg.archive_db = Some(original.clone());
    let cam = &cfg.camera[0];
    assert!(Archive::imported_reader(&cfg)?
        .clips(cam, 10, 20)?
        .is_empty());
    let wrong_alias = import(&original, &refreshed)
        .arg("--recordings")
        .arg(root)
        .arg("--alias")
        .arg(dir.path())
        .output()?;
    assert!(!wrong_alias.status.success() && !refreshed.exists());
    assert!(import(&original, &refreshed)
        .arg("--recordings")
        .arg(root)
        .arg("--alias")
        .arg(&alias)
        .status()?
        .success());
    cfg.archive_db = Some(refreshed);
    fs::remove_file(&alias)?;
    symlink(dir.path(), &alias)?;
    let archive = Archive::imported_reader(&cfg)?;
    let clips = archive.clips(cam, 10, 20)?;
    assert_eq!(clips.len(), 1);
    assert_eq!(
        std::io::read_to_string(archive.open_clip(&clips[0])?)?,
        "second"
    );
    fs::remove_file(root.join("second.mp4"))?;
    symlink(outside, root.join("second.mp4"))?;
    assert!(archive.clips(cam, 10, 20)?.is_empty());
    Ok(())
}

#[test]
fn event_uses_overlapping_clips_and_resolves_thumbnail() {
    let (_temp, cfg) = fixture();
    let a = Archive::open(&cfg).unwrap();
    assert_eq!(a.events.len(), 1);
    let event = &a.events[0];
    assert_eq!((event.camera, event.start, event.end), (0, 301, 311));
    assert_eq!(event.label, "car");
    assert!(event
        .thumbnail
        .as_ref()
        .unwrap()
        .ends_with("gate/event1.webp"));
    let clips = a.clips(&cfg.camera[0], event.start, event.end).unwrap();
    assert_eq!(clips.len(), 2);
    assert!(clips[0].path.ends_with("first.mp4"));
    assert!(clips[1].path.ends_with("second.mp4"));
    assert_eq!(
        std::io::read_to_string(a.sample_file(&cfg.camera[0]).unwrap()).unwrap(),
        "second"
    );
    assert!(a.sample_file(&cfg.camera[1]).is_err());
}

fn case_sensitive_cameras() -> anyhow::Result<(TempDir, Config)> {
    let (temp, mut cfg) = fixture();
    cfg.camera[1].id = "GATE".into();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DROP TABLE recordings;
         DROP TABLE event;
         CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE,start_time,end_time);
         CREATE TABLE event(id,camera TEXT COLLATE NOCASE,label,start_time,end_time);
         INSERT INTO recordings VALUES
           ('gate','second.mp4',100,110),
           ('GATE','first.mp4',105,120);
         INSERT INTO event VALUES
           ('one','gate','car',100,120),
           ('two','GATE','car',105,120);",
    )?;
    Ok((temp, cfg))
}

#[test]
fn native_motion_selection_respects_case_before_grouping() -> anyhow::Result<()> {
    let (_temp, cfg) = case_sensitive_cameras()?;
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "CREATE TABLE motion_clips(camera TEXT COLLATE NOCASE,start_time,end_time,state);
         INSERT INTO motion_clips SELECT camera,start_time,end_time,1 FROM recordings;",
    )?;
    let selected = Archive::desktop(&cfg, true, false, Some(0))?;
    assert_eq!(selected.events.len(), 1);
    assert_eq!(
        (selected.events[0].camera, selected.events[0].end),
        (0, 110)
    );
    Ok(())
}

#[test]
fn imported_camera_scope_keeps_listings_and_groups_separate() -> anyhow::Result<()> {
    let (_temp, cfg) = case_sensitive_cameras()?;
    for footage in [false, true] {
        let selected = Archive::desktop(&cfg, false, footage, Some(0))?;
        assert_eq!(selected.events.len(), 1);
        assert_eq!(selected.events[0].camera, 0);
    }
    let all = Archive::footage(&cfg, false)?;
    assert_eq!(all.events.len(), 2);
    assert_eq!((all.events[1].camera, all.events[1].end), (0, 110));
    Ok(())
}

#[test]
fn imported_camera_scope_applies_before_candidate_limits() -> anyhow::Result<()> {
    let (_temp, cfg) = case_sensitive_cameras()?;
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DELETE FROM recordings;
         WITH RECURSIVE busy(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM busy WHERE n<1025)
         INSERT INTO recordings SELECT 'GATE','missing-'||n||'.mp4',100,110 FROM busy;",
    )?;
    let page = Archive::camera_events(&cfg, false, 0, 1)?;
    let cam = &cfg.camera[0];
    assert!(page.page_clips(cam, 0, None, 1, || true)?.is_empty());
    assert!(page.comparison_clips(cam, 105., || true)?.is_empty());
    assert!(page
        .imported_comparison(cam, 0, Moment::new(105).unwrap(), || true)?
        .is_none());
    Ok(())
}

#[test]
fn imported_camera_scope_preserves_exact_ids_across_queries() -> anyhow::Result<()> {
    let (_temp, cfg) = case_sensitive_cameras()?;
    let cam = &cfg.camera[0];
    let page = Archive::camera_events(&cfg, false, 0, 1)?;
    let clips = page.page_clips(cam, 0, None, 1, || true)?;
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].1.start, 100.);
    assert_eq!(page.clips(cam, 100, 120)?.len(), 1);
    assert!(page.clip_at(cam, 115., || true)?.is_none());
    assert!(page.adjacent_clip(cam, 101., false, || true)?.is_none());
    assert!(page.first_in_hour(cam, 115., 120., || true)?.is_none());
    assert_eq!(std::io::read_to_string(page.sample_file(cam)?)?, "second");

    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    let clip = &clips[0].1;
    page.open_clip(clip)?;
    db.execute("UPDATE recordings SET camera='GATE'", [])?;
    assert!(page.open_clip(clip).is_err());
    assert!(page.recheck_publication(clip).is_err());
    db.execute("UPDATE recordings SET camera='gate',path='SECOND.mp4'", [])?;
    assert!(page.open_clip(clip).is_err());
    Ok(())
}

#[test]
fn imported_camera_scope_rejects_numeric_coercion() -> anyhow::Result<()> {
    let (_temp, mut cfg) = fixture();
    cfg.camera[0].id = "01".into();
    let cam = &cfg.camera[0];
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DROP TABLE recordings;
         CREATE TABLE recordings(camera NUMERIC,path,start_time,end_time);
         INSERT INTO recordings VALUES (1,'first.mp4',100,110);",
    )?;
    let reader = Archive::imported_reader(&cfg)?;
    let date = glib::DateTime::from_unix_local(100)?.format("%F")?;
    let day = reader.recording_day(std::slice::from_ref(&cam.id), &date, || true)?;
    assert!(day.cameras[0].iter().all(|cell| cell.seconds == 0.));
    assert!(reader.clips(cam, 100, 110)?.is_empty());
    assert!(reader.sample_file(cam).is_err());
    Ok(())
}

#[test]
fn imported_camera_scope_accepts_numeric_text_verbatim() -> anyhow::Result<()> {
    let (_temp, mut cfg) = fixture();
    cfg.camera[0].id = "01".into();
    let cam = &cfg.camera[0];
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DROP TABLE recordings;
         CREATE TABLE recordings(camera TEXT,path,start_time,end_time);
         INSERT INTO recordings VALUES ('01','second.mp4',100,110),('1','first.mp4',100,110);",
    )?;
    let reader = Archive::imported_reader(&cfg)?;
    assert_eq!(reader.clips(cam, 100, 110)?.len(), 1);
    assert_eq!(std::io::read_to_string(reader.sample_file(cam)?)?, "second");
    Ok(())
}

#[test]
fn tied_clips_keep_the_same_order_across_index_upgrades() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    for (path, end) in [("short.mp4", 305.), ("z.mp4", 315.), ("a.mp4", 315.)] {
        fs::write(cfg.recordings.as_ref().unwrap().join(path), b"tied")?;
        db.execute(
            "INSERT INTO recordings VALUES('gate',?1,302.1,?2)",
            (path, end),
        )?;
    }
    for columns in ["camera,start_time", "camera,start_time,end_time,path DESC"] {
        db.execute_batch(&format!(
            "DROP INDEX IF EXISTS camera_time; CREATE INDEX camera_time ON recordings({columns});"
        ))?;
        let archive = Archive::open(&cfg)?;
        let clips = archive.clips(&cfg.camera[0], 303, 310)?;
        let names = clips
            .iter()
            .map(|c| c.path.file_name().unwrap().to_string_lossy())
            .collect::<Vec<_>>();
        assert_eq!(names, ["a.mp4", "z.mp4", "second.mp4", "short.mp4"]);
    }
    Ok(())
}

#[test]
fn groups_never_repeat_a_boundary_clip() {
    let (_temp, cfg) = fixture();
    for native in [false, true] {
        let a = Archive::footage(&cfg, native).unwrap();
        assert_eq!(a.events.len(), 2);
        for (e, file) in a.events.iter().zip(["second.mp4", "first.mp4"]) {
            let clips = a.group(&cfg.camera[0], e).unwrap();
            assert_eq!(clips.len(), 1);
            assert!(clips[0].path.ends_with(file));
        }
    }
}

#[test]
fn media_must_stay_under_its_root() {
    let (temp, cfg) = fixture();
    let root = cfg.recordings.as_ref().unwrap();
    fs::write(temp.path().join("outside.mp4"), []).unwrap();
    symlink("../outside.mp4", root.join("linked.mp4")).unwrap();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap()).unwrap();
    db.execute_batch(
        "INSERT INTO recordings VALUES
            ('gate','../outside.mp4',400,410),
            ('gate','linked.mp4',410,420),
            ('gate','missing.mp4',420,430),
            ('gate','index.db',430,440),
            ('gate','first.mp4',450,440);",
    )
    .unwrap();
    let a = Archive::open(&cfg).unwrap();
    assert!(a.clips(&cfg.camera[0], 400, 460).unwrap().is_empty());
}

#[test]
fn archive_identity_pins_the_catalog_across_replacement() {
    let (_temp, cfg) = fixture();
    let index = cfg.archive_db.as_ref().unwrap();
    let native = Archive::motion_reader(&cfg).unwrap();
    let imported = Archive::imported_reader(&cfg).unwrap();
    let same = Archive::imported_reader(&cfg).unwrap();
    assert!(!native.same_archive(&imported));
    fs::rename(index, index.with_extension("old")).unwrap();
    Connection::open(index)
        .unwrap()
        .execute_batch("CREATE TABLE replacement(i)")
        .unwrap();
    assert!(imported.same_archive(&same));
    assert!(!native.same_archive(&Archive::motion_reader(&cfg).unwrap()));
    assert!(!imported.same_archive(&Archive::imported_reader(&cfg).unwrap()));
}

#[test]
fn wal_commits_do_not_change_archive_identity() {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap()).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    let before = Archive::open(&cfg).unwrap();
    db.execute(
        "INSERT INTO event VALUES ('extra','gate','person',310,314)",
        [],
    )
    .unwrap();
    let after = Archive::open(&cfg).unwrap();
    assert!(before.same_archive(&after));
    assert_eq!(after.events.len(), before.events.len() + 1);
}

#[test]
fn opening_a_missing_index_does_not_create_one() {
    let (temp, mut cfg) = fixture();
    let absent = temp.path().join("missing.db");
    cfg.archive_db = Some(absent.clone());
    assert!(Archive::open(&cfg).is_err());
    assert!(!absent.exists());
}

#[test]
fn older_dates_and_labels_remain_searchable_after_the_desktop_limit() -> anyhow::Result<()> {
    let (_temp, mut cfg) = fixture();
    cfg.thumbnails = None;
    let midnight = glib::DateTime::from_local(2025, 1, 15, 0, 0, 0.)?.to_unix();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch("DELETE FROM recordings; DELETE FROM event;")?;
    db.execute(
        "INSERT INTO recordings VALUES ('gate','first.mp4',?1-5.25,?1+0.25)",
        [midnight],
    )?;
    db.execute(
        "WITH RECURSIVE busy(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM busy WHERE n<5000)
         INSERT INTO recordings SELECT 'gate','new'||n,?1+86400+n*300,?1+86410+n*300 FROM busy",
        [midnight],
    )?;
    db.execute_batch(
        "CREATE TABLE motion_clips AS SELECT *,1 AS state,0 AS bytes,0 AS inode,'' AS modified FROM recordings;
         CREATE INDEX by_path ON motion_clips(path);
         INSERT INTO event SELECT path,camera,CASE WHEN path='first.mp4' THEN 'rare' ELSE 'new' END,
              start_time,end_time FROM recordings;",
    )?;
    let m = cfg.store.as_ref().unwrap().join("first.mp4").metadata()?;
    db.execute(
        "UPDATE motion_clips SET inode=?1,modified=?2,bytes=?3 WHERE path='first.mp4'",
        (
            m.ino(),
            format!("{}-{}", m.mtime(), m.mtime_nsec()),
            m.len(),
        ),
    )?;
    for (native, footage) in [(false, false), (true, false), (true, true), (false, true)] {
        let all = Archive::desktop(&cfg, native, footage, None)?;
        assert_eq!(all.events.len(), 5000);
        assert!(all.overview.capped);
        assert!(!all.overview.overview_capped);
        assert!(all.overview.days.iter().any(|day| day == "2025-01-15"));
        let filter = DesktopFilter {
            day: Some("2025-01-15".into()),
            hour: Some(0),
            label: None,
        };
        let result = Archive::desktop_filtered(&cfg, native, footage, Some(0), &filter)?;
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].exact_start, midnight as f64 - 5.25);
        assert_eq!(result.events[0].exact_end, midnight as f64 + 0.25);
        assert_eq!(result.overview.seek, [Some(midnight)]);
        assert_eq!(result.overview.days, all.overview.days);
        assert!(!result.overview.capped);
        if footage {
            assert_eq!(result.group(&cfg.camera[0], &result.events[0])?.len(), 1);
        }
    }
    let label = |name: &str| {
        Archive::desktop_filtered(
            &cfg,
            false,
            false,
            None,
            &DesktopFilter {
                label: Some(name.into()),
                ..Default::default()
            },
        )
    };
    let rare = label("rare")?;
    assert_eq!(rare.events.len(), 1);
    assert_eq!(rare.overview.labels, ["new", "rare"]);
    let new = label("new")?;
    assert_eq!(new.events.len(), 5000);
    assert!(!new.overview.capped);
    Ok(())
}

#[test]
fn imported_event_uses_exact_subsecond_overlap_at_search_edge() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         INSERT INTO event VALUES ('brief','gate','person',100.2,100.9);
         INSERT INTO recordings VALUES
            ('gate','first.mp4',100.0,100.2),
            ('gate','second.mp4',100.2,100.9),
            ('gate','first.mp4',100.9,101.0);",
    )?;
    let at = Moment::new(1900).unwrap();
    let archive = Archive::camera_events_near(&cfg, false, 0, 50, Some(at))?;
    let cam = &cfg.camera[0];
    let event = &archive.events[0];
    for clips in [
        archive.event_near(cam, event, at)?,
        archive.event_tail(cam, event, 3600)?,
    ] {
        assert_eq!(clips.len(), 1);
        assert!(clips[0].path.ends_with("second.mp4"));
    }
    let page = archive.page_clips(cam, 0, Some(at), 512, || true)?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].1.start, 100.2);
    Ok(())
}

#[test]
fn near_includes_only_the_lower_point_and_excludes_a_range_ending_there() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM event; INSERT INTO event VALUES
         ('point','gate','person',100,100),('past','gate','person',75,100),
         ('future','gate','person',3700,3700);",
    )?;
    let page = Archive::camera_events_near(&cfg, false, 0, 50, Moment::new(1900))?;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].id.as_deref(), Some("point"));
    Ok(())
}

#[test]
fn page_includes_start_but_excludes_end_at_an_instantaneous_detection() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         INSERT INTO event VALUES ('point','gate','person',302.1,302.1);
         INSERT INTO recordings VALUES
           ('gate','first.mp4',300.0,302.1), ('gate','second.mp4',302.1,303.0);",
    )?;
    let archive = Archive::camera_events_near(&cfg, false, 0, 50, None)?;
    let page = archive.page_clips(&cfg.camera[0], 0, None, 512, || true)?;
    assert_eq!(page.len(), 1);
    assert!(page[0].1.path.ends_with("second.mp4"));
    let cam = &cfg.camera[0];
    let event = &archive.events[0];
    for clips in [
        archive.event_tail(cam, event, 3600)?,
        archive.event_near(cam, event, Moment::new(302).unwrap())?,
    ] {
        assert_eq!(clips.len(), 1);
        assert!(clips[0].path.ends_with("second.mp4"));
    }
    Ok(())
}

#[test]
fn dense_pages_stop_after_the_nearest_verified_candidates() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         INSERT INTO event VALUES ('long','gate','person',0,3600);
         WITH RECURSIVE times(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM times WHERE n<3599)
         INSERT INTO recordings SELECT 'gate',CASE n WHEN 1800 THEN 'missing.mp4' ELSE 'second.mp4' END,
                n,n+1 FROM times;"
    )?;
    for at in [None, Moment::new(1800)] {
        let archive = Archive::camera_events_near(&cfg, false, 0, 50, at)?;
        let visits = std::cell::Cell::new(0);
        let page = archive.page_clips(&cfg.camera[0], 0, at, 512, || {
            visits.set(visits.get() + 1);
            true
        })?;
        assert_eq!(page.len(), 512);
        assert!(visits.get() <= 514);
        assert!(page.windows(2).all(|p| p[0].1.start < p[1].1.start));
        assert_eq!(page[0].1.start, if at.is_some() { 1544. } else { 3088. });
        assert!(archive
            .page_clips(&cfg.camera[0], 0, at, 512, || false)
            .is_err());
    }
    Ok(())
}

#[test]
fn timed_pages_keep_clips_for_selected_events_after_the_fiftieth() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         WITH RECURSIVE times(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM times WHERE n<51)
         INSERT INTO event SELECT printf('%04d',n),'gate','person',10,30 FROM times;
         INSERT INTO recordings VALUES ('gate','first.mp4',10,11),('gate','second.mp4',11,12);",
    )?;
    let at = Moment::new(10);
    let page = Archive::camera_events_near(&cfg, false, 0, 1024, at)?;
    let cam = &cfg.camera[0];
    let clips = page.page_clips(cam, 0, at, 512, || true)?;
    assert_eq!(clips.len(), 100);
    for (i, pair) in clips.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!((pair[0].0, pair[1].0), (i, i));
        assert_eq!((pair[0].1.start, pair[1].1.start), (10., 11.));
    }
    // A full event selection remains useful if the remaining work budget
    // runs out scanning rows for events already excluded from this page.
    db.execute_batch(
        "WITH RECURSIVE times(n) AS (VALUES(52) UNION ALL SELECT n+1 FROM times WHERE n<1024)
         INSERT INTO event SELECT printf('%04d',n),'gate','person',10,30 FROM times;",
    )?;
    let page = Archive::camera_events_near(&cfg, false, 0, 1024, at)?;
    let visits = std::cell::Cell::new(0);
    let clips = page.page_clips(cam, 0, at, 512, || {
        visits.set(visits.get() + 1);
        true
    })?;
    assert_eq!(clips.len(), 50);
    assert!(visits.get() <= 1026);
    Ok(())
}

#[test]
fn nontext_paths_do_not_hide_playable_candidates() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         INSERT INTO event VALUES ('e','gate','person',0,3600);
         WITH RECURSIVE times(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM times WHERE n<1024)
         INSERT INTO recordings SELECT 'gate',NULL,n,3600 FROM times;
         INSERT INTO recordings VALUES('gate',X'00',1200,3600),('gate','second.mp4',0,3600);",
    )?;
    for at in [None, Moment::new(1800)] {
        let page = Archive::camera_events_near(&cfg, false, 0, 50, at)?;
        let clips = page.page_clips(&cfg.camera[0], 0, at, 512, || true)?;
        assert_eq!(clips.len(), 1);
        assert!(clips[0].1.path.ends_with("second.mp4"));
    }
    Ok(())
}

#[test]
fn missing_candidates_cannot_publish_a_false_page_boundary_or_gap() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    let cam = &cfg.camera[0];
    db.execute_batch(
        "DELETE FROM event; DELETE FROM recordings;
         INSERT INTO event VALUES ('e','gate','person',0,3600);
         WITH RECURSIVE times(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM times WHERE n<1024)
         INSERT INTO recordings SELECT 'gate','missing-'||n||'.mp4',n,3600 FROM times;",
    )?;
    let at = Moment::new(1800);
    let page = Archive::camera_events_near(&cfg, false, 0, 50, at)?;
    // Exactly the budget is conclusive. One more unverified candidate is not.
    assert!(page.page_clips(cam, 0, at, 512, || true)?.is_empty());
    db.execute(
        "INSERT INTO recordings VALUES('gate','second.mp4',0,3600)",
        [],
    )?;
    for when in [None, at] {
        let visits = std::cell::Cell::new(0);
        let result = page.page_clips(cam, 0, when, 512, || {
            visits.set(visits.get() + 1);
            true
        });
        assert!(result.is_err());
        assert!(visits.get() <= 1026);
    }
    // Use distinct paths so each missing file has one unambiguous journal
    // row and counts toward the same bound for a stream-scoped reader.
    db.execute_batch(
        "CREATE TABLE motion_clips AS SELECT *,1 AS state FROM recordings;
         CREATE UNIQUE INDEX journal_path ON motion_clips(path);
         CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT);",
    )?;
    db.execute(
        "INSERT INTO motion_origins SELECT DISTINCT path,?1 FROM recordings",
        [kestrel_wall::model::stream_identity(cam)],
    )?;
    let stream = Archive::stream_reader(&cfg, 0)?;
    for result in [
        stream.clip_at(cam, 1800., || true),
        stream.verified_clip_at(cam, 1800., || true),
    ] {
        assert!(matches!(result, Err(error) if error.to_string().contains("Too many unavailable")));
    }
    let desktop = Archive::imported_reader(&cfg)?;
    assert!(desktop.clip_at(cam, 1800., || true)?.is_some());
    Ok(())
}

#[test]
fn archive_directory_pin_rejects_a_fifo_without_a_writer() -> anyhow::Result<()> {
    let (temp, mut cfg) = fixture();
    let fifo = temp.path().join("fifo");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU)?;
    cfg.recordings = Some(fifo);
    let (send, recv) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let _ = send.send(Archive::imported_reader(&cfg).is_err());
    });
    assert!(recv.recv_timeout(std::time::Duration::from_secs(2))?);
    reader.join().unwrap();
    Ok(())
}

#[test]
fn imported_links_may_use_the_original_configured_spelling() -> anyhow::Result<()> {
    let (temp, mut cfg) = fixture();
    let alias = temp.path().join("alias");
    let root = cfg.recordings.replace(alias.clone()).unwrap();
    symlink(&root, &alias)?;
    symlink(alias.join("second.mp4"), root.join("alias.mp4"))?;
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "DELETE FROM recordings; INSERT INTO recordings VALUES ('gate','alias.mp4',0,1);",
    )?;
    db.execute(
        "INSERT INTO recordings VALUES ('gate',?1,1,2)",
        [alias.join("second.mp4").to_str().unwrap()],
    )?;
    let archive = Archive::imported_reader(&cfg)?;
    fs::remove_file(&alias)?;
    fs::create_dir(&alias)?;
    fs::write(alias.join("second.mp4"), "wrong")?;
    let clips = archive.clips(&cfg.camera[0], 0, 2)?;
    assert_eq!(clips.len(), 2);
    for clip in clips {
        assert_eq!(
            std::io::read_to_string(archive.open_clip(&clip)?)?,
            "second"
        );
    }
    Ok(())
}

#[test]
fn absolute_directory_aliases_stay_beneath_the_original_import_root() -> anyhow::Result<()> {
    let (temp, cfg) = fixture();
    let root = cfg.recordings.as_ref().unwrap();
    fs::create_dir(root.join("real"))?;
    symlink(root.join("real"), root.join("day"))?;
    symlink(root.join("second.mp4"), root.join("real/clip.mp4"))?;
    symlink(temp.path(), root.join("outside"))?;
    symlink(root.join(".."), root.join("up"))?;
    symlink(root.join("loop"), root.join("loop"))?;
    fs::write(temp.path().join("clip.mp4"), b"outside")?;
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM recordings;
         INSERT INTO recordings VALUES
             ('gate','day/clip.mp4',0,1),('gate','outside/clip.mp4',1,2),
             ('gate','up/clip.mp4',2,3),('gate','loop/clip.mp4',3,4);",
    )?;
    let imported = Archive::imported_reader(&cfg)?;
    let native = Archive::motion_reader(&cfg)?;
    assert!(native.clips(&cfg.camera[0], 0, 4)?.is_empty());
    let clips = imported.clips(&cfg.camera[0], 0, 4)?;
    assert_eq!(clips.len(), 1);
    fs::rename(root, temp.path().join("old"))?;
    fs::create_dir_all(root.join("real"))?;
    fs::write(root.join("real/clip.mp4"), b"replacement")?;
    assert_eq!(
        std::io::read_to_string(imported.open_clip(&clips[0])?)?,
        "second"
    );
    Ok(())
}

#[test]
fn compare_at_the_exact_cut_rejects_gaps_and_skips_missing_overlaps() -> anyhow::Result<()> {
    let (_temp, cfg) = fixture();
    let db = Connection::open(cfg.archive_db.as_ref().unwrap())?;
    db.execute_batch(
        "INSERT INTO recordings VALUES
           ('gate','overlap.mp4',301.5,303.0),
           ('gate','missing.mp4',301.75,330),
           ('garage','second.mp4',302.2,340)",
    )?;
    fs::write(
        cfg.recordings.as_ref().unwrap().join("overlap.mp4"),
        b"overlapping",
    )?;
    let camera = &cfg.camera[0];
    for archive in [
        Archive::motion_reader(&cfg)?,
        Archive::imported_reader(&cfg)?,
    ] {
        let at = |t| archive.clip_at(camera, t, || true);
        assert!(at(f64::NAN).is_err());
        assert!(archive.clip_at(camera, 302.1, || false).is_err());
        assert!(at(291.999)?.is_none());
        for (instant, file) in [
            (292., "first.mp4"),
            (301.99, "overlap.mp4"),
            (302.1, "second.mp4"),
            (312.099, "second.mp4"),
        ] {
            assert!(at(instant)?.unwrap().path.ends_with(file));
        }
        assert!(at(312.1)?.is_none());
        assert!(at(320.)?.is_none());
    }
    // No motion journal. Desktop recordings must never become browser grants.
    let stream = Archive::stream_reader(&cfg, 0)?;
    assert!(stream.clip_at(camera, 302.1, || true)?.is_none());
    assert!(stream.clip_at(&cfg.camera[1], 320., || true).is_err());
    Ok(())
}

#[test]
fn legacy_inline_ordinals_cross_ties_with_different_end_times() -> anyhow::Result<()> {
    use kestrel_wall::model::{EventKey, EventPage};
    let (_temp, cfg) = fixture();
    Connection::open(cfg.archive_db.as_ref().unwrap())?.execute_batch(
        "DELETE FROM event;
         INSERT INTO event VALUES
            ('x','gate','same',10,20),('x','gate','same',10,30),
            ('other','gate','same',11,40);",
    )?;
    let inline = |row| EventKey {
        start: 10.,
        id: Some("x".into()),
        row,
        details: None,
        clip: None,
    };
    let list = |page| Archive::camera_event_page(&cfg, false, 0, 50, &page);
    let older = list(EventPage::Older(inline(Some(2))))?;
    assert_eq!(older.events.len(), 1);
    assert_eq!(older.events[0].exact_end, 20.);
    let newer = list(EventPage::Newer(inline(None)))?;
    assert_eq!(newer.events.len(), 2);
    assert!(newer.events.iter().any(|e| e.exact_end == 30.));
    assert!(!newer.events.iter().any(|e| e.exact_end == 20.));
    Ok(())
}
