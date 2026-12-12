---
title: Declaring views
description: Every attribute of #[derive(View)] — tables, keys, columns, embedded values, references and collections.
---

A view is a Rust struct deriving `mabat::View`. It names its table, and each field is a column unless an attribute
makes it an embedded value, a reference or a collection ([MPA-CORE-1](../../spec/mpa/#mpa-core-1)).

```rust
use mabat::View;
use uuid::Uuid;

#[derive(View)]
#[view(table = "task")]                       // key = "id" by default
struct TaskView {
    id: Uuid,
    name: String,
    description: Option<String>,              // nullable: NULL is None
    #[view(column = "created")]
    created_at: chrono::DateTime<chrono::Utc>,
    #[view(json)]
    metadata: Option<Metadata>,               // any serde type, from a JSON or JSONB column
    #[view(embed(prefix = "addr_"))]
    address: Address,                         // columns addr_street, addr_city
    #[view(to_one(fk = "assignee_id"))]
    assignee: Option<PersonView>,             // a reference to another view
    #[view(child(fk = "parent_id", order_by = "position, name desc"))]
    children: Vec<SubtaskView>,               // a collection of another view
}

#[derive(View)]
#[view(embedded)]
struct Address {
    street: String,
    city: String,
}
```

## The view

| Attribute | Meaning | Rule |
| --- | --- | --- |
| `table = "t"` | The table the view is loaded from | [MPA-VIEW-1](../../spec/mpa/#mpa-view-1) |
| `key = "c"`, `key = "a, b"` | The key column, `id` by default, or the columns of a [composite key](#composite-keys) | [MPA-VIEW-2](../../spec/mpa/#mpa-view-2) |
| `filterable = "a, b"`, `filterable(a: T)` | Columns loads filter and order by, without a field for them | [MPA-VIEW-14](../../spec/mpa/#mpa-view-14) |
| `embedded` | A struct stored in the columns of the view that contains it | [MPA-VIEW-3](../../spec/mpa/#mpa-view-3) |
| `databases = "postgres, mysql"` | Limit the databases the view is generated for | [MPA-DB-2](../../spec/mpa/#mpa-db-2) |

The same table can have as many views as the use cases that read it: a list view with three columns and a detail
view with every relationship.

A table in another schema is named with it, `table = "sales.order"`, and quoted part by part.

`filterable` is for the columns a list filters or sorts by but does not show, such as a status or a creation
date. Declaring them makes them part of the view's contract: an [override](../overrides/) has to select them, so
a filter keeps working when a query is tuned ([Filters](../loading/#filters)).

```rust
#[derive(View)]
#[view(table = "task", filterable = "status, created_at")]
struct TaskRow {
    id: i64,
    name: String,
}
```

With the types of their values, `filterable(status: String, created_at: DateTime<Utc>)`, they are typed in
[`filter_by`](../loading/#typed-columns) as the columns of fields are.

An embedded struct may be generic over types, for values that recur with different types: each use is a shape of
its own ([MPA-VIEW-4](../../spec/mpa/#mpa-view-4)).

```rust
#[derive(View)]
#[view(embedded)]
struct Range<T> {
    start: T,
    end: T,
}

#[derive(View)]
#[view(table = "booking")]
struct Booking {
    id: i64,
    #[view(embed(prefix = "stay_"))]
    stay: Range<NaiveDate>,      // stay_start, stay_end
    #[view(embed(prefix = "guests_"))]
    guests: Range<i32>,          // guests_start, guests_end
}
```

A field typed by a parameter is a column or another embedded struct, and its type implements
`mabat::GenericColumn`: decoded and encoded by the database, `Serialize` for JSON (chrono needs its `serde` feature),
`Clone` and `PartialEq`. Views themselves are not generic: a table has fixed column types.

## Fields

- **Columns** are named like the field, unless `column` names them. `Option<T>` is nullable; a NULL in a
  non-`Option` field is a decode error that names the path ([MPA-VIEW-5](../../spec/mpa/#mpa-view-5)).
- **`json`** decodes a JSON column with `serde` ([MPA-VIEW-6](../../spec/mpa/#mpa-view-6)).
- **`embed`** holds an embedded struct or an [enum](../enums/), whose columns carry an optional prefix; embedded
  values nest and prefixes concatenate ([MPA-VIEW-7](../../spec/mpa/#mpa-view-7)).
- **`to_one(fk = "c")`** references another view through a foreign key of this table, held as `T`, `Box<T>`,
  `Arc<T>` or `Ref<T>`. `Option<T>` makes it optional; a required reference to a missing row is an error
  ([MPA-VIEW-8](../../spec/mpa/#mpa-view-8)). A reference to its own view, such as a parent, is
  [recursive](../collections/#chains-of-parents).
- **`to_one(fk = "c", join)`** selects the referenced row in this view's own query, with a `LEFT JOIN`, instead
  of a query of its own: one round trip less for each such reference, which is what counts when the database is
  on a network ([MPA-VIEW-15](../../spec/mpa/#mpa-view-15)). An override of the query selects the joined columns
  under the field's path, `owner.name`. The referenced view can join references of its own, which the same query
  joins (`owner.team.name`), and can have collections and other references, which load by queries below the
  joined row, named `owner.tasks`. Only a join that leads back to itself, such as an employee's manager, is
  refused: load that with [`depth`](../collections/#chains-of-parents).
- **`child(fk = "c")`** is a to-many collection, described in [Collections and recursion](../collections/).
- **`version`** marks an integer column for [optimistic locking](../writing/#optimistic-locking).

Invalid combinations are compile errors that name the attribute: a `child` without `fk`, `index` on a map,
`version` on a collection ([MPA-VIEW-11](../../spec/mpa/#mpa-view-11)). The complete list is on the
[attributes reference](../../reference/attributes/).

## Composite keys

A table whose key has several columns names them in order, and whatever references it names as many columns
([MPA-VIEW-16](../../spec/mpa/#mpa-view-16)):

```rust
#[derive(View)]
#[view(table = "order_line", key = "order_id, line_no")]
struct OrderLine {
    order_id: i64,
    line_no: i32,
    product: String,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Allocation>,
}

#[derive(View)]
#[view(table = "shipment")]
struct Shipment {
    id: i64,
    #[view(to_one(fk = "order_id, line_no"))]
    line: Option<OrderLine>,
}

let line = mabat.load::<OrderLine>().by_key((7, 2)).one(&mut conn).await?;
let lines = mabat.load::<OrderLine>().by_keys([(7, 1), (7, 2), (9, 1)]).all(&mut conn).await?;
```

- **The key is a tuple** of the types of the key fields, here `(i64, i32)`, so `by_key` is checked as a key of
  one column is. Keys are matched as rows: `(7, 1)` and `(9, 2)` never select `(7, 2)`.
- **Or a struct of its own.** Embed a struct that holds the key's columns and mark the field `key`; `by_key`
  then takes the struct. It converts into `mabat::Key` with one line, which also fixes the order of its parts:

  ```rust
  #[derive(View, Clone)]
  #[view(embedded)]
  struct OrderLineId { order_id: i64, line_no: i32 }

  impl From<OrderLineId> for mabat::Key {
      fn from(id: OrderLineId) -> Self { (id.order_id, id.line_no).into() }
  }

  #[derive(View)]
  #[view(table = "order_line", key = "order_id, line_no")]
  struct OrderLine {
      #[view(embed, key)]
      id: OrderLineId,
      product: String,
  }
  ```
- **Foreign keys** list one column for each column of the key they reference, in the key's order. A count that
  differs fails when the view is planned. A collection can still link by one column to a parent with a key of
  one column while its own key is composite: an order's lines by `order_id`.
- **Saving** works by all the columns of the key. An element whose own key contains its parent's, such as an
  allocation keyed by `(order_id, line_no, seq)`, has fields for those columns: give them the parent's values.
- **One generated column.** The database can generate one column of the key, such as the `id` of
  `key = "tenant, id"`: mark its field `#[view(generated)]`, an `Option`, and the application assigns the others
  ([MPA-WRITE-13](../../spec/mpa/#mpa-write-13)).
- **Everything else works as with one column:** recursive trees and chains, graphs, `save_all` and
  `save_graph`. Not supported: two generated columns in one key, and a foreign key of only some of the key's
  columns ([MPA-NOT-11](../../spec/mpa/#mpa-not-11)).

## How fields are read

Every query aliases its columns with the field's path — `name`, `address.city`, `children.notes` — and rows are
decoded by alias, never by position ([MPA-PLAN-2](../../spec/mpa/#mpa-plan-2),
[MPA-PLAN-3](../../spec/mpa/#mpa-plan-3)). That is what lets an [override](../overrides/) select columns in any
order, from any table, as long as it keeps the aliases.
