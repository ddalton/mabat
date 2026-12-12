//! Rendering a query plan as SQL, for PostgreSQL, MySQL and SQLite.
//!
//! The SQL is built from the plan, never by editing SQL text. Every identifier is quoted,
//! and every value is bound. On PostgreSQL, keys are bound as one array parameter
//! (`= ANY($1)`); on MySQL and SQLite, which have no array parameters, as a list of
//! parameters (`IN (?, ?, …)`).

use std::fmt::Write;

use crate::filter::{Filter, Params};
use crate::plan::{Link, QueryPlan};
use crate::shape::OrderBy;

/// Table alias of the entity selected by a query.
const TABLE_ALIAS: &str = "t0";

/// Table alias of the link table of a many-to-many collection.
const LINK_ALIAS: &str = "j";

/// Name and alias of the recursive CTE of a recursive collection.
const TREE: &str = "$tree";
const TREE_ALIAS: &str = "r";

/// Table alias of a child query whose rows are numbered per parent, for paging.
const RANKED_ALIAS: &str = "p";

/// Alias of the number of a child row among the rows of its parent, for paging.
pub const ROW_ALIAS: &str = "$row";

/// The SQL dialect of a database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Dialect {
    #[default]
    Postgres,
    MySql,
    Sqlite,
}

impl Dialect {
    /// Quote an identifier.
    pub fn quote(self, ident: &str) -> String {
        match self {
            Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
            Dialect::Postgres | Dialect::Sqlite => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// Quote the name of a table. A name qualified by its schema (or on MySQL its database),
    /// `sales.order`, is quoted part by part: `"sales"."order"`.
    pub fn quote_table(self, table: &str) -> String {
        table.split('.').map(|part| self.quote(part)).collect::<Vec<_>>().join(".")
    }

    /// Whether keys and lists are bound as one array parameter.
    pub fn binds_arrays(self) -> bool {
        self == Dialect::Postgres
    }

    /// The placeholder of parameter `n`, counted from 1. MySQL and SQLite bind parameters in
    /// the order of their placeholders.
    pub fn placeholder(self, n: usize) -> String {
        match self {
            Dialect::Postgres => format!("${n}"),
            Dialect::MySql | Dialect::Sqlite => "?".to_string(),
        }
    }

    /// `expr` is one of the keys: `expr = ANY($1)` with an array, or `expr IN (?, …)` with
    /// `count` parameters (at least one).
    pub fn keys_condition(self, expr: &str, count: usize) -> String {
        match self {
            Dialect::Postgres => format!("{expr} = ANY($1)"),
            Dialect::MySql | Dialect::Sqlite => format!("{expr} IN ({})", list(count.max(1))),
        }
    }

    /// The row of the columns `exprs` is one of the keys: [`Dialect::keys_condition`] for one
    /// column. For a composite key, on PostgreSQL an array per column, `$1`, `$2`, …, unnested
    /// into rows; each column is first compared with its array, which gives the parameters
    /// their types and lets an index on the first columns be used. On MySQL and SQLite, `count`
    /// rows of parameters.
    pub fn key_condition(self, exprs: &[String], count: usize) -> String {
        if let [expr] = exprs {
            return self.keys_condition(expr, count);
        }
        let row = format!("({})", exprs.join(", "));
        match self {
            Dialect::Postgres => {
                let each: Vec<String> =
                    exprs.iter().enumerate().map(|(i, expr)| format!("{expr} = ANY(${})", i + 1)).collect();
                format!("{} AND {row} IN ({})", each.join(" AND "), self.key_rows(exprs.len(), count))
            }
            Dialect::MySql | Dialect::Sqlite => format!("{row} IN ({})", self.key_rows(exprs.len(), count)),
        }
    }

    /// The keys as rows, for `(a, b) IN (…)`: what [`KEYS_TOKEN`] stands for with a key of
    /// `parts` columns (more than one).
    pub fn key_rows(self, parts: usize, count: usize) -> String {
        let rows = || vec![format!("({})", list(parts)); count.max(1)].join(", ");
        match self {
            Dialect::Postgres => {
                let arrays: Vec<String> = (1..=parts).map(|n| format!("${n}")).collect();
                format!("SELECT * FROM unnest({})", arrays.join(", "))
            }
            Dialect::MySql => rows(),
            Dialect::Sqlite => format!("VALUES {}", rows()),
        }
    }

    /// `expr` as text, for tag columns of any type, e.g. a PostgreSQL or MySQL enum.
    fn text(self, expr: &str) -> String {
        match self {
            Dialect::Postgres => format!("{expr}::text"),
            Dialect::MySql => format!("CAST({expr} AS CHAR)"),
            Dialect::Sqlite => format!("CAST({expr} AS TEXT)"),
        }
    }

    /// `OFFSET` without `LIMIT`, which MySQL and SQLite do not allow on their own.
    fn offset_only(self, offset: u64) -> String {
        match self {
            Dialect::Postgres => format!("OFFSET {offset}"),
            Dialect::MySql => format!("LIMIT 18446744073709551615 OFFSET {offset}"),
            Dialect::Sqlite => format!("LIMIT -1 OFFSET {offset}"),
        }
    }

    /// The path of keys of the anchor of a recursive CTE, its extension by the next key, and
    /// the condition that the next key is not on the path, which stops cycles.
    fn path(self, key: &str, path: &str) -> (String, String, String) {
        match self {
            Dialect::Postgres => (format!("ARRAY[{key}]"), format!("{path} || {key}"), format!("{key} <> ALL({path})")),
            Dialect::Sqlite => (
                format!("',' || {key} || ','"),
                format!("{path} || {key} || ','"),
                format!("instr({path}, ',' || {key} || ',') = 0"),
            ),
            Dialect::MySql => (
                format!("CAST(CONCAT(',', {key}, ',') AS CHAR(8000))"),
                format!("CONCAT({path}, {key}, ',')"),
                format!("LOCATE(CONCAT(',', {key}, ','), {path}) = 0"),
            ),
        }
    }
}

/// One expression, or the row of several: `(a, b)`.
fn row(exprs: &[String]) -> String {
    match exprs {
        [expr] => expr.clone(),
        _ => format!("({})", exprs.join(", ")),
    }
}

/// The columns of a key or a foreign key, as columns of `source`.
fn key_exprs(source: &str, columns: &str, dialect: Dialect) -> Vec<String> {
    crate::columns(columns).map(|column| format!("{source}.{}", dialect.quote(column))).collect()
}

/// The columns of the tree of a recursive query that hold a key: `k`, or `k0`, `k1`, … for a
/// composite key.
fn tree_columns(name: &str, parts: usize, dialect: Dialect) -> Vec<String> {
    if parts == 1 {
        vec![dialect.quote(name)]
    } else {
        (0..parts).map(|i| dialect.quote(&format!("{name}{i}"))).collect()
    }
}

/// Each of `left` equals the one of `right` at its position.
fn equal(left: &[String], right: &[String]) -> String {
    left.iter().zip(right).map(|(l, r)| format!("{l} = {r}")).collect::<Vec<_>>().join(" AND ")
}

/// `count` placeholders for MySQL and SQLite: `?, ?, ?`.
fn list(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// How to render a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Render {
    pub dialect: Dialect,
    pub layout: Layout,
    /// The number of keys bound: of the root query when it is loaded by keys, or the keys a
    /// child query is selected by. Only MySQL and SQLite need it, for their `IN` lists.
    pub keys: usize,
    /// On MySQL and SQLite, write the keys as the [`KEYS_TOKEN`] placeholder of override
    /// files, for scaffolding and the manifest.
    pub keys_token: bool,
    /// Also select the filterable columns that no field holds, as `$filter.<column>`: the SQL
    /// of the manifest, which an override is scaffolded from and has to select them. The
    /// query that runs leaves them out, as it filters by the columns of its table.
    pub filter_columns: bool,
    /// The number of columns of the keys, see [`QueryPlan::key_params`]. Rendering a plan
    /// sets it.
    pub key_parts: usize,
}

impl Render {
    pub const fn new(dialect: Dialect) -> Render {
        Render { dialect, layout: Layout::Line, keys: 1, keys_token: false, filter_columns: false, key_parts: 1 }
    }

    /// For the keys of a query of `plan`.
    fn of(self, plan: &QueryPlan) -> Render {
        Render { key_parts: plan.key_params(), ..self }
    }

    /// Write the keys as the [`KEYS_TOKEN`] placeholder on MySQL and SQLite.
    pub const fn with_keys_token(self) -> Render {
        Render { keys_token: true, ..self }
    }

    /// Also select the filterable columns, see [`Render::filter_columns`].
    pub const fn with_filter_columns(self) -> Render {
        Render { filter_columns: true, ..self }
    }

    /// The row of `exprs` is one of the keys, see [`Dialect::key_condition`].
    fn keys_condition(&self, exprs: &[String]) -> String {
        if self.keys_token && !self.dialect.binds_arrays() {
            format!("{} IN ({KEYS_TOKEN})", row(exprs))
        } else {
            self.dialect.key_condition(exprs, self.keys)
        }
    }

    pub const fn with_layout(self, layout: Layout) -> Render {
        Render { layout, ..self }
    }

    pub const fn with_keys(self, keys: usize) -> Render {
        Render { keys, ..self }
    }

    fn quote(&self, ident: &str) -> String {
        self.dialect.quote(ident)
    }
}

impl Default for Render {
    fn default() -> Self {
        Render::new(Dialect::Postgres)
    }
}

/// Options of a query: of the root query, or of a to-many child query.
///
/// For a child query, the filter applies to the rows of each parent, `order_by` replaces the
/// order of the collection, and `limit` and `offset` page the rows of each parent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootOptions {
    /// Restrict the root rows to the bound keys. Always set for a child query.
    pub by_keys: bool,
    /// Restrict the rows to the rows that match. Its values are bound after the keys and the
    /// named parameters.
    pub filter: Option<Filter>,
    /// The names of the parameters of the root query's own SQL (`:name`), in the order their
    /// values are bound: after the keys, before the filter's values.
    pub params: Vec<String>,
    /// The number of values of each list parameter slot of the filter (0 for other slots),
    /// for MySQL and SQLite, which bind each value of a list.
    pub filter_lists: Vec<usize>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

impl RootOptions {
    /// `true` if the rows are paged.
    pub fn paged(&self) -> bool {
        self.limit.is_some() || self.offset.is_some()
    }

    /// The condition on the number of a row among the rows of its parent, for paging.
    fn row_range(&self, row: &str) -> String {
        let offset = self.offset.unwrap_or(0);
        match self.limit {
            Some(limit) => format!("{row} > {offset} AND {row} <= {}", offset.saturating_add(limit)),
            None => format!("{row} > {offset}"),
        }
    }

    /// The placeholder number of the first named parameter on PostgreSQL: after the keys, an
    /// array for each of the `key_parts` columns of the key (`$2` after a key of one column),
    /// else `$1`.
    pub fn first_param(&self, key_parts: usize) -> usize {
        if self.by_keys { 1 + key_parts } else { 1 }
    }

    /// The placeholder number of the first filter value on PostgreSQL: after the keys and the
    /// named parameters.
    pub fn first_filter_param(&self, key_parts: usize) -> usize {
        self.first_param(key_parts) + self.params.len()
    }

    /// The WHERE clause of the root query, without `WHERE`, or `None` if there are no
    /// conditions. `key` is the key column reference.
    fn conditions<'a>(
        &'a self,
        render: &Render,
        key: &[String],
        filter_keys: bool,
        column: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<String>, &'a str> {
        let mut conditions = Vec::new();
        if filter_keys {
            conditions.push(render.keys_condition(key));
        }
        if let Some(filter) = &self.filter {
            let mut rendered = String::new();
            let first = self.first_filter_param(render.key_parts);
            let params = Params { dialect: render.dialect, first, lists: &self.filter_lists };
            filter.render(&mut rendered, column, &params)?;
            conditions.push(if conditions.is_empty() { rendered } else { format!("({rendered})") });
        }
        Ok((!conditions.is_empty()).then(|| conditions.join(" AND ")))
    }
}

/// Quote an identifier for PostgreSQL.
pub fn quote_ident(ident: &str) -> String {
    Dialect::Postgres.quote(ident)
}

/// How a statement is laid out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Layout {
    /// On one line, for running and logging.
    #[default]
    Line,
    /// One column per line and one clause per line, for reading and editing.
    Multiline,
}

/// Render the SELECT statement of a query in the plan for PostgreSQL.
///
/// A child or to-one query always filters on the keys bound as `$1`. The root query does
/// so only when [`RootOptions::by_keys`] is set.
pub fn select(plan: &QueryPlan, root: &RootOptions) -> String {
    render(plan, root, &Render::default())
}

/// Render the SELECT statement of a query in the plan for PostgreSQL with the given layout.
pub fn select_with(plan: &QueryPlan, root: &RootOptions, layout: Layout) -> String {
    render(plan, root, &Render::default().with_layout(layout))
}

/// Render the SELECT statement of a query in the plan.
pub fn render(plan: &QueryPlan, root: &RootOptions, render: &Render) -> String {
    let (column_separator, clause) = match render.layout {
        Layout::Line => (", ", " "),
        Layout::Multiline => (",\n       ", "\n"),
    };
    let render = &render.of(plan);
    let dialect = render.dialect;
    let q = |ident: &str| render.quote(ident);
    let table = dialect.quote_table(plan.shape.table);
    let keys = key_exprs(TABLE_ALIAS, plan.shape.key_column, dialect);
    let mut sql = String::new();
    if let Some(cte) = &plan.cte {
        // All levels of a recursive collection or chain of references: the keys of the rows,
        // then their columns, each row once even if it is reached from several keys. The path
        // of keys stops the recursion at cycles in the data.
        let tree = q(TREE);
        let (path, depth) = (q("path"), q("depth"));
        let (ks, ns) = (tree_columns("k", keys.len(), dialect), tree_columns("n", keys.len(), dialect));
        let in_tree = |names: &[String]| -> Vec<String> { names.iter().map(|n| format!("{TREE_ALIAS}.{n}")).collect() };
        // What the path holds for each row: its key, or the columns of a composite key as one value
        let element = match (&keys[..], dialect) {
            ([key], _) => key.clone(),
            (_, Dialect::Postgres) => format!("ROW({})", keys.join(", ")),
            (_, Dialect::Sqlite) => keys.join(" || '/' || "),
            (_, Dialect::MySql) => format!("CONCAT({})", keys.join(", '/', ")),
        };
        let (anchor_path, next_path, not_on_path) = dialect.path(&element, &format!("{TREE_ALIAS}.{path}"));
        let limit = cte.depth.map(|limit| format!(" AND {TREE_ALIAS}.{depth} < {limit}")).unwrap_or_default();
        let select_keys: Vec<String> = keys.iter().zip(&ks).map(|(key, k)| format!("{key} AS {k}")).collect();
        // A collection starts at the rows referencing the parent keys and goes on to the rows
        // referencing those; a chain of references starts at the rows with the keys and goes
        // on to the rows they reference, whose keys the tree carries as `n`
        let (anchor_keys, next, select_next, carry_next) = match (cte.follow, &plan.link) {
            (Some(follow), _) => {
                let follow = key_exprs(TABLE_ALIAS, follow, dialect);
                let select: Vec<String> = follow.iter().zip(&ns).map(|(f, n)| format!(", {f} AS {n}")).collect();
                let carry: Vec<String> = follow.iter().map(|f| format!(", {f}")).collect();
                (render.keys_condition(&keys), equal(&keys, &in_tree(&ns)), select.concat(), carry.concat())
            }
            (None, Link::Child { fk, .. }) => {
                let fk = key_exprs(TABLE_ALIAS, fk, dialect);
                (render.keys_condition(&fk), equal(&fk, &in_tree(&ks)), String::new(), String::new())
            }
            (None, _) => unreachable!("only collections and references are recursive"),
        };
        let _ = write!(
            sql,
            "WITH RECURSIVE {tree} AS ({clause}SELECT {}{select_next}, {anchor_path} AS {path}, \
             1 AS {depth} FROM {table} AS {TABLE_ALIAS} WHERE {anchor_keys}{clause}UNION ALL{clause}\
             SELECT {}{carry_next}, {next_path}, {TREE_ALIAS}.{depth} + 1 \
             FROM {table} AS {TABLE_ALIAS} JOIN {tree} AS {TREE_ALIAS} ON {next} \
             WHERE {not_on_path}{limit}{clause}){clause}",
            select_keys.join(", "),
            keys.join(", "),
        );
    }
    // The order of the rows, and for a child query its key column and whether it is paged
    let child = match &plan.link {
        Link::Child { fk, through } if plan.cte.is_none() => {
            let source = if through.is_some() { LINK_ALIAS } else { TABLE_ALIAS };
            Some(key_exprs(source, fk, dialect))
        }
        _ => None,
    };
    let order_by: &[OrderBy] = match &plan.link {
        Link::Root => &root.order_by,
        Link::Child { .. } if child.is_some() && !root.order_by.is_empty() => &root.order_by,
        Link::Child { .. } => &plan.order_by,
        Link::ToOne { .. } | Link::Variant { .. } => &[],
    };
    let mut terms: Vec<String> = order_by
        .iter()
        .map(|o| format!("{TABLE_ALIAS}.{}{}", q(o.column), if o.descending { " DESC" } else { "" }))
        .collect();
    // Child rows are ordered deterministically, ending with the key
    if !matches!(plan.link, Link::Root) {
        for (column, expr) in crate::columns(plan.shape.key_column).zip(&keys) {
            if !order_by.iter().any(|o| o.column == column) {
                terms.push(expr.clone());
            }
        }
    }
    let paged = child.is_some() && root.paged();

    sql.push_str("SELECT ");
    for (i, column) in plan.columns.iter().enumerate() {
        if i > 0 {
            sql.push_str(column_separator);
        }
        let source = match column.join {
            Some(join) => join_alias(join),
            None if column.from_link => LINK_ALIAS.to_string(),
            None => TABLE_ALIAS.to_string(),
        };
        let expr = format!("{source}.{}", q(&column.column));
        let expr = if column.as_text { dialect.text(&expr) } else { expr };
        let _ = write!(sql, "{expr} AS {}", q(&column.alias));
    }
    if render.filter_columns {
        for column in plan.filter_only() {
            let _ = write!(sql, "{column_separator}{TABLE_ALIAS}.{} AS {}", q(&column.column), q(&column.alias));
        }
    }
    if let (true, Some(fk)) = (paged, &child) {
        // The number of each row among the rows of its parent
        let _ = write!(
            sql,
            "{column_separator}ROW_NUMBER() OVER (PARTITION BY {} ORDER BY {}) AS {}",
            fk.join(", "),
            terms.join(", "),
            q(ROW_ALIAS)
        );
    }
    if plan.cte.is_some() {
        let ks = tree_columns("k", keys.len(), dialect);
        let _ = write!(
            sql,
            "{clause}FROM (SELECT DISTINCT {} FROM {tree}) AS {TREE_ALIAS} JOIN {table} AS {TABLE_ALIAS} ON {}",
            ks.join(", "),
            equal(&keys, &ks.iter().map(|k| format!("{TREE_ALIAS}.{k}")).collect::<Vec<_>>()),
            tree = q(TREE),
        );
    } else {
        let _ = write!(sql, "{clause}FROM {table} AS {TABLE_ALIAS}");
    }
    if let Link::Child { through: Some(through), .. } = &plan.link {
        let _ = write!(
            sql,
            " JOIN {} AS {LINK_ALIAS} ON {}",
            dialect.quote_table(through.table),
            equal(&key_exprs(LINK_ALIAS, through.target, dialect), &keys)
        );
    }
    // The rows of the to-one references the query selects itself; a reference to no row, or
    // to a row that is gone, selects NULLs
    for (i, join) in plan.joins.iter().enumerate() {
        let alias = join_alias(i);
        let from = join.from.map_or_else(|| TABLE_ALIAS.to_string(), join_alias);
        let _ = write!(
            sql,
            "{clause}LEFT JOIN {} AS {alias} ON {}",
            dialect.quote_table(join.table),
            equal(&key_exprs(&alias, join.key_column, dialect), &key_exprs(&from, join.fk, dialect))
        );
    }

    let column = |name: &str| Some(format!("{TABLE_ALIAS}.{}", q(name)));
    match &plan.link {
        Link::Root => {
            if let Ok(Some(conditions)) = root.conditions(render, &keys, root.by_keys, &column) {
                let _ = write!(sql, "{clause}WHERE {conditions}");
            }
        }
        _ if plan.cte.is_some() => {}
        Link::Child { .. } => {
            // The keys of the parents, and the filter of the collection
            let fk = child.as_deref().unwrap_or_default();
            if let Ok(Some(conditions)) = root.conditions(render, fk, true, &column) {
                let _ = write!(sql, "{clause}WHERE {conditions}");
            }
        }
        Link::ToOne { .. } | Link::Variant { .. } => {
            let condition = render.keys_condition(&keys);
            let _ = write!(sql, "{clause}WHERE {condition}");
        }
    }

    if paged {
        // The page of the rows of each parent, in order
        let row = format!("{RANKED_ALIAS}.{}", q(ROW_ALIAS));
        return format!(
            "SELECT * FROM ({sql}){clause}AS {RANKED_ALIAS} WHERE {}{clause}ORDER BY {row}",
            root.row_range(&row)
        );
    }
    if !terms.is_empty() {
        let _ = write!(sql, "{clause}ORDER BY {}", terms.join(", "));
    }
    if let Link::Root = plan.link {
        paging(&mut sql, clause, root, dialect);
    }

    sql
}

/// The alias of a joined table, by its index in [`QueryPlan::joins`]: `t1`, `t2`, … after the
/// query's own table, [`TABLE_ALIAS`].
fn join_alias(join: usize) -> String {
    format!("t{}", join + 1)
}

/// Append `LIMIT` and `OFFSET`.
fn paging(sql: &mut String, clause: &str, root: &RootOptions, dialect: Dialect) {
    match (root.limit, root.offset) {
        (Some(limit), offset) => {
            let _ = write!(sql, "{clause}LIMIT {limit}");
            if let Some(offset) = offset {
                let _ = write!(sql, "{clause}OFFSET {offset}");
            }
        }
        (None, Some(offset)) => {
            let _ = write!(sql, "{clause}{}", dialect.offset_only(offset));
        }
        (None, None) => {}
    }
}

/// Table alias of an override used as a subquery.
const OVERRIDE_ALIAS: &str = "o";

/// The placeholder of the keys in override SQL, on any database: `WHERE n.task_id IN (:keys)`
/// on MySQL and SQLite, where it becomes one placeholder per key, and
/// `WHERE n.task_id = ANY(:keys)` on PostgreSQL, where it becomes `$1`, the array of keys.
pub const KEYS_TOKEN: &str = ":keys";

/// Replace [`KEYS_TOKEN`] in override SQL: by `$1` on PostgreSQL, by `count` placeholders on
/// MySQL and SQLite. Only the token itself is replaced, not `::keys` or `:keys_x`, and
/// not in string literals or quoted identifiers.
pub fn expand_keys(sql: &str, dialect: Dialect, count: usize, key_parts: usize) -> String {
    let replacement = keys_replacement(dialect, count, key_parts);
    let mut out = String::with_capacity(sql.len());
    let mut quote = None;
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if matches!(c, '\'' | '"' | '`') => quote = Some(c),
            None if rest.starts_with(KEYS_TOKEN) => {
                let before = out.chars().next_back();
                let after = rest[KEYS_TOKEN.len()..].chars().next();
                let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
                if before != Some(':') && !word(after) {
                    out.push_str(&replacement);
                    rest = &rest[KEYS_TOKEN.len()..];
                    continue;
                }
            }
            None => {}
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// What [`KEYS_TOKEN`] becomes: `$1` or `count` placeholders for a key of one column, and the
/// keys as rows for a composite key, see [`Dialect::key_rows`].
fn keys_replacement(dialect: Dialect, count: usize, key_parts: usize) -> String {
    match (key_parts, dialect.binds_arrays()) {
        (0 | 1, true) => dialect.placeholder(1),
        (0 | 1, false) => list(count.max(1)),
        _ => dialect.key_rows(key_parts, count),
    }
}

/// A placeholder of SQL with named parameters, in the order of the text: see [`expand_params`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The keys, [`KEYS_TOKEN`].
    Keys,
    /// The named parameter with this index.
    Param(usize),
}

/// The `:name` tokens of SQL, outside literals, quoted identifiers and comments, and not a
/// `::` cast, each with its byte range.
fn param_tokens(sql: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let bytes = sql.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                i += 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 2;
            }
            b':' if bytes.get(i + 1) == Some(&b':') => i += 2,
            b':' if bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') => {
                let start = i;
                i += 1;
                while i < bytes.len() && word(bytes[i]) {
                    i += 1;
                }
                tokens.push((start..i, &sql[start + 1..i]));
            }
            _ => i += 1,
        }
    }
    tokens
}

/// Whether SQL takes the keys: [`KEYS_TOKEN`] outside literals and comments, or `$1`.
pub fn takes_keys(sql: &str) -> bool {
    param_tokens(sql).iter().any(|(_, name)| *name == "keys") || sql.contains("$1")
}

/// The names of the named parameters of SQL (`:name`), each once, in the order they first
/// appear; [`KEYS_TOKEN`] is not one.
pub fn param_names(sql: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, name) in param_tokens(sql) {
        if name != "keys" && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Replace the keys token and the named parameters `:name` of SQL with placeholders: the keys
/// as for [`expand_keys`], and the parameter `names[i]` as `$(first + i)` on PostgreSQL, `?`
/// elsewhere. Returns the SQL and its placeholders in the order of the text, which is the order
/// MySQL and SQLite bind them in. A parameter that is not in `names` is the error.
pub fn expand_params(
    sql: &str,
    dialect: Dialect,
    keys: usize,
    key_parts: usize,
    names: &[String],
    first: usize,
) -> Result<(String, Vec<Slot>), String> {
    let keys_replacement = keys_replacement(dialect, keys, key_parts);
    let mut out = String::with_capacity(sql.len());
    let mut slots = Vec::new();
    let mut last = 0;
    for (range, name) in param_tokens(sql) {
        out.push_str(&sql[last..range.start]);
        if name == "keys" {
            out.push_str(&keys_replacement);
            slots.push(Slot::Keys);
        } else {
            let index = names.iter().position(|n| n == name).ok_or_else(|| name.to_string())?;
            out.push_str(&dialect.placeholder(first + index));
            slots.push(Slot::Param(index));
        }
        last = range.end;
    }
    out.push_str(&sql[last..]);
    Ok((out, slots))
}

/// Apply the root options to the SQL of an override of the root query.
///
/// The override becomes a subquery, so ordering and filters refer to its column aliases:
/// each column of [`RootOptions::order_by`] and [`RootOptions::filter`] is mapped to the
/// alias it is selected as. With `filter_keys`, the rows are restricted to the bound keys;
/// this is for an override that does not take the keys as a parameter itself. When there is
/// nothing to apply, the override is returned as is.
///
/// Returns a column that the plan does not select as the error.
pub fn wrap_root<'a>(
    sql: &str,
    plan: &QueryPlan,
    root: &'a RootOptions,
    filter_keys: bool,
    render: &Render,
) -> Result<String, &'a str> {
    let sql = trim_statement(sql);
    if !filter_keys
        && root.filter.is_none()
        && root.order_by.is_empty()
        && root.limit.is_none()
        && root.offset.is_none()
    {
        return Ok(sql.to_string());
    }

    let render = &render.of(plan);
    let mut wrapped = format!("SELECT * FROM ({sql}\n) AS {OVERRIDE_ALIAS}");
    let column = |name: &str| override_column(plan, name, render.dialect);
    let key = override_key(plan, render.dialect);
    if let Some(conditions) = root.conditions(render, &key, filter_keys, &column)? {
        let _ = write!(wrapped, " WHERE {conditions}");
    }
    let mut terms = Vec::new();
    for order in &root.order_by {
        let column = column(order.column).ok_or(order.column)?;
        terms.push(format!("{column}{}", if order.descending { " DESC" } else { "" }));
    }
    if !terms.is_empty() {
        let _ = write!(wrapped, " ORDER BY {}", terms.join(", "));
    }
    paging(&mut wrapped, " ", root, render.dialect);
    Ok(wrapped)
}

/// Apply the options of a to-many child query to its override, used as a subquery: the
/// filter, the order and the page of the rows of each parent. Columns are referred to by the
/// alias they are selected as. The override is returned as is without options.
///
/// Returns a column that cannot be referred to as the error.
pub fn wrap_child<'a>(
    sql: &str,
    plan: &QueryPlan,
    options: &'a RootOptions,
    render: &Render,
) -> Result<String, &'a str> {
    let sql = trim_statement(sql);
    if options.filter.is_none() && options.order_by.is_empty() && !options.paged() {
        return Ok(sql.to_string());
    }
    let column = |name: &str| override_column(plan, name, render.dialect);
    let mut terms = Vec::new();
    let order_by = if options.order_by.is_empty() { &plan.order_by } else { &options.order_by };
    for order in order_by {
        let column = column(order.column).ok_or(order.column)?;
        terms.push(format!("{column}{}", if order.descending { " DESC" } else { "" }));
    }
    terms.extend(override_key(plan, render.dialect));
    let parent: Vec<String> = crate::part_aliases(crate::PARENT_ALIAS, plan.key_params())
        .iter()
        .map(|alias| format!("{OVERRIDE_ALIAS}.{}", render.quote(alias)))
        .collect();
    let parent = parent.join(", ");

    let mut wrapped = String::from("SELECT *");
    if options.paged() {
        let _ = write!(
            wrapped,
            ", ROW_NUMBER() OVER (PARTITION BY {parent} ORDER BY {}) AS {}",
            terms.join(", "),
            render.quote(ROW_ALIAS)
        );
    }
    let _ = write!(wrapped, " FROM ({sql}\n) AS {OVERRIDE_ALIAS}");
    // The keys are in the override; only the filter is added
    let render = &render.of(plan);
    if let Some(conditions) = options.conditions(render, &[], false, &column)? {
        let _ = write!(wrapped, " WHERE {conditions}");
    }
    if options.paged() {
        let row = format!("{RANKED_ALIAS}.{}", render.quote(ROW_ALIAS));
        return Ok(format!(
            "SELECT * FROM ({wrapped}) AS {RANKED_ALIAS} WHERE {} ORDER BY {row}",
            options.row_range(&row)
        ));
    }
    let _ = write!(wrapped, " ORDER BY {}", terms.join(", "));
    Ok(wrapped)
}

/// Count the rows of the root query that match the keys and the filter. Ordering and
/// paging are ignored. With `override_sql`, the override is counted as a subquery, and
/// `filter_keys` says whether the keys are applied to it, as in [`wrap_root`].
///
/// Returns a column that cannot be referred to as the error.
pub fn count<'a>(
    plan: &QueryPlan,
    root: &'a RootOptions,
    override_sql: Option<(&str, bool)>,
    render: &Render,
) -> Result<String, &'a str> {
    let render = &render.of(plan);
    match override_sql {
        None => {
            let mut sql =
                format!("SELECT count(*) FROM {} AS {TABLE_ALIAS}", render.dialect.quote_table(plan.shape.table));
            let key = key_exprs(TABLE_ALIAS, plan.shape.key_column, render.dialect);
            let column = |name: &str| Some(format!("{TABLE_ALIAS}.{}", render.quote(name)));
            if let Some(conditions) = root.conditions(render, &key, root.by_keys, &column)? {
                let _ = write!(sql, " WHERE {conditions}");
            }
            Ok(sql)
        }
        Some((override_sql, filter_keys)) => {
            let mut sql = format!("SELECT count(*) FROM ({}\n) AS {OVERRIDE_ALIAS}", trim_statement(override_sql));
            let key = override_key(plan, render.dialect);
            let column = |name: &str| override_column(plan, name, render.dialect);
            if let Some(conditions) = root.conditions(render, &key, filter_keys, &column)? {
                let _ = write!(sql, " WHERE {conditions}");
            }
            Ok(sql)
        }
    }
}

/// The keys of the rows of the root query, in its order: the keys and the filter, the order
/// and the page, selecting only the key, as the view's key alias. A stream reads them first,
/// then loads the rows a batch of keys at a time. With `override_sql`, the override is a
/// subquery, and `filter_keys` says whether the keys are applied to it, as in [`wrap_root`].
///
/// Returns a column that cannot be referred to as the error.
pub fn keys<'a>(
    plan: &QueryPlan,
    root: &'a RootOptions,
    override_sql: Option<(&str, bool)>,
    render: &Render,
) -> Result<String, &'a str> {
    let render = &render.of(plan);
    let (mut sql, key, source): (String, Vec<String>, &str) = match override_sql {
        None => {
            let key = key_exprs(TABLE_ALIAS, plan.shape.key_column, render.dialect);
            let selected: Vec<String> = key
                .iter()
                .zip(plan.key_aliases())
                .map(|(key, alias)| format!("{key} AS {}", render.quote(alias)))
                .collect();
            let sql = format!(
                "SELECT {} FROM {} AS {TABLE_ALIAS}",
                selected.join(", "),
                render.dialect.quote_table(plan.shape.table)
            );
            (sql, key, TABLE_ALIAS)
        }
        Some((override_sql, _)) => {
            let key = override_key(plan, render.dialect);
            let sql =
                format!("SELECT {} FROM ({}\n) AS {OVERRIDE_ALIAS}", key.join(", "), trim_statement(override_sql));
            (sql, key, OVERRIDE_ALIAS)
        }
    };
    let filter_keys = override_sql.map_or(root.by_keys, |(_, filter_keys)| filter_keys);
    let column = |name: &str| match override_sql {
        None => Some(format!("{source}.{}", render.quote(name))),
        Some(_) => override_column(plan, name, render.dialect),
    };
    if let Some(conditions) = root.conditions(render, &key, filter_keys, &column)? {
        let _ = write!(sql, " WHERE {conditions}");
    }
    let mut terms = Vec::new();
    for order in &root.order_by {
        let column = column(order.column).ok_or(order.column)?;
        terms.push(format!("{column}{}", if order.descending { " DESC" } else { "" }));
    }
    if !terms.is_empty() {
        let _ = write!(sql, " ORDER BY {}", terms.join(", "));
    }
    paging(&mut sql, " ", root, render.dialect);
    Ok(sql)
}

/// The reference to a column of the view's table in an override used as a subquery: the
/// alias it is selected as. A computed field is selected by its name.
fn override_column(plan: &QueryPlan, column: &str, dialect: Dialect) -> Option<String> {
    let alias = plan.filter_alias(column)?;
    Some(format!("{OVERRIDE_ALIAS}.{}", dialect.quote(alias)))
}

/// The columns of the key in an override used as a subquery: the aliases they are selected as.
fn override_key(plan: &QueryPlan, dialect: Dialect) -> Vec<String> {
    plan.key_aliases().map(|alias| format!("{OVERRIDE_ALIAS}.{}", dialect.quote(alias))).collect()
}

fn trim_statement(sql: &str) -> &str {
    sql.trim_end().trim_end_matches(';').trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::{Child, Field, FieldKind, ValueType, ViewShape};

    static ITEM_FIELDS: [Field; 1] =
        [Field { name: "label", kind: FieldKind::Column { column: "my \"label\"", ty: ValueType::TEXT } }];
    static ITEM: ViewShape = ViewShape::new("Item", "item", "id", &ITEM_FIELDS);

    static ORDER: [OrderBy; 1] = [OrderBy::asc("position")];
    static LIST_FIELDS: [Field; 1] = [Field {
        name: "items",
        kind: FieldKind::Child(Child { order_by: &ORDER, ..Child::new("list_id", || &ITEM) }),
    }];
    static LIST: ViewShape = ViewShape::new("List", "list", "id", &LIST_FIELDS);

    #[test]
    fn keys_of_the_root_query() {
        let plan = QueryPlan::build(&LIST).unwrap();
        let root = RootOptions {
            order_by: vec![OrderBy::desc("name")],
            limit: Some(10),
            offset: Some(20),
            ..RootOptions::default()
        };
        assert_eq!(
            keys(&plan, &root, None, &Render::default()).unwrap(),
            "SELECT t0.\"id\" AS \"$key\" FROM \"list\" AS t0 ORDER BY t0.\"name\" DESC LIMIT 10 OFFSET 20"
        );
        let by_keys = RootOptions { by_keys: true, ..RootOptions::default() };
        assert_eq!(
            keys(&plan, &by_keys, Some(("SELECT id AS \"$key\" FROM list;", true)), &Render::default()).unwrap(),
            "SELECT o.\"$key\" FROM (SELECT id AS \"$key\" FROM list\n) AS o WHERE o.\"$key\" = ANY($1)"
        );
        assert_eq!(keys(&plan, &root, Some(("SELECT 1", false)), &Render::default()), Err("name"));
    }

    static LINE_FIELDS: [Field; 3] = [
        Field { name: "order_id", kind: FieldKind::Column { column: "order_id", ty: ValueType::TEXT } },
        Field { name: "line_no", kind: FieldKind::Column { column: "line_no", ty: ValueType::TEXT } },
        Field { name: "parts", kind: FieldKind::Child(Child::new("order_id, line_no", || &PART)) },
    ];
    static LINE: ViewShape = ViewShape::new("Line", "order_line", "order_id, line_no", &LINE_FIELDS);
    static PART: ViewShape = ViewShape::new("Part", "part", "order_id, line_no, seq", &[]);

    #[test]
    fn composite_keys() {
        let plan = QueryPlan::build(&LINE).unwrap();
        assert_eq!(plan.key_alias, "order_id, line_no");
        let by_keys = RootOptions { by_keys: true, ..RootOptions::default() };
        // PostgreSQL: an array for each column of the key, unnested into rows
        assert_eq!(
            select(&plan, &by_keys),
            "SELECT t0.\"order_id\" AS \"order_id\", t0.\"line_no\" AS \"line_no\" FROM \"order_line\" AS t0 \
             WHERE t0.\"order_id\" = ANY($1) AND t0.\"line_no\" = ANY($2) AND (t0.\"order_id\", t0.\"line_no\") \
             IN (SELECT * FROM unnest($1, $2))"
        );
        // The values of a filter come after the arrays
        let filter = Filter::Compare { column: "line_no".into(), op: crate::filter::CompareOp::Gt, param: 0 };
        let filtered = RootOptions { by_keys: true, filter: Some(filter), ..RootOptions::default() };
        assert!(select(&plan, &filtered).ends_with("unnest($1, $2)) AND (t0.\"line_no\" > $3)"));

        // A collection by the key of its parent: the columns of the foreign key as `$parent.n`,
        // its own key as `$key.n`, ordered by its key
        let parts = plan.children[0].plan().unwrap();
        let aliases: Vec<&str> = parts.columns.iter().map(|c| c.alias.as_str()).collect();
        assert_eq!(aliases, ["$key.0", "$key.1", "$key.2", "$parent.0", "$parent.1"]);
        assert_eq!(parts.key_params(), 2);
        let mysql = render(parts, &by_keys, &Render::new(Dialect::MySql).with_keys(2));
        assert!(
            mysql.ends_with(
                "WHERE (t0.`order_id`, t0.`line_no`) IN ((?, ?), (?, ?)) ORDER BY t0.`order_id`, t0.`line_no`, t0.`seq`"
            ),
            "{mysql}"
        );
        let sqlite = render(parts, &by_keys, &Render::new(Dialect::Sqlite).with_keys(1));
        assert!(sqlite.contains("WHERE (t0.\"order_id\", t0.\"line_no\") IN (VALUES (?, ?)) ORDER BY"), "{sqlite}");
        let token = render(parts, &by_keys, &Render::new(Dialect::Sqlite).with_keys_token());
        assert!(token.contains("WHERE (t0.\"order_id\", t0.\"line_no\") IN (:keys) ORDER BY"), "{token}");

        // What `:keys` stands for in an override, and the keys of an override used as a subquery
        assert_eq!(expand_keys("(a, b) IN (:keys)", Dialect::MySql, 2, 2), "(a, b) IN ((?, ?), (?, ?))");
        assert_eq!(expand_keys("(a, b) IN (:keys)", Dialect::Sqlite, 1, 2), "(a, b) IN (VALUES (?, ?))");
        assert_eq!(
            expand_keys("(a, b) IN (:keys)", Dialect::Postgres, 5, 2),
            "(a, b) IN (SELECT * FROM unnest($1, $2))"
        );
        let wrapped = wrap_root("SELECT 1", &plan, &by_keys, true, &Render::default()).unwrap();
        assert!(
            wrapped.contains(
                "o.\"order_id\" = ANY($1) AND o.\"line_no\" = ANY($2) AND (o.\"order_id\", o.\"line_no\") IN"
            )
        );
        assert_eq!(
            keys(&plan, &RootOptions::default(), None, &Render::default()).unwrap(),
            "SELECT t0.\"order_id\" AS \"order_id\", t0.\"line_no\" AS \"line_no\" FROM \"order_line\" AS t0"
        );
    }

    #[test]
    fn foreign_keys_have_a_column_per_key_column() {
        static FIELDS: [Field; 1] = [Field { name: "parts", kind: FieldKind::Child(Child::new("order_id", || &PART)) }];
        static WRONG: ViewShape = ViewShape::new("Wrong", "order_line", "order_id, line_no", &FIELDS);
        let error = QueryPlan::build(&WRONG).unwrap_err().to_string();
        assert!(
            error.contains("`order_id` names 1 column(s), but the key of Wrong, `order_id, line_no`, has 2"),
            "{error}"
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("name"), "\"name\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn root_select() {
        let plan = QueryPlan::build(&ITEM).unwrap();
        assert_eq!(
            select(&plan, &RootOptions::default()),
            "SELECT t0.\"id\" AS \"$key\", t0.\"my \"\"label\"\"\" AS \"label\" FROM \"item\" AS t0"
        );
    }

    #[test]
    fn root_by_keys_with_paging() {
        let plan = QueryPlan::build(&ITEM).unwrap();
        let options = RootOptions {
            by_keys: true,
            order_by: vec![OrderBy::desc("id")],
            limit: Some(10),
            offset: Some(20),
            ..RootOptions::default()
        };
        assert_eq!(
            select(&plan, &options),
            "SELECT t0.\"id\" AS \"$key\", t0.\"my \"\"label\"\"\" AS \"label\" FROM \"item\" AS t0 \
             WHERE t0.\"id\" = ANY($1) ORDER BY t0.\"id\" DESC LIMIT 10 OFFSET 20"
        );
    }

    #[test]
    fn multiline_layout() {
        let plan = QueryPlan::build(&LIST).unwrap();
        assert_eq!(
            select_with(plan.children[0].plan().unwrap(), &RootOptions::default(), Layout::Multiline),
            "SELECT t0.\"id\" AS \"$key\",\n       t0.\"list_id\" AS \"$parent\",\n       \
             t0.\"my \"\"label\"\"\" AS \"label\"\nFROM \"item\" AS t0\nWHERE t0.\"list_id\" = ANY($1)\n\
             ORDER BY t0.\"position\", t0.\"id\""
        );
    }

    #[test]
    fn wrapped_root_override() {
        let plan = QueryPlan::build(&ITEM).unwrap();
        let sql = "SELECT id AS \"$key\", label AS \"label\" FROM item;\n";
        assert_eq!(
            wrap_root(sql, &plan, &RootOptions::default(), false, &Render::default()),
            Ok(sql.trim_end().trim_end_matches(';').into())
        );

        let options = RootOptions {
            by_keys: true,
            order_by: vec![OrderBy::desc("my \"label\"")],
            limit: Some(5),
            ..RootOptions::default()
        };
        assert_eq!(
            wrap_root(sql, &plan, &options, true, &Render::default()),
            Ok("SELECT * FROM (SELECT id AS \"$key\", label AS \"label\" FROM item\n) AS o \
                WHERE o.\"$key\" = ANY($1) ORDER BY o.\"label\" DESC LIMIT 5"
                .into())
        );

        let options = RootOptions { order_by: vec![OrderBy::asc("nope")], ..RootOptions::default() };
        assert_eq!(wrap_root(sql, &plan, &options, false, &Render::default()), Err("nope"));
    }

    #[test]
    fn root_filters() {
        use crate::filter::{CompareOp, Filter};
        let plan = QueryPlan::build(&ITEM).unwrap();
        let filter = Filter::Or(vec![
            Filter::Compare { column: "my \"label\"".into(), op: CompareOp::Eq, param: 0 },
            Filter::Null { column: "id".into(), negated: false },
        ]);
        let options = RootOptions { by_keys: true, filter: Some(filter.clone()), ..RootOptions::default() };
        assert_eq!(
            select(&plan, &options),
            "SELECT t0.\"id\" AS \"$key\", t0.\"my \"\"label\"\"\" AS \"label\" FROM \"item\" AS t0 \
             WHERE t0.\"id\" = ANY($1) AND ((t0.\"my \"\"label\"\"\" = $2) OR (t0.\"id\" IS NULL))"
        );
        assert_eq!(
            count(&plan, &options, None, &Render::default()),
            Ok("SELECT count(*) FROM \"item\" AS t0 \
                WHERE t0.\"id\" = ANY($1) AND ((t0.\"my \"\"label\"\"\" = $2) OR (t0.\"id\" IS NULL))"
                .into())
        );

        // Without keys, the filter values start at $1; in an override, columns are aliases
        let options = RootOptions { filter: Some(filter), ..RootOptions::default() };
        assert_eq!(
            wrap_root("SELECT 1;", &plan, &options, false, &Render::default()),
            Ok("SELECT * FROM (SELECT 1\n) AS o WHERE (o.\"label\" = $1) OR (o.\"$key\" IS NULL)".into())
        );
        assert_eq!(
            count(&plan, &options, Some(("SELECT 1", false)), &Render::default()),
            Ok("SELECT count(*) FROM (SELECT 1\n) AS o WHERE (o.\"label\" = $1) OR (o.\"$key\" IS NULL)".into())
        );

        let options = RootOptions {
            filter: Some(Filter::Null { column: "nope".into(), negated: false }),
            ..RootOptions::default()
        };
        assert_eq!(wrap_root("SELECT 1", &plan, &options, false, &Render::default()), Err("nope"));
    }

    #[test]
    fn child_select() {
        let plan = QueryPlan::build(&LIST).unwrap();
        let child = plan.children[0].plan().unwrap();
        assert_eq!(
            select(child, &RootOptions::default()),
            "SELECT t0.\"id\" AS \"$key\", t0.\"list_id\" AS \"$parent\", t0.\"my \"\"label\"\"\" AS \"label\" \
             FROM \"item\" AS t0 WHERE t0.\"list_id\" = ANY($1) ORDER BY t0.\"position\", t0.\"id\""
        );
    }

    #[test]
    fn child_options_filter_order_and_page_each_parent() {
        use crate::filter::{CompareOp, Filter};
        let plan = QueryPlan::build(&LIST).unwrap();
        let child = plan.children[0].plan().unwrap();
        let filter = Filter::Compare { column: "my \"label\"".into(), op: CompareOp::Ne, param: 0 };
        let options = RootOptions {
            by_keys: true,
            filter: Some(filter),
            order_by: vec![OrderBy::desc("my \"label\"")],
            limit: Some(2),
            offset: Some(1),
            ..RootOptions::default()
        };
        assert_eq!(
            select(child, &options),
            "SELECT * FROM (SELECT t0.\"id\" AS \"$key\", t0.\"list_id\" AS \"$parent\", \
             t0.\"my \"\"label\"\"\" AS \"label\", ROW_NUMBER() OVER (PARTITION BY t0.\"list_id\" \
             ORDER BY t0.\"my \"\"label\"\"\" DESC, t0.\"id\") AS \"$row\" FROM \"item\" AS t0 \
             WHERE t0.\"list_id\" = ANY($1) AND (t0.\"my \"\"label\"\"\" <> $2)) AS p \
             WHERE p.\"$row\" > 1 AND p.\"$row\" <= 3 ORDER BY p.\"$row\""
        );

        // Without paging: the filter and the order only
        let options = RootOptions { limit: None, offset: None, ..options };
        let sql = render(child, &options, &Render::new(Dialect::Sqlite).with_keys(2));
        assert_eq!(
            sql,
            "SELECT t0.\"id\" AS \"$key\", t0.\"list_id\" AS \"$parent\", t0.\"my \"\"label\"\"\" AS \"label\" \
             FROM \"item\" AS t0 WHERE t0.\"list_id\" IN (?, ?) AND (t0.\"my \"\"label\"\"\" <> ?) \
             ORDER BY t0.\"my \"\"label\"\"\" DESC, t0.\"id\""
        );
    }
    #[test]
    fn child_options_wrap_overrides() {
        use crate::filter::{CompareOp, Filter};
        let plan = QueryPlan::build(&LIST).unwrap();
        let child = plan.children[0].plan().unwrap();
        let sql = "SELECT i.id AS \"$key\", i.list_id AS \"$parent\", i.\"my \"\"label\"\"\" AS \"label\" FROM item i \
                   WHERE i.list_id = ANY($1);";
        assert_eq!(
            wrap_child(sql, child, &RootOptions::default(), &Render::default()).unwrap(),
            sql.trim_end_matches(';')
        );

        let filter = Filter::Compare { column: "my \"label\"".into(), op: CompareOp::Ne, param: 0 };
        let options = RootOptions {
            by_keys: true,
            filter: Some(filter),
            order_by: vec![OrderBy::desc("my \"label\"")],
            limit: Some(1),
            ..RootOptions::default()
        };
        let wrapped = wrap_child(sql, child, &options, &Render::default()).unwrap();
        assert!(
            wrapped.starts_with(
                "SELECT * FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY o.\"$parent\" \
                 ORDER BY o.\"label\" DESC, o.\"$key\") AS \"$row\" FROM (SELECT i.id"
            ),
            "{wrapped}"
        );
        assert!(
            wrapped.ends_with(
                ") AS o WHERE o.\"label\" <> $2) AS p WHERE p.\"$row\" > 0 AND p.\"$row\" <= 1 ORDER BY p.\"$row\""
            ),
            "{wrapped}"
        );

        // A column the view does not select cannot be referred to: of the options, or of the
        // collection's order, which the options use when they have none
        let options = RootOptions { order_by: vec![OrderBy::asc("secret")], ..RootOptions::default() };
        assert_eq!(wrap_child(sql, child, &options, &Render::default()), Err("secret"));
        let options = RootOptions { limit: Some(1), ..RootOptions::default() };
        assert_eq!(wrap_child(sql, child, &options, &Render::default()), Err("position"));
    }

    #[test]
    fn mysql_and_sqlite_bind_keys_as_lists() {
        let plan = QueryPlan::build(&LIST).unwrap();
        let child = plan.children[0].plan().unwrap();
        assert_eq!(
            render(child, &RootOptions::default(), &Render::new(Dialect::MySql).with_keys(3)),
            "SELECT t0.`id` AS `$key`, t0.`list_id` AS `$parent`, t0.`my \"label\"` AS `label` FROM `item` AS t0 \
             WHERE t0.`list_id` IN (?, ?, ?) ORDER BY t0.`position`, t0.`id`"
        );
        assert_eq!(
            render(child, &RootOptions::default(), &Render::new(Dialect::Sqlite).with_keys(2)),
            "SELECT t0.\"id\" AS \"$key\", t0.\"list_id\" AS \"$parent\", t0.\"my \"\"label\"\"\" AS \"label\" \
             FROM \"item\" AS t0 WHERE t0.\"list_id\" IN (?, ?) ORDER BY t0.\"position\", t0.\"id\""
        );
        assert_eq!(expand_keys("WHERE x IN (:keys)", Dialect::Sqlite, 3, 1), "WHERE x IN (?, ?, ?)");
        assert_eq!(expand_keys("WHERE x = ANY($1)", Dialect::Postgres, 3, 1), "WHERE x = ANY($1)");
        assert_eq!(expand_keys("WHERE x = ANY(:keys)", Dialect::Postgres, 3, 1), "WHERE x = ANY($1)");
        assert_eq!(
            expand_keys("SELECT ':keys', x::keys, :keys_x FROM t WHERE x IN (:keys)", Dialect::MySql, 2, 1),
            "SELECT ':keys', x::keys, :keys_x FROM t WHERE x IN (?, ?)"
        );
    }

    #[test]
    fn mysql_and_sqlite_filters_and_paging() {
        use crate::filter::{CompareOp, Filter};
        let plan = QueryPlan::build(&ITEM).unwrap();
        let filter = Filter::And(vec![
            Filter::In { column: "id".into(), param: 0, negated: false },
            Filter::Like { column: "my \"label\"".into(), param: 1, case_insensitive: true },
            Filter::Compare { column: "id".into(), op: CompareOp::Gt, param: 2 },
        ]);
        let options = RootOptions {
            by_keys: true,
            filter: Some(filter),
            filter_lists: vec![2, 0, 0],
            offset: Some(5),
            ..RootOptions::default()
        };
        assert_eq!(
            render(&plan, &options, &Render::new(Dialect::MySql).with_keys(1)),
            "SELECT t0.`id` AS `$key`, t0.`my \"label\"` AS `label` FROM `item` AS t0 WHERE t0.`id` IN (?) AND \
             ((t0.`id` IN (?, ?)) AND (LOWER(t0.`my \"label\"`) LIKE LOWER(?)) AND (t0.`id` > ?)) \
             LIMIT 18446744073709551615 OFFSET 5"
        );
        let sqlite = render(&plan, &options, &Render::new(Dialect::Sqlite).with_keys(1));
        assert!(sqlite.ends_with("LIMIT -1 OFFSET 5"), "{sqlite}");
    }

    #[test]
    fn named_parameters() {
        let sql = "SELECT c.id, x::text, ':not' AS \"a:b\" -- :comment\n FROM c WHERE d >= :from AND c.id IN (:keys) \
                   /* :block */ AND d < :to AND e = :from";
        assert_eq!(param_names(sql), ["from", "to"]);
        let names = vec!["to".to_string(), "from".to_string()];
        let (pg, slots) = expand_params(sql, Dialect::Postgres, 1, 1, &names, 2).unwrap();
        assert!(pg.ends_with("WHERE d >= $3 AND c.id IN ($1) /* :block */ AND d < $2 AND e = $3"), "{pg}");
        assert!(pg.contains("x::text, ':not' AS \"a:b\" -- :comment"), "{pg}");
        assert_eq!(slots, [Slot::Param(1), Slot::Keys, Slot::Param(0), Slot::Param(1)]);
        let (sqlite, _) = expand_params(sql, Dialect::Sqlite, 2, 1, &names, 1).unwrap();
        assert!(sqlite.ends_with("WHERE d >= ? AND c.id IN (?, ?) /* :block */ AND d < ? AND e = ?"), "{sqlite}");
        assert_eq!(expand_params(sql, Dialect::Sqlite, 1, 1, &names[..1], 1).unwrap_err(), "from");
    }

    #[test]
    fn mysql_and_sqlite_recursive_paths() {
        use crate::shape::Recursion;
        static TREE_FIELDS: [Field; 1] = [Field {
            name: "children",
            kind: FieldKind::Child(Child {
                recursion: Some(Recursion::Cte { depth: None }),
                ..Child::new("parent_id", || &TREE)
            }),
        }];
        static TREE: ViewShape = ViewShape::new("Tree", "node", "id", &TREE_FIELDS);
        let plan = QueryPlan::build(&TREE).unwrap();
        let level = plan.children[0].plan().unwrap();
        let mysql = render(level, &RootOptions::default(), &Render::new(Dialect::MySql).with_keys(2));
        assert!(mysql.starts_with("WITH RECURSIVE `$tree` AS ( SELECT t0.`id` AS `k`, CAST(CONCAT(',', t0.`id`, ',') AS CHAR(8000)) AS `path`"), "{mysql}");
        assert!(mysql.contains("WHERE t0.`parent_id` IN (?, ?) UNION ALL"), "{mysql}");
        assert!(mysql.contains("WHERE LOCATE(CONCAT(',', t0.`id`, ','), r.`path`) = 0"), "{mysql}");
        let sqlite = render(level, &RootOptions::default(), &Render::new(Dialect::Sqlite).with_keys(1));
        assert!(sqlite.contains("instr(r.\"path\", ',' || t0.\"id\" || ',') = 0"), "{sqlite}");
    }
}
