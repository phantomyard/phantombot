use super::*;

const PERSON: &str = "INSERT INTO contact (id, entry) VALUES ('anna', '{\"later\":1}')";

fn sql(database: &mut Database, sql: &'static str) -> Vec<Row> {
    let mut answer = database.run(&[Statement::new(sql, [])]).unwrap();
    answer.remove(0)
}

fn number(database: &mut Database, query: &'static str) -> i64 {
    sql(database, query)[0].integer(0).unwrap()
}

#[test]
fn a_file_of_version_1_is_brought_up_to_date_with_everything_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account.sqlite");
    sql(
        &mut Database::open_with(&path, &SCHEMA[..1]).unwrap(),
        PERSON,
    );

    let next = "ALTER TABLE contact ADD COLUMN extra TEXT NOT NULL DEFAULT 'new';";
    let schema = [SCHEMA[0], next];
    // Twice: the second time there is nothing left to do.
    for _ in 0..2 {
        let mut database = Database::open_with(&path, &schema).unwrap();
        assert_eq!(number(&mut database, "PRAGMA user_version"), 2);
        let row = &sql(&mut database, "SELECT id, entry, extra FROM contact")[0];
        let texts = [0, 1, 2].map(|column| row.text(column).unwrap());
        assert_eq!(texts, ["anna", "{\"later\":1}", "new"]);
    }
}

#[test]
fn an_upgrade_that_fails_halfway_leaves_the_old_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account.sqlite");
    sql(
        &mut Database::open_with(&path, &SCHEMA[..1]).unwrap(),
        PERSON,
    );

    let broken = "DROP TABLE contact; ALTER TABLE nothing ADD COLUMN x;";
    assert!(Database::open_with(&path, &[SCHEMA[0], broken]).is_err());
    let mut database = Database::open_with(&path, &SCHEMA[..1]).unwrap();
    assert_eq!(number(&mut database, "PRAGMA user_version"), 1);
    assert_eq!(number(&mut database, "SELECT count(*) FROM contact"), 1);
}

#[test]
fn a_file_from_a_newer_app_is_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account.sqlite");
    let newer = [SCHEMA[0], "CREATE TABLE later (x TEXT) STRICT;"];
    drop(Database::open_with(&path, &newer).unwrap());
    let Err(error) = Database::open_with(&path, &SCHEMA[..1]) else {
        panic!("it was opened");
    };
    assert_eq!(error.0, "the file is from a newer app");
}

#[test]
fn a_batch_is_done_as_a_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let mut database = Database::open(&dir.path().join("account.sqlite")).unwrap();
    let person = Statement::new(PERSON, []);
    // The second one breaks the primary key.
    assert!(database.run(&[person.clone(), person]).is_err());
    assert_eq!(number(&mut database, "SELECT count(*) FROM contact"), 0);
}

#[test]
fn values_come_back_as_they_were_given() {
    let dir = tempfile::tempdir().unwrap();
    let mut database = Database::open(&dir.path().join("account.sqlite")).unwrap();
    let values = [
        Value::Null,
        Value::Integer(i64::MIN),
        Value::Text("é\0👋".into()),
    ];
    let echo = Statement::new("SELECT ?1, ?2, ?3", values.clone());
    assert_eq!(database.run(&[echo]).unwrap(), [[Row(values.to_vec())]]);
}

/// MSG-001: the caller goes on at once, and hears the answers in order.
#[test]
fn msg_001_the_store_answers_from_its_own_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("account.sqlite");
    let (heard, answers) = channel();
    let mut store = SqliteStore::open(&path, move |input| heard.send(input).unwrap()).unwrap();
    // Another window has the file locked, so the store cannot go on yet.
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    store.submit(1, vec![Statement::new(PERSON, [])]);
    store.submit(2, vec![Statement::new("SELECT id FROM contact", [])]);
    assert!(answers.try_recv().is_err());
    other.execute_batch("COMMIT").unwrap();
    drop(store); // finishes both

    let answers: Vec<_> = answers.iter().collect();
    let [Input::Stored {
        ticket: 1,
        answer: Ok(_),
    }, Input::Stored {
        ticket: 2,
        answer: Ok(rows),
    }] = &answers[..]
    else {
        panic!("not the two answers in order");
    };
    assert_eq!(rows[0][0].text(0), Ok("anna"));
}

#[test]
fn the_clock_gives_milliseconds_since_1970() {
    // 2026-01-01, and a thousand years later.
    assert!((1_767_225_600_000..33_000_000_000_000).contains(&SystemClock.now_ms()));
}
