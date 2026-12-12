# Mabat design

| | |
| --- | --- |
| Status | As built: this document describes Mabat as it is. Section 18 lists what the original design proposed and was built differently |
| Author | Dilip Dalton |
| Created | 2026-10-07 |
| Lineage | Rust successor to the ideas in [XOR](https://github.com/ddalton/xor) (Java) |

> The contract is the [MPA specification](mpa.md); this document is the design and its reasoning.

## Contents

1. [Summary](#1-summary)
2. [Motivation](#2-motivation)
3. [Goals and non-goals](#3-goals-and-non-goals)
4. [Concepts](#4-concepts)
5. [Defining views](#5-defining-views)
6. [Algebraic data types](#6-algebraic-data-types)
7. [Recursion, sharing and cycles](#7-recursion-sharing-and-cycles)
8. [Query planning](#8-query-planning)
9. [Overrides: tuning without code changes](#9-overrides-tuning-without-code-changes)
10. [Execution and reconstitution](#10-execution-and-reconstitution)
11. [Transactions and concurrency](#11-transactions-and-concurrency)
12. [Errors](#12-errors)
13. [GraphQL and dynamic shapes](#13-graphql-and-dynamic-shapes)
14. [Writes](#14-writes)
15. [Composite keys](#15-composite-keys)
16. [Crate layout](#16-crate-layout)
17. [Testing and benchmarks](#17-testing-and-benchmarks)
18. [History](#18-history)
19. [Prior art](#19-prior-art)
20. [Risks and open questions](#20-risks-and-open-questions)

---

## 1. Summary

Mabat loads typed aggregates from a relational database. The shape of the result is declared with ordinary
Rust types: structs, enums, `Option`, `Vec`, maps and recursive types. Mabat plans and runs the queries that
fill that shape.

The query behind a view can be **replaced in configuration**, without code changes, by hand-tuned SQL written
by a DBA. Mabat checks every replacement against the Rust type at startup, so tuning can't silently corrupt
results.

Three things set it apart from existing Rust database crates:

- **Sum types are first class.** `enum Payment { Card { .. }, Bank { .. } }` maps to the database with a
  chosen strategy, and decoding is exhaustive and checked.
- **Cyclic and shared object graphs without `Rc`, `Weak` or `RefCell`.** A view picks a tree, a shared DAG,
  or an arena-backed graph with typed references.
- **Queries that are separate from the shape.** A view defines *what* is returned. The query that produces it
  can be generated, overridden, split or reordered without touching the application.

The name is the Hebrew word *mabat* (מבט), "a view": the library is built around views, the shape of the data
an application wants to see, independent of the queries that produce it.

## 2. Motivation

### 2.1 The problem XOR solved

In an ORM-based application the slow part is usually turning the object model into SQL. The ORM decides join
order, fetch strategy and N+1 behavior, and fixing a slow query means changing code. XOR introduced the
**view**: a named shape of data that application code asks for, whose underlying query can be swapped in XML
for user OQL, native SQL or a stored procedure. A DBA could tune production queries without a release.

Building XOR also showed where that design goes wrong. The most important lessons:

| Lesson from XOR | Consequence for Mabat |
| --- | --- |
| Native query columns were mapped by position, so swapping two same-typed columns silently corrupted data | Columns are mapped **by name**, each name found once per result and then read by position. There is no mapping by position |
| Configuration errors appeared only when a query ran | Every override is checked **at startup** and in CI |
| List order depended on the row order the SQL returned | Elements are placed by an index column, whatever order the rows arrive in |
| Global mutable state: a cached model one operation could corrupt for the next, and a static parallel switch | An **immutable registry** built once. Options are passed per call |
| Parallel child queries ran on other connections and couldn't see the caller's transaction | Child queries run **on the caller's transaction** by default |
| Exceptions were wrapped but not thrown | `Result` everywhere. Errors name the view, the path and the SQL |
| SQL was rewritten with string surgery | Generated SQL is rendered from the plan. Override SQL is opaque and only has its placeholders bound |

### 2.2 The gap in Rust

| Crate | What it does | What's missing for this use case |
| --- | --- | --- |
| Diesel | Type-safe query builder; `Queryable`/`Selectable` structs | Flat rows; no aggregates, sum types or runtime-swappable SQL |
| SeaORM | Async ORM over SeaQuery; relations, partial models, and since 2.0 an entity loader that batches nested relations | No sum-type mapping, graphs or override workflow |
| SQLx | Async driver; `query_as!` checked at compile time | SQL lives in code; flat `FromRow`; nested results are hand-written |
| cornucopia / clorinde | Generates Rust from `.sql` files at build time | SQL is fixed at build time; flat results |

None of them loads a nested, typed aggregate that includes enums with data and cycles, from queries a DBA can
replace in production.

### 2.3 Ownership and cyclic graphs

A relational schema is a graph. Task has a parent and children, and person and project reference each other.
Holding a cyclic graph in Rust usually means `Rc<RefCell<T>>` with `Weak` back-references, which costs runtime
borrow checks and is easy to get wrong. A data-loading crate gets to choose how results are represented, so
it can pick representations Rust handles well (section 7) instead of forcing pointers onto the graph.

## 3. Goals and non-goals

### Goals

- **G1.** Declare the shape of a read with Rust types, using a derive macro.
- **G2.** Support products (structs), sums (enums with data), `Option`, `Vec`, `BTreeMap`/`HashMap`, and
  recursive types.
- **G3.** Load an aggregate with a few batched queries and no N+1 problem.
- **G4.** Let each view's query be replaced from configuration, and check every replacement at startup and in CI.
- **G5.** Represent shared and cyclic data safely without `Rc`/`Weak`/`RefCell`.
- **G6.** Async, built on SQLx. PostgreSQL first, then MySQL and SQLite (all three are supported).
- **G7.** Match hand-written SQLx performance for the same SQL (decoding overhead within about 10%).
- **G8.** Return the same view as typed values or as JSON, so it can back a GraphQL or REST API.

### Non-goals

- **Replacing an ORM for writes.** Writes save whole aggregates and graphs (section 14); set-based updates and
  bulk SQL stay in SQL.
- **Schema migrations.** Use existing tools such as sqlx-cli, refinery or atlas.
- **Compile-time checking of override SQL.** Overrides change at runtime by design; they're checked at
  startup and in CI.
- **Inheritance.** Rust has none. Sum types and composition cover the same modeling needs.
- **A query language of its own.** Filtering covers comparisons, lists, patterns and boolean groups on the
  root table; anything else is override SQL.

## 4. Concepts

| Term | Meaning |
| --- | --- |
| **View** | A Rust type that derives `View`. It's the contract for the shape of the data |
| **Shape** | The runtime representation of a view, generated by the derive macro: a tree of product, sum, collection, optional and scalar nodes |
| **Path** | The address of a value inside a shape, such as `name`, `children.name`, `status.Blocked.reason` or `status.$tag` |
| **Query plan** | The tree of queries that fills a shape. Each query fills a subtree, and child queries are joined to parents by key |
| **Override** | Replacement SQL for one query in a plan, supplied in configuration |
| **Registry** | The immutable set of views, plans and validated overrides built at startup |
| **Representation** | How a field's values are held in memory: owned, shared or in a graph (section 7) |

```mermaid
flowchart LR
    T["Rust type<br/>#[derive(View)]"] --> S["Shape<br/>(static, generated)"]
    S --> P["Query plan"]
    O["Override files<br/>(TOML / .sql)"] --> V["Validation<br/>(startup, CI)"]
    P --> V
    V --> R["Registry<br/>(immutable, Arc)"]
    R --> E["Executor<br/>(SQLx)"]
    E --> D[("PostgreSQL, MySQL, SQLite")]
    E --> X["Reconstitution"]
    X --> Out["Typed value / Graph / JSON"]
```

## 5. Defining views

### 5.1 A first view

```rust
use mabat::View;
use uuid::Uuid;

#[derive(View, Debug)]
#[view(table = "task", filterable(created_at: chrono::DateTime<chrono::Utc>))]
pub struct TaskView {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,

    // to-many child collection, loaded by a child query
    #[view(child(fk = "parent_id"))]
    pub children: Vec<TaskSummary>,

    // ordered list: elements are placed by the index column, whatever the row order
    #[view(child(through = "task_dependant", fk = "task_id", target = "dependant_id", index = "dep_seq"))]
    pub dependants: Vec<TaskSummary>,

    // map keyed by a column
    #[view(child(fk = "project_id", key = "name"))]
    pub subprojects: std::collections::BTreeMap<String, ProjectSummary>,

    // to-one: a query of its own, or `join` to select it in this view's query
    #[view(to_one(fk = "assignee_id", join))]
    pub assignee: Option<PersonSummary>,

    #[view(embed)]
    pub status: Status, // a sum type, see section 6
}

#[derive(View, Debug)]
#[view(table = "task")]
pub struct TaskSummary {
    pub id: Uuid,
    pub name: String,
}
```

### 5.2 Loading

```rust
let mabat = Mabat::builder()
    .register::<TaskView>()
    .overrides_dir("mabat/overrides")          // optional, section 9
    .build(&mut conn)                          // checks every query, generated or overridden
    .await?;

// by key: the key is of the type of the key field
let task: TaskView = mabat.load::<TaskView>().by_key(task_id).one(&mut tx).await?;

// with a filter on the root, by the view's typed columns
let recent: Vec<TaskView> = mabat
    .load::<TaskView>()
    .filter_by(|task| task.created_at.gt(since) & task.name.ilike("%release%"))
    .order_by("name")
    .limit(50)
    .all(&mut tx)
    .await?;
```

- **The registry takes no pool.** `build(&mut conn)` checks the views on the connection it is given and
  returns an immutable `Mabat`. Every load takes its own connection or transaction.
- **Two entry points.** `Mabat::load` runs the queries with the registry's overrides. The free function
  `mabat::load_generated` runs the generated queries only; its name says at each call that it ignores overrides.
  It plans a view once and keeps the plan.
- **Terminals.** `all`, `one`, `optional`, `count`, `graph` (section 7.3), `json` (section 13) and `stream`
  (section 11). `count()` runs `SELECT count(*)` with the same keys and filters, ignoring order and paging.
- **A load is typed by what it returns.** `Load<T, Typed>` has every terminal. `select(selection)` returns a
  `Load<T, Json>`, which has only the JSON terminals, because a selection of fields cannot fill a value of the
  view. Asking it for values is a compile error.

**Keys.** `View::Key` is the type of the view's key field, and `by_key` and `by_keys` take what converts into it,
so a key of another type does not compile. A view without a field for its key column takes any `Key`. Code that is
generic over views, such as the GraphQL crate, uses `by_key_value`, which takes a `Key` and checks its kind when the
load runs.

**Filters** use a small API of Mabat's own, `mabat::filter`, not SeaQuery: a SeaQuery expression renders its own
placeholders and needs its own SQLx binder, while the keys are already bound as `$1`.

- **Conditions.** `eq`, `ne`, `lt`, `le`, `gt`, `ge`, `is_null`, `is_not_null`, `is_in`, `not_in`, `like` and
  `ilike`, combined with `&`, `|`, `!`, `Condition::all` and `Condition::any`. Several `filter` calls all apply.
- **Typed columns.** The derive generates a struct of the view's columns (`View::Columns`): a `Column<T>` per
  field that is a column, the `filterable` columns, and the foreign keys of references. `filter_by` passes it to
  a closure, so a column the view lacks and a value of the wrong type are compile errors. `col("name")` remains
  for columns named at run time.
- **Values.** `filter::Value` has variants for booleans, integers, floats, text, UUIDs and chrono types, which
  bind lists as one array. `Value::custom` holds a value of any other type SQLx binds, such as a decimal or an
  enum of the application, behind a type-erased binder per enabled database. The derive picks `Column<T>` or
  `CustomColumn<T, D>` from the name of the field's type. A wrong guess still works: the custom path binds any
  type, only without the array form for lists. `D` is the set of the view's databases, so a PostgreSQL enum
  filters a `databases = "postgres"` view in a program that also enables MySQL.
- **Binding.** Values are bound after the keys. A list is one array (`= ANY($n)`) on PostgreSQL, so the
  statement is the same for any length; an empty list is a constant.
- **Which columns.** A filter on an overridden query is applied to the override as a subquery, so it can only
  name what the override selects. The columns a registry's load may filter and order by are therefore part of the
  view's contract (section 9.2). Any other column is refused before a query runs, overridden or not.
- **Scope.** `filter` applies to the root query. `nested("children", Nested::new()…)` gives a to-many child
  query a filter, an order and a page per parent (section 13).

**Reports.** `Load::sql(text)` runs `text` as the root query. It becomes an override of `$root` for that load, so
the subquery wrapping of filters, order and paging applies, and children load by the keys it selects.

- Named parameters `:name` (`Load::bind`) are found by a small lexer that skips literals, quoted identifiers,
  comments and `::` casts. PostgreSQL numbers them after the keys and before the filter's values. MySQL and
  SQLite bind in the order of the text, so there the keys are bound among the values.
- `#[view(computed)]` is a field the generated query does not select, only SQL of the load or an override. The
  manifest lists it with the role `computed`, so override checks require it and the generated query's check does
  not. A required computed field with no SQL fails the load before it runs.

### 5.3 Attributes

| Attribute | On | Meaning |
| --- | --- | --- |
| `table = "..."` | struct | Root table of the view; `schema.table` is quoted part by part |
| `key = "id"`, `key = "a, b"` | struct | Primary key column; defaults to `id`. Several columns are a composite key (section 15) |
| `filterable = "a, b"`, `filterable(a: T)` | struct | Columns loads filter and order by without a field for them (section 9.2) |
| `databases = "postgres, mysql"` | struct, enum | The databases the code is generated for |
| `column = "..."` | field | Column name when it differs from the field name |
| `child(fk, through, target, index, key, order_by, depth, recursive)` | `Vec`/map field | To-many relationship loaded by a child query |
| `to_one(fk, join, depth, recursive)` | field | To-one relationship: a query of its own, or with `join` a `LEFT JOIN` in the query of its view (section 8.1) |
| `embed`, `embed(prefix = "...")` | field | An embedded struct or enum, stored in the columns of this view; with `key`, the struct of a composite key |
| `tag = "..."`, `strategy = "..."`, `lenient` | enum | Sum type mapping (section 6) |
| `json` | field | Decode and write the column with `serde` |
| `computed` | field | A value only SQL of the load or an override selects |
| `version`, `generated` | field | Optimistic locking, and a key the database generates (section 14) |

The representation of section 7 has no attribute: the field types choose it (`T`, `Box<T>`, `Arc<T>`, `Ref<T>`).

Attribute errors, such as a missing `fk` or an `index` on a field that isn't a `Vec`, are reported at compile
time by the macro, and tested with `trybuild`.

## 6. Algebraic data types

### 6.1 Products

Structs and tuple structs are product types. A struct marked `#[view(embedded)]` is **embedded**: a field that
holds it is marked `#[view(embed)]`, and its fields come from the same row, with an optional column prefix.

```rust
#[derive(View)]
#[view(embedded)]
pub struct Address { pub street: String, pub city: String }

// in a view:
#[view(embed(prefix = "addr_"))]
pub address: Address,
```

An embedded struct can have type parameters (`Range<T>`). Rust has no generic statics, so each instantiation
builds its shape the first time it is asked for, kept by `TypeId` and named after it (`Range<NaiveDate>`). Views
stay concrete, as a table has fixed column types.

### 6.2 Sums

Each enum chooses a mapping strategy:

| Strategy | Schema | Good for |
| --- | --- | --- |
| `tag` (default) | A tag column plus nullable columns per variant in the same table | Small enums |
| `table_per_variant` | A tag column; each variant's data in its own table, keyed by the parent key | Variants with many or distinct fields |

A JSON column is not a strategy of enums: `#[view(json)]` is a field attribute that works for any `serde` type.

```rust
#[derive(View, Debug)]
#[view(tag = "status_kind")]                     // strategy = "tag"
pub enum Status {
    #[view(tag_value = "open")]
    Open,
    #[view(tag_value = "assigned")]
    Assigned { assignee: String },
    #[view(tag_value = "blocked")]
    Blocked { reason: String, since: chrono::DateTime<chrono::Utc> },
}

#[derive(View, Debug)]
#[view(tag = "kind", strategy = "table_per_variant")]
pub enum Payment {
    #[view(table = "card_payment")]
    Card { last4: String, network: Network },
    #[view(table = "bank_payment")]
    Bank { iban: String },
    #[view(table = "voucher_payment")]
    Voucher(VoucherDetails),                     // tuple variant holding a product
}
```

- **Marking enum fields.** A field holding an enum is marked `#[view(embed)]`, like an embedded struct,
  optionally with a column `prefix`. The struct's derive can't tell an enum from a column type, so the
  attribute is needed.
- **Tags.** The tag column is selected as `text`, so it can be a text column, a PostgreSQL enum or a number.
  `tag_value` defaults to the variant name. Two variants with the same tag value are a compile error.
- **`table_per_variant`.** Each variant with data is a view of its own table, named `Enum::Variant`. Its key
  column holds the key of the containing view. Its fields can be child collections and to-one references. It
  needs to be a direct field of a view, not nested in an embedded struct or another enum.
- **Variants stored in columns** can't hold child collections or references; the macro says to use
  `table_per_variant`.
- **Not supported:** `Option<Enum>` fields. A unit variant can stand for "none".

### 6.3 Paths for sum types

Variant fields have paths that name the variant explicitly, which keeps alias-based mapping unambiguous:

| Path | Value |
| --- | --- |
| `status.$tag` | The discriminator |
| `status.Assigned.assignee` | Field of the `Assigned` variant |
| `payment.Voucher.0.code` | A field inside a tuple variant |

### 6.4 Decoding rules

- Decoding is an exhaustive `match` on the tag, generated by the macro.
- An **unknown tag value** is an error, not a default.
- A **non-null column that belongs to a different variant** than the tag is an error by default, or ignored
  when the enum is marked `#[view(lenient)]`. This catches a broken override or inconsistent data.
- The columns that must be NULL for a variant are the columns of the other variants, without the columns it
  shares with them: two variants can map a field to the same column. A nested enum's columns belong to the
  variant that contains it. Columns an override doesn't select aren't checked.
- A unit variant needs only the tag.
- Nested sums (`enum A { X(B) }` where `B` is an enum) compose: each level has its own `$tag` path.

### 6.5 Planning for `table_per_variant`

Each variant table is a child query named after the variant's path, such as `payment.Card`, so it can be
overridden, including with a join. It runs only for the keys of rows whose tag names the variant, and not at all
when no row does. Joining every variant table in the parent's query was considered and not built: the query per
variant never reads a table no row uses.

## 7. Recursion, sharing and cycles

A relational schema is a graph, while the most convenient Rust value is a tree. Mabat makes the
representation a per-field choice, made by the field's type.

```mermaid
flowchart TB
    Q["Same rows from the database"] --> T["Tree<br/>owned values, back-references as ids"]
    Q --> S["Shared<br/>Arc&lt;T&gt; for repeated entities, a DAG"]
    Q --> G["Graph<br/>arena + typed Ref&lt;T&gt;, real cycles"]
```

### 7.1 Tree (the default)

A view is a finite unrolling of the graph. Edges that point back become ids.

```rust
#[derive(View)]
#[view(table = "task")]
pub struct TaskTree {
    pub id: TaskId,
    pub name: String,
    pub parent_id: Option<TaskId>,               // back-reference as an id
    #[view(child(fk = "parent_id", depth = 5))]
    pub children: Vec<TaskTree>,                 // recursive, owned
}
```

A recursive view needs either a `depth` limit or `recursive = "cte"`, inside `child(..)` or `to_one(..)`. A cycle
without one fails to plan, with a hint.

- **`depth = n`.**
  - The plan stays finite: when a collection leads back to a view whose query it already entered, the child
    repeats that query (`ChildQuery::Repeat`) instead of planning it again.
  - At run time, each level runs the same query with the keys of the level above. It stops at `n` levels, or
    when a level is empty.
  - This also covers cycles through several views (A → B → A), with the annotation on any collection of the
    cycle.
- **`recursive = "cte"`.**
  - One `WITH RECURSIVE` query selects the keys of all levels, each row once, then their columns. Its recursive
    field reads the next level from the same rows (`ChildQuery::Same`). An optional `depth` limits the levels.
  - Collections below the recursive view load with one query for all levels.
  - The CTE carries the path of keys, so the recursion in the database stops at cycles in the data. If the
    loaded rows' parents still form a cycle, loading fails with `Error::Cycle` rather than looping forever.
  - It needs a collection that contains its own view directly, without `through`. Use `depth` otherwise.
- **Overrides.** Every level of a recursive collection has the query name of its first level, so one override
  applies to all levels.

**Recursive references** are chains of parents. Rust needs the owned form to be `Option<Box<T>>`, so `Box<T>` is
a to-one form, decoded into `Box::new` and written through `Borrow<T>` like `Arc<T>`.

- **`depth = n`** reuses `ChildQuery::Repeat`: each level is the to-one query run with the `$ref` keys of the
  level above. The level below the last has no query, and its references decode as `None`.
- **`recursive = "cte"`** reuses `ChildQuery::Same`, with `Cte::follow` naming the foreign key: the anchor is the
  rows with the keys, and the recursive step joins the rows each one references.
- **No `depth` with `cte` on a reference.** Chains merge where collections don't: a row reached at level 1 from
  one key and level 3 from another is one row in one query, so a limit there is not a limit per chain. `depth = n`
  alone is exact, as each level is its own query.

### 7.2 Shared

Results are read-only, so an identity map can return `Arc<T>` for entities reached by more than one path.
Without cycles this needs no `Weak` and no `RefCell`.

```rust
#[derive(View)]
#[view(table = "task")]
pub struct TaskShared {
    pub name: String,
    #[view(to_one(fk = "assignee_id"))]
    pub assignee: Arc<PersonSummary>,            // one allocation per person
    #[view(to_one(fk = "reviewer_id"))]
    pub reviewer: Option<Arc<PersonSummary>>,
}
```

- **Selecting it.** The field type chooses: `Arc<T>`, `Option<Arc<T>>` or `Vec<Arc<T>>`.
- **Identity.** Values are shared per load by view type and key, across fields and collections. A person who is
  both the assignee and the reviewer, or on two projects, is one allocation. No state outlives a load;
  `Pooled::snapshot` or a `REPEATABLE READ` transaction gives several loads one snapshot instead.
- **Cycles.** A cycle of `Arc` fields fails to plan like any unannotated cycle.

### 7.3 Graph

For genuinely cyclic models, the result is a `Graph`: one arena per entity type, with relationships stored as
typed indices.

```rust
#[derive(View)]
#[view(table = "task")]
pub struct Task {
    pub name: String,
    #[view(to_one(fk = "parent_id"))]
    pub parent: Option<Ref<Task>>,
    #[view(child(fk = "parent_id"))]
    pub children: Vec<Ref<Task>>,
    #[view(to_one(fk = "assignee_id"))]
    pub assignee: Ref<Person>,
}

let g = mabat.load::<Task>().by_key(root_id).graph(&mut tx).await?;

let root = g.root().unwrap();
for child in root.children(&g) {
    let parent = child.parent(&g).unwrap();      // follows the cycle back to the root
    println!("{} <- {} ({})", parent.name, child.name, child.assignee(&g).name);
}
```

- **Selecting it.** The field types choose: `Ref<T>`, `Option<Ref<T>>` and `Vec<Ref<T>>`.
- **`Ref<T>`** is `Copy`, `Eq` and `Hash`, and stores an index together with the graph's id. A `Ref` used with
  another graph panics.
- **Navigation** borrows `&Graph`: there are no runtime borrow checks. The derive generates a method per
  reference field, named after it: `parent(&g)`, `children(&g)`.
- **API.** `roots()`, `root()`, `root_refs()`, `get(r)`, `get_mut(r)`, `all::<T>()` and `count::<T>()`. `Graph`
  is `Send + Sync`.
- **Loading.**
  - A view with references is loaded with `.graph(conn)`, which returns a `Graph` with the matching rows as
    roots. `.all()` fails with `Error::GraphRequired`: moving this to compile time would need trait bounds
    that are cyclic for recursive views.
  - The graph holds every entity reachable through references. A cycle through a reference needs no `depth`:
    it plans as a repeated query, and the load fetches each entity once and expands each collection of an
    entity once.
  - A graph runs its queries one at a time on one connection: which query fetches an entity first decides
    where its row is, and that stays the same from run to run.
- **Decoding.** Edges are recorded while loading, then each entity is decoded once into the arena of its type.
  A `Ref` is an arena index allocated by key, so an entity can be referenced before it is decoded. Owned values
  inside entities are decoded as trees, and their references are part of the graph.
- **JSON.** `Load::graph_json` loads the graph as `graph` does, collecting each entity's JSON object by `$id`
  (`View:key`). The roots are written depth first, each entity in full where it is first reached and `$ref`
  elsewhere.
- **Mutation** goes through `&mut Graph` (`g.get_mut(r)`), which records changed entities for writes
  (section 14).
- **Not supported:** references inside variant tables.

## 8. Query planning

### 8.1 From shape to plan

```mermaid
flowchart TB
    S["Shape: TaskView"] --> R["Root query<br/>task + embedded + joined references + tag columns"]
    R -->|"parent ids"| C1["Child query: children<br/>WHERE parent_id = ANY($1)"]
    R -->|"parent ids"| C2["Child query: dependants<br/>through task_dependant, index dep_seq"]
    R -->|"parent ids"| C3["Child query: subprojects<br/>key = name"]
    C1 -->|"ids"| C11["Grandchild query, if nested"]
```

Rules:

1. The root query selects the root table, embedded structs, `join` references and the columns of `tag` enums.
2. Each to-many relationship is a child query keyed by the parent keys collected from the parent's rows. This
   avoids both N+1 queries and the cartesian blow-up of joining collections.
3. A to-one reference is a child query by its keys, like a collection, unless it is marked `join`.
4. **Keys.** On PostgreSQL, child queries bind the parent keys as one array: `WHERE fk = ANY($1)`. On MySQL and
   SQLite, keys are bound as `IN (?, …)`, padded to a power of two by repeating the last key, so a few
   statements serve every count, and split into statements of at most 1,000 keys for child queries. The root
   query is never split, since that would break its ordering and paging. Text keys are grouped by exact value,
   so on MySQL, whose default collations compare case-insensitively, a foreign key must match its key's case.
5. Queries at the same depth are independent and can run concurrently (section 11).
6. Generated SQL is built from the plan, never by editing strings. A small renderer (`mabat_core::sql`) builds
   the statements from the plan and the filter tree, with every identifier quoted and every value bound. Mabat
   needs only SELECT, joins on keys, simple conditions, ORDER BY, LIMIT, OFFSET and `count(*)`, so it doesn't
   depend on SeaQuery.
7. Every selected column gets an alias equal to its path. The key column is selected once: under the alias of
   the field that holds it, or as `$key` if no field does. Generated queries and override queries are therefore
   decoded the same way.

**Joined references.** `to_one(fk, join)` makes the query of the view select the referenced row with a
`LEFT JOIN`, its columns under the path of the field (`owner.name`).

- **In the plan** it is a `ChildQuery::Joined`: a plan that is not a query. The query's `joins` list the joined
  tables, aliased `t1`, `t2`, …, each with the table that holds its foreign key.
- **In the loader** it is a node that shares its parent's rows and reads the columns under its prefix.
- **What the joined view contains** loads as usual. Its own `join` references are joined by the same query, on
  the joined table (`owner.team.name`). Its collections, other references and variant tables are queries below
  it, named by their paths (`owner.tasks`) and batched by the keys in the joined columns.
- **Opt-in.** A join changes the columns an override of the query selects, so making it the default would
  invalidate existing override files. It also repeats the referenced row for every row that references it,
  where a query by keys reads it once.
- **A join that leads back to itself** fails to plan: it has no levels to stop at. Use `depth`.
- **Filters and orders** name only the columns of the query's own table.

### 8.2 Plan inspection

```rust
let plan = mabat::plan::<TaskView>()?;
println!("{}", plan.explain());                    // the query tree with its SQL
println!("{}", mabat.explain::<TaskView>().unwrap()); // the same, with the overrides that run
```

## 9. Overrides: tuning without code changes

### 9.1 Format

Overrides live in a directory, one file per view. A query is addressed by its name: `$root`, or the path of the
field the query fills, such as `children.notes`.

```toml
# mabat/overrides/TaskView.toml
[query."$root"]
sql = """
SELECT t.id                AS "id",
       t.name              AS "name",
       t.description       AS "description",
       t.status_kind       AS "status.$tag",
       t.assignee          AS "status.Assigned.assignee",
       t.blocked_reason    AS "status.Blocked.reason",
       t.blocked_since     AS "status.Blocked.since",
       t.assignee_id       AS "$ref.assignee",
       p.id                AS "assignee.id",
       p.name              AS "assignee.name",
       t.created_at        AS "$filter.created_at"
FROM task t
LEFT JOIN person p ON p.id = t.assignee_id
"""

[query.dependants]
# any join order and sort; elements are placed by "$index"
sql = """
SELECT td.task_id   AS "$parent",
       td.dep_seq   AS "$index",
       d.id         AS "id",
       d.name       AS "name"
FROM task_dependant td JOIN task d ON d.id = td.dependant_id
WHERE td.task_id = ANY($1)
"""
```

- **TOML:** `TaskView.toml`, with a `[query."<name>"]` table per query, and an optional `shadow = true`.
- **SQL:** `TaskView.sql`, with a `-- mabat: query <name>` line before each query, optionally followed by
  `, shadow`. Each query may end with `;`, so the file can be run in `psql` as is.
- A view has at most one override file. `mabat::scaffold::<T, B>()` writes a TOML file with the generated SQL of
  every query, as a starting point.

System columns:

| Alias | Meaning |
| --- | --- |
| `$key` | The key of the row, when no field holds it |
| `$parent` | Parent key, used to attach child rows to their parent |
| `$ref.<field>` | The foreign key of a to-one reference |
| `$index` | List index, an integer, used to place elements |
| `$map_key` | Map key |
| `<path>.$tag` | Sum type discriminator |
| `$filter.<column>` | A filterable column that no field holds (section 9.2) |

### 9.2 Contract

- **Columns.** Every column has an alias that is a path in the shape, or a system column. Every non-optional
  path of the query is covered. Column types are compatible with the Rust field types. An `Option` path may be
  left out: it is then always `None`, and the check warns (`M0105`).
- **Root query.** It takes either no parameter or the array of root keys as `$1`. Without a parameter, it is
  used as a subquery, which `by_keys`, filters, `order_by`, `limit` and `offset` filter, order and page. With
  `$1`, the load needs `by_key` or `by_keys`. It may also take named parameters, `:name`, bound by each load.
- **Other queries** take the array of the keys they are selected by as `$1`, or `:keys` on any database.
- **Key columns** hold integer, text or uuid values. A `$parent` column holds the same kind of key as its
  parent, and a referenced view's key the same kind as the reference. For a query below a joined reference, the
  parent's key is the joined column (`owner.id`).
- **Nullability** is not checked against a database, because a prepared statement does not report it. A `NULL`
  in a non-`Option` field fails when it is decoded, with the path of the field. A schema snapshot does check it.

**Filterable columns.** A filter on an overridden query is applied to the override as a subquery, so it can only
name what the override selects. A load whose filter named another column of the table would work until the day a
DBA overrode its query, which is the opposite of what overrides promise. So the columns a load may filter and
order by are part of the view's contract: the columns of its fields, and those it declares `filterable`, which an
override selects as `$filter.<column>`. The manifest lists them with the role `filter`, and the SQL it scaffolds
overrides from selects them. A registry's load refuses any other column before it runs, overridden or not.

### 9.3 Validation

At startup, and with `mabat check` in CI, Mabat:

1. prepares each statement on the database without running it,
2. reads the column names and types from the prepared statement,
3. checks every alias against the shape, checks coverage and type compatibility,
4. fails with a report listing every problem in every view.

```text
error[M0102]: override for TaskView.$root does not match the view
  --> mabat/overrides/TaskView.toml:3
   | column 5 "status.Blocked.reasn" is not a path in TaskView (did you mean "status.Blocked.reason"?)
   | path "status.Blocked.since" is not covered
   | column 2 "name" has type INT4, expected TEXT for String
```

- **Generated queries** are checked as well, so schema drift is found at startup. A problem with a generated
  query that a valid override replaces is only a warning.
- **Failure policy.** Refuse to start (the default), or `OnInvalid::UseGenerated`, which falls back only for
  invalid overrides. A broken generated query or a view that cannot be planned always fails.
- **Transactions.** Each statement is prepared in a transaction, or a savepoint inside the caller's, that is
  rolled back, so checking does not abort a transaction.
- **CI.** The application can run `Mabat::builder()...check(&mut conn)` as a test.

**DBA tooling.**

- **The manifest.** A binary can't know the application's view types, so the application writes a *manifest*
  (`Builder::manifest()`, JSON) of every query of its views: name, link and generated SQL; the aliases and
  their roles; the tables and columns behind them; and the database type names each field accepts, computed
  from SQLx's own compatibility rules when the manifest is written.
- **One checker.** The startup check runs on the same manifest, so the application and the tool report the
  same problems.
- **The `mabat` tool** (crate `mabat-cli`) runs `check`, `explain`, `scaffold` and `schema` on a manifest with no
  Rust toolchain. `check --schema file.sql` creates the schema in a temporary schema inside a transaction that
  is rolled back, so a DBA can check overrides against any scratch database.
- **Schema snapshots.** `mabat check --snapshot`, or a build script with `mabat-check`, checks the views against
  a committed snapshot of the schema with no database: `cargo build` fails on drift. The snapshot's types are
  named as SQLx names them, as the manifest's accepted types are.

| Code | Problem |
| --- | --- |
| `M0100` | An override file could not be read or parsed |
| `M0101` | A file or query does not address a registered view or query |
| `M0102` | Columns do not match the view |
| `M0103` | The statement does not prepare |
| `M0104` | Wrong parameters |
| `M0105` | An optional path is not selected (warning) |
| `M0201`–`M0207` | Against a snapshot: missing tables and columns, undecodable column types, nullable columns under fields that are not `Option` (warning), mismatched link keys, keys that are not primary keys (warning), generated keys the database does not generate |
| `M0301` | A view cannot be planned |

### 9.4 Shadow mode

`shadow = true` on an override runs both the override and the generated query and compares them. This lets a DBA
prove a tuned query is equivalent before switching to it.

- **How rows are compared.** On rows, not decoded values, using the encoded value of every column the override
  selects: to-many rows in order per parent, other rows by key.
- **Where results go.** A mismatch is a `tracing` warning, and `Mabat::shadow_stats()` returns runs, mismatches
  and the total time of each query. The override's rows are used.
- **Why it matters.** Shadow mode is the only check that catches two columns of the same type swapped in an
  override.

### 9.5 Reloading

- **Triggering.** `Mabat::reload(&mut conn)` reads the files again. It returns `Reloaded::Unchanged` when they
  are the same as at the last attempt, so it is cheap to call on a timer, on `SIGHUP` or from an admin endpoint.
  Mabat does not watch files itself, which would need a file watcher and a connection pool of its own.
- **All or nothing.** A changed file is validated first and only then swapped in atomically (`ArcSwap`). A
  reload with any error changes nothing and returns the report, whatever `OnInvalid` is.
- **Running loads** keep the overrides they started with.
- **Shadow statistics** are kept for overrides whose SQL did not change.

## 10. Execution and reconstitution

1. Run the root query. Its rows, with their keys, are a *node*.
2. For each child query, bind the collected keys, run it, and group the rows by `$parent`, or by their own key
   for a reference. A joined reference is a node over the same rows.
3. Decode each root row, attaching its children:
   - `Vec`: in `$index` order when an index is declared, otherwise in row order. A duplicate or NULL index is
     an error. Duplicate rows aren't collapsed: a many-to-many list may hold the same element twice.
   - Maps: `BTreeMap` or `HashMap`, keyed by `$map_key`.
   - `Option`: the row with the referenced key, or `None`.
4. For a graph, edges are recorded while loading, and each entity is decoded once into its arena.

**Positional decoding.** A node keeps the column names of its rows, read from the first row, and a decoder's
alias is looked up there, starting at the column after the one read last. Decoders read the columns in about the
order the query selects them, so a lookup is usually one string comparison, not hashing the name, and the value
is read by position. An override's columns may be in any order: a lookup that misses searches the names. Child
rows are grouped by the parent key into one list of row indices with a range per key, hashed with `foldhash`. The
parity example (`crates/mabat/examples/parity.rs`), 1,000 tasks with 10 subtasks each, runs about 3% over
hand-written SQLx.

**The derive's traits.** The derive implements `ViewDecoder` and `ViewEncoder` for each enabled database. They
are public as bounds for code that is generic over views. Their methods, and the `Node` and `RowWrite` types
those methods take, are hidden: they are an interface between the derive and the executor, and change with it.

## 11. Transactions and concurrency

- Every load takes a connection or a transaction. All queries of a plan run on it by default, so they see the
  caller's uncommitted writes and one snapshot.
- There's no global state. The registry is immutable and options are per call.

**Concurrent loads.** `Pooled::snapshot(&pool, n)` and `Pooled::read_committed(&pool, n)` are passed where a load
takes a connection (`.all(&mut pooled)`), so every terminal, count, check and registry accepts them.

- **Snapshots.** The first connection begins `REPEATABLE READ READ ONLY` and exports its snapshot with
  `pg_export_snapshot()`; the others import it. `snapshot` is only defined for PostgreSQL pools, so asking for
  one on MySQL or SQLite does not compile. The transactions are rolled back at the end, or when the load is
  dropped.
- **Scheduling.** The child queries of a level run together, each on a connection held for that query only, so
  a load needs no more than `n` connections and cannot deadlock on its own pool.
- **Graphs** run their queries one at a time (section 7.3).
- **Pipelining** on one connection is not done: SQLx 0.9 has no pipelining API.

**Streaming.** `Load::stream` reads the keys of every matching root with the filter, order and page, then loads
each batch of keys by the by-keys path and puts the batch's values back in the order of the keys. The stream
keeps one runner for its whole life, so a `Pooled::snapshot` snapshot spans every batch.

- **On one PostgreSQL connection** the keys query is a cursor,
  `DECLARE mabat_stream_keys NO SCROLL CURSOR WITH HOLD FOR …`, and each batch runs `FETCH FORWARD n`. `WITH HOLD`
  lets the cursor be declared outside a transaction as well as inside one, without the stream having to begin,
  commit or roll back anything: SQLx cannot run a rollback when a stream is dropped. A dropped stream leaves the
  cursor open, so it has a fixed name, and a stream first closes one left on its connection.
- **Elsewhere** the stream holds the key list: a `Pooled` cursor would need one connection for the whole stream,
  MySQL has cursors only in stored procedures, and SQLite has none.

**Tracing.** Every statement goes through a handful of `Backend` methods, which run it in a `mabat.statement`
span (database, SQL, rows, `elapsed_ms`). Each query has a `mabat.query` span named as overrides name it, and each
public operation a span of its own. All at `debug`; bound values are never recorded, as they may be personal data.

## 12. Errors

All errors are `mabat::Error`, using `thiserror`, and carry the view, path and SQL involved. Decoding, planning
and execution errors are variants (`Decode`, `Plan`, `Query`, …), not codes; codes belong to the diagnostics of
checks (section 9.3). Nothing is swallowed: lenient behaviors such as `#[view(lenient)]` are opt-in.

`Error`, `PlanError`, `Key` and `filter::Value` are `#[non_exhaustive]`, and `Backend` and `Conn` are sealed, so
that variants, kinds of key and databases can be added in minor versions.

## 13. GraphQL and dynamic shapes

Typed views are compiled in, while a GraphQL selection set is only known at runtime. Both go through the same
core:

```mermaid
flowchart LR
    A["#[derive(View)] type"] --> SH["Shape"]
    B["GraphQL selection set"] --> SE["Selection"]
    SH --> PL["Planner"]
    SE --> PL
    PL --> EX["Executor"] --> OUT["Typed value or serde_json::Value"]
```

- **Selections.** `mabat_core::Selection` is a tree of field names, built in code or parsed from GraphQL-like
  text. `QueryPlan::build_selected` plans only the selected columns and child queries, plus the key column. A
  view selected without fields loads its columns and embedded values, but not its collections and references,
  so every selection has a finite depth. Embedded structs and enums are loaded whole.
- **Recursion and graphs.** A selection disables cycle detection, recursion and graph handling below it: each
  selected level is a query, and references into a graph are loaded as values.
- **JSON.** The derive generates `decode_json` next to `decode`. A column is written with its Rust type's
  `Serialize`, chosen at compile time by autoref specialization, so views whose column types do not implement
  it still compile and only fail when such a column is loaded as JSON. Enums are objects with a `__typename`
  field, tuple fields are `_0`, `_1`, …
- **Overrides** apply to selected plans as to whole ones: queries are found by path, and decoding by alias
  ignores the columns a selection does not use.

**The schema is generated.** `mabat-graphql` builds an async-graphql dynamic schema from the shapes of the views
given as root fields and every view they reach. `#[derive(View)]` records the Rust type of each column
(`ValueType`, found from the name of the type) for the scalar types and the filters.

- **Types.** Views and embedded structs are objects, enums with data are unions of an object per variant with a
  `_variant` field, enums without data are GraphQL enums, and maps are lists of `{ key, value }`. Field names
  are the Rust names.
- **Resolution.** A root field turns its selection set, with fragments resolved, into a `Selection` and runs one
  JSON load; the field resolvers below read the JSON objects.
- **Arguments.** `where` filters the columns of the root view, `orderBy` sorts by them, and `limit` and `offset`
  page. Nested lists take the same arguments: `Load::nested` gives a to-many child query a filter after its
  keys condition, an order that replaces the collection's, and a page per parent with
  `ROW_NUMBER() OVER (PARTITION BY fk ORDER BY …)`. An override of the query is wrapped as a subquery. Arguments
  are keyed by the query's name, so the levels of a depth-limited recursive collection share them.

## 14. Writes

Writes save whole aggregates by view, with the same shape as reads. They never go through override SQL:
overrides are for reads.

- **The API** is `save`, `save_changes`, `save_all`, `delete`, `save_graph` and `save_graph_changes`, each in a
  transaction, or a savepoint in the caller's. Statements run when they are called: there is no session to
  flush.
- **The derive generates `ViewEncoder` and `EmbeddedEncoder`** next to the decoders: a `RowWrite` per row, with
  the rows of owned collections, the links of many-to-many collections and the rows of variant tables. Column
  types are written through `Encode`, JSON fields through `Serialize`, chosen by autoref specialization, so
  views whose types cannot be written still compile and only fail when saved.

**`save`.**

- A row is updated by key (`UPDATE … WHERE key = ?`), and upserted only if no row matched, as JPA's `merge`
  updates an existing entity and inserts a new one, but without its `SELECT`. A view of some of a table's
  columns therefore fails only when its row is new and the other columns need values.
- An owned collection selects the keys of its rows, deletes those that are gone with what they own (deepest
  first), then saves the others with the parent's key and, for ordered lists, their position.
- A many-to-many collection replaces its links. A to-one reference writes its foreign key only, joined or not.
- An enum in columns writes its tag as a literal, so any tag column type accepts it, its variant's columns,
  and NULL to the other variants'.

**`save_changes(&before, &mut after)`** builds the rows from a comparison generated by the derive: columns and
embedded values compared with `PartialEq`, to-one references by key, owned collections element by element,
matched by key, and links as lists of keys. Existing rows get `UPDATE … SET <changed>`, or no statement; new
elements are saved whole; removed ones are deleted with what they own, from `before`'s keys, with no `SELECT`.

**Optimistic locking.** A `#[view(version)]` field. A save runs
`UPDATE … SET …, version = version + 1 WHERE key = ? AND version = ?`, then if no row matched, inserts the row
unless one has the key. An update that matches no row is a conflict. The new versions are written back into the
value through a `Written` tree.

**Generated keys.** `#[view(generated)]` on the key field, an `Option` of an integer. A row whose key is `None`
is inserted without its key column, and the key is read back: `INSERT … RETURNING` on PostgreSQL and SQLite, the
statement's `LAST_INSERT_ID()` on MySQL. Its owned rows are then written with that key, and the keys go back into
the value. An element without a key is new, in `save` and `save_changes` alike. A value with a key is upserted
as before, so on PostgreSQL the column is `GENERATED BY DEFAULT AS IDENTITY`, not `GENERATED ALWAYS`.

**`save_all(&mut values, conn)`** writes many values as loads read them: statements per table and level of the
aggregate, not per row.

- The derive's rows keep owned copies of their bound values in batch mode, the `batch` argument of
  `ViewEncoder::write`, because SQLx cannot merge the arguments of separate statements. A type that cannot be
  cloned makes the value fall back to `save`'s path, in the same transaction.
- For each table, one `UPDATE` from a table of values updates the rows that exist and returns their keys; the
  others are inserted by one multi-row upsert. On PostgreSQL the table of values is cast to the column types,
  read once from `pg_attribute`, because `VALUES` types its columns on its own. MySQL cannot return keys, so
  there the rows that exist are found with `SELECT … FOR UPDATE` first.
- Then variant rows, owned collections and links, a level at a time. Generated keys are still inserted one by
  one: neither `RETURNING`'s order nor MySQL's auto-increment values tell which row got which key.

**Graphs.** `save_graph(&mut graph, conn)` saves every entity of a graph.

- **Order.** An entity depends on the entities its row references, on those whose collections write its foreign
  key, and on those its owned values reference. The strongly connected components of these dependencies
  (Tarjan) are saved in order, referenced ones first. Inside a cycle, the optional references between its
  entities are written NULL and set by an `UPDATE` once the cycle is saved; required references alone in a
  cycle are an error. This follows XOR.
- **Collections of references.** Through a link table, the entity's links are replaced. By a foreign key, the
  collection is the inverse of the elements' reference by that column if they have one (as JPA's `mappedBy`),
  and is checked to agree with it; otherwise it writes its elements' foreign key and position, and unlinks the
  rows that are no longer elements.
- **Changed entities.** `Graph` keeps a set of the entities `insert` added and `get_mut` handed out.
  `save_graph_changes` builds the rows of every entity, so that the checks of collections against references
  see the whole graph, then writes only the changed entities. `get_mut` counts as a change whether or not the
  entity changed, as comparing would need a copy of each entity.

## 15. Composite keys

A table whose key has several columns, such as `order_line (order_id, line_no)`, is a view like any other.

```rust
#[derive(View)]
#[view(table = "order_line", key = "order_id, line_no")]
struct OrderLine {
    order_id: i64,
    line_no: i32,
    quantity: i32,
    #[view(child(fk = "order_id, line_no"))]      // the child's columns, in the order of the key's
    allocations: Vec<Allocation>,
}

let line = mabat.load::<OrderLine>().by_key((7, 2)).one(&mut conn).await?;
```

**The key is an algebraic type at both ends.**

- **As a value** it is one more variant of the `Key` sum type: `Key::Composite`, holding the values of its
  columns. Everything that already worked on a `Key` works unchanged: grouping child rows by their parent, the
  identity map of shared values and graphs, and `$id` in graph JSON (`OrderLine:7/2`).
- **As a declaration** it is a product type. `View::Key` is the tuple of the types of the key fields,
  `(i64, i32)`, so `by_key((7, 2))` is typed as a key of one column is. A view can instead embed a struct of the
  key, `#[view(embed, key)] id: OrderLineId`, and `by_key` takes the struct. The struct converts into `Key` by
  an `impl From`, written by hand so that the order of its parts is stated, not inferred from field order.

**Shapes hold a list of columns as one string.** `ViewShape::key_column`, the `fk` of a collection or a
reference, and the `fk` and `target` of a link table hold one column name, or several separated by commas, as
the attributes are written; `mabat_core::columns` splits them. A list type would have been cleaner in the core,
but every shape is a `static` the derive generates, and the string keeps single-column views, their shapes and
their manifests exactly as they were. A foreign key names one column for each column of the key it references;
the planner refuses a count that differs (`PlanError::KeyColumns`).

**Aliases.** The columns of a composite key are selected one by one: under the aliases of their fields when each
has one (`order_id`, `line_no`, or `id.order_id` for a struct of the key), else as `$key.0`, `$key.1`. A parent
key is `$parent.0`, `$parent.1`, and a reference `$ref.<field>.0`, `$ref.<field>.1`. A key of one column keeps
its aliases, so existing override files are unchanged. In the loader, a key column of a node is a list of
positions, read into one `Key`.

**Batching by keys** is where the design had to choose, since `fk = ANY($1)` takes one array.

| Database | SQL | Why |
| --- | --- | --- |
| PostgreSQL | `a = ANY($1) AND b = ANY($2) AND (a, b) IN (SELECT * FROM unnest($1, $2))` | One array per key column: the statement is the same for any number of keys, and each array is a type SQLx already binds. The two `ANY` conditions are implied by the third, and are there for two reasons: they give the parameters their types when the checks prepare the statement without values, and they let an index on the leading columns be used |
| MySQL | `(a, b) IN ((?, ?), (?, ?), …)` | Row values, padded to a power of two and split as key lists are |
| SQLite | `(a, b) IN (VALUES (?, ?), (?, ?), …)` | SQLite compares a row value with a `VALUES` list, not with a list of rows |

An array of a composite type on PostgreSQL was rejected: it needs a type declared in the database per key
shape. Comparing each column with its own array alone would select the combinations of the parts: `(1, 2)` and
`(2, 1)` would also select `(1, 1)` and `(2, 2)`.

- A `KeyList` of composite keys is a list per key column: an array each on PostgreSQL, bound row by row
  elsewhere. Keys of different shapes in one load are `Error::MixedKeys`.
- Named parameters and filter values are numbered after the arrays, so `RootOptions::first_param` takes the
  number of key columns.
- An override takes the keys as rows: `(a, b) IN (:keys)` on MySQL and SQLite, and on PostgreSQL the arrays,
  with casts, since nothing else in its SQL may type them. The checks require a parameter per key column.

**Writes.** Upserts conflict on all key columns (`ON CONFLICT (a, b)`), updates and deletes match all of them,
and a reference writes each column of its foreign key, or NULL to each.

**A column the database generates.** Sequences and identity columns generate one value, so one column of a
composite key can be `generated`, as the `id` of `(tenant, id)`. The row carries the values of the other columns;
the insert returns the generated one, and the two make the key that the rows it owns are written with.

**Recursive queries.** The tree of a `WITH RECURSIVE` query carries a column per key column (`k0`, `k1`), and its
cycle guard holds each row as one value: `ROW(a, b)` in an array on PostgreSQL, and the columns joined by `/` in
the text path of MySQL and SQLite.

**Batches and graphs.** `save_all` updates rows from a table of values joined on every key column, and reads the
keys the update returns as rows. `save_graph` writes each column of a reference from its column of the referenced
entity's key.

**A column is written once.** The key of an element often contains its parent's, and a reference can share
columns with the key of its own row. Where a field and a foreign key hold the same column, the foreign key is
written after the fields and skips the column: the field's value is used.

**Not built:** two generated columns in one key, since an insert returns one generated value on MySQL; and a
foreign key of only some of the key's columns, which would not identify a row.

## 16. Crate layout

| Crate | Contents | Depends on |
| --- | --- | --- |
| `mabat-core` | Shapes, paths, the planner, the SQL renderer of reads and writes, filter trees, selections | none (no database) |
| `mabat-derive` | `#[derive(View)]`: generates the static shape, the columns, the decoders and the encoders | `syn`, `quote` |
| `mabat-sqlx` | The executor, the decoder runtime, `Graph`/`Ref`, errors, filter values, validation, overrides, shadow mode, writes, and a sealed `Backend` trait implemented for each database | `sqlx` 0.9 |
| `mabat-check` | The manifest of the views, override file parsing, reports, schema snapshots, checking views against a snapshot, and the build script entry point | `serde`, `toml` (no database) |
| `mabat-cli` | `mabat check`, `explain`, `scaffold` and `schema`, on a manifest written by the application | `mabat-sqlx` |
| `mabat-graphql` | A GraphQL schema generated from views | `async-graphql` |
| `mabat` | The facade that re-exports the above | all |

The derive macro generates shapes and the code that reads and writes fields. Planning and SQL live in
`mabat-core`, so they are unit-tested without macros or a database, and running them lives in `mabat-sqlx`.

`mabat::shape` and `mabat::query` expose the shapes and the plan for tools such as `mabat-graphql`. They follow
what the derive supports, so minor versions may add fields and variants to them.

## 17. Testing and benchmarks

- **Unit tests** in `mabat-core`: planning, SQL rendering, filters and selections.
- **Macro tests** with `trybuild` for compile errors, with snapshots for the compiler CI pins.
- **Integration tests** against a throwaway PostgreSQL cluster and MySQL server (`scripts/with-postgres.sh`,
  `scripts/with-mysql.sh`) or CI's services, and SQLite in memory.
- **End-to-end tests** (`mabat-e2e`) run against the Pagila and Chinook sample databases, comparing every load
  with SQL. They found two bugs the hand-written test schemas had missed: statements prepared by the checks
  were reused by loads with a parameter type PostgreSQL had inferred for the check, and SQLx's check for
  `text[]` panicked on a type the manifest passed it by name only.
- **Mutation-style checks** (`crates/mabat/tests/overrides.rs`): broken overrides generated from each test
  view's plan must fail validation.
- **The specification** is tested for consistency: every derive attribute and every `Error` variant is indexed
  (`crates/mabat/tests/mpa.rs`).
- **Benchmarks.** The `parity` example compares a load with hand-written SQLx. `benches/orm-comparison`
  measures the same load with Mabat, hand-written SQLx, SeaORM and diesel-async at 1, 100 and 10,000 roots; the
  results are in the performance guide.
- **Not built:** property tests.

## 18. History

The design was built in eight milestones, in this order: core reads; sum types; overrides; collections and
recursion; shared values and graphs; MySQL, SQLite and concurrent loads; GraphQL; writes. After them came
`save_changes`, generated keys, `save_graph` and `save_all`, the manifest and the `mabat` tool, schema snapshots,
streaming, recursive references, positional decoding and the MPA specification. The [changelog](../CHANGELOG.md)
has the releases.

What the original design proposed and was not built, with the reason:

| Proposed | Built instead | Why |
| --- | --- | --- |
| A `representation` attribute on the view | The field types choose (`Arc<T>`, `Ref<T>`) | A view can mix owned, shared and graph fields |
| A `json` strategy for enums | `#[view(json)]` on any field | It is not specific to enums |
| To-one references joined by default | `join` is opt-in | A join changes what an override selects (section 8.1) |
| Joining variant tables | A query per variant present | It never reads a table no row uses |
| A registry that owns a pool | `build(&mut conn)`; loads take a connection | Loads run in the caller's transaction |
| A file watcher for reloading | `Mabat::reload`, called by the application | No watcher or pool of Mabat's own |
| `.concurrency(..)` on a load | `Pooled`, passed as the connection | Every terminal and check accepts it |
| Pipelining on one connection | Not built | SQLx 0.9 has no pipelining API |
| Error codes for every error | `Error` variants; codes for check diagnostics | Variants are matched, diagnostics are read |
| SeaQuery for generated SQL | A small renderer in `mabat-core` | Mabat needs little SQL, and its own placeholders |
| `plan.write_mermaid` | `explain` | Text is enough to review a plan |
| `testcontainers`, `proptest` | Scripts for throwaway servers; end-to-end round trips | Faster to run locally |

## 19. Prior art

| Project | Relationship |
| --- | --- |
| XOR (Java) | Origin of the view and override concept, query splitting, ordering writes with SCC and topological sort |
| Blaze-Persistence Entity Views (Java) | Typed views over JPA; no runtime-swappable SQL |
| MyBatis (Java) | SQL kept outside the code with result maps; no checking against types, flat or manually nested |
| Diesel, SeaORM, SQLx (Rust) | Foundations and neighbors; Mabat builds on SQLx |
| Ecto / Elixir preloads | Batched child queries per association; inspiration for the planner |
| petgraph, slotmap (Rust) | Arena and typed-index patterns behind the graph representation |
| Haskell `lens` prisms | The optics vocabulary for sum types |

## 20. Risks and open questions

| Risk | Mitigation |
| --- | --- |
| Rust users expect compile-time SQL checks | Overrides are checked at startup and in CI; generated SQL is correct by construction; views are checked against a committed schema snapshot by a build script, so `cargo build` fails on drift |
| Overlap with SeaORM and Diesel | Mabat is an aggregate mapper that works alongside them for queries that are not aggregates, not a replacement |
| Complexity of the proc macro | A thin macro, logic in `mabat-core` and `mabat-sqlx`, `trybuild` tests |
| Sum-type strategies don't match legacy schemas | `json` fields and overrides as escape hatches; a tag value per variant |
| The planner picks a poor strategy | `explain`, `join` and `recursive` per field, and overrides |
| Types are classified by their names (`ValueType`, typed columns) | A wrong guess costs a GraphQL scalar type or the array form of a list, never correctness. A trait cannot replace it: the derive sees only tokens |

Open questions:

1. Should override files support per-environment variants (`TaskView.prod.toml`)? An application can already
   pass the directory of its environment to `overrides_dir`; variants would only help when environments share
   most of their files.
2. Should `Graph` support incremental loading, more of the graph into an existing `Graph`?
3. Should `json` fields accept a type parameter (`Event<P>`)? Embedded structs can be generic; JSON payloads
   cannot yet.
4. Should views read from sources other than SQL, such as borrowed (`&'a T`) views? SQLite in memory covers
   in-memory data; borrowed views would need lifetimes on views, which the derive refuses.
5. Should `GraphRequired` become a compile error? It needs trait bounds that are cyclic for recursive views.
