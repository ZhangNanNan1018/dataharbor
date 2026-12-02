use super::*;
use crate::operations::OperationContext;
use crate::studio::database::{self, DatabaseComparison, SyncMode, TableSelection};

fn select(preview: &DatabaseComparison, names: &[&str]) -> Vec<TableSelection> {
    names
        .iter()
        .map(|name| {
            let row = preview.tables.iter().find(|r| r.table == *name).unwrap();
            TableSelection {
                table: row.table.clone(),
                statement_ids: row.statements.iter().map(|s| s.id.clone()).collect(),
            }
        })
        .collect()
}

#[test]
fn creates_checked_tables_with_keys_indexes_defaults_and_data_in_dependency_order() {
    let f = Fixture::new();
    let src=f.database("src","CREATE TABLE z_parent(a INTEGER NOT NULL,b INTEGER NOT NULL, PRIMARY KEY(b,a)); CREATE TABLE a_child(id INTEGER PRIMARY KEY,a INTEGER,b INTEGER,v TEXT DEFAULT 'x',FOREIGN KEY(b,a) REFERENCES z_parent(b,a)); CREATE INDEX ix_v ON a_child(v); INSERT INTO z_parent VALUES(1,2); INSERT INTO a_child(id,a,b) VALUES(1,1,2); CREATE TABLE empty_table(id INTEGER PRIMARY KEY); CREATE TABLE ignored(id INTEGER PRIMARY KEY);");
    let dst = f.database("dst", "SELECT 1");
    let op = OperationContext::detached();
    let preview = || database::compare(&f.state, pair(&src, &dst), SyncMode::Data, &op).unwrap();
    let p = preview();
    assert!(p.tables.iter().all(|r| r.status == "missing"));
    assert_eq!(
        database::page(&f.state, &p.preview_id, "a_child", 1)
            .unwrap()
            .len(),
        1
    );
    let result = database::apply(
        &f.state,
        &p.preview_id,
        select(&p, &["a_child"]),
        false,
        &op,
    )
    .unwrap();
    assert_eq!(result[0].status, "skipped");
    assert!(result[0].message.contains("z_parent"));
    let p = preview();
    let result = database::apply(
        &f.state,
        &p.preview_id,
        select(&p, &["a_child", "z_parent", "empty_table"]),
        false,
        &op,
    )
    .unwrap();
    assert!(
        result.iter().all(|r| r.status == "done"),
        "{:?}",
        result.iter().map(|r| &r.message).collect::<Vec<_>>()
    );
    assert_eq!(
        f.rows(&dst, "a_child"),
        vec![vec![json!(1), json!(1), json!(2), json!("x")]]
    );
    assert!(f.rows(&dst, "empty_table").is_empty());
    let p = preview();
    assert!(p.tables.iter().all(|r| if r.table == "ignored" {
        r.status == "missing"
    } else {
        r.status == "equal"
    }));
    let p = database::compare(&f.state, pair(&src, &dst), SyncMode::Structure, &op).unwrap();
    assert!(p
        .tables
        .iter()
        .filter(|r| r.table != "ignored")
        .all(|r| r.status == "equal"));
}

#[test]
fn detects_drift_pages_differences_and_keeps_target_only_rows_until_selected() {
    let f = Fixture::new();
    let src=f.database("src","CREATE TABLE items(id INTEGER PRIMARY KEY,v TEXT); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<52) INSERT INTO items SELECT x,'new' FROM n; CREATE TABLE no_key(x TEXT); CREATE TABLE bad(id INTEGER PRIMARY KEY,missing TEXT)");
    let dst=f.database("dst","CREATE TABLE items(id INTEGER PRIMARY KEY,v TEXT); INSERT INTO items VALUES(1,'old'),(80,'extra'); CREATE TABLE other(id INTEGER PRIMARY KEY); CREATE TABLE bad(id INTEGER PRIMARY KEY)");
    let op = OperationContext::detached();
    let preview = || database::compare(&f.state, pair(&src, &dst), SyncMode::Data, &op).unwrap();
    let p = preview();
    let row = p.tables.iter().find(|r| r.table == "items").unwrap();
    assert_eq!((row.inserted, row.updated, row.target_only), (51, 1, 1));
    assert_eq!(p.tables.iter().filter(|t| t.status == "blocked").count(), 2);
    assert!(p
        .tables
        .iter()
        .any(|t| t.table == "other" && t.status == "targetOnly"));
    assert_eq!(
        database::page(&f.state, &p.preview_id, "items", 1)
            .unwrap()
            .len(),
        50
    );
    assert_eq!(
        database::page(&f.state, &p.preview_id, "items", 2)
            .unwrap()
            .len(),
        3
    );
    let mut records = database::page(&f.state, &p.preview_id, "items", 1).unwrap();
    records.extend(database::page(&f.state, &p.preview_id, "items", 2).unwrap());
    let updated = records.iter().find(|r| r.kind == "update").unwrap();
    assert_eq!(updated.source[1].value, json!("new"));
    assert_eq!(updated.target[1].value, json!("old"));
    assert!(records
        .iter()
        .filter(|r| r.kind == "insert")
        .all(|r| r.target.is_empty()));
    assert!(records
        .iter()
        .filter(|r| r.kind == "delete")
        .all(|r| r.source.is_empty()));
    f.execute(&src, "UPDATE items SET v='changed' WHERE id=1");
    assert!(
        database::apply(&f.state, &p.preview_id, select(&p, &["items"]), false, &op)
            .unwrap_err()
            .to_string()
            .contains("重新比对")
    );
    let p = preview();
    let result =
        database::apply(&f.state, &p.preview_id, select(&p, &["items"]), false, &op).unwrap();
    assert_eq!(result[0].committed_rows, 52);
    let p = preview();
    let result =
        database::apply(&f.state, &p.preview_id, select(&p, &["items"]), true, &op).unwrap();
    assert_eq!(result[0].committed_rows, 1);
    assert_eq!(f.rows(&dst, "items").len(), 52);
}

#[test]
fn selected_structure_statements_and_cascading_deletes_respect_table_selection() {
    let f = Fixture::new();
    let src=f.database("src","CREATE TABLE parent(id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT 'draft'); CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent(id) ON DELETE CASCADE)");
    let dst=f.database("dst","CREATE TABLE parent(id INTEGER PRIMARY KEY,extra TEXT); CREATE TABLE child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES parent(id) ON DELETE CASCADE); INSERT INTO parent VALUES(1,'keep'); INSERT INTO child VALUES(1,1)");
    let op = OperationContext::detached();
    let mut req = pair(&src, &dst);
    req.allow_destructive = true;
    let p = database::compare(&f.state, req, SyncMode::Structure, &op).unwrap();
    let row = p.tables.iter().find(|r| r.table == "parent").unwrap();
    let add = row
        .statements
        .iter()
        .find(|s| s.kind == "add-column")
        .unwrap();
    assert!(add.sql.contains("DEFAULT 'draft'"));
    assert!(row
        .statements
        .iter()
        .any(|s| s.kind == "drop-column" && s.warning));
    let selected = vec![TableSelection {
        table: "parent".into(),
        statement_ids: vec![add.id.clone()],
    }];
    assert_eq!(
        database::apply(&f.state, &p.preview_id, selected, false, &op).unwrap()[0].status,
        "done"
    );
    assert_eq!(
        f.rows(&dst, "parent")[0],
        vec![json!(1), json!("keep"), json!("draft")]
    );
    let p = database::compare(&f.state, pair(&src, &dst), SyncMode::Data, &op).unwrap();
    let result =
        database::apply(&f.state, &p.preview_id, select(&p, &["parent"]), true, &op).unwrap();
    assert_eq!(result[0].status, "failed");
    assert_eq!(f.rows(&dst, "child").len(), 1);
    let p = database::compare(&f.state, pair(&src, &dst), SyncMode::Data, &op).unwrap();
    let results = database::apply(
        &f.state,
        &p.preview_id,
        select(&p, &["parent", "child"]),
        true,
        &op,
    )
    .unwrap();
    assert!(results
        .iter()
        .all(|r| r.status == "done" && r.committed_rows == 1));
}

#[test]
fn cancel_during_database_write_keeps_committed_count_and_recompare_resumes() {
    let f = Fixture::new();
    let src=f.database("src","CREATE TABLE items(id INTEGER PRIMARY KEY); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<5000) INSERT INTO items SELECT x FROM n");
    let dst = f.database("dst", "SELECT 1");
    let op = OperationContext::detached();
    let preview = || {
        database::compare(
            &f.state,
            pair(&src, &dst),
            SyncMode::Data,
            &OperationContext::detached(),
        )
        .unwrap()
    };
    let p = preview();
    let selection = select(&p, &["items"]);
    let results = std::thread::scope(|s| {
        let worker = s.spawn(|| database::apply(&f.state, &p.preview_id, selection, false, &op));
        while !worker.is_finished() && op.snapshot().committed == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        op.request_cancel().unwrap();
        worker.join().unwrap().unwrap()
    });
    assert_eq!(results[0].status, "partial");
    let committed = results[0].committed_rows;
    assert!(committed > 0 && committed < 5000);
    assert_eq!(f.rows(&dst, "items").len(), committed);
    let p = preview();
    assert_eq!(p.tables[0].inserted, 5000 - committed);
    let remaining = database::apply(
        &f.state,
        &p.preview_id,
        select(&p, &["items"]),
        false,
        &OperationContext::detached(),
    )
    .unwrap();
    assert_eq!(remaining[0].committed_rows, 5000 - committed);
}

#[test]
#[ignore = "requires disposable PostgreSQL database demo (DATAHARBOR_TEST_POSTGRES_PORT)"]
fn postgres_database_sync_preserves_sequences_indexes_and_foreign_keys() {
    let f = Fixture::new();
    let port = std::env::var("DATAHARBOR_TEST_POSTGRES_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let id = f
        .state
        .save_connection(SaveConnectionRequest {
            name: "pg-sync".into(),
            engine: Engine::Postgres,
            host: "127.0.0.1".into(),
            port,
            username: "postgres".into(),
            password: Some("dataharbor".into()),
            database: "demo".into(),
            ..Default::default()
        })
        .unwrap()
        .connection
        .id;
    f.state.connect(&id).unwrap();
    let sql = |statement: &str| {
        f.state
            .with_session(&id, |s| s.execute("demo", statement, None))
            .unwrap()
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let src = format!("src_{suffix}");
    let dst = format!("dst_{suffix}");
    sql(&format!("CREATE SCHEMA {src}; CREATE SCHEMA {dst}; CREATE TABLE {src}.z_parent(id SERIAL PRIMARY KEY, value TEXT DEFAULT 'unset'); CREATE TABLE {src}.a_child(id INTEGER PRIMARY KEY,p INTEGER REFERENCES {src}.z_parent ON DELETE CASCADE); CREATE INDEX child_p ON {src}.a_child(p) WHERE p>0; INSERT INTO {src}.z_parent(value) VALUES('parent'); INSERT INTO {src}.a_child VALUES(4,1);"));
    let mut req = pair(&id, &id);
    req.source_database = "demo".into();
    req.target_database = "demo".into();
    req.source_schema = src.clone();
    req.target_schema = dst.clone();
    let op = OperationContext::detached();
    let preview = database::compare(&f.state, req.clone(), SyncMode::Data, &op).unwrap();
    assert!(
        preview.tables.iter().all(|t| t.status == "missing"),
        "{:?}",
        preview.tables
    );
    let results = database::apply(
        &f.state,
        &preview.preview_id,
        select(&preview, &["a_child", "z_parent"]),
        false,
        &op,
    )
    .unwrap();
    assert!(results.iter().all(|r| r.status == "done"), "{results:?}");
    assert_eq!(
        sql(&format!(
            "INSERT INTO {dst}.z_parent DEFAULT VALUES RETURNING id"
        ))
        .rows[0][0],
        json!("2")
    );
    let p = database::compare(&f.state, req.clone(), SyncMode::Structure, &op).unwrap();
    assert!(
        p.tables.iter().all(|t| t.status == "equal"),
        "{:?}",
        p.tables
    );
    let sqlite = f.database("portable", "SELECT 1");
    sql(&format!("CREATE TABLE {src}.portable(id INTEGER PRIMARY KEY); INSERT INTO {src}.portable VALUES(3); CREATE TABLE {src}.unsupported(id UUID PRIMARY KEY)"));
    req.target_id = sqlite.clone();
    req.target_database = "main".into();
    req.target_schema = "main".into();
    let p = database::compare(&f.state, req, SyncMode::Data, &op).unwrap();
    assert!(p
        .tables
        .iter()
        .any(|t| t.table == "unsupported" && t.status == "blocked"));
    let results = database::apply(
        &f.state,
        &p.preview_id,
        select(&p, &["portable"]),
        false,
        &op,
    )
    .unwrap();
    assert_eq!(results[0].status, "done", "{results:?}");
    assert_eq!(f.rows(&sqlite, "portable"), vec![vec![json!(3)]]);
    sql(&format!(
        "DROP SCHEMA {src} CASCADE; DROP SCHEMA {dst} CASCADE"
    ));
}

#[test]
fn table_appearing_after_preview_and_partial_creation_are_retryable() {
    let f = Fixture::new();
    let src=f.database("src","CREATE TABLE items(id INTEGER PRIMARY KEY,v INTEGER CHECK(v>0)); CREATE TABLE spare(id INTEGER PRIMARY KEY);");
    let dst = f.database("dst", "SELECT 1");
    let raw = rusqlite::Connection::open(f.directory.join("src.sqlite")).unwrap();
    raw.execute_batch("PRAGMA ignore_check_constraints=ON; INSERT INTO items VALUES(1,-1)")
        .unwrap();
    drop(raw);
    let op = OperationContext::detached();
    let preview = || database::compare(&f.state, pair(&src, &dst), SyncMode::Data, &op).unwrap();
    let p = preview();
    f.execute(&dst, "CREATE TABLE spare(id INTEGER PRIMARY KEY)");
    assert!(database::apply(&f.state, &p.preview_id, select(&p, &["spare"]), false, &op).is_err());
    let p = preview();
    let result =
        database::apply(&f.state, &p.preview_id, select(&p, &["items"]), false, &op).unwrap();
    assert_eq!(result[0].status, "partial");
    assert_eq!(result[0].committed_rows, 0);
    f.execute(&src, "UPDATE items SET v=1 WHERE id=1");
    let p = preview();
    assert!(p
        .tables
        .iter()
        .find(|t| t.table == "items")
        .unwrap()
        .statements
        .is_empty());
    assert_eq!(
        database::apply(&f.state, &p.preview_id, select(&p, &["items"]), false, &op).unwrap()[0]
            .committed_rows,
        1
    );
}
