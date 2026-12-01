use bitgranary::catalog::Checkpoint;
use bitgranary::{Column, Engine, Error, Expr, Fault, Kind, Mode, Schema, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "bitgranary-export-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("could not create test directory: {err}"),
            }
        }
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }

    fn target(&self) -> PathBuf {
        self.0.join("export")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("clean test directory");
    }
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("score", Kind::Integer, true).unwrap(),
        Column::enumeration("city", true, ["east".to_owned(), "west".to_owned()]).unwrap(),
    ])
    .unwrap()
}

fn rows() -> Vec<Vec<Value>> {
    vec![
        vec![2.into(), "east".into()],
        vec![Value::Null, "east".into()],
        vec![5.into(), Value::Null],
        vec![9.into(), "west".into()],
        vec![2.into(), "west".into()],
        vec![Value::Null, Value::Null],
    ]
}

fn source(path: &Path) -> Engine {
    let db = Engine::create(path, schema()).unwrap();
    db.append(rows(), Some("score"), Fault::None).unwrap();
    db
}

#[test]
fn export_round_trips_rows_liveness_columns_indexes_and_next_row() {
    let tmp = Temp::new();
    let db = source(&tmp.db());
    db.delete(&[2, 4], Fault::None).unwrap();
    db.build_index(1, "city", Fault::None).unwrap();
    let original = db.snapshot().unwrap();
    let report = db
        .export(original.generation(), tmp.target(), Fault::None)
        .unwrap();
    assert_eq!(report.generation, original.generation());
    assert_eq!(report.next_row, original.next_row());
    assert_eq!(report.segments, 1);

    // Appending and sweeping the source after export must not touch the target.
    db.append(vec![vec![7.into(), "west".into()]], None, Fault::None)
        .unwrap();
    db.sweep(1, Fault::None).unwrap();

    let target = Engine::open(tmp.target()).unwrap();
    let view = target.snapshot().unwrap();
    assert_eq!(view.generation(), original.generation());
    assert_eq!(view.next_row(), original.next_row());
    let verification = view.verify().unwrap();
    assert_eq!(verification.live_rows, 4);
    assert_eq!(verification.indexes, 1);
    for row in 1..=6 {
        assert_eq!(
            view.row(row).unwrap(),
            original.row(row).unwrap(),
            "row {row}"
        );
    }
    let expr = Expr::parse("city = 'west' OR city IS NULL").unwrap();
    assert_eq!(
        view.query(&expr, Mode::RequireIndex).unwrap().ids,
        original.query(&expr, Mode::RequireIndex).unwrap().ids
    );
    // The exported generation keeps its own next row ID for a later append.
    assert_eq!(view.next_row(), 7);
    drop(view);
    let appended = target
        .append(vec![vec![1.into(), "east".into()]], None, Fault::None)
        .unwrap();
    assert_eq!(appended.first_row, 7);
}

#[test]
fn export_of_retained_older_generation_ignores_newer_edits() {
    let tmp = Temp::new();
    let db = source(&tmp.db());
    let older = db.snapshot().unwrap();
    db.delete(&[1], Fault::None).unwrap();
    let report = db
        .export(older.generation(), tmp.target(), Fault::None)
        .unwrap();
    assert_eq!(report.generation, 1);
    let target = Engine::open(tmp.target()).unwrap();
    let view = target.snapshot().unwrap();
    assert_eq!(view.generation(), 1);
    assert!(
        view.row(1).unwrap().is_some(),
        "older generation kept row 1"
    );
    assert_eq!(view.verify().unwrap().live_rows, 6);
    // No artifact from the newer generation leaked into the target.
    let objects = fs::read_dir(tmp.target().join("objects")).unwrap().count();
    assert_eq!(objects, view.verify().unwrap().segments as usize * 2 + 1);
}

#[test]
fn interrupted_export_is_not_openable_and_retries_to_completion() {
    let tmp = Temp::new();
    let db = source(&tmp.db());
    let generation = db.snapshot().unwrap().generation();
    let failure = db.export(
        generation,
        tmp.target(),
        Fault::Interrupt(Checkpoint::BeforePublish),
    );
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::BeforePublish))
    ));
    assert!(
        Engine::open(tmp.target()).is_err(),
        "a partially exported target must not open"
    );

    let retried = db.export(generation, tmp.target(), Fault::None).unwrap();
    assert_eq!(retried.generation, generation);
    let target = Engine::open(tmp.target()).unwrap();
    assert_eq!(target.snapshot().unwrap().verify().unwrap().live_rows, 6);
}

#[test]
fn export_never_overwrites_an_existing_target() {
    let tmp = Temp::new();
    let db = source(&tmp.db());
    let generation = db.snapshot().unwrap().generation();
    db.export(generation, tmp.target(), Fault::None).unwrap();

    // A completed target already contains a database.
    assert!(db.export(generation, tmp.target(), Fault::None).is_err());

    // An unrelated non-empty directory is also refused.
    let other = tmp.0.join("unrelated");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("keep.txt"), b"keep").unwrap();
    assert!(db.export(generation, &other, Fault::None).is_err());
    assert_eq!(fs::read(other.join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn retry_refuses_a_tampered_partial_target() {
    let tmp = Temp::new();
    let db = source(&tmp.db());
    let generation = db.snapshot().unwrap().generation();
    let failure = db.export(
        generation,
        tmp.target(),
        Fault::Interrupt(Checkpoint::BeforePublish),
    );
    assert!(matches!(
        failure,
        Err(Error::Interrupted(Checkpoint::BeforePublish))
    ));
    // Corrupt one copied object; the retry must not silently trust it.
    let object = fs::read_dir(tmp.target().join("objects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = fs::read(&object).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&object, &bytes).unwrap();
    assert!(db.export(generation, tmp.target(), Fault::None).is_err());
}
