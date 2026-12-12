---
title: Use cases
description: The situations Mabat is built for, each with the code you write and what Mabat does with it, and the situations it is not for.
---

Mabat fits when an application reads or writes **nested values** from a relational database: a row together with
the rows it owns and references. Each use case below shows what you write, what Mabat runs, and where the guide
goes deeper.

| You need | Use case |
| --- | --- |
| A row with its related rows, as one typed value | [A detail page](#a-detail-page) |
| A short list and a full record from the same table | [A list and a detail view of one table](#a-list-and-a-detail-view-of-one-table) |
| A slow query fixed without a release | [A query a DBA tunes](#a-query-a-dba-tunes) |
| A status that carries data | [A status with data](#a-status-with-data) |
| Categories, org charts, threads | [A tree](#a-tree) |
| An edit form saved back | [Editing and saving](#editing-and-saving) |
| JSON or GraphQL straight from the database | [An API that returns what the client asks for](#an-api-that-returns-what-the-client-asks-for) |
| Totals and rankings with their rows | [A report](#a-report) |
| Every row of a large table | [An export](#an-export) |
| Tables whose key has several columns | [A legacy schema](#a-legacy-schema) |
| To keep Diesel or SeaORM | [An application that already has an ORM](#an-application-that-already-has-an-orm) |

## A detail page

A page shows a task with its assignee, its subtasks and their notes. By hand this is four queries and the code
that groups their rows; with one query per row it is the N+1 problem.

```rust
#[derive(View)]
#[view(table = "task")]
struct TaskDetail {
    id: i64,
    name: String,
    #[view(to_one(fk = "assignee_id", join))]     // selected by the task's own query
    assignee: Option<Person>,
    #[view(child(fk = "parent_id", order_by = "position"))]
    subtasks: Vec<Subtask>,                       // one query for all subtasks
}

#[derive(View)]
#[view(table = "task")]
struct Subtask {
    name: String,
    #[view(child(fk = "task_id"))]
    notes: Vec<Note>,                             // one query for the notes of all subtasks
}

let task = mabat.load::<TaskDetail>().by_key(id).one(&mut conn).await?;
```

Mabat runs one query for the task, joined to its assignee, one for the subtasks and one for all their notes,
whatever the number of rows. The same code loads fifty tasks with the same three queries.

Guides: [Declaring views](../../guides/views/), [Collections and recursion](../../guides/collections/).

## A list and a detail view of one table

A list shows three columns of each task and filters by a status it does not show. The detail page reads
everything. One model struct for both fetches every column for the list.

```rust
#[derive(View)]
#[view(table = "task", filterable(status: String))]
struct TaskRow {
    id: i64,
    name: String,
    priority: i32,
}

let page = mabat.load::<TaskRow>()
    .filter_by(|task| task.status.eq("open") & task.priority.ge(3))
    .order_by("name")
    .limit(20)
    .all(&mut conn)
    .await?;
let total = mabat.load::<TaskRow>().filter_by(|task| task.status.eq("open")).count(&mut conn).await?;
```

Each view selects only its own columns. The filter's columns are the view's, typed by its fields: a misspelled
column or a value of the wrong type does not compile.

Guide: [Loading](../../guides/loading/#typed-columns).

## A query a DBA tunes

A query is slow in production. The fix is an index hint, a different join order or a materialized view, and the
person who knows that is a DBA, not the author of the Rust code.

```toml
# mabat/overrides/TaskDetail.toml
[query.subtasks]
sql = '''
SELECT s.id AS "$key", s.parent_id AS "$parent", s.name AS "name"
FROM task_recent s
WHERE s.parent_id = ANY($1)
ORDER BY s.position
'''
shadow = true
```

- **Checked before it runs.** At startup, and in CI with the `mabat` command line tool, the override is prepared
  on the database and its columns and types are compared with the view. A broken override stops the
  application from starting, or is skipped, as you choose.
- **Proved equivalent.** With `shadow = true`, both the override and the generated query run, and their rows are
  compared, so the DBA sees mismatches and timings before relying on it.
- **No release.** `mabat.reload(&mut conn)` puts a changed file in use if it passes the checks.

Guides: [Overrides](../../guides/overrides/), [The mabat CLI](../../guides/cli/).

## A status with data

A payment is a card with its last four digits, or a bank transfer with an IBAN. In Rust that is an enum with
data. Most Rust ORMs make you flatten it into optional fields and check the combinations yourself.

```rust
#[derive(View)]
#[view(tag = "payment_kind")]
enum Payment {
    #[view(tag_value = "none")]
    Unpaid,
    #[view(tag_value = "card")]
    Card { last4: String },
    #[view(tag_value = "bank")]
    Bank { iban: String },
}
```

The variant is read from the tag column, and decoding is strict: an unknown tag, or a column of another variant
that is not NULL, is an error that names the row's view and path. Variants with many fields can live in a table
per variant.

Guide: [Enums with data](../../guides/enums/).

## A tree

Categories contain categories; an employee has reports who have reports.

```rust
#[derive(View)]
#[view(table = "category")]
struct Category {
    id: i64,
    name: String,
    #[view(child(fk = "parent_id", order_by = "name", recursive = "cte"))]
    children: Vec<Category>,
}
```

`recursive = "cte"` loads every level with one `WITH RECURSIVE` query; `depth = 3` runs one query per level
instead and stops at three. A chain of parents, such as breadcrumbs, is the same attribute on a reference. Data
that is a real graph, where rows reference each other in cycles, loads into a `Graph` with typed references and
no `Rc` or `RefCell`.

Guides: [Collections and recursion](../../guides/collections/#recursive-trees),
[Shared values and graphs](../../guides/graphs/).

## Editing and saving

A form edits a project and its tasks: some tasks change, one is added, one is removed. By hand that is a diff and
a list of inserts, updates and deletes in the right order.

```rust
let before = mabat.load::<Project>().by_key(id).one(&mut tx).await?;
let mut after = before.clone();
after.name = form.name;
after.tasks.retain(|task| !form.removed.contains(&task.id));
after.tasks.push(new_task);

mabat::save_changes(&before, &mut after, &mut tx).await?;
```

`save_changes` writes only what differs: an `UPDATE` of the changed columns, an insert for the new task, a delete
for the removed one with what it owned. `mabat::save` writes the whole value without a copy to compare with. A
`#[view(version)]` field turns a concurrent edit into `Error::Conflict` instead of a lost update.

Guide: [Saving](../../guides/writing/).

## An API that returns what the client asks for

A REST endpoint returns JSON; a GraphQL client selects fields. Loading whole structs and serializing them reads
columns nobody asked for.

```rust
let selection = Selection::parse("name assignee { name } subtasks { name }")?;
let tasks = mabat.load::<TaskDetail>().select(selection).json(&mut conn).await?;
```

Only the selected columns are read and only the selected collections are queried. The `mabat-graphql` crate
builds a GraphQL schema from the same views, with filters, ordering and paging as arguments.

Guides: [JSON and selections](../../guides/json/), [GraphQL](../../guides/graphql/).

## A report

The top customers of a period, each with the invoices that made the total. The totals come from an aggregate
that no view could generate; the invoices are an ordinary collection.

```rust
let top = mabat.load::<TopCustomer>()
    .sql(r#"SELECT c.customer_id AS "customer_id", c.last_name AS "last_name", sum(i.total) AS "spent"
            FROM customer c JOIN invoice i ON i.customer_id = c.customer_id
            WHERE i.invoice_date >= :from
            GROUP BY c.customer_id, c.last_name"#)
    .bind("from", from)
    .order_by_desc("spent")
    .limit(10)
    .all(&mut conn)
    .await?;
```

Your SQL is the root query, and a `#[view(computed)]` field holds what it computes. The collections of the view
still load by the keys your SQL selects, so the report comes out typed and nested.

Guide: [Loading](../../guides/loading/#reports).

## An export

Every order with its lines, written to a file. Loading them all at once holds the whole table in memory.

```rust
use futures_util::TryStreamExt;

let mut orders = mabat.load::<Order>().order_by("id").batch_size(500).stream(&mut conn);
while let Some(order) = orders.try_next().await? {
    write(&order)?;
}
```

A stream loads a batch of root rows with their collections, yields them, then loads the next, holding one batch
in memory. `json_stream` yields JSON objects, for NDJSON responses.

For large **flat** results with nothing nested, a query builder or plain SQLx is the better tool: see
[Not a fit](#not-a-fit).

Guide: [Loading](../../guides/loading/#streaming).

## A legacy schema

The tables exist, and they were not designed for an ORM: keys of several columns, column names that are not
field names, tables in other schemas.

```rust
#[derive(View)]
#[view(table = "sales.order_line", key = "order_id, line_no")]
struct OrderLine {
    order_id: i64,
    line_no: i32,
    #[view(column = "prod_desc")]
    product: String,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Allocation>,
}

let line = mabat.load::<OrderLine>().by_key((7, 2)).one(&mut conn).await?;
```

Views describe the tables as they are; Mabat creates and migrates nothing. A build script can check the views
against a committed snapshot of the schema, so `cargo build` fails when a column a view reads is renamed.

Guides: [Declaring views](../../guides/views/#composite-keys), [The mabat CLI](../../guides/cli/).

## An application that already has an ORM

Mabat does not need the whole application. It runs on SQLx connections, next to Diesel or SeaORM, and can take
over one endpoint at a time: usually the nested reads first.

Guide: [Alongside Diesel or SeaORM](../with-an-orm/).

## Not a fit

- **Ad-hoc and analytical queries.** A query that is written once, or whose result is not a view's shape, is
  plain SQL. Write it with SQLx on the same connection.
- **Large flat results.** Mabat is within 7–14% of hand-written SQLx for nested loads, but a driver built for
  bulk rows is faster for many rows: in the [benchmark](../../guides/performance/), diesel-async is 35–40%
  faster at 100 and 10,000 rows.
- **Set-based writes.** `UPDATE … WHERE status = 'stale'` is one SQL statement, not a load and a save.
- **Migrations.** Use sqlx-cli, refinery or atlas.
- **Dynamic schemas.** A view is a Rust type known when the program is compiled.
