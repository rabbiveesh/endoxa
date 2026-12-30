//! From one store to several in one database, and back, while others read and write (`pg/tenants.rs`).
#![cfg(feature = "postgres")]

use memory_store::pg::{Pg, State};
use memory_store::{Queue, Side, Store};

fn md(id: &str, claim: &str) -> (String, String) {
    (id.into(), format!("---\nid: {id}\nslug: {id}\nscope: repo:x\nclaim:\n  kind: text\n  text: >-\n    {claim}\nprovenance:\n  txn_time: 2026-01-01T00:00:00Z\n---\n"))
}

/// Every index and column as the database describes it.
fn shape(c: &mut postgres::Client, schema: &str) -> Vec<String> {
    let of = |r: &postgres::Row| r.get::<_, String>(0);
    let mut all: Vec<String> = c.query("SELECT indexdef FROM pg_indexes WHERE schemaname = $1 ORDER BY 1", &[&schema]).unwrap().iter().map(of).collect();
    let columns = "SELECT concat_ws(' ', table_name, column_name, data_type, column_default) FROM information_schema.columns WHERE table_schema = $1 AND table_name <> 'meta' ORDER BY 1";
    all.extend(c.query(columns, &[&schema]).unwrap().iter().map(of));
    all.extend(c.query("SELECT concat_ws(' ', (SELECT relname FROM pg_class WHERE oid = conrelid), conname, pg_get_constraintdef(oid)) FROM pg_constraint WHERE connamespace = $1::text::regnamespace AND contype <> 'n' ORDER BY 1", &[&schema]).unwrap().iter().map(of));
    all
}

/// A read and a write of each kind, as a server of either sort does them. Returns how many memories there are.
fn works(pg: &Pg, n: usize) -> usize {
    let id = format!("b_{n}");
    assert_eq!(pg.put_all(&[md(&id, &format!("memory number {n}"))]).unwrap().0, 1);
    assert_eq!(pg.put_all(&[md(&id, &format!("memory number {n}"))]).unwrap().0, 0, "the same again adds nothing");
    pg.put_vectors("m", &[(&id, &[1.0, n as f32])]).unwrap();
    pg.put_vectors("m", &[(&id, &[1.0, n as f32])]).unwrap();
    pg.add(&[("embed", id.clone(), 0.0), ("embed", id, 0.0)]).unwrap();
    assert_eq!(pg.take("embed", 9, 60.0).unwrap().len(), 1, "a job is there once");
    pg.write("note", &n.to_string()).unwrap();
    pg.write("note", &n.to_string()).unwrap();
    assert_eq!(pg.read("note").unwrap(), Some(n.to_string()));
    pg.append("log", "line").unwrap();
    assert_eq!(pg.vectors("m").len(), pg.load().unwrap().iter().count());
    pg.load().unwrap().iter().count()
}

#[test]
fn a_store_goes_to_tenants_and_back_in_use() {
    let Ok(url) = std::env::var("MEM_TEST_DATABASE_URL") else { return };
    let schema = format!("ten_{}", std::process::id());
    let connect = || Pg::connect(&url, &schema).unwrap();
    let mut sql = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    sql.batch_execute("SET application_name = 'test'").unwrap(); // a nameless one is taken for an old server
    let alone = connect();
    assert_eq!(works(&alone, 1), 1);
    assert_eq!(alone.state().unwrap(), State::Alone, "nothing moves by itself");
    assert!(alone.beside_it("other").is_err_and(|e| e.contains("tenants on")));
    let before = shape(&mut sql, &schema);

    // There: the server from before goes on beside a new one.
    connect().tenants_on().unwrap();
    assert_eq!(connect().state().unwrap(), State::Both(true));
    let split = connect();
    assert_eq!((works(&alone, 2), works(&split, 3), works(&alone, 4)), (2, 3, 4));
    assert!(split.tenants_finish().is_err_and(|e| e.contains("haven't been restarted")), "the old one still runs");
    drop(alone);
    split.tenants_finish().unwrap();
    assert_eq!(split.state().unwrap(), State::Split);
    assert_eq!(works(&split, 5), 5);

    // And back. Another store in it has to be gone first.
    let schema_of = format!("SET search_path TO {schema}, public;");
    sql.batch_execute(&format!("{schema_of} INSERT INTO tenants (name) VALUES ('other'); INSERT INTO log (tenant_id, id, md) VALUES (2, 'b_x', 'x')")).unwrap();
    assert!(split.tenants_off().is_err_and(|e| e.contains("`other` (1 records)")));
    sql.batch_execute("ALTER TABLE log DISABLE TRIGGER append_only; DELETE FROM log WHERE tenant_id = 2; ALTER TABLE log ENABLE TRIGGER append_only").unwrap();
    split.tenants_off().unwrap();
    let alone = connect();
    assert_eq!((works(&split, 6), works(&alone, 7), works(&split, 8)), (6, 7, 8));
    assert!(alone.tenants_finish().is_err_and(|e| e.contains("haven't been restarted")));
    drop(split);
    alone.tenants_finish().unwrap();
    assert_eq!(alone.state().unwrap(), State::Alone);
    assert_eq!(works(&alone, 9), 9);
    assert_eq!(shape(&mut sql, &schema), before, "the tables are what they were");

    // Half the way and back again.
    alone.tenants_on().unwrap();
    alone.tenants_off().unwrap();
    alone.tenants_finish().unwrap();
    assert_eq!(works(&alone, 10), 10);
    assert_eq!(shape(&mut sql, &schema), before);
    let version: String = sql.query_one("SELECT value FROM meta WHERE key = 'schema'", &[]).unwrap().get(0);
    assert_eq!(version, "4", "a `mem` from before can start on it");
    sql.batch_execute(&format!("DROP SCHEMA {schema} CASCADE")).unwrap();
}
