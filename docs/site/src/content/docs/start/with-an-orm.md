---
title: Alongside Diesel or SeaORM
description: Where Mabat helps an application that already uses Diesel or SeaORM, what stays with the ORM, and how to adopt it one endpoint at a time.
---

Mabat does not replace a query builder. It takes over the part of an ORM-based application that query builders
leave to the application: reading and writing **nested values**, and changing the SQL behind them **without a
release**. Everything else stays where it is.

## What it replaces

| In the application today | With Mabat |
| --- | --- |
| A `belonging_to(&parents)` query and a `grouped_by` for each level of nesting (Diesel), repeated in every handler that needs the nested value | One view; `mabat::load_generated::<OrderView>().all(conn)` runs the same batched queries, at any depth |
| A hand-written join whose rows repeat the parent, folded back into structs | A `child` collection, loaded by its own batched query, so parents never repeat |
| Whole model structs fetched because a second struct per use case is tedious. Lemmy, on Diesel, found one query moving [about 50 MB per vote](https://phiresky.github.io/blog/2023/improving-lemmy-performance) for a community with 20,000 followers, because it selected two full models of over 20 columns each to read one URL | A view per use case: a list view of three columns and a detail view with every relationship read the same table, and each selects only its columns |
| An enum with data flattened into nullable columns and re-assembled by hand, or kept as JSON | `#[derive(View)]` on the enum: a tag column, or a table per variant, decoded strictly |
| A tree loaded with a hand-written `WITH RECURSIVE`, or one query per level | `child(fk, recursive = "cte")` or `depth = n` |
| A slow query fixed by changing Rust code and shipping a release | An [override file](../../guides/overrides/): the DBA replaces the query, the checks compare it with the view at startup, shadow mode proves it returns the same rows |
| Saving a parent with its children: delete, insert and update statements ordered by hand | `mabat::save`, or `save_changes` for only what changed, in one transaction |

What Mabat does not do, and the ORM keeps doing: migrations, set-based `UPDATE … WHERE`, ad-hoc and analytical
queries, and tables with composite keys ([MPA-NOT-11](../../spec/mpa/#mpa-not-11)).

SeaORM 2's entity loader already batches nested relations, so the first row of the table matters less there.
The other rows are what Mabat adds to a SeaORM application: views of some of the columns, enums with data,
graphs, and SQL that changes without a release.

## Sharing connections

- **SeaORM 2 and SQLx** run on the same SQLx pool. Take it from SeaORM
  (`db.get_postgres_connection_pool()`) and pass a connection of it, or a `Pooled`, to Mabat. A SeaORM transaction
  does not hand out its connection, so one transaction cannot span both: keep a use case's reads and writes in
  one library.
- **Diesel** has its own connections (`diesel-async` runs on `tokio-postgres`). Mabat needs a SQLx pool next to
  Diesel's, to the same database. Size the two pools together, and again keep each transaction in one library.

## Adopting it one endpoint at a time

1. **Pick the read that hurts**: the handler with the most queries, the most grouping code, or the query a DBA
   keeps asking to change.
2. **Declare its view** over the existing tables. Nothing in the schema changes, and the ORM's models stay.
3. **Check it against the schema.** `Mabat::builder().register::<V>().check(&mut conn)` in a test reports every
   column or type that does not match, like a compiler. With a [schema snapshot](../../guides/cli/) the check
   runs in `cargo build`, without a database.
4. **Compare, then switch.** Load the value both ways in a test and compare. `mabat::plan::<V>()?.explain()`
   prints the queries to put next to the ORM's.
5. **Give the DBA the files.** Register the view in a `Mabat` registry with an overrides directory. From then
   on a tuned query is a file change, checked at startup.

Views that are lists declare the columns they filter and sort by as
[`filterable`](../../guides/views/#the-view), and references to plain rows, such as an author or a category, can
be [joined](../../guides/views/#fields) into the query of their view, so a list of 50 rows with three lookups is
one round trip, as the hand-written join was.

## Cost

Against hand-written SQLx running the same queries, Mabat's planning and decoding cost 7 to 14% in the
[benchmark](../../guides/performance/), about what SeaORM costs for many rows. Diesel on `tokio-postgres` is
faster than all three for large results, by the driver: for a bulk export of flat rows, keep Diesel.
