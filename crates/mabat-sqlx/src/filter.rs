//! Filters on the rows of the root query of a load.
//!
//! ```ignore
//! use mabat::filter::col;
//!
//! let open = mabat::load_generated::<TaskView>()
//!     .filter(col("status").eq("open").and(col("created_at").gt(since)))
//!     .filter(col("assignee_id").is_in([1_i64, 2, 3]))
//!     .all(&mut conn)
//!     .await?;
//! ```
//!
//! Filters name columns of the view's table, like [`Load::order_by`](crate::Load::order_by).
//! Values are always bound as parameters. A list of values is bound as one array, so the
//! statement is the same whatever the length of the list.

use std::borrow::Cow;
use std::marker::PhantomData;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use mabat_core::filter::{CompareOp, Filter};
use uuid::Uuid;

/// A value to compare a column with. A type that has no variant is a [`Value::custom`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    Bool(bool),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Text(String),
    Uuid(Uuid),
    Timestamptz(DateTime<Utc>),
    Timestamp(NaiveDateTime),
    Date(NaiveDate),
    /// A value of another type, made by [`Value::custom`].
    Custom(Custom),
}

/// Binds itself to a query of the database `DB`.
#[doc(hidden)]
pub trait BindTo<DB: sqlx::Database> {
    fn bind_to<'q>(
        &self,
        query: sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>,
    ) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>;
}

/// PostgreSQL, in the set of databases a custom value is bound on: see [`BindableIn`].
#[derive(Debug, Clone, Copy)]
pub struct Pg;
/// MySQL, in the set of databases a custom value is bound on: see [`BindableIn`].
#[derive(Debug, Clone, Copy)]
pub struct My;
/// SQLite, in the set of databases a custom value is bound on: see [`BindableIn`].
#[derive(Debug, Clone, Copy)]
pub struct Lite;

/// Every database: the set [`Value::custom`] binds a value on.
pub type All = (Pg, My, Lite);

/// A value of any type that SQLx binds, kept to be bound later on the databases of the set `D`.
#[doc(hidden)]
pub struct KeptIn<T, D>(T, PhantomData<fn() -> D>);

impl<T: std::fmt::Debug, D> std::fmt::Debug for KeptIn<T, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Bound in place of a value on a database that is not in its set: encoding it is the error.
#[cfg_attr(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")), allow(dead_code))]
struct NotBound(&'static str);

// What each database needs when its feature is enabled. A bound cannot be conditional, so
// `$binds` is a trait that every type implements when the database is disabled.
macro_rules! database {
    ($feature:literal, $db:ty, $name:literal, $binds:ident) => {
        #[cfg(feature = $feature)]
        #[doc(hidden)]
        pub trait $binds: BindTo<$db> {}
        #[cfg(feature = $feature)]
        impl<T: BindTo<$db> + ?Sized> $binds for T {}
        #[cfg(not(feature = $feature))]
        #[doc(hidden)]
        pub trait $binds {}
        #[cfg(not(feature = $feature))]
        impl<T: ?Sized> $binds for T {}

        #[cfg(feature = $feature)]
        impl sqlx::Type<$db> for NotBound {
            fn type_info() -> <$db as sqlx::Database>::TypeInfo {
                <String as sqlx::Type<$db>>::type_info()
            }
        }

        #[cfg(feature = $feature)]
        impl sqlx::Encode<'_, $db> for NotBound {
            fn encode_by_ref(
                &self,
                _: &mut <$db as sqlx::Database>::ArgumentBuffer,
            ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
                Err(format!("a custom filter value of type {} is not bound on {}", self.0, $name).into())
            }
        }
    };
}

database!("postgres", sqlx::Postgres, "PostgreSQL", BindsPostgres);
database!("mysql", sqlx::MySql, "MySQL", BindsMySql);
database!("sqlite", sqlx::Sqlite, "SQLite", BindsSqlite);

// How a value kept for the set `$set` is bound on a database: as itself when the database is in
// the set, and otherwise as a value that fails.
macro_rules! bind_in {
    ($feature:literal, $db:ty, $set:ty, yes) => {
        #[cfg(feature = $feature)]
        impl<T> BindTo<$db> for KeptIn<T, $set>
        where
            T: for<'t> sqlx::Encode<'t, $db> + sqlx::Type<$db> + Clone,
        {
            fn bind_to<'q>(
                &self,
                query: sqlx::query::Query<'q, $db, <$db as sqlx::Database>::Arguments>,
            ) -> sqlx::query::Query<'q, $db, <$db as sqlx::Database>::Arguments> {
                query.bind(self.0.clone())
            }
        }
    };
    ($feature:literal, $db:ty, $set:ty, no) => {
        #[cfg(feature = $feature)]
        impl<T> BindTo<$db> for KeptIn<T, $set> {
            fn bind_to<'q>(
                &self,
                query: sqlx::query::Query<'q, $db, <$db as sqlx::Database>::Arguments>,
            ) -> sqlx::query::Query<'q, $db, <$db as sqlx::Database>::Arguments> {
                query.bind(NotBound(std::any::type_name::<T>()))
            }
        }
    };
}

macro_rules! database_set {
    ($set:ty, $pg:tt, $my:tt, $lite:tt) => {
        bind_in!("postgres", sqlx::Postgres, $set, $pg);
        bind_in!("mysql", sqlx::MySql, $set, $my);
        bind_in!("sqlite", sqlx::Sqlite, $set, $lite);
    };
}

database_set!((Pg, My, Lite), yes, yes, yes);
database_set!((Pg, My), yes, yes, no);
database_set!((Pg, Lite), yes, no, yes);
database_set!((My, Lite), no, yes, yes);
database_set!((Pg,), yes, no, no);
database_set!((My,), no, yes, no);
database_set!((Lite,), no, no, yes);

#[doc(hidden)]
pub trait Erased: BindsPostgres + BindsMySql + BindsSqlite + std::fmt::Debug + Send + Sync {}

impl<T: BindsPostgres + BindsMySql + BindsSqlite + std::fmt::Debug + Send + Sync> Erased for T {}

/// A type whose values a filter can compare a column with on the databases of the set `D`,
/// such as [`All`], `(Pg,)` or `(Pg, My)`: one that SQLx binds on each of them whose feature is
/// enabled. Implemented for every such type.
///
/// A view declared for some databases only, `#[view(databases = "postgres")]`, has columns of
/// that set, so that a type of one database, such as a PostgreSQL enum, filters them in a
/// program that also enables the others.
pub trait BindableIn<D>: Clone + std::fmt::Debug + Send + Sync + 'static {
    #[doc(hidden)]
    fn keep(self) -> Custom;
}

impl<T, D> BindableIn<D> for T
where
    T: Clone + std::fmt::Debug + Send + Sync + 'static,
    D: 'static,
    KeptIn<T, D>: Erased,
{
    fn keep(self) -> Custom {
        Custom(std::sync::Arc::new(KeptIn::<T, D>(self, PhantomData)))
    }
}

/// A type that SQLx binds on every database whose feature is enabled: [`BindableIn`] [`All`].
pub trait Bindable: BindableIn<All> {}

impl<T: BindableIn<All>> Bindable for T {}

/// A value of a type that [`Value`] has no variant for, see [`Value::custom`].
#[derive(Debug, Clone)]
pub struct Custom(std::sync::Arc<dyn Erased>);

impl Custom {
    /// Bind the value to a query.
    #[cfg_attr(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")), allow(dead_code))]
    pub(crate) fn bind<'q, DB: sqlx::Database>(
        &self,
        query: sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>,
    ) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>
    where
        dyn Erased: BindTo<DB>,
    {
        BindTo::<DB>::bind_to(&*self.0, query)
    }
}

/// Two custom values are equal when they are written the same by `Debug`.
impl PartialEq for Custom {
    fn eq(&self, other: &Custom) -> bool {
        format!("{:?}", self.0) == format!("{:?}", other.0)
    }
}

impl Value {
    /// A value of any type that SQLx binds: a decimal, a time, or your own enum that
    /// implements `sqlx::Type`. The type needs to be bindable on every database whose feature
    /// is enabled; see [`Value::custom_in`] for a type of some databases only.
    ///
    /// ```ignore
    /// col("status").eq(Value::custom(Status::Open))
    /// ```
    ///
    /// A list of custom values is compared value by value, `status = $1 OR status = $2`, not as
    /// one array, so the statement depends on the length of the list.
    pub fn custom<T: Bindable>(value: T) -> Value {
        Value::Custom(value.keep())
    }

    /// A [custom](Value::custom) value of a type that only the databases of the set `D` bind,
    /// in a program that enables others as well: `Value::custom_in::<(Pg,), _>(Status::Open)`.
    /// On another database, the query fails when the value is bound.
    pub fn custom_in<D, T: BindableIn<D>>(value: T) -> Value {
        Value::Custom(value.keep())
    }
}

macro_rules! value_from {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(impl From<$ty> for Value {
            fn from(value: $ty) -> Self {
                Value::$variant(value)
            }
        })*
    };
}

value_from! {
    bool => Bool,
    i16 => I16,
    i32 => I32,
    i64 => I64,
    f32 => F32,
    f64 => F64,
    String => Text,
    Uuid => Uuid,
    DateTime<Utc> => Timestamptz,
    NaiveDateTime => Timestamp,
    NaiveDate => Date,
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::Text(value.to_string())
    }
}

impl From<&String> for Value {
    fn from(value: &String) -> Self {
        Value::Text(value.clone())
    }
}

/// The values of a list, bound as one array on PostgreSQL and one by one elsewhere. All values of a list have the same Rust type,
/// so they have the same variant.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub enum Values {
    Bool(Vec<bool>),
    I16(Vec<i16>),
    I32(Vec<i32>),
    I64(Vec<i64>),
    F32(Vec<f32>),
    F64(Vec<f64>),
    Text(Vec<String>),
    Uuid(Vec<Uuid>),
    Timestamptz(Vec<DateTime<Utc>>),
    Timestamp(Vec<NaiveDateTime>),
    Date(Vec<NaiveDate>),
}

impl Values {
    pub(crate) fn len(&self) -> usize {
        match self {
            Values::Bool(v) => v.len(),
            Values::I16(v) => v.len(),
            Values::I32(v) => v.len(),
            Values::I64(v) => v.len(),
            Values::F32(v) => v.len(),
            Values::F64(v) => v.len(),
            Values::Text(v) => v.len(),
            Values::Uuid(v) => v.len(),
            Values::Timestamptz(v) => v.len(),
            Values::Timestamp(v) => v.len(),
            Values::Date(v) => v.len(),
        }
    }

    /// The values one by one, for drivers that bind each value of a list.
    #[allow(dead_code)]
    pub(crate) fn into_values(self) -> Vec<Value> {
        match self {
            Values::Bool(v) => v.into_iter().map(Value::Bool).collect(),
            Values::I16(v) => v.into_iter().map(Value::I16).collect(),
            Values::I32(v) => v.into_iter().map(Value::I32).collect(),
            Values::I64(v) => v.into_iter().map(Value::I64).collect(),
            Values::F32(v) => v.into_iter().map(Value::F32).collect(),
            Values::F64(v) => v.into_iter().map(Value::F64).collect(),
            Values::Text(v) => v.into_iter().map(Value::Text).collect(),
            Values::Uuid(v) => v.into_iter().map(Value::Uuid).collect(),
            Values::Timestamptz(v) => v.into_iter().map(Value::Timestamptz).collect(),
            Values::Timestamp(v) => v.into_iter().map(Value::Timestamp).collect(),
            Values::Date(v) => v.into_iter().map(Value::Date).collect(),
        }
    }

    /// `None` if the list is empty.
    fn new(values: Vec<Value>) -> Option<Values> {
        macro_rules! collect {
            ($variant:ident) => {
                Values::$variant(
                    values
                        .into_iter()
                        .filter_map(|v| match v {
                            Value::$variant(v) => Some(v),
                            _ => None,
                        })
                        .collect(),
                )
            };
        }
        Some(match values.first()? {
            Value::Bool(_) => collect!(Bool),
            Value::I16(_) => collect!(I16),
            Value::I32(_) => collect!(I32),
            Value::I64(_) => collect!(I64),
            Value::F32(_) => collect!(F32),
            Value::F64(_) => collect!(F64),
            Value::Text(_) => collect!(Text),
            Value::Uuid(_) => collect!(Uuid),
            Value::Timestamptz(_) => collect!(Timestamptz),
            Value::Timestamp(_) => collect!(Timestamp),
            Value::Date(_) => collect!(Date),
            Value::Custom(_) => return None,
        })
    }
}

/// A value bound for a parameter slot of a filter.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    One(Value),
    List(Values),
}

impl Bound {
    /// The number of values of a list, 0 for a single value.
    pub(crate) fn list_len(&self) -> usize {
        match self {
            Bound::One(_) => 0,
            Bound::List(values) => values.len(),
        }
    }
}

/// A column of the view's table, to build a [`Condition`] on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Col(Cow<'static, str>);

/// A column of the view's table, to build a [`Condition`] on.
pub fn col(column: impl Into<String>) -> Col {
    Col(Cow::Owned(column.into()))
}

impl Col {
    /// A column by a name known when the program is compiled.
    #[doc(hidden)]
    pub const fn new(column: &'static str) -> Col {
        Col(Cow::Borrowed(column))
    }

    fn compare(&self, op: CompareOp, value: impl Into<Value>) -> Condition {
        Condition {
            filter: Filter::Compare { column: self.0.to_string(), op, param: 0 },
            values: vec![Bound::One(value.into())],
        }
    }

    pub fn eq(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Eq, value)
    }

    pub fn ne(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Ne, value)
    }

    pub fn lt(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Lt, value)
    }

    pub fn le(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Le, value)
    }

    pub fn gt(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Gt, value)
    }

    pub fn ge(&self, value: impl Into<Value>) -> Condition {
        self.compare(CompareOp::Ge, value)
    }

    pub fn is_null(&self) -> Condition {
        Condition { filter: Filter::Null { column: self.0.to_string(), negated: false }, values: Vec::new() }
    }

    pub fn is_not_null(&self) -> Condition {
        Condition { filter: Filter::Null { column: self.0.to_string(), negated: true }, values: Vec::new() }
    }

    /// The column is one of the values. Always false for an empty list.
    pub fn is_in<T: Into<Value>>(&self, values: impl IntoIterator<Item = T>) -> Condition {
        self.list(values, false)
    }

    /// The column is none of the values. Always true for an empty list. Like `NOT IN` in
    /// SQL, a NULL column matches neither `is_in` nor `not_in`.
    pub fn not_in<T: Into<Value>>(&self, values: impl IntoIterator<Item = T>) -> Condition {
        self.list(values, true)
    }

    fn list<T: Into<Value>>(&self, values: impl IntoIterator<Item = T>, negated: bool) -> Condition {
        let values: Vec<Value> = values.into_iter().map(Into::into).collect();
        // Custom values have no array type: the column is compared with each of them
        if matches!(values.first(), Some(Value::Custom(_))) {
            let any = Condition::any(values.into_iter().map(|value| self.eq(value)));
            return if negated { !any } else { any };
        }
        match Values::new(values) {
            Some(values) => Condition {
                filter: Filter::In { column: self.0.to_string(), param: 0, negated },
                values: vec![Bound::List(values)],
            },
            None if negated => Condition::all([]),
            None => Condition::any([]),
        }
    }

    /// The column matches a `LIKE` pattern, with `%` and `_` as wildcards.
    pub fn like(&self, pattern: impl Into<String>) -> Condition {
        self.pattern(pattern, false)
    }

    /// The column matches a `LIKE` pattern, ignoring case.
    pub fn ilike(&self, pattern: impl Into<String>) -> Condition {
        self.pattern(pattern, true)
    }

    fn pattern(&self, pattern: impl Into<String>, case_insensitive: bool) -> Condition {
        Condition {
            filter: Filter::Like { column: self.0.to_string(), param: 0, case_insensitive },
            values: vec![Bound::One(Value::Text(pattern.into()))],
        }
    }
}

/// A column of a view's table whose values are of type `T`, to build a [`Condition`] on:
/// a field of the columns of a view, which `#[derive(View)]` generates and
/// [`Load::filter_by`](crate::Load::filter_by) passes.
///
/// ```ignore
/// let open = mabat.load::<TaskView>()
///     .filter_by(|task| task.status.eq("open") & task.created_at.gt(since))
///     .all(&mut conn)
///     .await?;
/// ```
///
/// The name is the column's, so it cannot be misspelled, and a value of another type than the
/// field's does not compile.
pub struct Column<T> {
    name: &'static str,
    _type: PhantomData<fn() -> T>,
}

/// A [`Column`] of a type that [`Value`] has no variant for, such as a decimal or your own
/// enum: its values are bound as [`Value::custom`] values.
///
/// `D` is the set of databases of the view, see [`BindableIn`].
pub struct CustomColumn<T, D = All> {
    name: &'static str,
    _type: PhantomData<fn() -> (T, D)>,
}

macro_rules! column_type {
    ($column:ident $(, $set:ident)?) => {
        impl<T $(, $set)?> $column<T $(, $set)?> {
            #[doc(hidden)]
            pub const fn new(name: &'static str) -> Self {
                $column { name, _type: PhantomData }
            }

            /// The name of the column, for [`Load::order_by`](crate::Load::order_by).
            pub const fn name(&self) -> &'static str {
                self.name
            }

            /// The column without the type of its values.
            pub fn untyped(&self) -> Col {
                Col(Cow::Borrowed(self.name))
            }

            pub fn is_null(&self) -> Condition {
                self.untyped().is_null()
            }

            pub fn is_not_null(&self) -> Condition {
                self.untyped().is_not_null()
            }
        }

        impl<T $(, $set)?> Clone for $column<T $(, $set)?> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T $(, $set)?> Copy for $column<T $(, $set)?> {}

        impl<T $(, $set)?> std::fmt::Debug for $column<T $(, $set)?> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_tuple(stringify!($column)).field(&self.name).finish()
            }
        }
    };
}

column_type!(Column);
column_type!(CustomColumn, D);

macro_rules! comparisons {
    ($column:ident $(, $set:ident)?; $bound:path; $value:expr) => {
        impl<T: $bound $(, $set)?> $column<T $(, $set)?> {
            pub fn eq(&self, value: impl Into<T>) -> Condition {
                self.untyped().eq($value(value.into()))
            }

            pub fn ne(&self, value: impl Into<T>) -> Condition {
                self.untyped().ne($value(value.into()))
            }

            pub fn lt(&self, value: impl Into<T>) -> Condition {
                self.untyped().lt($value(value.into()))
            }

            pub fn le(&self, value: impl Into<T>) -> Condition {
                self.untyped().le($value(value.into()))
            }

            pub fn gt(&self, value: impl Into<T>) -> Condition {
                self.untyped().gt($value(value.into()))
            }

            pub fn ge(&self, value: impl Into<T>) -> Condition {
                self.untyped().ge($value(value.into()))
            }

            /// The column is one of the values. Always false for an empty list.
            pub fn is_in<V: Into<T>>(&self, values: impl IntoIterator<Item = V>) -> Condition {
                self.untyped().is_in(values.into_iter().map(|value| $value(value.into())))
            }

            /// The column is none of the values. Always true for an empty list.
            pub fn not_in<V: Into<T>>(&self, values: impl IntoIterator<Item = V>) -> Condition {
                self.untyped().not_in(values.into_iter().map(|value| $value(value.into())))
            }
        }
    };
}

comparisons!(Column; Into<Value>; Into::<Value>::into);
comparisons!(CustomColumn, D; BindableIn<D>; Value::custom_in::<D, T>);

impl Column<String> {
    /// The column matches a `LIKE` pattern, with `%` and `_` as wildcards.
    pub fn like(&self, pattern: impl Into<String>) -> Condition {
        self.untyped().like(pattern)
    }

    /// The column matches a `LIKE` pattern, ignoring case.
    pub fn ilike(&self, pattern: impl Into<String>) -> Condition {
        self.untyped().ilike(pattern)
    }
}

/// A condition on the rows of the root query, built from [`col`] and combined with
/// [`Condition::and`] (`&`), [`Condition::or`] (`|`) and `!`.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    filter: Filter,
    /// The values of the parameter slots of `filter`, in slot order.
    values: Vec<Bound>,
}

impl Condition {
    /// All of the conditions; true when there are none.
    pub fn all(conditions: impl IntoIterator<Item = Condition>) -> Condition {
        Condition::group(conditions, true)
    }

    /// Any of the conditions; false when there are none.
    pub fn any(conditions: impl IntoIterator<Item = Condition>) -> Condition {
        Condition::group(conditions, false)
    }

    fn group(conditions: impl IntoIterator<Item = Condition>, all: bool) -> Condition {
        let mut filters = Vec::new();
        let mut values = Vec::new();
        for condition in conditions {
            let mut filter = condition.filter;
            filter.shift(values.len());
            values.extend(condition.values);
            // Flatten groups of the same kind
            match filter {
                Filter::And(inner) if all => filters.extend(inner),
                Filter::Or(inner) if !all => filters.extend(inner),
                filter => filters.push(filter),
            }
        }
        let filter = if all { Filter::And(filters) } else { Filter::Or(filters) };
        Condition { filter, values }
    }

    /// Both conditions.
    pub fn and(self, other: Condition) -> Condition {
        Condition::all([self, other])
    }

    /// Either condition.
    pub fn or(self, other: Condition) -> Condition {
        Condition::any([self, other])
    }

    pub(crate) fn into_parts(self) -> (Filter, Vec<Bound>) {
        (self.filter, self.values)
    }
}

impl std::ops::BitAnd for Condition {
    type Output = Condition;

    fn bitand(self, other: Condition) -> Condition {
        self.and(other)
    }
}

impl std::ops::BitOr for Condition {
    type Output = Condition;

    fn bitor(self, other: Condition) -> Condition {
        self.or(other)
    }
}

impl std::ops::Not for Condition {
    type Output = Condition;

    fn not(self) -> Condition {
        Condition { filter: Filter::Not(Box::new(self.filter)), values: self.values }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(condition: &Condition) -> String {
        let mut out = String::new();
        let lists: Vec<usize> = condition.values.iter().map(Bound::list_len).collect();
        let params =
            mabat_core::filter::Params { dialect: mabat_core::sql::Dialect::Postgres, first: 1, lists: &lists };
        condition.filter.render(&mut out, &|c| Some(c.to_string()), &params).unwrap();
        out
    }

    #[test]
    fn conditions_number_their_values_in_order() {
        let condition = col("a").eq(1_i64).and(col("b").is_in(["x", "y"]).or(!col("c").like("%z")));
        assert_eq!(render(&condition), "(a = $1) AND ((b = ANY($2)) OR (NOT (c LIKE $3)))");
        assert_eq!(
            condition.values,
            [
                Bound::One(Value::I64(1)),
                Bound::List(Values::Text(vec!["x".into(), "y".into()])),
                Bound::One(Value::Text("%z".into())),
            ]
        );
    }

    #[test]
    fn groups_are_flattened() {
        let condition = col("a").is_null().and(col("b").is_not_null()).and(col("c").ge(2_i32));
        assert_eq!(render(&condition), "(a IS NULL) AND (b IS NOT NULL) AND (c >= $1)");
    }

    #[test]
    fn empty_lists_are_constants() {
        assert_eq!(render(&col("a").is_in(Vec::<i64>::new())), "FALSE");
        assert_eq!(render(&col("a").not_in(Vec::<i64>::new())), "TRUE");
        assert!(col("a").is_in(Vec::<i64>::new()).values.is_empty());
    }
}
