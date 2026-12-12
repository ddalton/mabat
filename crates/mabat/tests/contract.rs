//! What a view promises whatever SQL fills it: the columns loads may filter by, to-one
//! references joined in the query of their view, and tables qualified by a schema.

mod common;

use common::TestDb;
use mabat::filter::col;
use mabat::query::QueryPlan;
use mabat::{Error, Mabat, View};
use serde_json::json;

const DDL: &str = r#"
CREATE TABLE person (
    id   BIGINT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'staff'
);
CREATE TABLE task (
    id          BIGINT PRIMARY KEY,
    name        TEXT NOT NULL,
    status      TEXT NOT NULL,
    priority    INT NOT NULL,
    owner_id    BIGINT NOT NULL REFERENCES person (id),
    reviewer_id BIGINT REFERENCES person (id)
);
CREATE TABLE note (
    id      BIGINT PRIMARY KEY,
    task_id BIGINT NOT NULL REFERENCES task (id),
    kind    TEXT NOT NULL,
    body    TEXT NOT NULL,
    pinned  BOOLEAN NOT NULL DEFAULT false
);
INSERT INTO person VALUES (1, 'Ada', 'staff'), (2, 'Grace', 'guest');
INSERT INTO task VALUES
    (1, 'Plan',    'open',   3, 1, 2),
    (2, 'Build',   'open',   1, 2, NULL),
    (3, 'Release', 'closed', 2, 1, 1);
INSERT INTO note VALUES (1, 1, 'todo', 'first'), (2, 1, 'done', 'second'), (3, 2, 'todo', 'third');
"#;

async fn setup(name: &str) -> Option<TestDb> {
    TestDb::new(name, DDL).await
}

// Filterable columns

/// `status` and `priority` are not fields: loads filter and order by them all the same.
#[derive(View, Debug, PartialEq)]
#[view(table = "task", filterable = "status, priority")]
struct Task {
    id: i64,
    name: String,
    #[view(child(fk = "task_id", order_by = "id"))]
    notes: Vec<Note>,
}

#[derive(View, Debug, PartialEq)]
#[view(table = "note", filterable = "kind")]
struct Note {
    body: String,
}

/// The same table without the declaration.
#[derive(View, Debug, PartialEq)]
#[view(table = "task")]
struct Undeclared {
    id: i64,
    name: String,
}

fn names(tasks: &[Task]) -> Vec<&str> {
    tasks.iter().map(|t| t.name.as_str()).collect()
}

#[tokio::test]
async fn a_registry_filters_only_by_columns_an_override_selects() {
    let Some(mut db) = setup("contract_filter").await else { return };
    let open = || col("status").eq("open");

    // Without a registry there is no override to break: any column of the table filters
    let tasks =
        mabat::load_generated::<Undeclared>().filter(open()).order_by("priority").all(&mut db.conn).await.unwrap();
    assert_eq!(tasks.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

    // A registry refuses the column before any override exists, not when one is added
    let mabat = Mabat::builder().register::<Undeclared>().register::<Task>().build(&mut db.conn).await.unwrap();
    let error = mabat.load::<Undeclared>().filter(open()).all(&mut db.conn).await.unwrap_err();
    assert!(matches!(&error, Error::ColumnNotSelected { view: "Undeclared", column } if column == "status"), "{error}");
    assert!(error.to_string().contains("filterable = \"status\""), "{error}");
    let error = mabat.load::<Undeclared>().order_by("priority").count(&mut db.conn).await.unwrap_err();
    assert!(matches!(error, Error::ColumnNotSelected { .. }), "{error}");
    // The columns of its fields always filter
    assert_eq!(mabat.load::<Undeclared>().filter(col("name").eq("Plan")).count(&mut db.conn).await.unwrap(), 1);

    // Declared columns filter and order, and so do those of a collection's view
    let tasks = mabat.load::<Task>().filter(open()).order_by("priority").all(&mut db.conn).await.unwrap();
    assert_eq!(names(&tasks), ["Build", "Plan"]);
    let todo = mabat::Nested::new().filter(col("kind").eq("todo"));
    let tasks = mabat.load::<Task>().by_key(1_i64).nested("notes", todo).all(&mut db.conn).await.unwrap();
    assert_eq!(tasks[0].notes, [Note { body: "first".into() }]);
    // The key and the parent key are selected by every query of a collection
    let first = mabat::Nested::new().filter(col("task_id").eq(1_i64) & col("id").lt(2_i64));
    let tasks = mabat.load::<Task>().by_key(1_i64).nested("notes", first).all(&mut db.conn).await.unwrap();
    assert_eq!(tasks[0].notes.len(), 1);
    let undeclared = mabat::Nested::new().filter(col("pinned").eq(true));
    let error = mabat.load::<Task>().nested("notes", undeclared).all(&mut db.conn).await.unwrap_err();
    assert!(matches!(&error, Error::ColumnNotSelected { view: "Note", column } if column == "pinned"), "{error}");

    db.drop().await;
}

#[tokio::test]
async fn an_override_selects_the_filterable_columns() {
    let Some(mut db) = setup("contract_override").await else { return };

    // An override that leaves a filterable column out does not match the view
    let without = "[query.\"$root\"]\nsql = '''SELECT t.id AS \"id\", t.name AS \"name\", t.status AS \
                   \"$filter.status\" FROM task t'''\n";
    let report = Mabat::builder().register::<Task>().overrides("Task", without).check(&mut db.conn).await.unwrap();
    let errors: Vec<String> = report.errors().map(|d| format!("{} {}", d.code, d.notes.join("; "))).collect();
    assert_eq!(errors.len(), 1, "{report}");
    assert!(errors[0].starts_with("M0102") && errors[0].contains("$filter.priority"), "{report}");

    // The scaffold of the generated queries selects them, so it passes the checks as it is
    let scaffold = mabat::scaffold::<Task, sqlx::Postgres>().unwrap();
    assert!(scaffold.contains("AS \"$filter.status\""), "{scaffold}");
    assert!(scaffold.contains("AS \"$filter.kind\""), "{scaffold}");
    let report = Mabat::builder().register::<Task>().overrides("Task", scaffold).check(&mut db.conn).await.unwrap();
    assert!(report.is_ok(), "{report}");
    // The queries that run do not select them
    let sql = mabat::query::select(&mabat::plan::<Task>().unwrap(), &Default::default());
    assert!(!sql.contains("$filter"), "{sql}");

    // With them, the same loads return the same values, whichever SQL runs
    let tuned = "[query.\"$root\"]\nsql = '''SELECT t.id AS \"id\", upper(t.name) AS \"name\", t.status AS \
                 \"$filter.status\", t.priority AS \"$filter.priority\" FROM task t'''\n\
                 [query.notes]\nsql = '''SELECT n.task_id AS \"$parent\", n.id AS \"$key\", n.body AS \"body\", \
                 n.kind AS \"$filter.kind\" FROM note n WHERE n.task_id = ANY($1) ORDER BY n.id'''\n";
    let mabat = Mabat::builder().register::<Task>().overrides("Task", tuned).build(&mut db.conn).await.unwrap();
    let tasks = mabat
        .load::<Task>()
        .filter(col("status").eq("open"))
        .order_by_desc("priority")
        .nested("notes", mabat::Nested::new().filter(col("kind").eq("todo")))
        .all(&mut db.conn)
        .await
        .unwrap();
    assert_eq!(names(&tasks), ["PLAN", "BUILD"]);
    assert_eq!(tasks[0].notes, [Note { body: "first".into() }]);
    assert_eq!(mabat.load::<Task>().filter(col("status").eq("closed")).count(&mut db.conn).await.unwrap(), 1);

    db.drop().await;
}

// Joined references

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "person")]
struct Person {
    id: i64,
    name: String,
}

/// A person without a key field: the key is selected as `owner.$key`.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "person")]
struct PersonName {
    name: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "task")]
struct Joined {
    id: i64,
    name: String,
    #[view(to_one(fk = "owner_id", join))]
    owner: PersonName,
    #[view(to_one(fk = "reviewer_id", join))]
    reviewer: Option<Person>,
}

/// The same references loaded by queries of their own.
#[derive(View, Debug, PartialEq)]
#[view(table = "task")]
struct Queried {
    id: i64,
    name: String,
    #[view(to_one(fk = "owner_id"))]
    owner: PersonName,
    #[view(to_one(fk = "reviewer_id"))]
    reviewer: Option<Person>,
}

#[tokio::test]
async fn joined_references_load_in_the_query_of_their_view() {
    let Some(mut db) = setup("contract_join").await else { return };

    let plan: QueryPlan = mabat::plan::<Joined>().unwrap();
    assert_eq!(plan.query_count(), 1, "{}", plan.explain());
    assert_eq!(mabat::plan::<Queried>().unwrap().query_count(), 3);
    let sql = mabat::query::select(&plan, &Default::default());
    assert!(sql.contains("LEFT JOIN \"person\" AS t1 ON t1.\"id\" = t0.\"owner_id\""), "{sql}");
    assert!(sql.contains("t2.\"name\" AS \"reviewer.name\""), "{sql}");

    // The same values as with a query per reference
    let joined = mabat::load_generated::<Joined>().order_by("id").all(&mut db.conn).await.unwrap();
    let queried = mabat::load_generated::<Queried>().order_by("id").all(&mut db.conn).await.unwrap();
    assert_eq!(joined.len(), 3);
    for (joined, queried) in joined.iter().zip(&queried) {
        assert_eq!((&joined.owner, &joined.reviewer), (&queried.owner, &queried.reviewer));
    }
    assert_eq!(joined[1].reviewer, None);
    assert_eq!(joined[2].reviewer, Some(Person { id: 1, name: "Ada".into() }));

    // Filters, orders and counts name the columns of the view's own table
    let tasks =
        mabat::load_generated::<Joined>().filter(col("name").like("%l%")).order_by_desc("name").all(&mut db.conn);
    assert_eq!(tasks.await.unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [3, 1, 2]);
    assert_eq!(
        mabat::load_generated::<Joined>().filter(col("owner_id").eq(1_i64)).count(&mut db.conn).await.unwrap(),
        2
    );

    // As JSON, whole and selected
    let json = mabat::load_generated::<Joined>().by_key(2_i64).json(&mut db.conn).await.unwrap();
    assert_eq!(json, [json!({ "id": 2, "name": "Build", "owner": { "name": "Grace" }, "reviewer": null })]);
    let selection = mabat::Selection::parse("name reviewer { name }").unwrap();
    let json = mabat::load_generated::<Joined>().by_key(1_i64).select(selection).json(&mut db.conn).await.unwrap();
    assert_eq!(json, [json!({ "name": "Plan", "reviewer": { "name": "Grace" } })]);

    // The checks know the columns, and an override of the query selects them
    let report = Mabat::builder().register::<Joined>().check(&mut db.conn).await.unwrap();
    assert!(report.is_ok(), "{report}");
    let tuned = "[query.\"$root\"]\nsql = '''SELECT t.id AS \"id\", t.name AS \"name\", t.owner_id AS \"$ref.owner\", \
                 o.id AS \"owner.$key\", lower(o.name) AS \"owner.name\", t.reviewer_id AS \"$ref.reviewer\", \
                 r.id AS \"reviewer.id\", r.name AS \"reviewer.name\" FROM task t JOIN person o ON o.id = t.owner_id \
                 LEFT JOIN person r ON r.id = t.reviewer_id'''\n";
    let mabat = Mabat::builder().register::<Joined>().overrides("Joined", tuned).build(&mut db.conn).await.unwrap();
    let task = mabat.load::<Joined>().by_key(1_i64).one(&mut db.conn).await.unwrap();
    assert_eq!(task.owner, PersonName { name: "ada".into() });
    assert_eq!(task.reviewer, Some(Person { id: 2, name: "Grace".into() }));
    let missing = "[query.\"$root\"]\nsql = '''SELECT t.id AS \"id\", t.name AS \"name\", t.owner_id AS \
                   \"$ref.owner\", t.reviewer_id AS \"$ref.reviewer\" FROM task t'''\n";
    let report = Mabat::builder().register::<Joined>().overrides("Joined", missing).check(&mut db.conn).await.unwrap();
    assert!(report.errors().any(|d| d.code == "M0102" && d.notes.iter().any(|n| n.contains("owner.name"))), "{report}");

    // A required reference to a row that is gone is still an error
    db.execute("ALTER TABLE task DROP CONSTRAINT task_owner_id_fkey; UPDATE task SET owner_id = 99 WHERE id = 3").await;
    let error = mabat::load_generated::<Joined>().by_key(3_i64).one(&mut db.conn).await.unwrap_err();
    assert!(matches!(&error, Error::MissingReference { view: "Joined", path } if path == "owner"), "{error}");

    db.drop().await;
}

#[tokio::test]
async fn saving_writes_the_foreign_key_of_a_joined_reference() {
    let Some(mut db) = setup("contract_join_save").await else { return };

    #[derive(View, Debug, PartialEq, Clone)]
    #[view(table = "task", filterable = "status")]
    struct Editable {
        id: i64,
        name: String,
        status: String,
        priority: i32,
        #[view(to_one(fk = "owner_id", join))]
        owner: Person,
    }

    let mut task = mabat::load_generated::<Editable>().by_key(1_i64).one(&mut db.conn).await.unwrap();
    assert_eq!(task.owner.name, "Ada");
    task.owner = Person { id: 2, name: "ignored".into() };
    task.name = "Plan again".into();
    mabat::save(&mut task, &mut db.conn).await.unwrap();
    let saved = mabat::load_generated::<Editable>().by_key(1_i64).one(&mut db.conn).await.unwrap();
    assert_eq!((saved.name.as_str(), saved.owner.name.as_str()), ("Plan again", "Grace"));

    db.drop().await;
}

#[test]
fn a_join_selects_one_row_of_the_referenced_view() {
    #[derive(View)]
    #[view(table = "task")]
    #[allow(dead_code)]
    struct WithNotes {
        id: i64,
        #[view(child(fk = "task_id"))]
        notes: Vec<Note>,
    }

    #[derive(View)]
    #[view(table = "note")]
    #[allow(dead_code)]
    struct NoteOfTask {
        body: String,
        #[view(to_one(fk = "task_id", join))]
        task: WithNotes,
    }

    let error = mabat::plan::<NoteOfTask>().unwrap_err().to_string();
    assert!(error.contains("`join` cannot select WithNotes") && error.contains("remove `join`"), "{error}");
}

// Tables qualified by a schema

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "mabat_contract_archive.item")]
struct ArchivedItem {
    id: i64,
    label: String,
    #[view(child(through = "mabat_contract_archive.item_tag", fk = "item_id", target = "tag_id", order_by = "id"))]
    tags: Vec<ArchivedTag>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "mabat_contract_archive.tag")]
struct ArchivedTag {
    id: i64,
    name: String,
}

#[tokio::test]
async fn tables_are_qualified_by_their_schema() {
    let Some(mut db) = setup("contract_schema").await else { return };
    // Another schema than the test's, which is the connection's search path
    db.execute(
        "DROP SCHEMA IF EXISTS mabat_contract_archive CASCADE;
         CREATE SCHEMA mabat_contract_archive;
         CREATE TABLE mabat_contract_archive.item (id BIGINT PRIMARY KEY, label TEXT NOT NULL);
         CREATE TABLE mabat_contract_archive.tag (id BIGINT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE mabat_contract_archive.item_tag (item_id BIGINT NOT NULL, tag_id BIGINT NOT NULL);
         INSERT INTO mabat_contract_archive.tag VALUES (1, 'old'), (2, 'cold');",
    )
    .await;

    let sql = mabat::query::select(&mabat::plan::<ArchivedItem>().unwrap(), &Default::default());
    assert!(sql.contains("FROM \"mabat_contract_archive\".\"item\" AS t0"), "{sql}");

    let tag = |id, name: &str| ArchivedTag { id, name: name.into() };
    let mut items = vec![
        ArchivedItem { id: 1, label: "first".into(), tags: vec![tag(1, "old"), tag(2, "cold")] },
        ArchivedItem { id: 2, label: "second".into(), tags: vec![] },
    ];
    mabat::save(&mut items[0], &mut db.conn).await.unwrap();
    mabat::save_all(&mut items, &mut db.conn).await.unwrap();
    let report = Mabat::builder().register::<ArchivedItem>().check(&mut db.conn).await.unwrap();
    assert!(report.is_ok(), "{report}");
    let loaded = mabat::load_generated::<ArchivedItem>().order_by("id").all(&mut db.conn).await.unwrap();
    assert_eq!(loaded, items);
    assert!(mabat::delete::<ArchivedItem, _>(1_i64, &mut db.conn).await.unwrap());
    assert_eq!(mabat::load_generated::<ArchivedItem>().count(&mut db.conn).await.unwrap(), 1);

    db.execute("DROP SCHEMA mabat_contract_archive CASCADE").await;
    db.drop().await;
}
