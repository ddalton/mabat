//! An application whose views are checked against its database schema by its build script,
//! with no database: see `build.rs`.
//!
//! - `mabat/views.json`, the manifest of the views, is written by `tests/files.rs`.
//! - `mabat/schema.json`, the snapshot of the schema, is written by `mabat schema` (here, from
//!   `mabat/schema.sql` by `tests/files.rs`, to keep the example self-contained).
//! - `build.rs` checks the one against the other, so a view that reads a column the schema does
//!   not have fails `cargo build`.

use mabat::{Mabat, View};

/// Lists filter by `archived`, which no field holds: it is declared `filterable`, so the build
/// checks that the column exists, and an override of the root query has to select it.
#[derive(View, Debug, Clone, PartialEq)]
#[view(table = "project", filterable(archived: bool))]
pub struct ProjectView {
    #[view(generated)]
    pub id: Option<i64>,
    pub name: String,
    pub description: Option<String>,
    /// Selected by the project's own query, with a join.
    #[view(to_one(fk = "owner_id", join))]
    pub owner: Option<PersonView>,
    #[view(child(fk = "project_id", order_by = "id"))]
    pub tasks: Vec<TaskView>,
}

#[derive(View, Debug, Clone, PartialEq)]
#[view(table = "person")]
pub struct PersonView {
    pub id: i64,
    pub name: String,
}

#[derive(View, Debug, Clone, PartialEq)]
#[view(table = "task")]
pub struct TaskView {
    pub id: i64,
    pub title: String,
    pub done: bool,
}

/// The registry of the application's views.
pub fn views() -> mabat::Builder<sqlx::Sqlite> {
    Mabat::builder().register::<ProjectView>().overrides_dir("mabat/overrides")
}
