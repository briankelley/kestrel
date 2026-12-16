//! Older and newer pages of one authorized stream, with the same limits as Jump.
use super::*;

const PATH: &str = "/api/cameras/a/events";
const POST: &str = "POST /api/cameras/a/events";

fn record(f: &Fixture, db: &Connection, start: f64, origin: &str) -> Result<()> {
    let path = f.store.join(format!("entry-{start}.mp4"));
    fs::write(&path, b"clip")?;
    let info = path.metadata()?;
    let stamp = format!("{}-{}", info.mtime(), info.mtime_nsec());
    let file = path.to_str().unwrap();
    db.execute(
        "INSERT INTO recordings VALUES('a',?1,?2,?2+10,4)",
        (file, start),
    )?;
    db.execute(
        "INSERT INTO motion_clips VALUES(?1,'a',?2,?2+10,4,?3,?4,1)",
        (file, start, info.ino(), stamp),
    )?;
    db.execute(
        "INSERT INTO motion_origins SELECT ?1,source FROM motion_origins WHERE path=?2",
        (
            file,
            f.store
                .join(format!("private-{origin}.mp4"))
                .to_str()
                .unwrap(),
        ),
    )?;
    Ok(())
}

#[test]
fn pages_survive_new_publications_and_retention_on_one_stream() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    let start = |n| 1_797_163_200.123456 + f64::from(n) * 20.;
    db.execute_batch("BEGIN")?;
    for n in 0..101 {
        record(&f, &db, start(n), "a")?;
    }
    record(&f, &db, start(50) + 10., "b")?; // Mustn't bridge two groups.
    record(&f, &db, start(103), "b")?;
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a", "--live", "b"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let query = |data: Value| server.request(POST, &cookie, Some(&data), &[]);
    let latest = server.get(PATH, &cookie)?.json()?;
    assert_eq!(latest["events"][0]["start"], start(100) as i64);
    assert_eq!(latest["newer"], Value::Null);
    assert_eq!(latest["older"], json!({"start":start(51), "id":null}));
    let request = json!({"older":latest["older"]});
    server.request(POST, "", Some(&request), &[])?.expect(401);
    server
        .request("POST /api/cameras/b/events", &cookie, Some(&request), &[])?
        .expect(404);
    server
        .request(POST, &cookie, Some(&request), &[("Origin", "")])?
        .expect(403);
    for bad in [
        json!({"older":{"start":-1}}),
        json!({"newer":{"start":253402300800_i64}}),
        json!({"older":{"start":105,"id":"b"}}),
        json!({"older":{"start":105,"camera":"b"}}),
        json!({"older":{"start":105},"at":105}),
        json!({"older":{"start":105},"newer":{"start":105}}),
    ] {
        query(bad)?.expect(422);
    }
    record(&f, &db, start(101), "a")?;
    let second = query(request)?.json()?;
    assert_eq!(second["newer"]["start"], start(50));
    assert_eq!(second["older"]["start"], start(1));
    let back = query(json!({"newer":second["newer"]}))?.json()?;
    assert_eq!(back["events"], latest["events"]);
    assert_eq!(back["newer"]["start"], start(100));
    let newest = query(json!({"newer":back["newer"]}))?.json()?;
    assert_eq!(newest["events"].as_array().unwrap().len(), 1);
    assert!(newest["newer"].is_null());
    // The boundary itself no longer exists, but the older page still does.
    db.execute("DELETE FROM recordings WHERE start_time=?1", [start(1)])?;
    let oldest = query(json!({"older":second["older"]}))?.json()?;
    assert_eq!(oldest["events"].as_array().unwrap().len(), 2);
    assert_eq!(oldest["events"][1]["start"], 100);
    assert!(oldest["older"].is_null());
    let gap = query(json!({"at":1_000_000}))?.json()?;
    assert_eq!(gap["events"], json!([]));
    let before = query(json!({"older":gap["older"]}))?.json()?;
    assert_eq!(before["events"][0]["start"], 100);
    let after = query(json!({"newer":gap["newer"]}))?.json()?;
    assert_eq!(after["events"][49]["start"], start(0) as i64);
    Ok(())
}

#[test]
fn imported_pagination_before_the_epoch_preserves_exact_row_identity() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "UPDATE recordings SET start_time=-100,end_time=10 WHERE camera='a';
         DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<51)
         INSERT INTO event SELECT 'a','motion','same-imported-id',-i-0.25,-i+0.25 FROM n;
         INSERT INTO event VALUES ('a','motion','same-imported-id',-50.25,-49.75);",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let query = |data: Value| server.request(POST, &cookie, Some(&data), &[]);
    query(json!({"at":-1}))?.expect(200);
    // Existing browser tabs can send a legacy inline boundary.
    let previous = query(json!({"older":{"start":-50.25,"id":"same-imported-id","row":2}}))?
        .expect(200)
        .json()?;
    let first = server.get(PATH, &cookie)?.json()?;
    let second = query(json!({"older":first["older"]}))?.json()?;
    assert_eq!(second["events"], previous["events"]);
    assert_eq!(second["events"].as_array().unwrap().len(), 2);
    assert_eq!(second["events"][0]["start"], -51);
    assert_eq!(second["events"][1]["start"], -52);
    assert!(!first.to_string().contains("same-imported-id"));
    let mut ids = std::collections::HashSet::new();
    for page in [&first, &second] {
        for event in page["events"].as_array().unwrap() {
            let id = event["id"].as_str().context("Missing event identity")?;
            assert!(id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(ids.insert(id));
        }
    }
    assert_eq!(ids.len(), 52);
    let back = query(json!({"newer":second["newer"]}))?.json()?;
    assert_eq!(back["events"], first["events"]);
    let other = server.get(PATH, &server.login("reader", &key)?)?.json()?;
    assert_ne!(other["events"][0]["id"], first["events"][0]["id"]);
    Ok(())
}

#[test]
fn tied_imported_events_and_a_page_of_missing_clips_do_not_strand_the_reader() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<100)
         INSERT INTO event SELECT 'a','motion',printf('%03d',i),101.125,106 FROM n;
         INSERT INTO event VALUES ('a','motion',NULL,101.125,106);
         INSERT INTO event VALUES ('b','hidden','other',101.125,106);",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let query = |data: Value| server.request(POST, &cookie, Some(&data), &[])?.json();
    let first = server.get(PATH, &cookie)?.json()?;
    assert_eq!(first["older"]["cursor"].as_str().unwrap().len(), 64);
    let second = query(json!({"older":first["older"]}))?;
    assert_eq!(second["events"].as_array().unwrap().len(), 50);
    assert_eq!(
        query(json!({"newer":second["newer"]}))?["events"],
        first["events"]
    );
    let last = query(json!({"older":second["older"]}))?;
    assert_eq!(last["events"].as_array().unwrap().len(), 1);
    assert_eq!(last["events"][0]["id"].as_str().unwrap().len(), 64);
    assert_eq!(
        query(json!({"newer":last["newer"]}))?["events"],
        second["events"]
    );
    // Querying the exact legacy tie remains equivalent to the saved key.
    assert_eq!(
        query(json!({"older":{"start":101.125,"id":"051"}}))?["events"],
        second["events"]
    );

    db.execute(
        "UPDATE event SET start_time=500,end_time=510 WHERE id>='051'",
        [],
    )?;
    let missing = server.get(PATH, &cookie)?.json()?;
    assert_eq!(missing["events"], json!([]));
    assert_eq!(
        query(json!({"older":missing["older"]}))?["events"],
        second["events"]
    );
    Ok(())
}

#[test]
fn clip_budget_does_not_hide_the_next_unexamined_event() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    for n in 1..12 {
        record(&f, &db, 100. + f64::from(n) * 10., "a")?;
    }
    db.execute_batch(
        "DROP VIEW event;
         CREATE VIEW event AS WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<50)
         SELECT 'a' AS camera,'motion' AS label,printf('%02d',i) AS id,
            100 AS start_time,220 AS end_time FROM n;",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let first = server.get(PATH, &cookie)?.json()?;
    let rows = first["events"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["clips"].as_array().unwrap().len())
            .sum::<usize>(),
        512
    );
    assert_eq!(first["older"]["cursor"].as_str().unwrap().len(), 64);
    let second = server
        .request(POST, &cookie, Some(&json!({"older":first["older"]})), &[])?
        .json()?;
    let legacy = server
        .request(
            POST,
            &cookie,
            Some(&json!({"older":{"start":100,"id":"08"}})),
            &[],
        )?
        .json()?;
    // The exact cursor also carries the four unexamined clips of the
    // boundary event. The legacy cursor begins with the next whole event.
    let continued = second["events"].as_array().unwrap();
    assert_eq!(continued.len(), 8);
    assert_eq!(&continued[1..], legacy["events"].as_array().unwrap());
    let edge = rows.last().unwrap();
    assert_eq!(continued[0]["id"], edge["id"]);
    let mut all = edge["clips"].as_array().unwrap().clone();
    all.extend_from_slice(continued[0]["clips"].as_array().unwrap());
    all.sort_by(|a, b| {
        a["start"]
            .as_f64()
            .unwrap()
            .total_cmp(&b["start"].as_f64().unwrap())
    });
    assert_eq!(all, *rows[0]["clips"].as_array().unwrap());
    assert!(second["older"].is_null());
    Ok(())
}

#[test]
fn jump_verifies_the_browser_winner_on_a_seek_tie_across_events() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    let path = f.store.join("private-a.mp4");
    let original = fs::File::open(&path)?;
    let info = original.metadata()?;
    let stamp = kestrel_wall::seal::create(&original, &info)?;
    db.execute(
        "UPDATE motion_clips SET modified=?1 WHERE camera='a'",
        [stamp],
    )?;
    fs::write(&path, b"012345678X")?;
    original.set_modified(info.modified()?)?;
    // This missing recording extends the first event past the playhead.
    record(&f, &db, 110., "a")?;
    fs::remove_file(f.store.join("entry-110.mp4"))?;
    record(&f, &db, 150., "a")?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    // Jump seeks 100 ms back from a clip end. The browser first prefers
    // smaller distance, then a containing event. The end is exclusive
    // after rounding up for display, including at fractional playheads.
    for (end, event_end, at, expected) in [
        (110.0, 140., 130., 2),
        (110.1, 140., 130., 1),
        (110.2, 140., 130., 1),
        (110.1, 130., 130., 2),
        (111.1, 130.1, 130.5, 1),
    ] {
        for table in ["recordings", "motion_clips"] {
            db.execute(
                &format!(
                    "UPDATE {table} SET end_time=CASE start_time WHEN 100 THEN ?1 ELSE ?2 END
                         WHERE camera='a' AND start_time IN (100,110)"
                ),
                (end, event_end),
            )?;
        }
        let response = server
            .request(POST, &cookie, Some(&json!({"at":at})), &[])?
            .json()?;
        let rows = response["events"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            expected,
            "clip ending at {end}, event ending at {event_end}"
        );
        assert_eq!(rows[0]["start"], 150);
        let id = rows[0]["clips"][0]["id"].as_str().unwrap();
        server
            .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
            .expect(200);
    }
    Ok(())
}

#[test]
fn reverse_turn_includes_the_split_boundary_after_retention_removes_the_tail() -> Result<()> {
    for (turn, reverse, unseen, neighbor) in
        [("older", "newer", 1, -10), ("newer", "older", 513, 520)]
    {
        let f = Fixture::new()?;
        let db = Connection::open(f.store.join("index.db"))?;
        db.execute_batch(
            "DROP VIEW event;
             CREATE TABLE event(camera, label, id TEXT, start_time REAL, end_time REAL);
             INSERT INTO event VALUES('a','motion','dense',1,514);
             ALTER TABLE recordings RENAME TO old;
             CREATE TABLE recordings AS SELECT * FROM old WHERE 0;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<513)
             INSERT INTO recordings SELECT camera,path,i,i+1,bytes FROM old,n WHERE camera='a';",
        )?;
        db.execute(
            "INSERT INTO event VALUES('a','motion','neighbor',?1,?1+1)",
            [neighbor],
        )?;
        db.execute(
            "INSERT INTO recordings SELECT camera,path,?1,?1+1,bytes FROM old WHERE camera='a'",
            [neighbor],
        )?;
        let key = f.issue("reader", &["--events", "a"])?;
        let server = f.server(true)?;
        let cookie = server.login("reader", &key)?;
        let query = |body: Value| server.request(POST, &cookie, Some(&body), &[])?.json();
        let first = if turn == "older" {
            server.get(PATH, &cookie)?.json()?
        } else {
            query(json!({"newer":{"start":0}}))?
        };
        assert_eq!(first["events"][0]["clips"].as_array().unwrap().len(), 512);
        assert!(first[turn]["cursor"].is_string());
        db.execute("DELETE FROM recordings WHERE start_time=?1", [unseen])?;
        let beyond = query(json!({(turn):first[turn]}))?;
        assert_eq!(beyond["events"][0]["start"], neighbor);
        let back = query(json!({(reverse):beyond[reverse]}))?;
        assert_eq!(back["events"].as_array().unwrap().len(), 1, "{reverse}");
        assert_eq!(back["events"][0]["clips"].as_array().unwrap().len(), 512);
        assert_eq!(back["events"], first["events"]);
    }
    Ok(())
}

#[test]
fn capped_jump_browses_the_split_pivot_and_skips_a_complete_one() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera,label,id,start_time,end_time);
         INSERT INTO event VALUES('a','motion','dense',1,514);
         ALTER TABLE recordings RENAME TO old;
         CREATE TABLE recordings AS SELECT * FROM old WHERE 0;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<513)
         INSERT INTO recordings SELECT camera,path,i,i+1,bytes FROM old,n WHERE camera='a';",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let turn = |query: Value| server.request(POST, &session, Some(&query), &[])?.json();
    let jump = || turn(json!({"at":90}));
    let timed = jump()?;
    assert_eq!(timed["events"][0]["clips"].as_array().unwrap().len(), 512);
    assert_eq!(timed["events"][0]["clips"][511]["start"], 512.);
    let browse = turn(json!({"older":timed["older"]}))?;
    assert_eq!(browse["events"][0]["id"], timed["events"][0]["id"]);
    assert_eq!(browse["events"][0]["clips"][511]["start"], 513.);
    let end = turn(json!({"older":browse["older"]}))?;
    assert_eq!(end["events"][0]["clips"][0]["start"], 1.);
    assert!(end["older"].is_null());
    db.execute("DELETE FROM recordings WHERE start_time=513", [])?;
    let complete = jump()?;
    assert_eq!(
        complete["events"][0]["clips"].as_array().unwrap().len(),
        512
    );
    for direction in ["older", "newer"] {
        assert_eq!(
            turn(json!({(direction):complete[direction]}))?["events"],
            json!([])
        );
    }
    Ok(())
}

#[test]
fn imported_recording_keys_are_unique_per_event_before_page_limits() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera,label,id,start_time,end_time);
         INSERT INTO event VALUES('a','motion','one',99,112),('a','motion','two',98,112);
         ALTER TABLE recordings RENAME TO old;
         CREATE TABLE recordings AS SELECT * FROM old WHERE 0;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1100)
         INSERT INTO recordings SELECT camera,path,100,110,bytes FROM old,n WHERE camera='a';
         INSERT INTO recordings SELECT camera,path,99,110,bytes FROM old WHERE camera='a';
         INSERT INTO recordings SELECT camera,path,100,111,bytes FROM old WHERE camera='a';",
    )?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    for page in [
        server.get(PATH, &cookie)?.json()?,
        server
            .request(POST, &cookie, Some(&json!({"at":104})), &[])?
            .json()?,
    ] {
        let rows = page["events"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["clips"], rows[1]["clips"]);
        let clips = rows[0]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), 3);
        assert_ne!(clips[1]["id"], clips[2]["id"]);
        assert_eq!(clips[0]["start"], 99.);
    }
    Ok(())
}

fn imported_overlap(compare: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if nix::unistd::Uid::effective().is_root() {
        // Root bypasses the synthetic read denial.
        return Ok(());
    }
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE VIEW event AS SELECT 'a' camera,'motion' label,'one' id,100 start_time,120 end_time;
         UPDATE recordings SET end_time=120 WHERE camera='a';
         INSERT INTO recordings VALUES ('a','later.mp4',105,115,5);",
    )?;
    fs::write(f.store.join("later.mp4"), b"later")?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let select = || -> Result<Value> {
        if compare {
            let answer = server
                .request(
                    "POST /api/cameras/a/compare",
                    &cookie,
                    Some(&json!({"at":110,"from":"b"})),
                    &[],
                )?
                .json()?;
            Ok(answer["clip"].clone())
        } else {
            let answer = server
                .request(POST, &cookie, Some(&json!({"at":110})), &[])?
                .json()?;
            Ok(answer["events"][0]["clips"][0].clone())
        }
    };
    let (winner, denied, fallback, expected) = if compare {
        (105., "later.mp4", 100., b"0123456789".as_slice())
    } else {
        (100., "private-a.mp4", 105., b"later".as_slice())
    };
    assert_eq!(select()?["start"], winner);
    fs::set_permissions(f.store.join(denied), fs::Permissions::from_mode(0o000))?;
    let clip = select()?;
    assert_eq!(clip["start"], fallback);
    let id = clip["id"].as_str().context("missing fallback")?;
    assert_eq!(
        server
            .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
            .expect(200)
            .body,
        expected
    );
    Ok(())
}

#[test]
fn imported_jump_verifies_the_earliest_covering_clip() -> Result<()> {
    imported_overlap(false)
}

#[test]
fn imported_compare_verifies_the_latest_covering_clip() -> Result<()> {
    imported_overlap(true)
}

#[test]
fn imported_case_insensitive_columns_cannot_broaden_access_or_retain_handles() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE VIEW event AS SELECT 'a' camera,'motion' label,'one' id,100 start_time,120 end_time;
         ALTER TABLE recordings RENAME TO old;
         CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE,start_time,end_time,bytes);
         INSERT INTO recordings VALUES('a','allowed.mp4',100,120,7),('A','other.mp4',105,115,5);",
    )?;
    fs::write(f.store.join("allowed.mp4"), b"allowed")?;
    fs::write(f.store.join("other.mp4"), b"other")?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let page = server.get(PATH, &session)?.expect(200).json()?;
    let clips = page["events"][0]["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 1);
    let id = clips[0]["id"].as_str().context("Missing recording")?;
    let route = format!("/api/cameras/a/clips/{id}");
    assert_eq!(server.get(&route, &session)?.expect(200).body, b"allowed");
    let compare = || {
        server
            .request(
                "POST /api/cameras/a/compare",
                &session,
                Some(&json!({"at":110,"from":"b"})),
                &[],
            )?
            .json()
    };
    assert_eq!(compare()?["clip"]["start"], 100.);
    db.execute(
        "UPDATE recordings SET camera='A' WHERE path='allowed.mp4'",
        [],
    )?;
    server.get(&route, &session)?.expect(404);
    assert!(compare()?["clip"].is_null());
    db.execute(
        "UPDATE recordings SET camera='a',path='ALLOWED.mp4' WHERE path='allowed.mp4'",
        [],
    )?;
    server.get(&route, &session)?.expect(404);
    Ok(())
}

#[test]
fn numeric_import_affinity_cannot_select_another_camera() -> Result<()> {
    let f = Fixture::new()?;
    let mut cfg = fs::read_to_string(&f.config)?;
    cfg = cfg.replace("id='a'", "id='01'");
    fs::write(&f.config, cfg)?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE VIEW event AS SELECT '01' camera,'motion' label,'one' id,100 start_time,120 end_time;
         ALTER TABLE recordings RENAME TO old;
         CREATE TABLE recordings(camera NUMERIC,path,start_time,end_time,bytes);
         INSERT INTO recordings VALUES(1,'private-c.mp4',100,110,6);",
    )?;
    let key = f.issue("reader", &["--events", "01"])?;
    let server = f.server(true)?;
    let session = server.login("reader", &key)?;
    let page = server
        .get("/api/cameras/01/events", &session)?
        .expect(200)
        .json()?;
    assert_eq!(page["events"], json!([]));
    Ok(())
}

#[test]
fn split_native_event_survives_retention_and_growth() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch("BEGIN")?;
    for t in [50., 110., 120.] {
        record(&f, &db, t, "a")?;
    }
    // The newer event leaves room for only the last of three adjacent clips.
    for i in 0..511 {
        record(&f, &db, 300. + f64::from(i), "a")?;
    }
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let latest = || server.get(PATH, &cookie)?.json();
    let turn = |data: Value| server.request(POST, &cookie, Some(&data), &[])?.json();
    let starts = |event: &Value| {
        event["clips"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["start"].as_f64().unwrap())
            .collect::<Vec<_>>()
    };
    let first = latest()?;
    assert_eq!(starts(&first["events"][1]), [120.]);
    record(&f, &db, 130., "a")?;
    let older = turn(json!({"older":first["older"]}))?;
    assert_eq!(starts(&older["events"][0]), [100., 110.]);
    let newer = turn(json!({"newer":older["newer"]}))?;
    assert_eq!(starts(&newer["events"][1]), [120., 130.]);

    let first = latest()?;
    db.execute(
        "DELETE FROM recordings WHERE camera='a' AND start_time=100",
        [],
    )?;
    let older = turn(json!({"older":first["older"]}))?;
    assert_eq!(starts(&older["events"][0]), [110., 120.]);
    assert_eq!(starts(&older["events"][1]), [50.]);
    let newer = turn(json!({"newer":older["newer"]}))?;
    assert_eq!(starts(&newer["events"][1]), [130.]);

    // If the entire event disappears, do not apply its edge to a neighbor.
    let first = latest()?;
    db.execute(
        "DELETE FROM recordings WHERE camera='a' AND start_time BETWEEN 110 AND 130",
        [],
    )?;
    let older = turn(json!({"older":first["older"]}))?;
    assert_eq!(starts(&older["events"][0]), [50.]);
    Ok(())
}

#[test]
fn removed_native_edge_preserves_both_sides_of_a_split_after_retention() -> Result<()> {
    use kestrel_wall::seal;

    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch("BEGIN")?;
    for t in [110., 120., 130.] {
        record(&f, &db, t, "a")?;
    }
    // A pre-digest recording at 110 will outlive both sealed neighbors.
    for name in ["private-a.mp4", "entry-120.mp4", "entry-130.mp4"] {
        let path = f.store.join(name);
        let file = fs::File::open(&path)?;
        db.execute(
            "UPDATE motion_clips SET modified=?1 WHERE path=?2",
            (
                seal::create(&file, &file.metadata()?)?,
                path.to_str().unwrap(),
            ),
        )?;
    }
    for i in 0..510 {
        record(&f, &db, 300. + f64::from(i), "a")?;
    }
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let turn = |data: Value| server.request(POST, &cookie, Some(&data), &[])?.json();
    let first = server.get(PATH, &cookie)?.json()?;
    assert_eq!(first["events"][1]["clips"][0]["start"], 120.);
    assert_eq!(first["events"][1]["clips"][1]["start"], 130.);

    // Model the recorder's committed removals at cutoff 131, including
    // the on-disk files. The newer recording at 130 is not due yet.
    let mut due = db.prepare(
        "SELECT path,modified FROM motion_clips WHERE camera='a' AND end_time<131 ORDER BY start_time",
    )?;
    let expired = due
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    db.execute_batch("BEGIN")?;
    for (path, stamp) in expired {
        if seal::present(&stamp) {
            for table in ["recordings", "motion_clips", "motion_origins"] {
                db.execute(&format!("DELETE FROM {table} WHERE path=?1"), [&path])?;
            }
            fs::remove_file(path)?;
        }
    }
    db.execute_batch("COMMIT")?;
    let older = turn(json!({"older":first["older"]}))?;
    assert_eq!(older["events"][0]["start"], 110);
    let id = older["events"][0]["clips"][0]["id"]
        .as_str()
        .context("missing legacy recording")?;
    assert_eq!(
        server
            .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
            .expect(200)
            .body,
        b"clip"
    );
    let newer = turn(json!({"newer":older["newer"]}))?;
    assert_eq!(newer["events"].as_array().unwrap().len(), 2);
    assert_eq!(newer["events"][1]["start"], 130);
    assert_eq!(
        turn(json!({"older":newer["older"]}))?["events"],
        older["events"]
    );
    Ok(())
}

#[test]
fn a_replacement_at_the_native_edge_does_not_inherit_its_tuple() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch("BEGIN")?;
    for start in 101..=613 {
        record(&f, &db, f64::from(start), "a")?;
    }
    db.execute_batch("COMMIT")?;
    let key = f.issue("reader", &["--events", "a"])?;
    let server = f.server(false)?;
    let cookie = server.login("reader", &key)?;
    let turn = |data: Value| server.request(POST, &cookie, Some(&data), &[])?.json();
    let first = turn(json!({"newer":{"start":0}}))?;
    assert_eq!(first["events"][0]["clips"][511]["start"], 611.);
    // The group still spans the cut. A shorter replacement sorts before
    // the old tuple, and a longer one sorts after it on the reverse turn.
    let replace = |end: i64| -> Result<()> {
        for table in ["motion_clips", "recordings"] {
            db.execute(
                &format!("UPDATE {table} SET end_time=?1 WHERE start_time=611"),
                [end],
            )?;
        }
        Ok(())
    };
    replace(620)?;
    let newer = turn(json!({"newer":first["newer"]}))?;
    let clips = &newer["events"][0]["clips"];
    assert_eq!(clips.as_array().unwrap().len(), 3);
    assert_eq!(clips[0]["end"], 620.);
    replace(622)?;
    let older = turn(json!({"older":newer["older"]}))?;
    let clips = &older["events"][0]["clips"];
    assert_eq!(clips.as_array().unwrap().len(), 512);
    assert_eq!(clips[511]["end"], 622.);
    Ok(())
}

#[test]
fn imported_comparison_reserves_overlap_before_the_event_cap() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "UPDATE recordings SET start_time=110,end_time=120 WHERE camera='a';
         DROP VIEW event;
         CREATE TABLE event(camera,label,id,start_time REAL,end_time REAL);
         INSERT INTO event VALUES('a','motion','winner',100,120);
         WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<1024)
         INSERT INTO event SELECT 'a','motion',printf('%04d',i),109,110 FROM n;",
    )?;
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let compare = || {
        server
            .request(
                "POST /api/cameras/a/compare",
                &cookie,
                Some(&json!({"from":"b","at":110})),
                &[],
            )?
            .expect(200)
            .json()
    };
    let first = compare()?;
    assert_eq!(first["clip"]["start"], 110.);
    // Earlier clips can make all those detections eligible. The latest
    // covering recording must still win.
    fs::write(f.store.join("older.mp4"), b"earlier")?;
    db.execute(
        "INSERT INTO recordings VALUES('a','older.mp4',108,115,7)",
        [],
    )?;
    assert_eq!(compare()?["clip"], first["clip"]);
    db.execute("DELETE FROM event WHERE id='winner'", [])?;
    assert_eq!(compare()?["clip"]["start"], 108.);
    // These windows also share a newer missing file. Verify it once so
    // the same detection repeated 1,024 times cannot hide the fallback.
    db.execute(
        "INSERT INTO recordings VALUES('a','missing.mp4',109,111,7)",
        [],
    )?;
    assert_eq!(compare()?["clip"]["start"], 108.);
    db.execute("DELETE FROM recordings WHERE path='older.mp4'", [])?;
    assert!(compare()?["clip"].is_null());
    db.execute("INSERT INTO event VALUES('a','point','cut',110,110)", [])?;
    assert_eq!(compare()?["clip"], first["clip"]);
    Ok(())
}

#[test]
fn imported_recording_key_is_bounded_before_ranking() -> Result<()> {
    let f = Fixture::new()?;
    let db = Connection::open(f.store.join("index.db"))?;
    db.execute_batch(
        "DROP VIEW event;
         CREATE TABLE event(camera,label,id,start_time REAL,end_time REAL);
         INSERT INTO event VALUES('a','motion','winner',100,120);
         DELETE FROM recordings WHERE camera='a';",
    )?;
    // All aliases resolve to the short file once the prefix is stripped.
    let key_path = |len| {
        let prefix = "/media/frigate/recordings";
        let name = "private-a.mp4";
        format!(
            "{prefix}{}{name}",
            "/".repeat(len - prefix.len() - name.len())
        )
    };
    for (len, start) in [(4095, 100), (4096, 101), (1024 * 1024, 102)] {
        db.execute(
            "INSERT INTO recordings VALUES('a',?1,?2,120,10)",
            (key_path(len), start),
        )?;
    }
    let key = f.issue("reader", &["--events", "a,b"])?;
    let server = f.server(true)?;
    let cookie = server.login("reader", &key)?;
    let listed = server.get(PATH, &cookie)?.json()?;
    let clips = listed["events"][0]["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0]["start"], 100.);
    let compare = server
        .request(
            "POST /api/cameras/a/compare",
            &cookie,
            Some(&json!({"from":"b","at":110})),
            &[],
        )?
        .expect(200)
        .json()?;
    assert_eq!(compare["clip"]["id"], clips[0]["id"]);
    let id = clips[0]["id"].as_str().unwrap();
    assert_eq!(
        server
            .get(&format!("/api/cameras/a/clips/{id}"), &cookie)?
            .expect(200)
            .body,
        b"0123456789"
    );
    Ok(())
}
