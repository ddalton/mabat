use mabat_core::PlanError;

/// Errors of loading and saving views. Each error names the view and the path involved.
///
/// New versions may add variants, so a `match` on an error needs a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Plan(#[from] PlanError),

    #[error("query for {view} at `{path}` failed: {source}\n  sql: {sql}")]
    Query {
        view: &'static str,
        path: String,
        sql: String,
        #[source]
        source: sqlx::Error,
    },

    #[error("could not decode `{path}` of {view}: {source}")]
    Decode {
        view: &'static str,
        path: String,
        #[source]
        source: sqlx::Error,
    },

    #[error("{view}: the to-one reference `{path}` points to a row that was not found")]
    MissingReference { view: &'static str, path: String },

    #[error("{view}: the tag `{path}` is NULL")]
    NullTag { view: &'static str, path: String },

    #[error("{view}: the tag `{path}` is {tag:?}, which is not one of {expected:?}")]
    UnknownTag { view: &'static str, path: String, tag: String, expected: Vec<&'static str> },

    #[error("{view}: `{path}` belongs to another variant than {tag:?}, but is not NULL")]
    OtherVariantColumn { view: &'static str, path: String, tag: String },

    #[error("{view}: the row of the variant table `{path}` was not found")]
    MissingVariant { view: &'static str, path: String },

    #[error("{view}: the list `{path}` cannot be placed: {message}")]
    ListIndex { view: &'static str, path: String, message: String },

    #[error("{view}: the rows of the recursive collection `{path}` form a cycle, which a tree cannot hold")]
    Cycle { view: &'static str, path: String },

    #[error("a reference into the graph points to a {view} that was not loaded")]
    UnloadedReference { view: &'static str },

    #[error(
        "{view} has references into a graph (`Ref<T>`); load it with `.graph(..)`, or as JSON with `.graph_json(..)` or a selection"
    )]
    GraphRequired { view: &'static str },

    /// Optimistic locking: the row was changed or deleted since the value was loaded.
    #[error("{view}: the row with key {key} was changed or deleted since it was loaded")]
    Conflict { view: &'static str, key: String },

    #[error("{view} cannot be written: {message}")]
    Write { view: &'static str, message: String },

    #[error("{view}: the arguments of `{path}` cannot be applied: {reason}")]
    NestedArguments { view: &'static str, path: String, reason: &'static str },

    #[error("{view}: `{path}` cannot be written as JSON: {message}")]
    Json { view: &'static str, path: String, message: String },

    #[error("{view}: two elements of the map `{path}` have the same key")]
    DuplicateMapKey { view: &'static str, path: String },

    #[error("{view}: the keys to load have different types")]
    MixedKeys { view: &'static str },

    #[error("{view}: no row found")]
    NotFound { view: &'static str },

    #[error("{view}: expected one row, found {count}")]
    TooManyRows { view: &'static str, count: usize },

    /// The views or their overrides do not pass the checks.
    #[error("the views do not match the database\n{0}")]
    Invalid(crate::Report),

    /// The connection failed while checking the views.
    #[error("checking the views failed: {0}")]
    Check(#[source] sqlx::Error),

    /// A connection of a [`crate::Pooled`] load could not be opened, or could not join the
    /// snapshot of the load.
    #[error("could not open a pooled connection: {0}")]
    Connection(#[source] sqlx::Error),

    #[error("the manifest describes views for {manifest}, but the connection is to {connection}")]
    ManifestBackend { manifest: String, connection: &'static str },

    #[error("{view}: the registry was built for {registry}, but the connection is to {connection}")]
    WrongBackend { view: &'static str, registry: &'static str, connection: &'static str },

    #[error("{view} is not registered; register it with Mabat::builder().register::<{view}>()")]
    NotRegistered { view: &'static str },

    #[error("{view}: the override of the root query ({origin}) takes the keys as $1, so load it by_key or by_keys")]
    KeysRequired { view: &'static str, origin: String },

    /// A column used by `order_by` or `filter` is neither the column of a field of the view nor
    /// one of its `filterable` columns. An override of the query does not select such a column,
    /// so a filter by it would stop working when the query is overridden: a load of a
    /// [`Mabat`](crate::Mabat) registry refuses it whether the query is overridden or not, and
    /// any load refuses it when the query runs SQL of its own.
    #[error(
        "{view}: cannot order or filter by `{column}`: no field of the view holds it; declare it with \
         `#[view(filterable = \"{column}\")]`, so that overrides of the query select it as `$filter.{column}`"
    )]
    ColumnNotSelected { view: &'static str, column: String },

    /// The named parameters of the root query's SQL and the values bound with
    /// [`Load::bind`](crate::Load::bind) do not match.
    #[error("{view}: {message}")]
    Params { view: &'static str, message: String },
}
