//! The manifest of views: see [`mabat_check::manifest`]. The application writes it with
//! [`Builder::manifest`](crate::Builder::manifest), and [`check`] checks it against a database.

use std::path::PathBuf;

pub use mabat_check::manifest::*;
use mabat_core::sql::{self, Layout, Render, RootOptions};
use mabat_core::{INDEX_ALIAS, KEY_ALIAS, Link, MAP_KEY_ALIAS, PARENT_ALIAS, PlanError, QueryPlan, REF_ALIAS_PREFIX};
use sqlx::Database;

use crate::Error;
use crate::backend::{Backend, Conn};
use crate::check::{self, ViewEntry};
use crate::describe::{ColumnType, DescribeFn, Description, short_type_name};
use crate::registry::Overrides;
use crate::report::Report;

/// Check the override files of the directories against the views and the database, as
/// the application does at startup.
pub async fn check<C: Conn>(manifest: &Manifest, conn: &mut C, overrides: &[PathBuf]) -> Result<Report, Error> {
    if manifest.backend != C::Backend::NAME {
        return Err(Error::ManifestBackend { manifest: manifest.backend.clone(), connection: C::Backend::NAME });
    }
    let mut report = Report::default();
    let files = crate::overrides::read_override_files(overrides, &[], &mut report);
    let mut conn = conn.source().single().await?;
    check::check::<C::Backend>(&mut conn, manifest, files, &mut report).await.map_err(Error::Check)?;
    Ok(report)
}

/// The type of a column, as the manifest records it.
fn type_manifest(column: &ColumnType) -> TypeManifest {
    TypeManifest {
        rust: short_type_name(column.rust_type),
        sql: column.sql_type.clone(),
        accepts: column.accepts.clone(),
    }
}

/// Build the manifest of a view and its plan.
pub(crate) fn build<B: Backend>(view: &ViewEntry<B>) -> Result<(ViewManifest, QueryPlan), PlanError> {
    let plan = QueryPlan::build(view.shape)?;
    let mut queries = Vec::new();
    add_query::<B>(&mut queries, &plan, view.describe, None, None);
    Ok((ViewManifest { name: view.shape.name.to_string(), queries }, plan))
}

/// A to-one reference that a query joins: the prefix of the aliases of its columns, its plan
/// and the description of its view.
struct JoinedView<'a, B: Backend> {
    prefix: String,
    plan: &'a QueryPlan,
    description: Description<B>,
}

/// The references `plan` joins, and those the referenced views join themselves, which the
/// query of `plan` selects as well.
fn joined_views<'a, B: Backend>(
    plan: &'a QueryPlan,
    description: &Description<B>,
    prefix: &str,
    out: &mut Vec<JoinedView<'a, B>>,
) {
    for child in &plan.children {
        let mabat_core::ChildQuery::Joined(target) = &child.query else { continue };
        let Some((describe, _)) = description.child(child.field_index) else { continue };
        let mut joined = Description::<B>::default();
        describe(&mut joined);
        let prefix = format!("{prefix}{}.", plan.shape.fields[child.field_index].name);
        let at = out.len();
        out.push(JoinedView { prefix: prefix.clone(), plan: target, description: Description::default() });
        joined_views(target, &joined, &prefix, out);
        out[at].description = joined;
    }
}

fn add_query<B: Backend>(
    queries: &mut Vec<QueryManifest>,
    plan: &QueryPlan,
    describe: DescribeFn<B>,
    map_key: Option<&ColumnType>,
    parent: Option<(usize, Option<ParentJoin>)>,
) {
    let mut description = Description::<B>::default();
    describe(&mut description);

    let mut joined = Vec::new();
    joined_views(plan, &description, "", &mut joined);
    let mut columns: Vec<ColumnManifest> = plan
        .columns
        .iter()
        .map(|c| {
            let alias = c.alias.clone();
            // A column of a joined reference: a field of the referenced view, or its key
            let of_join = c.join.and_then(|j| {
                let prefix = plan.joins[j].alias_prefix.as_str();
                let view = joined.iter().find(|view| view.prefix == prefix)?;
                let column = alias.strip_prefix(prefix).and_then(|a| view.description.column_type(a));
                Some((view.plan.shape.table, column))
            });
            // The columns of a composite key are `$key.0`, `$key.1`, …, and of its parent's
            let system = [KEY_ALIAS, PARENT_ALIAS].into_iter().find(|system| {
                let part = alias.strip_prefix(system).and_then(|rest| rest.strip_prefix('.'));
                part.is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            });
            let (role, column) = match (system.unwrap_or(alias.as_str()), &of_join) {
                (_, Some((_, column))) => (Role::Field, *column),
                (KEY_ALIAS, _) => (Role::Key, None),
                (PARENT_ALIAS, _) => (Role::Parent, None),
                (INDEX_ALIAS, _) => (Role::Index, None),
                (MAP_KEY_ALIAS, _) => (Role::MapKey, map_key),
                (a, _) if a.starts_with(REF_ALIAS_PREFIX) => (Role::Reference, None),
                (a, _) => (Role::Field, description.column_type(a)),
            };
            ColumnManifest {
                alias,
                role,
                column: c.column.clone(),
                link_table: c.from_link,
                table: of_join.map(|(table, _)| table.to_string()).unwrap_or_default(),
                optional: column.is_some_and(|c| c.optional),
                r#type: column.map(type_manifest),
            }
        })
        .collect();
    for alias in &plan.computed {
        let column = description.column_type(alias);
        columns.push(ColumnManifest {
            alias: alias.clone(),
            role: Role::Computed,
            column: String::new(),
            link_table: false,
            table: String::new(),
            optional: column.is_some_and(|c| c.optional),
            r#type: column.map(type_manifest),
        });
    }
    for filter in plan.filter_only() {
        columns.push(ColumnManifest {
            alias: filter.alias.clone(),
            role: Role::Filter,
            column: filter.column.clone(),
            link_table: false,
            table: String::new(),
            optional: false,
            r#type: None,
        });
    }
    let link = match &plan.link {
        Link::Root => LinkManifest::Root,
        Link::Child { fk, through } => LinkManifest::Child {
            fk: fk.to_string(),
            through: through.map(|t| ThroughManifest { table: t.table.to_string(), target: t.target.to_string() }),
        },
        Link::ToOne { ref_alias } => LinkManifest::ToOne { ref_alias: ref_alias.clone() },
        Link::Variant { tag_alias, tag_value } => {
            LinkManifest::Variant { tag_alias: tag_alias.clone(), tag_value: tag_value.to_string() }
        }
    };
    queries.push(QueryManifest {
        name: plan.query_name().to_string(),
        view: plan.shape.name.to_string(),
        parent: parent.as_ref().map(|(index, _)| *index),
        parent_join: parent.and_then(|(_, join)| join),
        link,
        table: plan.shape.table.to_string(),
        key_column: plan.shape.key_column.to_string(),
        generated: description.generated_key,
        key_alias: plan.key_alias.clone(),
        sql: sql::render(
            plan,
            &RootOptions::default(),
            &Render::new(B::DIALECT).with_layout(Layout::Multiline).with_keys_token().with_filter_columns(),
        ),
        columns,
    });
    let index = queries.len() - 1;

    // Queries that are repeated for the levels of a recursive collection appear once
    add_children::<B>(queries, plan, &description, index, None);
    // The queries below the joined references: their parent rows are rows of this query
    for view in &joined {
        let join = ParentJoin {
            prefix: view.prefix.clone(),
            table: view.plan.shape.table.to_string(),
            key_column: view.plan.shape.key_column.to_string(),
            key_alias: format!("{}{}", view.prefix, view.plan.key_alias),
        };
        add_children::<B>(queries, view.plan, &view.description, index, Some(join));
    }
}

/// Add the queries of the child fields of `plan`, whose parent rows are rows of the query at
/// `index`: of the columns of a joined reference with `join`.
fn add_children<B: Backend>(
    queries: &mut Vec<QueryManifest>,
    plan: &QueryPlan,
    description: &Description<B>,
    index: usize,
    join: Option<ParentJoin>,
) {
    for child in &plan.children {
        let Some(child_plan) = child.plan() else { continue };
        let (describe, map_key) = match child.variant {
            None => description.child(child.field_index),
            Some(variant) => description.variant(child.field_index, variant).map(|describe| (describe, None)),
        }
        .expect("the description and the shape of a view have the same fields");
        add_query::<B>(queries, child_plan, describe, map_key, Some((index, join.clone())));
    }
}

/// The overrides of a view that passed the checks, by view name.
pub(crate) type CheckedOverrides = std::collections::HashMap<String, Overrides>;
