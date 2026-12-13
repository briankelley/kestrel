//! A tiny archive with two adjacent groups, one event and one unknown camera.
use kestrel_wall::model::{Archive, Config};
use rusqlite::Connection;
use std::{fs, os::unix::fs::symlink, path::Path};
use tempfile::TempDir;

fn fixture() -> (TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::load(Path::new("cameras.example.toml")).unwrap();
    let root = dir.path().join("video");
    let thumbs = dir.path().join("thumbs");
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(thumbs.join("gate")).unwrap();
    fs::write(thumbs.join("gate/event1.webp"), []).unwrap();
    fs::write(root.join("first.mp4"), []).unwrap();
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
