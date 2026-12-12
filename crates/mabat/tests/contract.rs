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

/// A task joined in the query of a note, with what the task contains and references: its
/// owner joined as well, its reviewer by a query, and its notes by a query.
#[derive(View, Debug, PartialEq)]
#[view(table = "task")]
struct TaskOfNote {
    id: i64,
    name: String,
    #[view(to_one(fk = "owner_id", join))]
    owner: Person,
    #[view(to_one(fk = "reviewer_id"))]
    reviewer: Option<PersonName>,
    #[view(child(fk = "task_id", order_by = "id"))]
    notes: Vec<Note>,
}

#[derive(View, Debug, PartialEq)]
#[view(table = "note")]
struct NoteWithTask {
    id: i64,
    body: String,
    #[view(to_one(fk = "task_id", join))]
    task: TaskOfNote,
}

/// The same views with a query per reference.
#[derive(View, Debug, PartialEq)]
#[view(table = "task")]
struct TaskOfNoteQueried {
    id: i64,
    name: String,
    #[view(to_one(fk = "owner_id"))]
    owner: Person,
    #[view(to_one(fk = "reviewer_id"))]
    reviewer: Option<PersonName>,
    #[view(child(fk = "task_id", order_by = "id"))]
    notes: Vec<Note>,
}

#[derive(View, Debug, PartialEq)]
#[view(table = "note")]
struct NoteWithTaskQueried {
    id: i64,
    body: String,
    #[view(to_one(fk = "task_id"))]
    task: TaskOfNoteQueried,
}

#[tokio::test]
async fn a_joined_view_loads_what_it_contains_and_references() {
    let Some(mut db) = setup("contract_join_nested").await else { return };

    // The note's query joins the task and the task's owner; the reviewer and the notes of the
    // task are queries below it
    let plan: QueryPlan = mabat::plan::<NoteWithTask>().unwrap();
    assert_eq!(plan.query_count(), 3, "{}", plan.explain());
    assert_eq!(mabat::plan::<NoteWithTaskQueried>().unwrap().query_count(), 5);
    let sql = mabat::query::select(&plan, &Default::default());
    assert!(sql.contains("LEFT JOIN \"task\" AS t1 ON t1.\"id\" = t0.\"task_id\""), "{sql}");
    assert!(sql.contains("LEFT JOIN \"person\" AS t2 ON t2.\"id\" = t1.\"owner_id\""), "{sql}");
    assert!(sql.contains("t2.\"name\" AS \"task.owner.name\""), "{sql}");
    let mut names = Vec::new();
    plan.walk(&mut |query| names.push(query.query_name().to_string()));
    assert_eq!(names, ["$root", "task.reviewer", "task.notes"]);

    let joined = mabat::load_generated::<NoteWithTask>().order_by("id").all(&mut db.conn).await.unwrap();
    let queried = mabat::load_generated::<NoteWithTaskQueried>().order_by("id").all(&mut db.conn).await.unwrap();
    assert_eq!(joined.len(), 3);
    for (joined, queried) in joined.iter().zip(&queried) {
        assert_eq!(joined.body, queried.body);
        assert_eq!((joined.task.id, &joined.task.name), (queried.task.id, &queried.task.name));
        assert_eq!(joined.task.owner, queried.task.owner);
        assert_eq!(joined.task.reviewer, queried.task.reviewer);
        assert_eq!(joined.task.notes, queried.task.notes);
    }
    assert_eq!(joined[0].task.owner.name, "Ada");
    assert_eq!(joined[0].task.reviewer, Some(PersonName { name: "Grace".into() }));
    assert_eq!(joined[0].task.notes.len(), 2);
    assert_eq!(joined[2].task.reviewer, None);

    // As JSON, and with a selection that leaves the queries below the join out
    let json = mabat::load_generated::<NoteWithTask>().by_key(3_i64).json(&mut db.conn).await.unwrap();
    assert_eq!(
        json,
        [json!({ "id": 3, "body": "third", "task": {
            "id": 2, "name": "Build", "owner": { "id": 2, "name": "Grace" }, "reviewer": null,
            "notes": [{ "body": "third" }]
        } })]
    );
    let selection = mabat::Selection::parse("body task { name owner { name } }").unwrap();
    let load = mabat::load_generated::<NoteWithTask>().by_key(1_i64).select(selection);
    let json = load.json(&mut db.conn).await.unwrap();
    assert_eq!(json, [json!({ "body": "first", "task": { "name": "Plan", "owner": { "name": "Ada" } } })]);

    // The checks pass, and the queries below the join are overridden by their names
    let report = Mabat::builder().register::<NoteWithTask>().check(&mut db.conn).await.unwrap();
    assert!(report.is_ok(), "{report}");
    let tuned = "[query.\"task.notes\"]\nsql = '''SELECT n.id AS \"$key\", n.task_id AS \"$parent\", \
                 upper(n.body) AS \"body\", n.kind AS \"$filter.kind\" FROM note n WHERE n.task_id = ANY($1) \
                 ORDER BY n.id'''\n";
    let mabat = Mabat::builder().register::<NoteWithTask>().overrides("NoteWithTask", tuned);
    let mabat = mabat.build(&mut db.conn).await.unwrap();
    let note = mabat.load::<NoteWithTask>().by_key(3_i64).one(&mut db.conn).await.unwrap();
    assert_eq!(note.task.notes, [Note { body: "THIRD".into() }]);
    let explained = mabat.explain::<NoteWithTask>().unwrap();
    assert!(explained.contains("task: TaskOfNote joined in this query"), "{explained}");
    assert!(explained.contains("task.notes: Note (to-many by task_id)"), "{explained}");
    // A query below the join whose keys are of another kind than the joined key is refused
    let wrong = "[query.\"task.notes\"]\nsql = '''SELECT n.id AS \"$key\", n.body AS \"$parent\", \
                 n.body AS \"body\", n.kind AS \"$filter.kind\" FROM note n WHERE n.body = ANY($1)'''\n";
    let report = Mabat::builder().register::<NoteWithTask>().overrides("NoteWithTask", wrong);
    let report = report.check(&mut db.conn).await.unwrap();
    assert!(report.errors().any(|d| d.notes.iter().any(|n| n.contains("the key of the parent query"))), "{report}");

    db.drop().await;
}

#[test]
fn a_join_that_leads_back_to_itself_is_refused() {
    #[derive(View)]
    #[view(table = "person")]
    #[allow(dead_code)]
    struct Chain {
        id: i64,
        #[view(to_one(fk = "manager_id", join))]
        manager: Option<Box<Chain>>,
    }

    let error = mabat::plan::<Chain>().unwrap_err().to_string();
    assert!(error.contains("`join` cannot select Chain") && error.contains("leads back"), "{error}");
}

// Typed columns and keys

/// How urgent a ticket is: a PostgreSQL enum, which a filter binds as a custom value.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Urgency {
    Low,
    High,
}

impl sqlx::Type<sqlx::Postgres> for Urgency {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        sqlx::postgres::PgTypeInfo::with_name("urgency")
    }
}

impl sqlx::Encode<'_, sqlx::Postgres> for Urgency {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        let label = match self {
            Urgency::Low => "low",
            Urgency::High => "high",
        };
        <&str as sqlx::Encode<sqlx::Postgres>>::encode(label, buf)
    }
}

impl<'r> sqlx::Decode<'r, sqlx::Postgres> for Urgency {
    fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        match <&str as sqlx::Decode<sqlx::Postgres>>::decode(value)? {
            "low" => Ok(Urgency::Low),
            "high" => Ok(Urgency::High),
            other => Err(format!("unknown urgency {other}").into()),
        }
    }
}

#[derive(View, Debug, PartialEq)]
#[view(table = "ticket", databases = "postgres", filterable(closed: bool, opened_on: chrono::NaiveDate))]
struct Ticket {
    id: i32,
    title: String,
    urgency: Urgency,
    estimate: Option<i64>,
    #[view(to_one(fk = "owner_id"))]
    owner: PersonName,
}

#[tokio::test]
async fn loads_filter_by_typed_columns() {
    let Some(mut db) = setup("contract_typed").await else { return };
    db.execute(
        "CREATE TYPE urgency AS ENUM ('low', 'high');
         CREATE TABLE ticket (
             id INT PRIMARY KEY, title TEXT NOT NULL, urgency urgency NOT NULL, estimate BIGINT,
             closed BOOLEAN NOT NULL, opened_on DATE NOT NULL, owner_id BIGINT NOT NULL REFERENCES person (id)
         );
         INSERT INTO ticket VALUES
             (1, 'Crash', 'high', 5, false, '2026-01-10', 1),
             (2, 'Typo', 'low', NULL, false, '2026-02-01', 2),
             (3, 'Leak', 'high', 8, true, '2026-03-05', 1)",
    )
    .await;
    let mabat = Mabat::builder().register::<Ticket>().build(&mut db.conn).await.unwrap();
    let titles = |tickets: Vec<Ticket>| tickets.into_iter().map(|t| t.title).collect::<Vec<_>>();

    // Fields by their names, with values of their types; a literal converts as `Into` does
    let load = mabat.load::<Ticket>().filter_by(|t| t.title.like("%a%") & t.estimate.ge(5)).order_by("id");
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Crash", "Leak"]);
    let load = mabat.load::<Ticket>().filter_by(|t| t.id.is_in([2, 3]) & t.estimate.is_null());
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Typo"]);

    // A column of a type of the application, here a PostgreSQL enum: one value and a list
    let load = mabat.load::<Ticket>().filter_by(|t| t.urgency.eq(Urgency::High)).order_by("id");
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Crash", "Leak"]);
    let load = mabat.load::<Ticket>().filter_by(|t| t.urgency.is_in([Urgency::Low, Urgency::High])).order_by("id");
    assert_eq!(load.count(&mut db.conn).await.unwrap(), 3);
    let load = mabat.load::<Ticket>().filter_by(|t| t.urgency.not_in([Urgency::High]));
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Typo"]);
    assert_eq!(
        mabat.load::<Ticket>().filter_by(|t| t.urgency.is_in(Vec::<Urgency>::new())).count(&mut db.conn).await.unwrap(),
        0
    );
    // By name: a type that only PostgreSQL binds says so, as other databases may be enabled
    let custom = col("urgency").ne(mabat::filter::Value::custom_in::<(mabat::filter::Pg,), _>(Urgency::High));
    assert_eq!(titles(mabat.load::<Ticket>().filter(custom).all(&mut db.conn).await.unwrap()), ["Typo"]);

    // Filterable columns with their types, and the foreign key of a reference
    let since = chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
    let load = mabat.load::<Ticket>().filter_by(|t| !t.closed.eq(true) & t.opened_on.ge(since));
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Typo"]);
    let load = mabat.load::<Ticket>().filter_by(|t| t.owner_id.eq(1_i64)).order_by(Ticket::columns().title.name());
    assert_eq!(titles(load.all(&mut db.conn).await.unwrap()), ["Crash", "Leak"]);

    // The key is of the type of the key field
    let ticket = mabat.load::<Ticket>().by_key(3).one(&mut db.conn).await.unwrap();
    assert_eq!((ticket.urgency, ticket.owner.name.as_str()), (Urgency::High, "Ada"));
    let found = mabat.load::<Ticket>().by_keys([1, 2]).count(&mut db.conn).await.unwrap();
    assert_eq!(found, 2);
    let ticket = mabat.load::<Ticket>().by_key_value(mabat::Key::Int(2)).one(&mut db.conn).await.unwrap();
    assert_eq!(ticket.title, "Typo");

    db.drop().await;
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
