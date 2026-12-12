//! `#[derive(View)]` for Mabat.
//!
//! Use it through the `mabat` crate, which documents the attributes.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2, TokenTree};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DataEnum, DeriveInput, Fields, GenericArgument, Ident, LitStr, PathArguments, Type};

/// Derive a Mabat view.
///
/// On a struct, either `#[view(table = "...", key = "...")]` for a view loaded from a
/// table (`key` defaults to `id`), or `#[view(embedded)]` for a struct stored in columns of
/// the table of the view that contains it.
///
/// On an enum, `#[view(tag = "...")]` names the tag column, whose value selects the
/// variant. The data of the variants is stored in columns of the containing view's table
/// (`strategy = "tag"`, the default), or in a table per variant whose key is the key of the
/// containing view (`strategy = "table_per_variant"`). `lenient` allows non-null columns
/// of other variants. On variants:
/// - `#[view(tag_value = "...")]`: the tag value, the variant name by default
/// - `#[view(table = "...", key = "...")]`: the variant's table and its key column (`id` by
///   default), for `table_per_variant`
///
/// On fields, including the fields of variants:
/// - `#[view(column = "...")]`: the column, when it differs from the field name
/// - `#[view(child(fk = "...", order_by = "a, b desc"))]`: a `Vec` loaded by a child query
/// - `#[view(to_one(fk = "..."))]`: a reference to another view, `Option` if the foreign
///   key is nullable, held as `T`, `Box<T>`, `Arc<T>` or `Ref<T>`. A reference back to its own
///   view, such as a parent, is an `Option<Box<T>>` or `Option<Arc<T>>` with `depth = n`, or
///   `recursive = "cte"` for the whole chain
/// - `#[view(embed)]` or `#[view(embed(prefix = "..."))]`: an embedded struct or an enum,
///   with an optional common column prefix
/// - `#[view(json)]`: a column decoded from JSON with `serde`
///
/// On any of these, `#[view(databases = "postgres, sqlite")]` limits the decoders to the
/// listed databases, for a view whose field types not every enabled database can decode.
/// By default a view is decoded on each database whose feature is enabled.
#[proc_macro_derive(View, attributes(view))]
pub fn derive_view(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    expand(input).unwrap_or_else(syn::Error::into_compile_error).into()
}

enum Target {
    View { table: String, key: String, filterable: Vec<(String, Option<Type>)> },
    Embedded,
    Sum { tag: String, strategy: Strategy, lenient: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Tag,
    TablePerVariant,
}

enum FieldSpec {
    Column {
        column: String,
    },
    Json {
        column: String,
    },
    /// A value that SQL computes, not a column of the table: `#[view(computed)]`.
    Computed,
    Embed {
        prefix: String,
        ty: Type,
    },
    Child(Box<ChildSpec>),
    ToOne {
        fk: String,
        optional: bool,
        target: Type,
        form: Form,
        /// Held in a `Box`.
        boxed: bool,
        recursion: Option<RecursionSpec>,
        /// Selected by the query of the view, with a join.
        join: bool,
    },
}

struct ChildSpec {
    form: Form,
    fk: String,
    order_by: Vec<(String, bool)>,
    /// The view of the elements.
    element: Type,
    /// The key type of a map collection.
    map_key_type: Option<Type>,
    /// `(table, target)`
    through: Option<(String, String)>,
    index: Option<String>,
    map_key: Option<String>,
    recursion: Option<RecursionSpec>,
}

/// How a related view is held.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// An owned value, `T`.
    Owned,
    /// A value shared by everything that references the same entity, `Arc<T>`.
    Shared,
    /// A reference into a graph, `Ref<T>`.
    Graph,
}

/// The form of `ty` and the view it holds: `Arc<T>`, `Ref<T>` or `T`.
fn form_of(ty: &Type) -> (Form, Type) {
    if let Some(inner) = generic_argument(ty, "Arc") {
        (Form::Shared, inner.clone())
    } else if let Some(inner) = generic_argument(ty, "Ref") {
        (Form::Graph, inner.clone())
    } else {
        (Form::Owned, ty.clone())
    }
}

enum RecursionSpec {
    Depth(u32),
    Cte(Option<u32>),
}

/// The `depth` and `recursive` attributes of a `child` or `to_one` field.
#[derive(Default)]
struct Recursive {
    depth: Option<u32>,
    cte: bool,
}

impl Recursive {
    /// Parse `depth = n` or `recursive = "cte"`; `false` for another attribute.
    fn parse(&mut self, inner: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
        if inner.path.is_ident("depth") {
            let lit = inner.value()?.parse::<syn::LitInt>()?;
            let value: u32 = lit.base10_parse()?;
            if value == 0 {
                return Err(syn::Error::new(lit.span(), "`depth` needs to be at least 1"));
            }
            self.depth = Some(value);
        } else if inner.path.is_ident("recursive") {
            let lit = inner.value()?.parse::<LitStr>()?;
            if lit.value() != "cte" {
                return Err(syn::Error::new(lit.span(), "expected `recursive = \"cte\"`"));
            }
            self.cte = true;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn spec(self) -> Option<RecursionSpec> {
        match (self.depth, self.cte) {
            (depth, true) => Some(RecursionSpec::Cte(depth)),
            (Some(depth), false) => Some(RecursionSpec::Depth(depth)),
            (None, false) => None,
        }
    }
}

/// The `Option<Recursion>` of a field's shape.
fn recursion_tokens(recursion: &Option<RecursionSpec>) -> TokenStream2 {
    match recursion {
        Some(RecursionSpec::Depth(depth)) => {
            quote! { ::core::option::Option::Some(__mabat::__private::Recursion::Depth(#depth)) }
        }
        Some(RecursionSpec::Cte(depth)) => {
            let depth = match depth {
                Some(depth) => quote! { ::core::option::Option::Some(#depth) },
                None => quote! { ::core::option::Option::None },
            };
            quote! { ::core::option::Option::Some(__mabat::__private::Recursion::Cte { depth: #depth }) }
        }
        None => quote! { ::core::option::Option::None },
    }
}

/// How a field is named: a named field, or the position of a tuple field.
enum Member {
    Named(Ident),
    Unnamed,
}

struct ViewField {
    vis: syn::Visibility,
    member: Member,
    /// The path segment: the field name, or the position of a tuple field.
    name: String,
    span: Span,
    ty: Type,
    spec: FieldSpec,
    /// `#[view(version)]`: the row's version, for optimistic locking.
    version: bool,
    /// `#[view(generated)]`: the key, generated by the database when the row is inserted.
    generated: bool,
    /// `#[view(embed, key)]`: an embedded struct that holds the columns of a composite key.
    key: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Unit,
    Named,
    Tuple,
}

struct VariantSpec {
    ident: Ident,
    tag_value: String,
    table: Option<(String, String)>,
    style: Style,
    fields: Vec<ViewField>,
}

/// The name of the facade crate that the generated code refers to.
const FACADE: &str = "mabat";

/// The path of the facade crate as the deriving crate depends on it, which may have renamed it.
fn facade() -> syn::Result<TokenStream2> {
    match proc_macro_crate::crate_name(FACADE) {
        // The facade's own examples and integration tests, which use it by its name
        Ok(proc_macro_crate::FoundCrate::Itself) => {
            let ident = Ident::new(&FACADE.replace('-', "_"), Span::call_site());
            Ok(quote! { ::#ident })
        }
        Ok(proc_macro_crate::FoundCrate::Name(name)) => {
            let ident = Ident::new(&name, Span::call_site());
            Ok(quote! { ::#ident })
        }
        Err(e) => Err(syn::Error::new(
            Span::call_site(),
            format!("`#[derive(View)]` needs the `{FACADE}` crate as a dependency: {e}"),
        )),
    }
}

fn expand(input: DeriveInput) -> syn::Result<TokenStream2> {
    let facade = facade()?;
    let items = expand_items(input)?;
    // The generated code refers to the facade as `__mabat`, whatever its name in Cargo.toml
    Ok(quote! {
        const _: () = {
            use #facade as __mabat;
            #items
        };
    })
}

fn expand_items(input: DeriveInput) -> syn::Result<TokenStream2> {
    let (target, databases) = parse_target(&input)?;
    // Only embedded structs, which have no table of their own, may be generic over types
    let generic = !input.generics.params.is_empty();
    let types_only = input.generics.params.iter().all(|p| matches!(p, syn::GenericParam::Type(_)));
    if generic && !(matches!(target, Target::Embedded) && types_only) {
        return Err(syn::Error::new(
            input.generics.span(),
            "a view cannot have generic parameters; an embedded struct (`#[view(embedded)]`) can have type parameters",
        ));
    }
    match (&input.data, target) {
        (Data::Struct(data), Target::View { table, key, filterable }) => {
            let fields = struct_fields(&input.ident, &data.fields)?;
            expand_view(&input.ident, &table, &key, &filterable, &fields, databases)
        }
        (Data::Struct(data), Target::Embedded) => {
            expand_embedded(&input.ident, &input.generics, &struct_fields(&input.ident, &data.fields)?, databases)
        }
        (Data::Enum(data), Target::Sum { tag, strategy, lenient }) => {
            let variants = parse_variants(data, strategy)?;
            expand_sum(&input.ident, &tag, strategy, lenient, &variants, databases)
        }
        (Data::Union(_), _) => Err(syn::Error::new(input.ident.span(), "a union cannot derive View")),
        _ => unreachable!("parse_target matches the kind of item"),
    }
}

fn struct_fields(ident: &Ident, fields: &Fields) -> syn::Result<Vec<ViewField>> {
    match fields {
        Fields::Named(named) => parse_fields(&named.named),
        _ => Err(syn::Error::new(ident.span(), "a view needs to be a struct with named fields")),
    }
}

fn parse_target(input: &DeriveInput) -> syn::Result<(Target, Databases)> {
    let is_enum = matches!(input.data, Data::Enum(_));
    let mut databases = Databases::ALL;
    let mut table = None;
    let mut key = None;
    let mut embedded = false;
    let mut filterable: Option<Vec<(String, Option<Type>)>> = None;
    let mut tag = None;
    let mut strategy = None;
    let mut lenient = false;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("view")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("databases") {
                databases = Databases::parse(&meta.value()?.parse::<LitStr>()?)?;
            } else if is_enum {
                if meta.path.is_ident("tag") {
                    tag = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if meta.path.is_ident("strategy") {
                    let lit = meta.value()?.parse::<LitStr>()?;
                    strategy = Some(match lit.value().as_str() {
                        "tag" => Strategy::Tag,
                        "table_per_variant" => Strategy::TablePerVariant,
                        _ => return Err(syn::Error::new(lit.span(), "expected `tag` or `table_per_variant`")),
                    });
                } else if meta.path.is_ident("lenient") {
                    lenient = true;
                } else {
                    return Err(meta.error(
                        "unknown view attribute for an enum, expected `tag`, `strategy`, `lenient` or `databases`",
                    ));
                }
            } else if meta.path.is_ident("table") {
                table = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("key") {
                key = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("embedded") {
                embedded = true;
            } else if meta.path.is_ident("filterable") {
                // Columns of the table that loads filter and order by without a field for them:
                // `filterable = "status, created_at"`, or with the types of their values,
                // `filterable(status: String, created_at: DateTime<Utc>)`
                let columns: Vec<(String, Option<Type>)> = if meta.input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in meta.input);
                    let mut columns = Vec::new();
                    while !content.is_empty() {
                        let name: Ident = content.parse()?;
                        content.parse::<syn::Token![:]>()?;
                        columns.push((name.to_string(), Some(content.parse::<Type>()?)));
                        if !content.is_empty() {
                            content.parse::<syn::Token![,]>()?;
                        }
                    }
                    if columns.is_empty() {
                        return Err(meta.error("expected columns and their types, such as `status: String`"));
                    }
                    columns
                } else {
                    let lit = meta.value()?.parse::<LitStr>()?;
                    let columns: Vec<(String, Option<Type>)> = lit
                        .value()
                        .split(',')
                        .map(|c| (c.trim().to_string(), None))
                        .filter(|(c, _)| !c.is_empty())
                        .collect();
                    if columns.is_empty() {
                        return Err(syn::Error::new(
                            lit.span(),
                            "expected column names, such as `\"status, created_at\"`",
                        ));
                    }
                    columns
                };
                filterable.get_or_insert_with(Vec::new).extend(columns);
            } else {
                return Err(meta.error(
                    "unknown view attribute, expected `table`, `key`, `filterable`, `embedded` or `databases`",
                ));
            }
            Ok(())
        })?;
    }

    if is_enum {
        let tag = tag.ok_or_else(|| {
            syn::Error::new(input.ident.span(), "missing `#[view(tag = \"...\")]`, the column that names the variant")
        })?;
        return Ok((Target::Sum { tag, strategy: strategy.unwrap_or(Strategy::Tag), lenient }, databases));
    }
    if (embedded || table.is_none()) && filterable.is_some() {
        return Err(syn::Error::new(input.ident.span(), "`filterable` names columns of the `table` of a view"));
    }
    let filterable = filterable.unwrap_or_default();
    let target = match (embedded, table) {
        (true, None) if key.is_none() => Target::Embedded,
        (true, _) => return Err(syn::Error::new(input.ident.span(), "an embedded struct has no `table` or `key`")),
        (false, Some(table)) => Target::View { table, key: key.unwrap_or_else(|| "id".to_string()), filterable },
        (false, None) => {
            return Err(syn::Error::new(
                input.ident.span(),
                "missing `#[view(table = \"...\")]`, or `#[view(embedded)]` for an embedded struct",
            ));
        }
    };
    Ok((target, databases))
}

fn parse_variants(data: &DataEnum, strategy: Strategy) -> syn::Result<Vec<VariantSpec>> {
    let mut variants: Vec<VariantSpec> = Vec::new();
    for variant in &data.variants {
        let mut tag_value = None;
        let mut table = None;
        let mut key = None;
        for attr in variant.attrs.iter().filter(|a| a.path().is_ident("view")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("tag_value") {
                    tag_value = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if meta.path.is_ident("table") {
                    table = Some(meta.value()?.parse::<LitStr>()?.value());
                } else if meta.path.is_ident("key") {
                    key = Some(meta.value()?.parse::<LitStr>()?.value());
                } else {
                    return Err(meta.error("unknown variant attribute, expected `tag_value`, `table` or `key`"));
                }
                Ok(())
            })?;
        }

        let (style, fields) = match &variant.fields {
            Fields::Unit => (Style::Unit, Vec::new()),
            Fields::Named(named) => (Style::Named, parse_fields(&named.named)?),
            Fields::Unnamed(unnamed) => (Style::Tuple, parse_fields(&unnamed.unnamed)?),
        };

        let span = variant.ident.span();
        let table = match (strategy, style, table) {
            (Strategy::Tag, _, table) => {
                if table.is_some() || key.is_some() {
                    return Err(syn::Error::new(
                        span,
                        "`table` and `key` need `strategy = \"table_per_variant\"` on the enum",
                    ));
                }
                None
            }
            (Strategy::TablePerVariant, Style::Unit, table) if table.is_some() || key.is_some() => {
                return Err(syn::Error::new(span, "a unit variant has no data, so it has no `table` or `key`"));
            }
            (Strategy::TablePerVariant, Style::Unit, None) => None,
            (Strategy::TablePerVariant, _, None) => {
                return Err(syn::Error::new(span, "missing `#[view(table = \"...\")]` for the variant's data"));
            }
            (Strategy::TablePerVariant, _, Some(table)) => Some((table, key.unwrap_or_else(|| "id".to_string()))),
        };

        if let Some(field) = fields.iter().find(|f| matches!(f.spec, FieldSpec::Computed)) {
            return Err(syn::Error::new(field.span, "a computed field belongs to a view, not to a variant"));
        }
        if strategy == Strategy::Tag {
            for field in &fields {
                if matches!(field.spec, FieldSpec::Child(_) | FieldSpec::ToOne { .. }) {
                    return Err(syn::Error::new(
                        field.span,
                        "a variant stored in columns can only contain columns, embedded values and json fields; \
                         use `strategy = \"table_per_variant\"` for child collections and references",
                    ));
                }
            }
        }

        for field in &fields {
            let graph = match &field.spec {
                FieldSpec::Child(child) => child.form == Form::Graph,
                FieldSpec::ToOne { form, .. } => *form == Form::Graph,
                _ => false,
            };
            if graph {
                return Err(syn::Error::new(
                    field.span,
                    "references into a graph (`Ref<T>`) are not supported in variants",
                ));
            }
        }

        let tag_value = tag_value.unwrap_or_else(|| variant.ident.unraw().to_string());
        if variants.iter().any(|v| v.tag_value == tag_value) {
            return Err(syn::Error::new(span, format!("two variants have the tag value {tag_value:?}")));
        }
        variants.push(VariantSpec { ident: variant.ident.clone(), tag_value, table, style, fields });
    }
    if variants.is_empty() {
        return Err(syn::Error::new(Span::call_site(), "an enum view needs at least one variant"));
    }
    Ok(variants)
}

fn parse_fields(fields: &syn::punctuated::Punctuated<syn::Field, syn::token::Comma>) -> syn::Result<Vec<ViewField>> {
    fields.iter().enumerate().map(|(i, f)| parse_field(f, i)).collect()
}

fn parse_field(field: &syn::Field, position: usize) -> syn::Result<ViewField> {
    let (member, name) = match &field.ident {
        Some(ident) => (Member::Named(ident.clone()), ident.unraw().to_string()),
        None => (Member::Unnamed, position.to_string()),
    };
    let span = field.ident.as_ref().map_or_else(|| field.ty.span(), Ident::span);
    let ty = field.ty.clone();
    let mut spec: Option<FieldSpec> = None;
    let mut column: Option<String> = None;
    let mut json = false;
    let mut version = false;
    let mut generated = false;
    let mut key = false;
    let mut computed = false;

    let set = |spec: &mut Option<FieldSpec>, value: FieldSpec, span: Span| -> syn::Result<()> {
        if spec.is_some() {
            return Err(syn::Error::new(span, "a field can be only one of `child`, `to_one` or `embed`"));
        }
        *spec = Some(value);
        Ok(())
    };

    for attr in field.attrs.iter().filter(|a| a.path().is_ident("view")) {
        attr.parse_nested_meta(|meta| {
            let span = meta.path.span();
            if meta.path.is_ident("column") {
                column = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("json") {
                json = true;
            } else if meta.path.is_ident("version") {
                version = true;
            } else if meta.path.is_ident("generated") {
                generated = true;
            } else if meta.path.is_ident("key") {
                key = true;
            } else if meta.path.is_ident("computed") {
                computed = true;
            } else if meta.path.is_ident("child") {
                let child = parse_child(&meta, &ty)?;
                set(&mut spec, FieldSpec::Child(Box::new(child)), span)?;
            } else if meta.path.is_ident("to_one") {
                let mut fk = None;
                let mut join = false;
                let mut recursion = Recursive::default();
                meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("fk") {
                        fk = Some(inner.value()?.parse::<LitStr>()?.value());
                    } else if inner.path.is_ident("join") {
                        join = true;
                    } else if !recursion.parse(&inner)? {
                        return Err(
                            inner.error("unknown `to_one` attribute, expected `fk`, `join`, `depth` or `recursive`")
                        );
                    }
                    Ok(())
                })?;
                let fk = fk.ok_or_else(|| syn::Error::new(span, "`to_one` needs `fk = \"...\"`"))?;
                let (optional, held) = match generic_argument(&ty, "Option") {
                    Some(inner) => (true, inner.clone()),
                    None => (false, ty.clone()),
                };
                let (boxed, held) = match generic_argument(&held, "Box") {
                    Some(inner) => (true, inner.clone()),
                    None => (false, held),
                };
                let (form, target) = form_of(&held);
                if boxed && form != Form::Owned {
                    return Err(syn::Error::new(ty.span(), "a `Box` holds an owned view, not an `Arc` or a `Ref`"));
                }
                let recursion = recursion.spec();
                if join && (recursion.is_some() || form == Form::Graph) {
                    return Err(syn::Error::new(
                        span,
                        "`join` selects the referenced row in the query of this view; a recursive reference and a \
                         reference into a graph load with queries of their own",
                    ));
                }
                if recursion.is_some() && form == Form::Graph {
                    return Err(syn::Error::new(
                        span,
                        "a reference into a graph loads the whole graph by itself; it takes no `depth` or `recursive`",
                    ));
                }
                if let Some(RecursionSpec::Cte(Some(_))) = recursion {
                    return Err(syn::Error::new(
                        span,
                        "`recursive = \"cte\"` on a reference loads the whole chain, as chains can share rows; use \
                         `depth = n` alone to limit it",
                    ));
                }
                if recursion.is_some() && !optional {
                    return Err(syn::Error::new(
                        ty.span(),
                        "a recursive reference needs to be an `Option`, `None` at the end of the chain",
                    ));
                }
                set(&mut spec, FieldSpec::ToOne { fk, optional, target, form, boxed, recursion, join }, span)?;
            } else if meta.path.is_ident("embed") {
                let mut prefix = String::new();
                if meta.input.peek(syn::token::Paren) {
                    meta.parse_nested_meta(|inner| {
                        if inner.path.is_ident("prefix") {
                            prefix = inner.value()?.parse::<LitStr>()?.value();
                        } else {
                            return Err(inner.error("unknown `embed` attribute, expected `prefix`"));
                        }
                        Ok(())
                    })?;
                }
                set(&mut spec, FieldSpec::Embed { prefix, ty: ty.clone() }, span)?;
            } else {
                return Err(meta.error(
                    "unknown view attribute, expected `column`, `json`, `version`, `generated`, `computed`, `child`, \
                     `to_one` or `embed`",
                ));
            }
            Ok(())
        })?;
    }

    if computed {
        if spec.is_some() || column.is_some() || json || version || generated {
            return Err(syn::Error::new(
                span,
                "`computed` is a value that SQL selects by the field's name; it takes no `column`, `json`, `version`, \
                 `generated`, `child`, `to_one` or `embed`",
            ));
        }
        if matches!(member, Member::Unnamed) {
            return Err(syn::Error::new(span, "a computed field needs a name, the alias SQL selects it as"));
        }
        return Ok(ViewField {
            vis: field.vis.clone(),
            member,
            name,
            span,
            ty,
            spec: FieldSpec::Computed,
            version,
            generated,
            key,
        });
    }

    let spec = match (spec, column, json) {
        (Some(_), _, true) => {
            return Err(syn::Error::new(span, "`json` only applies to column fields"));
        }
        (Some(_), Some(_), _) => {
            return Err(syn::Error::new(
                span,
                "`column` only applies to column fields; use `fk` for `child` and `to_one`, or `prefix` for `embed`",
            ));
        }
        (Some(spec), None, false) => spec,
        (None, None, _) if matches!(member, Member::Unnamed) => {
            return Err(syn::Error::new(span, "a tuple field needs `#[view(column = \"...\")]` or `#[view(embed)]`"));
        }
        (None, column, json) => {
            let column = column.unwrap_or_else(|| name.clone());
            if json { FieldSpec::Json { column } } else { FieldSpec::Column { column } }
        }
    };

    if version && !matches!(spec, FieldSpec::Column { .. }) {
        return Err(syn::Error::new(span, "`version` applies to an integer column field"));
    }
    if generated {
        let integer = generic_argument(&ty, "Option").is_some_and(|inner| {
            matches!(inner, Type::Path(path) if path.path.segments.last().is_some_and(|segment| {
                ["i16", "i32", "i64", "u32", "u64"].iter().any(|name| segment.ident == name)
            }))
        });
        if version || !matches!(spec, FieldSpec::Column { .. }) || !integer {
            return Err(syn::Error::new(
                span,
                "`generated` applies to the key field, an `Option` of an integer that is `None` until the row is \
                 inserted",
            ));
        }
    }
    if key && !matches!(spec, FieldSpec::Embed { .. }) {
        return Err(syn::Error::new(
            span,
            "`key` marks an `embed` field whose struct holds the columns of the view's key; a column that is the \
             key needs no attribute",
        ));
    }
    Ok(ViewField { vis: field.vis.clone(), member, name, span, ty, spec, version, generated, key })
}

fn parse_child(meta: &syn::meta::ParseNestedMeta<'_>, ty: &Type) -> syn::Result<ChildSpec> {
    let span = meta.path.span();
    let mut fk = None;
    let mut order_by = Vec::new();
    let mut through = None;
    let mut target = None;
    let mut index = None;
    let mut map_key = None;
    let mut recursive = Recursive::default();
    meta.parse_nested_meta(|inner| {
        let string = || -> syn::Result<String> { Ok(inner.value()?.parse::<LitStr>()?.value()) };
        if inner.path.is_ident("fk") {
            fk = Some(string()?);
        } else if inner.path.is_ident("order_by") {
            let lit = inner.value()?.parse::<LitStr>()?;
            order_by = parse_order_by(&lit)?;
        } else if inner.path.is_ident("through") {
            through = Some(string()?);
        } else if inner.path.is_ident("target") {
            target = Some(string()?);
        } else if inner.path.is_ident("index") {
            index = Some(string()?);
        } else if inner.path.is_ident("key") {
            map_key = Some(string()?);
        } else if recursive.parse(&inner)? {
        } else {
            return Err(inner.error(
                "unknown `child` attribute, expected `fk`, `order_by`, `through`, `target`, `index`, `key`, \
                 `depth` or `recursive`",
            ));
        }
        Ok(())
    })?;

    let fk = fk.ok_or_else(|| syn::Error::new(span, "`child` needs `fk = \"...\"`"))?;
    let through = match (through, target) {
        (Some(table), Some(target)) => Some((table, target)),
        (None, None) => None,
        _ => return Err(syn::Error::new(span, "`through` and `target` need to be used together")),
    };

    let (element, map_key_type) = match (generic_argument(ty, "Vec"), map_arguments(ty)) {
        (Some(element), _) => {
            if map_key.is_some() {
                return Err(syn::Error::new(ty.span(), "`key` needs a `BTreeMap` or `HashMap` field"));
            }
            (element.clone(), None)
        }
        (None, Some((key, value))) => {
            if map_key.is_none() {
                return Err(syn::Error::new(span, "a map collection needs `key = \"...\"`, the column of the map key"));
            }
            if index.is_some() {
                return Err(syn::Error::new(span, "`index` places the elements of a `Vec`, not of a map"));
            }
            (value.clone(), Some(key.clone()))
        }
        (None, None) => {
            return Err(syn::Error::new(
                ty.span(),
                "a `child` field needs to be a `Vec` of a view, or a `BTreeMap` or `HashMap` of views",
            ));
        }
    };

    let recursion = recursive.spec();
    if generic_argument(&element, "Box").is_some() {
        return Err(syn::Error::new(
            element.span(),
            "a collection holds its elements by value; `Box` is for to-one references",
        ));
    }
    let (form, element) = form_of(&element);
    if form != Form::Owned && map_key_type.is_some() {
        return Err(syn::Error::new(ty.span(), "the values of a map collection need to be owned views"));
    }
    if form == Form::Graph && recursion.is_some() {
        return Err(syn::Error::new(
            span,
            "a graph collection loads the whole graph by itself; it takes no `depth` or `recursive`",
        ));
    }
    Ok(ChildSpec { form, fk, order_by, element, map_key_type, through, index, map_key, recursion })
}

/// The key and value types of `BTreeMap<K, V>` or `HashMap<K, V>`.
fn map_arguments(ty: &Type) -> Option<(&Type, &Type)> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "BTreeMap" && segment.ident != "HashMap" {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else { return None };
    let mut types = args.args.iter().filter_map(|arg| match arg {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    });
    Some((types.next()?, types.next()?))
}

fn parse_order_by(lit: &LitStr) -> syn::Result<Vec<(String, bool)>> {
    let mut result = Vec::new();
    for term in lit.value().split(',') {
        let parts: Vec<&str> = term.split_whitespace().collect();
        match parts.as_slice() {
            [column] => result.push((column.to_string(), false)),
            [column, dir] if dir.eq_ignore_ascii_case("asc") => result.push((column.to_string(), false)),
            [column, dir] if dir.eq_ignore_ascii_case("desc") => result.push((column.to_string(), true)),
            _ => {
                return Err(syn::Error::new(
                    lit.span(),
                    "`order_by` is a comma separated list of columns, each optionally followed by `asc` or `desc`",
                ));
            }
        }
    }
    Ok(result)
}

/// The type argument of `Wrapper<T>`, e.g. `Vec` or `Option`.
fn generic_argument<'a>(ty: &'a Type, wrapper: &str) -> Option<&'a Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != wrapper {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else { return None };
    match args.args.first()? {
        GenericArgument::Type(inner) if args.args.len() == 1 => Some(inner),
        _ => None,
    }
}

/// The `ValueType` of a column field of Rust type `ty`: nullable for `Option`, a list for
/// `Vec` (except `Vec<u8>`), and a scalar named after the last path segment of the type.
fn value_type(ty: &Type, json: bool) -> TokenStream2 {
    let (nullable, ty) = match generic_argument(ty, "Option") {
        Some(inner) => (true, inner),
        None => (false, ty),
    };
    let name = |ty: &Type| match ty {
        Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        Type::Reference(reference) => match &*reference.elem {
            Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        },
        _ => None,
    };
    let (list, ty) = match generic_argument(ty, "Vec") {
        Some(inner) if name(inner).as_deref() != Some("u8") => (true, inner),
        _ => (false, ty),
    };
    let scalar = if json {
        quote! { Json }
    } else if generic_argument(ty, "Vec").is_some() {
        // What is left of a `Vec` is a `Vec<u8>`
        quote! { Bytes }
    } else {
        match name(ty).as_deref() {
            Some("bool") => quote! { Boolean },
            Some("i8" | "i16" | "i32" | "u8" | "u16") => quote! { Int },
            Some("i64" | "u32" | "u64" | "i128" | "u128" | "isize" | "usize") => quote! { BigInt },
            Some("f32" | "f64") => quote! { Float },
            Some("String" | "str" | "char") => quote! { String },
            Some("Uuid") => quote! { Uuid },
            Some("NaiveDate") => quote! { Date },
            Some("NaiveTime") => quote! { Time },
            Some("DateTime") => quote! { DateTime },
            Some("NaiveDateTime") => quote! { NaiveDateTime },
            Some("Decimal" | "BigDecimal") => quote! { Decimal },
            Some("Value") => quote! { Json },
            Some(other) => quote! { Other(#other) },
            None => quote! { Other("Unknown") },
        }
    };
    quote! {
        __mabat::__private::ValueType {
            scalar: __mabat::__private::Scalar::#scalar,
            nullable: #nullable,
            list: #list,
        }
    }
}

fn field_shape(field: &ViewField) -> TokenStream2 {
    let name = &field.name;
    let kind = match &field.spec {
        FieldSpec::Column { column } => {
            let ty = value_type(&field.ty, false);
            quote! { __mabat::__private::FieldKind::Column { column: #column, ty: #ty } }
        }
        FieldSpec::Json { column } => {
            let ty = value_type(&field.ty, true);
            quote! { __mabat::__private::FieldKind::Column { column: #column, ty: #ty } }
        }
        FieldSpec::Computed => {
            let ty = value_type(&field.ty, false);
            quote! { __mabat::__private::FieldKind::Computed { ty: #ty } }
        }
        FieldSpec::Embed { prefix, ty } => quote! {
            __mabat::__private::FieldKind::Embedded {
                column_prefix: #prefix,
                shape: <#ty as __mabat::Embedded>::shape,
            }
        },
        FieldSpec::Child(child) => {
            let ChildSpec { fk, order_by, element, through, index, map_key, recursion, form, .. } = &**child;
            let graph = *form == Form::Graph;
            let order_by = order_by.iter().map(|(column, descending)| {
                quote! { __mabat::__private::OrderBy { column: #column, descending: #descending } }
            });
            let option = |value: &Option<String>| match value {
                Some(value) => quote! { ::core::option::Option::Some(#value) },
                None => quote! { ::core::option::Option::None },
            };
            let through = match through {
                Some((table, target)) => quote! {
                    ::core::option::Option::Some(__mabat::__private::Through { table: #table, target: #target })
                },
                None => quote! { ::core::option::Option::None },
            };
            let index = option(index);
            let map_key = option(map_key);
            let recursion = recursion_tokens(recursion);
            quote! {
                __mabat::__private::FieldKind::Child(__mabat::__private::Child {
                    fk: #fk,
                    order_by: &[#(#order_by),*],
                    shape: <#element as __mabat::View>::shape,
                    through: #through,
                    index: #index,
                    map_key: #map_key,
                    recursion: #recursion,
                    graph: #graph,
                })
            }
        }
        FieldSpec::ToOne { fk, optional, target, form, recursion, join, .. } => {
            let graph = *form == Form::Graph;
            let recursion = recursion_tokens(recursion);
            quote! {
                __mabat::__private::FieldKind::ToOne {
                    fk: #fk,
                    optional: #optional,
                    shape: <#target as __mabat::View>::shape,
                    graph: #graph,
                    recursion: #recursion,
                    join: #join,
                }
            }
        }
    };
    quote! { __mabat::__private::Field { name: #name, kind: #kind } }
}

/// Where the fields being generated are, which decides how their aliases and field indices
/// are written.
#[derive(Clone, Copy)]
enum Scope<'a> {
    /// The fields of a view or of a variant table: aliases are the field names, and the
    /// field index of a field is its own.
    Row,
    /// Fields in the row of the containing view, under the runtime `prefix` followed by the
    /// given text: embedded structs and variants stored in columns. Field indices are the
    /// `field_index` argument.
    Prefixed(&'a str),
}

impl Scope<'_> {
    fn alias(&self, name: &str) -> TokenStream2 {
        match self {
            Scope::Row => quote! { #name },
            Scope::Prefixed(text) => {
                let suffix = format!("{text}{name}");
                quote! { &::std::format!("{}{}", prefix, #suffix) }
            }
        }
    }

    fn embed_prefix(&self, name: &str) -> TokenStream2 {
        match self {
            Scope::Row => {
                let prefix = format!("{name}.");
                quote! { #prefix }
            }
            Scope::Prefixed(text) => {
                let suffix = format!("{text}{name}.");
                quote! { &::std::format!("{}{}", prefix, #suffix) }
            }
        }
    }

    fn field_index(&self, index: usize) -> TokenStream2 {
        match self {
            Scope::Row => quote! { #index },
            Scope::Prefixed(_) => quote! { field_index },
        }
    }
}

/// The expression that decodes a field from `row` and `node`.
fn decode_value(field: &ViewField, index: usize, scope: Scope<'_>) -> TokenStream2 {
    let ty = &field.ty;
    let name = &field.name;
    let alias = scope.alias(name);
    match &field.spec {
        FieldSpec::Column { .. } | FieldSpec::Computed => match generic_argument(ty, "Option") {
            Some(inner) => quote! { __mabat::__private::optional_column::<#inner, __Backend>(row, node, #alias)? },
            None => quote! { __mabat::__private::column::<#ty, __Backend>(row, node, #alias)? },
        },
        FieldSpec::Json { .. } => match generic_argument(ty, "Option") {
            Some(inner) => quote! {
                __mabat::__private::optional_column::<__mabat::__private::Json<#inner>, __Backend>(row, node, #alias)?
                    .map(|json| json.0)
            },
            None => {
                quote! { __mabat::__private::column::<__mabat::__private::Json<#ty>, __Backend>(row, node, #alias)?.0 }
            }
        },
        FieldSpec::Embed { ty, .. } => {
            let prefix = scope.embed_prefix(name);
            let field_index = scope.field_index(index);
            quote! { <#ty as __mabat::EmbeddedDecoder<__Backend>>::decode_embedded(row, node, #prefix, #field_index)? }
        }
        FieldSpec::Child(child) => {
            let element = &child.element;
            match (&child.map_key_type, child.form) {
                (Some(key), _) => quote! { __mabat::__private::map::<#key, #element, #ty, _>(row, node, #index)? },
                (None, Form::Owned) => quote! { __mabat::__private::children::<#element, _>(row, node, #index)? },
                (None, Form::Shared) => {
                    quote! { __mabat::__private::shared_children::<#element, _>(row, node, #index)? }
                }
                (None, Form::Graph) => quote! { __mabat::__private::references::<#element, _>(row, node, #index)? },
            }
        }
        FieldSpec::ToOne { optional, target, form, boxed, .. } => {
            let ref_alias = format!("$ref.{name}");
            let helper = match (form, optional) {
                (Form::Owned, true) => quote! { to_one::<#target, _>(row, node, #index, #ref_alias) },
                (Form::Owned, false) => quote! { to_one_required::<#target, _>(row, node, #index, #ref_alias) },
                (Form::Shared, true) => quote! { shared_to_one::<#target, _>(row, node, #index, #ref_alias) },
                (Form::Shared, false) => quote! { shared_to_one_required::<#target, _>(row, node, #index, #ref_alias) },
                (Form::Graph, true) => quote! { reference::<#target, _>(row, node, #ref_alias) },
                (Form::Graph, false) => quote! { reference_required::<#target, _>(row, node, #ref_alias) },
            };
            match (boxed, optional) {
                (false, _) => quote! { __mabat::__private::#helper? },
                (true, true) => quote! { __mabat::__private::#helper?.map(::std::boxed::Box::new) },
                (true, false) => quote! { ::std::boxed::Box::new(__mabat::__private::#helper?) },
            }
        }
    }
}

/// The expression that decodes a field from `row` and `node` as JSON.
fn json_value(field: &ViewField, index: usize, scope: Scope<'_>) -> TokenStream2 {
    let ty = &field.ty;
    let name = &field.name;
    let alias = scope.alias(name);
    // A column through its type's `Serialize`, chosen by `JsonProbe`
    let probe = |ty: &Type, alias: TokenStream2| {
        quote! {{
            #[allow(unused_imports)]
            use __mabat::__private::{JsonFallback as _, JsonViaSerialize as _};
            (&__mabat::__private::JsonProbe::<#ty, __Backend>::NEW).json_column(row, node, #alias)
        }}
    };
    match &field.spec {
        FieldSpec::Column { .. } | FieldSpec::Computed => {
            let inner = generic_argument(ty, "Option").unwrap_or(ty);
            let value = probe(inner, alias);
            quote! { #value? }
        }
        FieldSpec::Json { .. } => quote! { __mabat::__private::json_raw::<__Backend>(row, node, #alias)? },
        FieldSpec::Embed { ty, .. } => {
            let prefix = scope.embed_prefix(name);
            let field_index = scope.field_index(index);
            quote! {
                <#ty as __mabat::EmbeddedDecoder<__Backend>>::decode_embedded_json(row, node, #prefix, #field_index)?
            }
        }
        FieldSpec::Child(child) => {
            let element = &child.element;
            match &child.map_key_type {
                Some(key) => {
                    let key = probe(key, quote! { alias });
                    quote! {
                        __mabat::__private::json_map::<#element, _>(row, node, #index, |row, node, alias| #key)?
                    }
                }
                None => quote! { __mabat::__private::json_children::<#element, _>(row, node, #index)? },
            }
        }
        FieldSpec::ToOne { optional, target, .. } => {
            let ref_alias = format!("$ref.{name}");
            quote! { __mabat::__private::json_to_one::<#target, _>(row, node, #index, #ref_alias, #optional)? }
        }
    }
}

/// The expression that collects the JSON fields of a struct or variant: those the plan
/// selected if `selected`, else all of them.
fn json_fields(fields: &[ViewField], scope: Scope<'_>, selected: bool) -> TokenStream2 {
    let pushes = fields.iter().enumerate().map(|(index, field)| {
        let value = json_value(field, index, scope);
        // The JSON name of a tuple field, which GraphQL cannot name by its position
        let name = if field.name.starts_with(|c: char| c.is_ascii_digit()) {
            format!("_{}", field.name)
        } else {
            field.name.clone()
        };
        let push = quote! { fields.push((::std::string::String::from(#name), #value)); };
        if selected {
            quote! { if node.selected(#index) { #push } }
        } else {
            push
        }
    });
    quote! {{
        #[allow(unused_mut)]
        let mut fields = ::std::vec::Vec::new();
        #(#pushes)*
        fields
    }}
}

/// The statement that writes a field, whose value is the reference `value`, to `row`. In a
/// prefixed scope, column names start with the runtime `prefix`.
fn write_value(field: &ViewField, index: usize, value: TokenStream2, scope: Scope<'_>) -> TokenStream2 {
    let column = |name: &str| match scope {
        Scope::Row => quote! { ::std::string::String::from(#name) },
        Scope::Prefixed(_) => quote! { ::std::format!("{}{}", prefix, #name) },
    };
    let probes = quote! {
        #[allow(unused_imports)]
        use __mabat::__private::{
            JsonWriteFallback as _, JsonWriteViaSerialize as _, WriteFallback as _, WriteOwned as _,
            WriteOwnedFallback as _, WriteViaEncode as _,
        };
    };
    let borrow = |ty: &Type, value: TokenStream2| quote! { ::core::borrow::Borrow::<#ty>::borrow(#value) };
    match &field.spec {
        // Not a column of the table: never written
        FieldSpec::Computed => quote! {},
        FieldSpec::Column { column: name } => {
            let ty = &field.ty;
            let column = column(name);
            // Kept for a batch if the type can be cloned, else encoded only
            quote! {{
                #probes
                let column = #column;
                if !(&__mabat::__private::OwnedProbe::<#ty, __Backend>::NEW).write_owned(row, &column, #value)? {
                    (&__mabat::__private::WriteProbe::<#ty, __Backend>::NEW).write_column(row, column, #value)?;
                }
            }}
        }
        FieldSpec::Json { column: name } => {
            let ty = &field.ty;
            let column = column(name);
            quote! {{ #probes (&__mabat::__private::JsonWriteProbe::<#ty, __Backend>::NEW).write_json(row, #column, #value)?; }}
        }
        FieldSpec::Embed { prefix: name, ty } => {
            let prefix = match scope {
                Scope::Row => quote! { #name },
                Scope::Prefixed(_) => quote! { &::std::format!("{}{}", prefix, #name) },
            };
            let field_index = scope.field_index(index);
            quote! { <#ty as __mabat::EmbeddedEncoder<__Backend>>::write_embedded(#value, row, #prefix, #field_index)?; }
        }
        FieldSpec::Child(child) => {
            let element = &child.element;
            if child.form == Form::Graph {
                // Written by `save_graph`, which knows the keys of the elements
                return quote! { row.graph_collection::<#element>(#index, &(#value)[..]); };
            }
            let element_value = borrow(element, quote! { element });
            let target_key = quote! { __mabat::__private::target_key::<#element, __Backend>(#element_value)? };
            let map_key = |row: TokenStream2| match (&child.map_key, &child.map_key_type) {
                (Some(name), Some(key)) => quote! {
                    #probes
                    if !(&__mabat::__private::OwnedProbe::<#key, __Backend>::NEW).write_owned(&mut #row, #name, key)? {
                        (&__mabat::__private::WriteProbe::<#key, __Backend>::NEW)
                            .write_column(&mut #row, ::std::string::String::from(#name), key)?;
                    }
                },
                _ => quote! {},
            };
            let pairs = if child.map_key_type.is_some() {
                quote! { (#value).iter() }
            } else {
                quote! { (#value).iter().map(|element| ((), element)) }
            };
            if child.through.is_some() {
                let set_map_key = map_key(quote! { link });
                quote! {{
                    let mut links = ::std::vec::Vec::new();
                    #[allow(unused_variables)]
                    for (key, element) in #pairs {
                        let mut link = __mabat::__private::RowWrite::<__Backend>::new(
                            <#element as __mabat::View>::shape(),
                            row.batch(),
                        );
                        link.set_key(::core::option::Option::Some(#target_key));
                        #set_map_key
                        links.push(link);
                    }
                    row.links(#index, links);
                }}
            } else {
                let set_map_key = map_key(quote! { element_row });
                quote! {{
                    let mut rows = ::std::vec::Vec::new();
                    #[allow(unused_variables)]
                    for (key, element) in #pairs {
                        #[allow(unused_mut)]
                        let mut element_row =
                            <#element as __mabat::ViewEncoder<__Backend>>::write(#element_value, row.batch())?;
                        #set_map_key
                        rows.push(element_row);
                    }
                    row.collection(#index, rows);
                }}
            }
        }
        FieldSpec::ToOne { fk, form, optional, target, .. } => {
            if *form == Form::Graph {
                // Written by `save_graph`, which knows the key of the entity
                let reference = if *optional {
                    quote! { *(#value) }
                } else {
                    quote! { ::core::option::Option::Some(*(#value)) }
                };
                return quote! { row.graph_reference::<#target>(#fk, #reference, #optional); };
            }
            let referenced = reference_key(field, value);
            quote! { row.reference(#fk, #referenced)?; }
        }
    }
}

/// The expression of the key referenced by a to-one field whose value is the reference
/// `value`: an `Option<Key>`, `None` for a reference that is `None`.
fn reference_key(field: &ViewField, value: TokenStream2) -> TokenStream2 {
    let FieldSpec::ToOne { optional, target, .. } = &field.spec else { unreachable!("a to-one field") };
    let key = |value: TokenStream2| {
        quote! { __mabat::__private::target_key::<#target, __Backend>(::core::borrow::Borrow::<#target>::borrow(#value))? }
    };
    if *optional {
        let key = key(quote! { target });
        quote! {
            match #value {
                ::core::option::Option::Some(target) => ::core::option::Option::Some(#key),
                ::core::option::Option::None => ::core::option::Option::None,
            }
        }
    } else {
        let key = key(value);
        quote! { ::core::option::Option::Some(#key) }
    }
}

/// The statement that writes a field of a view if it changed from `before`, for
/// `ViewEncoder::write_changes`.
fn change_value(field: &ViewField, index: usize) -> TokenStream2 {
    let member = match &field.member {
        Member::Named(member) => quote! { #member },
        Member::Unnamed => quote! { #index },
    };
    let (after, before) = (quote! { &self.#member }, quote! { &before.#member });
    let changed = |ty: &Type| {
        quote! {{
            #[allow(unused_imports)]
            use __mabat::__private::{ChangeFallback as _, ChangeViaEq as _};
            (&__mabat::__private::ChangeProbe::<#ty>::NEW).changed(#after, #before)
        }}
    };
    let write = write_value(field, index, after.clone(), Scope::Row);
    match &field.spec {
        FieldSpec::Computed => quote! {},
        FieldSpec::Column { .. } | FieldSpec::Json { .. } => {
            let changed = changed(&field.ty);
            quote! { if #changed { #write } }
        }
        FieldSpec::Embed { ty, .. } => {
            let changed = changed(ty);
            quote! { if #changed { #write } }
        }
        FieldSpec::ToOne { fk, form, .. } => {
            if *form == Form::Graph {
                return write;
            }
            let (after_key, before_key) = (reference_key(field, after), reference_key(field, before));
            quote! {{
                let after_key = #after_key;
                if after_key != #before_key {
                    row.reference(#fk, after_key)?;
                }
            }}
        }
        FieldSpec::Child(child) => {
            if child.form == Form::Graph {
                return write;
            }
            let element = &child.element;
            let borrow = quote! { ::core::borrow::Borrow::<#element>::borrow(element) };
            let pairs = |value: &TokenStream2| match &child.map_key_type {
                Some(_) => {
                    quote! { (#value).iter().map(|(key, element)| (key, #borrow)).collect::<::std::vec::Vec<_>>() }
                }
                None => quote! { (#value).iter().map(|element| ((), #borrow)).collect::<::std::vec::Vec<_>>() },
            };
            let (after_pairs, before_pairs) = (pairs(&after), pairs(&before));
            let key_changed = |after_key: TokenStream2, before_key: TokenStream2| match &child.map_key_type {
                Some(key) => quote! {{
                    #[allow(unused_imports)]
                    use __mabat::__private::{ChangeFallback as _, ChangeViaEq as _};
                    (&__mabat::__private::ChangeProbe::<#key>::NEW).changed(#after_key, #before_key)
                }},
                None => quote! { false },
            };
            if child.through.is_some() {
                // The links are replaced if the linked keys or the map keys differ
                let changed_key = key_changed(quote! { a.0 }, quote! { b.0 });
                quote! {{
                    let after_pairs = #after_pairs;
                    let before_pairs = #before_pairs;
                    let mut changed = after_pairs.len() != before_pairs.len();
                    for (a, b) in after_pairs.iter().zip(&before_pairs) {
                        let (a_key, b_key) = (
                            __mabat::__private::target_key::<#element, __Backend>(a.1)?,
                            __mabat::__private::target_key::<#element, __Backend>(b.1)?,
                        );
                        changed |= a_key != b_key || #changed_key;
                    }
                    if changed { #write }
                }}
            } else {
                let set_map_key = match (&child.map_key, &child.map_key_type) {
                    (Some(name), Some(key)) => {
                        let changed_key = key_changed(quote! { after_pairs[i].0 }, quote! { before_pairs[j].0 });
                        quote! {
                            let changed = match j {
                                ::core::option::Option::Some(j) => #changed_key,
                                ::core::option::Option::None => true,
                            };
                            if changed {
                                #[allow(unused_imports)]
                                use __mabat::__private::{WriteFallback as _, WriteViaEncode as _};
                                (&__mabat::__private::WriteProbe::<#key, __Backend>::NEW)
                                    .write_column(element_row, ::std::string::String::from(#name), after_pairs[i].0)?;
                            }
                        }
                    }
                    _ => quote! {},
                };
                quote! {{
                    let after_pairs = #after_pairs;
                    let before_pairs = #before_pairs;
                    let (rows, removed) = __mabat::__private::changes::<#element, __Backend>(
                        after_pairs.iter().map(|pair| pair.1).collect(),
                        before_pairs.iter().map(|pair| pair.1).collect(),
                        #[allow(unused_variables)]
                        |element_row, i, j| {
                            #set_map_key
                            ::core::result::Result::Ok(())
                        },
                    )?;
                    row.collection(#index, rows);
                    row.removed(#index, removed);
                }}
            }
        }
    }
}

/// The statement that writes back what saving produced into a field of a view: its version,
/// or the versions of the elements of an owned collection.
fn written_value(field: &ViewField, index: usize, view: &str) -> TokenStream2 {
    let member = match &field.member {
        Member::Named(member) => quote! { #member },
        Member::Unnamed => quote! { #index },
    };
    if field.generated {
        return quote! {
            if let ::core::option::Option::Some(key) = written.generated_key() {
                self.#member = ::core::option::Option::Some(::core::convert::TryFrom::try_from(key).map_err(|_| {
                    __mabat::Error::Write {
                        view: #view,
                        message: ::std::string::String::from("the generated key does not fit its field"),
                    }
                })?);
            }
        };
    }
    if field.version {
        return quote! {
            if let ::core::option::Option::Some(version) = written.version() {
                self.#member = ::core::convert::TryFrom::try_from(version).map_err(|_| __mabat::Error::Write {
                    view: #view,
                    message: ::std::string::String::from("the new version does not fit its field"),
                })?;
            }
        };
    }
    match &field.spec {
        FieldSpec::Child(child) if child.through.is_none() && child.form == Form::Owned => {
            let element = &child.element;
            let elements = if child.map_key_type.is_some() {
                quote! { self.#member.values_mut() }
            } else {
                quote! { self.#member.iter_mut() }
            };
            quote! {
                for (element, written) in #elements.zip(written.collection(#index)) {
                    <#element as __mabat::ViewEncoder<__Backend>>::written(element, written)?;
                }
            }
        }
        _ => quote! {},
    }
}

/// The statement that describes the Rust type of a field to `description`.
fn describe_value(field: &ViewField, index: usize, scope: Scope<'_>) -> TokenStream2 {
    let ty = &field.ty;
    let name = &field.name;
    let alias = scope.alias(name);
    let optional = generic_argument(ty, "Option");
    let is_optional = optional.is_some();
    match &field.spec {
        FieldSpec::Column { .. } | FieldSpec::Computed => quote! { description.column::<#ty>(#alias, #is_optional); },
        FieldSpec::Json { .. } => {
            let inner = optional.unwrap_or(ty);
            quote! { description.column::<__mabat::__private::Json<#inner>>(#alias, #is_optional); }
        }
        FieldSpec::Embed { ty, .. } => {
            let prefix = scope.embed_prefix(name);
            let field_index = scope.field_index(index);
            quote! { <#ty as __mabat::EmbeddedDecoder<__Backend>>::describe_embedded(description, #prefix, #field_index); }
        }
        FieldSpec::Child(child) => {
            let element = &child.element;
            match &child.map_key_type {
                None => quote! { description.view::<#element>(#index); },
                Some(key) => quote! { description.map::<#key, #element>(#index); },
            }
        }
        FieldSpec::ToOne { target, .. } => quote! { description.view::<#target>(#index); },
    }
}

/// The expression that builds a struct or variant from its decoded fields.
fn construct(path: TokenStream2, style: Style, fields: &[ViewField], scope: Scope<'_>) -> TokenStream2 {
    let values = fields.iter().enumerate().map(|(index, field)| {
        let value = decode_value(field, index, scope);
        match &field.member {
            Member::Named(ident) => quote! { #ident: #value },
            Member::Unnamed => value,
        }
    });
    match style {
        Style::Unit => path,
        Style::Named => quote! { #path { #(#values),* } },
        Style::Tuple => quote! { #path ( #(#values),* ) },
    }
}

/// The databases decoders are generated for: the name in `#[view(databases = "...")]`, the
/// facade's macro that keeps the decoder when the database's feature is enabled, and the
/// database type.
const BACKENDS: [(&str, &str, &str); 3] =
    [("postgres", "__if_postgres", "Postgres"), ("mysql", "__if_mysql", "MySql"), ("sqlite", "__if_sqlite", "Sqlite")];

/// The databases a view is decoded on, by their position in [`BACKENDS`].
#[derive(Clone, Copy)]
struct Databases([bool; 3]);

impl Databases {
    const ALL: Databases = Databases([true; 3]);

    fn parse(lit: &LitStr) -> syn::Result<Databases> {
        let mut databases = [false; 3];
        for name in lit.value().split(',').map(str::trim) {
            let position = BACKENDS.iter().position(|(n, _, _)| *n == name).ok_or_else(|| {
                syn::Error::new(
                    lit.span(),
                    format!("unknown database `{name}`, expected `postgres`, `mysql` or `sqlite`"),
                )
            })?;
            databases[position] = true;
        }
        Ok(Databases(databases))
    }
}

/// An item for each database, kept by the facade only for the enabled ones. `make` gets the
/// path of the database type; generated bodies refer to it as `__Backend`.
fn per_backend(databases: Databases, make: impl Fn(&TokenStream2) -> TokenStream2) -> TokenStream2 {
    let items = BACKENDS.iter().zip(databases.0).filter(|(_, on)| *on).map(|((_, gate, ty), _)| {
        let gate = Ident::new(gate, Span::call_site());
        let ty = Ident::new(ty, Span::call_site());
        let item = make(&quote! { __mabat::__private::#ty });
        quote! { __mabat::#gate! { #item } }
    });
    quote! { #(#items)* }
}

fn expand_view(
    ident: &Ident,
    table: &str,
    key: &str,
    filterable: &[(String, Option<Type>)],
    fields: &[ViewField],
    databases: Databases,
) -> syn::Result<TokenStream2> {
    let view_name = ident.to_string();
    let count = fields.len();
    let shapes = fields.iter().map(field_shape);
    let value = construct(quote! { Self }, Style::Named, fields, Scope::Row);
    let describers = fields.iter().enumerate().map(|(index, field)| describe_value(field, index, Scope::Row));
    let visits = fields.iter().enumerate().filter_map(|(index, field)| {
        let (target, entity) = match &field.spec {
            FieldSpec::Child(child) => (&child.element, child.form == Form::Graph),
            FieldSpec::ToOne { target, form, .. } => (target, *form == Form::Graph),
            _ => return None,
        };
        Some(quote! { __mabat::__private::graph_visit::<#target, _>(node, #index, graph, #entity)?; })
    });
    let navigation = navigation(ident, fields);

    let describers: Vec<TokenStream2> = describers.collect();
    let visits: Vec<TokenStream2> = visits.collect();
    let json = json_fields(fields, Scope::Row, true);
    let writes: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let value = match &field.member {
                Member::Named(member) => quote! { &self.#member },
                Member::Unnamed => quote! { &self.#index },
            };
            match (&field.spec, field.version) {
                (FieldSpec::Column { column }, true) => quote! { row.version(#column, *#value)?; },
                // A generated key is written once the database has generated it
                _ if field.generated => {
                    let write = write_value(field, index, value.clone(), Scope::Row);
                    quote! { if (#value).is_some() { #write } }
                }
                _ => write_value(field, index, value, Scope::Row),
            }
        })
        .collect();
    let view_name_str = ident.to_string();
    let changes: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| match (&field.spec, field.version, &field.member) {
            (FieldSpec::Column { column }, true, Member::Named(member)) => {
                quote! { row.version(#column, self.#member)?; }
            }
            _ => change_value(field, index),
        })
        .collect();
    let written_back: Vec<TokenStream2> =
        fields.iter().enumerate().map(|(index, field)| written_value(field, index, &view_name_str)).collect();
    // The key of a value is its key field. A composite key, `key = "order_id, line_no"`, has a
    // field for each of its columns, or none
    let key_columns: Vec<&str> = key.split(',').map(str::trim).collect();
    let field_of =
        |column: &str| fields.iter().find(|f| matches!(&f.spec, FieldSpec::Column { column: c } if c == column));
    let composite: Option<Vec<&ViewField>> =
        if key_columns.len() > 1 { key_columns.iter().map(|column| field_of(column)).collect() } else { None };
    let key_field = if key_columns.len() > 1 { None } else { field_of(key) };
    // A struct of the key, embedded: `#[view(embed, key)] id: OrderLineId`
    let key_struct = fields.iter().find(|f| f.key);
    if let (Some(field), true) = (key_struct, key_field.is_some() || composite.is_some()) {
        return Err(syn::Error::new(field.span, "the columns of the key already have fields; remove `key`"));
    }
    let in_key =
        |f: &ViewField| matches!(&f.spec, FieldSpec::Column { column } if key_columns.contains(&column.as_str()));
    if let Some(field) = fields.iter().find(|f| f.generated && !in_key(f)) {
        let message = if key_columns.len() > 1 {
            format!("`generated` applies to a field of a column of the key, `{key}`")
        } else {
            format!("`generated` applies to the key field, the field of the key column `{key}`")
        };
        return Err(syn::Error::new(field.span, message));
    }
    // The database generates one column of a composite key, the application assigns the others
    if let Some(field) = fields.iter().filter(|f| f.generated).nth(1) {
        return Err(syn::Error::new(
            field.span,
            "the database generates one column of a key: an insert returns one generated value",
        ));
    }
    let generated_part = composite.as_ref().and_then(|parts| parts.iter().position(|f| f.generated));
    let generated = key_field.is_some_and(|f| f.generated) || generated_part.is_some();
    let generated_key = if generated {
        quote! {
            fn generated_key() -> bool {
                true
            }
        }
    } else {
        quote! {}
    };
    let generate = if generated {
        quote! { value.generated_key(); }
    } else {
        quote! {}
    };
    let describe_generated = if generated {
        quote! { description.generated_key(); }
    } else {
        quote! {}
    };
    // The views of the entities of a graph that the references lead to, directly or through
    // owned values
    let graph_types: Vec<TokenStream2> = fields
        .iter()
        .filter_map(|field| match &field.spec {
            FieldSpec::ToOne { target, form: Form::Graph, .. } => Some(quote! { types.entity::<#target>(); }),
            FieldSpec::Child(child) if child.form == Form::Graph => {
                let element = &child.element;
                Some(quote! { types.entity::<#element>(); })
            }
            FieldSpec::Child(child) if child.through.is_none() => {
                let element = &child.element;
                Some(quote! { types.owned::<#element>(); })
            }
            _ => None,
        })
        .collect();
    // The values of the other columns of a composite key with a generated column, which a new
    // row needs to make its key once the database has generated that column
    let set_generated_part = match (&composite, generated_part) {
        (Some(parts), Some(position)) => {
            let column = key_columns[position];
            let values = parts.iter().map(|field| {
                let ty = &field.ty;
                let member = match &field.member {
                    Member::Named(member) => quote! { #member },
                    Member::Unnamed => {
                        let index = syn::Index::from(field.name.parse::<usize>().unwrap_or(0));
                        quote! { #index }
                    }
                };
                if field.generated {
                    quote! { self.#member.map(::core::convert::Into::into) }
                } else {
                    quote! { (&__mabat::__private::KeyProbe::<#ty>::NEW).key(&self.#member) }
                }
            });
            quote! {{
                #[allow(unused_imports)]
                use __mabat::__private::{KeyFallback as _, KeyViaInto as _};
                row.generated_part(#position, #column, ::std::vec![#(#values),*]);
            }}
        }
        _ => quote! {},
    };
    let key_value = match key_field {
        Some(field) if field.generated => {
            let member = match &field.member {
                Member::Named(member) => quote! { #member },
                Member::Unnamed => quote! { 0 },
            };
            quote! { self.#member.map(::core::convert::Into::into) }
        }
        Some(field) => {
            let ty = &field.ty;
            let member = match &field.member {
                Member::Named(member) => quote! { #member },
                Member::Unnamed => quote! { 0 },
            };
            quote! {{
                #[allow(unused_imports)]
                use __mabat::__private::{KeyFallback as _, KeyViaInto as _};
                (&__mabat::__private::KeyProbe::<#ty>::NEW).key(&self.#member)
            }}
        }
        None if key_struct.is_some() => {
            let field = key_struct.expect("checked above");
            let ty = &field.ty;
            let member = match &field.member {
                Member::Named(member) => quote! { #member },
                Member::Unnamed => {
                    let index = syn::Index::from(field.name.parse::<usize>().unwrap_or(0));
                    quote! { #index }
                }
            };
            quote! {{
                #[allow(unused_imports)]
                use __mabat::__private::{KeyFallback as _, KeyViaInto as _};
                (&__mabat::__private::KeyProbe::<#ty>::NEW).key(&self.#member)
            }}
        }
        None => match &composite {
            // The values of the key fields, in the order of the key
            Some(parts) => {
                let parts = parts.iter().map(|field| {
                    let ty = &field.ty;
                    let member = match &field.member {
                        Member::Named(member) => quote! { #member },
                        Member::Unnamed => {
                            let index = syn::Index::from(field.name.parse::<usize>().unwrap_or(0));
                            quote! { #index }
                        }
                    };
                    if field.generated {
                        // `None` until the row is inserted
                        quote! { self.#member.map(::core::convert::Into::into) }
                    } else {
                        quote! { (&__mabat::__private::KeyProbe::<#ty>::NEW).key(&self.#member) }
                    }
                });
                quote! {{
                    #[allow(unused_imports)]
                    use __mabat::__private::{KeyFallback as _, KeyViaInto as _};
                    __mabat::__private::composite_key([#(#parts),*])
                }}
            }
            None => quote! { ::core::option::Option::None },
        },
    };
    // The type `by_key` takes: the type of the key field, any key without one
    let key_type = match key_field {
        Some(field) if field.generated => {
            let ty = generic_argument(&field.ty, "Option").unwrap_or(&field.ty);
            quote! { #ty }
        }
        Some(field) => {
            let ty = &field.ty;
            quote! { #ty }
        }
        None if key_struct.is_some() => {
            let ty = &key_struct.expect("checked above").ty;
            quote! { #ty }
        }
        None => match &composite {
            Some(parts) => {
                let types = parts.iter().map(|field| match field.generated {
                    true => generic_argument(&field.ty, "Option").unwrap_or(&field.ty),
                    false => &field.ty,
                });
                quote! { (#(#types,)*) }
            }
            None => quote! { __mabat::Key },
        },
    };
    let (columns_type, columns_value) = columns(ident, fields, filterable, databases);
    let filterable = filterable.iter().map(|(column, _)| column);
    let decoders = per_backend(databases, |backend| {
        quote! {
            impl __mabat::ViewDecoder<#backend> for #ident {
                fn decode(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                ) -> ::core::result::Result<Self, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    ::core::result::Result::Ok(#value)
                }

                #[allow(unused_variables)]
                fn describe(description: &mut __mabat::__private::Description<#backend>) {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #(#describers)*
                    #describe_generated
                }

                #[allow(unused_variables)]
                fn decode_graph(
                    node: &__mabat::__private::Node<#backend>,
                    graph: &mut __mabat::__private::GraphBuilder,
                    entity: bool,
                ) -> ::core::result::Result<(), __mabat::Error> {
                    if entity {
                        __mabat::__private::graph_store::<Self, _>(node, graph)?;
                    }
                    #(#visits)*
                    ::core::result::Result::Ok(())
                }

                #[allow(unused_variables)]
                fn decode_json(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                ) -> ::core::result::Result<__mabat::__private::JsonValue, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    ::core::result::Result::Ok(__mabat::__private::json_object(::core::option::Option::None, #json))
                }
            }

            impl __mabat::ViewEncoder<#backend> for #ident {
                fn key(&self) -> ::core::option::Option<__mabat::__private::Key> {
                    #key_value
                }

                #generated_key

                #[allow(unused_variables)]
                fn graph_types(types: &mut __mabat::__private::GraphTypes<#backend>) {
                    #(#graph_types)*
                }

                #[allow(unused_variables, unreachable_code)]
                fn write(
                    &self,
                    batch: bool,
                ) -> ::core::result::Result<__mabat::__private::RowWrite<#backend>, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    let mut value =
                        __mabat::__private::RowWrite::<#backend>::new(<Self as __mabat::View>::shape(), batch);
                    #generate
                    let row = &mut value;
                    #(#writes)*
                    row.set_key(<Self as __mabat::ViewEncoder<#backend>>::key(self));
                    #set_generated_part
                    ::core::result::Result::Ok(value)
                }

                #[allow(unused_variables, unreachable_code)]
                fn write_changes(
                    &self,
                    before: &Self,
                ) -> ::core::result::Result<__mabat::__private::RowWrite<#backend>, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    let mut value =
                        __mabat::__private::RowWrite::<#backend>::new(<Self as __mabat::View>::shape(), false);
                    #generate
                    value.update();
                    let row = &mut value;
                    #(#changes)*
                    row.set_key(<Self as __mabat::ViewEncoder<#backend>>::key(self));
                    #set_generated_part
                    ::core::result::Result::Ok(value)
                }

                #[allow(unused_variables)]
                fn written(&mut self, written: &__mabat::__private::Written) -> ::core::result::Result<(), __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #(#written_back)*
                    ::core::result::Result::Ok(())
                }
            }
        }
    });

    Ok(quote! {
        #navigation

        #columns_type

        impl __mabat::View for #ident {
            type Key = #key_type;
            type Columns = __Columns;

            fn columns() -> __Columns {
                #columns_value
            }

            fn shape() -> &'static __mabat::__private::ViewShape {
                static FIELDS: [__mabat::__private::Field; #count] = [#(#shapes),*];
                static SHAPE: __mabat::__private::ViewShape = __mabat::__private::ViewShape {
                    name: #view_name,
                    table: #table,
                    key_column: #key,
                    fields: &FIELDS,
                    filterable: &[#(#filterable),*],
                };
                &SHAPE
            }
        }

        #decoders
    })
}

/// The struct of the columns of a view that loads filter by, and its value: a typed column per
/// field that is a column, under the name of the field, then the `filterable` columns and the
/// foreign keys of references under their own names, when the name is free.
fn columns(
    owner: &Ident,
    fields: &[ViewField],
    filterable: &[(String, Option<Type>)],
    databases: Databases,
) -> (TokenStream2, TokenStream2) {
    // The set of databases a value of a type of the application is bound on
    let set = (["Pg", "My", "Lite"].iter().zip(databases.0).filter(|(_, on)| *on))
        .map(|(name, _)| Ident::new(name, Span::call_site()));
    let set = quote! { (#(__mabat::filter::#set,)*) };
    // A column of a type that a filter value has a variant for binds lists as one array
    let typed = |ty: &Type| {
        let ty = generic_argument(ty, "Option").unwrap_or(ty);
        let last = match ty {
            Type::Path(path) => path.path.segments.last(),
            _ => None,
        };
        let known = last.is_some_and(|segment| {
            let name = segment.ident.to_string();
            let plain = matches!(segment.arguments, syn::PathArguments::None);
            match name.as_str() {
                "bool" | "i16" | "i32" | "i64" | "f32" | "f64" | "String" | "Uuid" | "NaiveDateTime" | "NaiveDate" => {
                    plain
                }
                "DateTime" => generic_argument(ty, "DateTime").is_some_and(|zone| {
                    matches!(zone, Type::Path(path) if path.path.segments.last().is_some_and(|s| s.ident == "Utc"))
                }),
                _ => false,
            }
        });
        if known {
            quote! { __mabat::filter::Column<#ty> }
        } else {
            quote! { __mabat::filter::CustomColumn<#ty, #set> }
        }
    };
    let mut names: Vec<String> = Vec::new();
    let mut declared = Vec::new();
    let mut values = Vec::new();
    let mut add = |name: &str, column: &str, ty: TokenStream2, new: TokenStream2| {
        let Ok(member) = syn::parse_str::<Ident>(name) else { return };
        if names.iter().any(|n| n == name) {
            return;
        }
        names.push(name.to_string());
        let doc = format!("The column `{column}`.");
        declared.push(quote! { #[doc = #doc] pub #member: #ty });
        values.push(quote! { #member: #new });
    };
    for field in fields {
        if let (FieldSpec::Column { column }, Member::Named(_)) = (&field.spec, &field.member) {
            let ty = typed(&field.ty);
            add(&field.name, column, ty.clone(), quote! { <#ty>::new(#column) });
        }
    }
    for (column, ty) in filterable {
        match ty {
            Some(ty) => {
                let ty = typed(ty);
                add(column, column, ty.clone(), quote! { <#ty>::new(#column) });
            }
            None => add(column, column, quote! { __mabat::filter::Col }, quote! { __mabat::filter::Col::new(#column) }),
        }
    }
    for field in fields {
        if let FieldSpec::ToOne { fk, .. } = &field.spec {
            add(fk, fk, quote! { __mabat::filter::Col }, quote! { __mabat::filter::Col::new(#fk) });
        }
    }
    let doc = format!("The columns of `{owner}` that loads filter by.");
    let declared = quote! {
        #[doc = #doc]
        #[derive(Debug, Clone)]
        #[non_exhaustive]
        pub struct __Columns {
            #(#declared),*
        }
    };
    (declared, quote! { __Columns { #(#values),* } })
}

/// Methods that follow the references of a view's fields into a graph, named after the
/// fields: `task.parent(&graph)` for `parent: Option<Ref<Task>>`.
fn navigation(owner: &Ident, fields: &[ViewField]) -> TokenStream2 {
    let methods: Vec<TokenStream2> = fields
        .iter()
        .filter_map(|field| {
            let Member::Named(ident) = &field.member else { return None };
            let vis = &field.vis;
            let doc = format!("Follow `{}` in the graph.", field.name);
            let method = match &field.spec {
                FieldSpec::ToOne { form: Form::Graph, optional: true, target, .. } => quote! {
                    #vis fn #ident<'g, R>(&'g self, graph: &'g __mabat::Graph<R>) -> ::core::option::Option<&'g #target> {
                        self.#ident.map(|r| graph.get(r))
                    }
                },
                FieldSpec::ToOne { form: Form::Graph, optional: false, target, .. } => quote! {
                    #vis fn #ident<'g, R>(&'g self, graph: &'g __mabat::Graph<R>) -> &'g #target {
                        graph.get(self.#ident)
                    }
                },
                FieldSpec::Child(child) if child.form == Form::Graph => {
                    let target = &child.element;
                    quote! {
                        #vis fn #ident<'g, R>(
                            &'g self,
                            graph: &'g __mabat::Graph<R>,
                        ) -> impl ::core::iter::Iterator<Item = &'g #target> + 'g {
                            self.#ident.iter().map(move |r| graph.get(*r))
                        }
                    }
                }
                _ => return None,
            };
            Some(quote! { #[doc = #doc] #method })
        })
        .collect();
    if methods.is_empty() {
        return TokenStream2::new();
    }
    quote! {
        impl #owner {
            #(#methods)*
        }
    }
}

/// Only a view's key field is generated: embedded values and variants have no key of their own.
fn no_generated_key(fields: &[ViewField]) -> syn::Result<()> {
    match fields.iter().find(|f| f.generated) {
        Some(field) => Err(syn::Error::new(
            field.span,
            "`generated` applies to the key field of a view; embedded values and variants have no key of their own",
        )),
        None => Ok(()),
    }
}

/// Whether a type mentions one of the type parameters.
fn mentions(ty: &Type, params: &[Ident]) -> bool {
    fn walk(tokens: TokenStream2, params: &[Ident]) -> bool {
        tokens.into_iter().any(|token| match token {
            TokenTree::Ident(ident) => params.contains(&ident),
            TokenTree::Group(group) => walk(group.stream(), params),
            _ => false,
        })
    }
    walk(quote! { #ty }, params)
}

fn expand_embedded(
    ident: &Ident,
    generics: &syn::Generics,
    fields: &[ViewField],
    databases: Databases,
) -> syn::Result<TokenStream2> {
    no_generated_key(fields)?;
    for field in fields {
        if matches!(field.spec, FieldSpec::Child(_) | FieldSpec::ToOne { .. } | FieldSpec::Computed) {
            return Err(syn::Error::new(
                field.span,
                "an embedded struct can only contain columns and other embedded structs",
            ));
        }
    }

    let view_name = ident.to_string();
    let count = fields.len();
    let params: Vec<Ident> = generics.type_params().map(|p| p.ident.clone()).collect();
    let generic = |field: &ViewField| mentions(&field.ty, &params);
    if let Some(field) = fields.iter().find(|f| matches!(f.spec, FieldSpec::Json { .. }) && generic(f)) {
        return Err(syn::Error::new(field.span, "a `json` field cannot have a type parameter's type"));
    }
    // A field typed by a type parameter finds its value type when the struct is instantiated
    let shapes: Vec<TokenStream2> = fields
        .iter()
        .map(|field| match &field.spec {
            FieldSpec::Column { column } if generic(field) => {
                let name = &field.name;
                let ty = &field.ty;
                quote! {
                    __mabat::__private::Field {
                        name: #name,
                        kind: __mabat::__private::FieldKind::Column {
                            column: #column,
                            ty: __mabat::__private::ValueType::of::<#ty>(),
                        },
                    }
                }
            }
            _ => field_shape(field),
        })
        .collect();
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let predicates = |extra: Vec<TokenStream2>| -> TokenStream2 {
        let existing: Vec<TokenStream2> =
            where_clause.map(|w| w.predicates.iter().map(|p| quote! { #p }).collect()).unwrap_or_default();
        let all: Vec<TokenStream2> = existing.into_iter().chain(extra).collect();
        if all.is_empty() {
            quote! {}
        } else {
            quote! { where #(#all),* }
        }
    };
    let statics: Vec<TokenStream2> =
        params.iter().map(|p| quote! { #p: ::core::marker::Send + ::core::marker::Sync + 'static }).collect();
    let shape_where = predicates(
        statics
            .iter()
            .cloned()
            .chain(fields.iter().filter(|f| generic(f) && matches!(f.spec, FieldSpec::Embed { .. })).map(|f| {
                let ty = &f.ty;
                quote! { #ty: __mabat::Embedded }
            }))
            .collect(),
    );
    let backend_where = |backend: &TokenStream2| {
        predicates(
            statics
                .iter()
                .cloned()
                .chain(fields.iter().filter(|f| generic(f)).map(|f| {
                    let ty = &f.ty;
                    match f.spec {
                        FieldSpec::Embed { .. } => quote! {
                            #ty: __mabat::EmbeddedDecoder<#backend> + __mabat::EmbeddedEncoder<#backend>
                        },
                        _ => quote! { #ty: __mabat::GenericColumn<#backend> },
                    }
                }))
                .collect(),
        )
    };
    let scope = Scope::Prefixed("");
    let value = construct(quote! { Self }, Style::Named, fields, scope);
    let describers = fields.iter().enumerate().map(|(index, field)| describe_value(field, index, scope));

    let describers: Vec<TokenStream2> = describers.collect();
    let json = json_fields(fields, scope, false);
    let json_body = quote! {
        ::core::result::Result::Ok(__mabat::__private::json_object(::core::option::Option::None, #json))
    };
    let writes: Vec<TokenStream2> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let value = match &field.member {
                Member::Named(member) => quote! { &self.#member },
                Member::Unnamed => quote! { &self.#index },
            };
            write_value(field, index, value, scope)
        })
        .collect();
    let write_body = quote! {
        #(#writes)*
        ::core::result::Result::Ok(())
    };
    let decoders = per_backend(databases, |backend| {
        let backend_where = backend_where(backend);
        quote! {
            impl #impl_generics __mabat::EmbeddedDecoder<#backend> for #ident #ty_generics #backend_where {
                #[allow(unused_variables)]
                fn decode_embedded(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<Self, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    ::core::result::Result::Ok(#value)
                }

                #[allow(unused_variables)]
                fn describe_embedded(
                    description: &mut __mabat::__private::Description<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #(#describers)*
                }

                #[allow(unused_variables)]
                fn decode_embedded_json(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<__mabat::__private::JsonValue, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #json_body
                }
            }

            impl #impl_generics __mabat::EmbeddedEncoder<#backend> for #ident #ty_generics #backend_where {
                #[allow(unused_variables, unreachable_code)]
                fn write_embedded(
                    &self,
                    row: &mut __mabat::__private::RowWrite<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<(), __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #write_body
                }
            }
        }
    });

    // Rust has no generic statics: a generic struct's shape is built once per instantiation
    let shape = if params.is_empty() {
        quote! {
            static FIELDS: [__mabat::__private::Field; #count] = [#(#shapes),*];
            static SHAPE: __mabat::__private::EmbeddedShape = __mabat::__private::EmbeddedShape {
                name: #view_name,
                kind: __mabat::__private::EmbeddedKind::Product { fields: &FIELDS },
            };
            &SHAPE
        }
    } else {
        quote! {
            __mabat::__private::generic_shape::<Self>(|| __mabat::__private::EmbeddedShape {
                name: __mabat::__private::generic_name::<Self>(),
                kind: __mabat::__private::EmbeddedKind::Product {
                    fields: __mabat::__private::leak_fields(::std::vec![#(#shapes),*]),
                },
            })
        }
    };
    Ok(quote! {
        impl #impl_generics __mabat::Embedded for #ident #ty_generics #shape_where {
            fn shape() -> &'static __mabat::__private::EmbeddedShape {
                #shape
            }
        }

        #decoders
    })
}

fn expand_sum(
    ident: &Ident,
    tag: &str,
    strategy: Strategy,
    lenient: bool,
    variants: &[VariantSpec],
    databases: Databases,
) -> syn::Result<TokenStream2> {
    let enum_name = ident.to_string();
    for variant in variants {
        no_generated_key(&variant.fields)?;
    }

    // Statics of the shape: the fields of each variant, and the view shape of each variant table
    let mut statics = Vec::new();
    let mut variant_shapes = Vec::new();
    for (i, variant) in variants.iter().enumerate() {
        let name = variant.ident.unraw().to_string();
        let tag_value = &variant.tag_value;
        let fields_static = format_ident!("V{i}_FIELDS");
        let count = variant.fields.len();
        let shapes = variant.fields.iter().map(field_shape);
        let data = match (&variant.table, variant.style) {
            (_, Style::Unit) => quote! { __mabat::__private::VariantData::Unit },
            (None, _) => {
                statics.push(quote! { static #fields_static: [__mabat::__private::Field; #count] = [#(#shapes),*]; });
                quote! { __mabat::__private::VariantData::Columns { fields: &#fields_static } }
            }
            (Some((table, key)), _) => {
                let shape_static = format_ident!("V{i}_SHAPE");
                let shape_fn = format_ident!("v{i}_shape");
                let view_name = format!("{enum_name}::{name}");
                statics.push(quote! {
                    static #fields_static: [__mabat::__private::Field; #count] = [#(#shapes),*];
                    static #shape_static: __mabat::__private::ViewShape = __mabat::__private::ViewShape {
                        name: #view_name,
                        table: #table,
                        key_column: #key,
                        fields: &#fields_static,
                        filterable: &[],
                    };
                    fn #shape_fn() -> &'static __mabat::__private::ViewShape {
                        &#shape_static
                    }
                });
                quote! { __mabat::__private::VariantData::Table { shape: #shape_fn } }
            }
        };
        variant_shapes.push(quote! {
            __mabat::__private::Variant { name: #name, tag_value: #tag_value, data: #data }
        });
    }
    let variant_count = variants.len();
    let strategy_tokens = match strategy {
        Strategy::Tag => quote! { __mabat::__private::SumStrategy::Tag },
        Strategy::TablePerVariant => quote! { __mabat::__private::SumStrategy::TablePerVariant },
    };

    // Decoding: a match on the tag
    let arms = variants.iter().map(|variant| {
        let variant_ident = &variant.ident;
        let name = variant.ident.unraw().to_string();
        let tag_value = &variant.tag_value;
        let path = quote! { Self::#variant_ident };
        match &variant.table {
            None => {
                let text = format!("{name}.");
                let value = construct(path, variant.style, &variant.fields, Scope::Prefixed(&text));
                quote! {
                    #tag_value => {
                        __mabat::__private::strict(row, node, prefix, #name, #tag_value)?;
                        ::core::result::Result::Ok(#value)
                    }
                }
            }
            Some(_) => {
                let value = construct(path, variant.style, &variant.fields, Scope::Row);
                quote! {
                    #tag_value => {
                        let (row, node) = __mabat::__private::variant(row, node, field_index, #name)?;
                        ::core::result::Result::Ok(#value)
                    }
                }
            }
        }
    });
    let tag_values = variants.iter().map(|v| &v.tag_value);

    // Writing: the tag, then the variant's columns with NULL for the other variants', or the
    // variant's table row
    let write_arms: Vec<TokenStream2> = variants
        .iter()
        .map(|variant| {
            let variant_ident = &variant.ident;
            let name = variant.ident.unraw().to_string();
            let tag_value = &variant.tag_value;
            let bindings: Vec<Ident> = (0..variant.fields.len()).map(|i| format_ident!("__field{i}")).collect();
            let pattern = match variant.style {
                Style::Unit => quote! { Self::#variant_ident },
                Style::Named => {
                    let members = variant.fields.iter().map(|f| match &f.member {
                        Member::Named(member) => quote! { #member },
                        Member::Unnamed => quote! { 0 },
                    });
                    quote! { Self::#variant_ident { #(#members: #bindings),* } }
                }
                Style::Tuple => quote! { Self::#variant_ident ( #(#bindings),* ) },
            };
            let write_tag = quote! { row.literal(::std::format!("{}{}", prefix, #tag), #tag_value); };
            match (&variant.table, variant.style) {
                (None, _) => {
                    let writes =
                        variant.fields.iter().enumerate().zip(&bindings).map(|((i, field), binding)| {
                            write_value(field, i, quote! { #binding }, Scope::Prefixed(""))
                        });
                    quote! {
                        #pattern => {
                            #write_tag
                            #(#writes)*
                            row.null_other_variants(<Self as __mabat::Embedded>::shape(), prefix, #name);
                        }
                    }
                }
                (Some(_), Style::Unit) => quote! {
                    #pattern => {
                        #write_tag
                        row.variant(field_index, #name, ::core::option::Option::None);
                    }
                },
                (Some(_), _) => {
                    let writes = variant
                        .fields
                        .iter()
                        .enumerate()
                        .zip(&bindings)
                        .map(|((i, field), binding)| write_value(field, i, quote! { #binding }, Scope::Row));
                    quote! {
                        #pattern => {
                            #write_tag
                            let table = __mabat::__private::variant_table(<Self as __mabat::Embedded>::shape(), #name);
                            let mut value = __mabat::__private::RowWrite::<__Backend>::new(table, row.batch());
                            {
                                let row = &mut value;
                                #(#writes)*
                            }
                            row.variant(field_index, #name, ::core::option::Option::Some(value));
                        }
                    }
                }
            }
        })
        .collect();
    let write_body = quote! {
        match self {
            #(#write_arms)*
        }
        ::core::result::Result::Ok(())
    };

    // Decoding as JSON: an object with the variant's name and fields
    let json_arms: Vec<TokenStream2> = variants
        .iter()
        .map(|variant| {
            let name = variant.ident.unraw().to_string();
            let tag_value = &variant.tag_value;
            match &variant.table {
                None => {
                    let text = format!("{name}.");
                    let fields = json_fields(&variant.fields, Scope::Prefixed(&text), false);
                    quote! {
                        #tag_value => {
                            __mabat::__private::strict(row, node, prefix, #name, #tag_value)?;
                            ::core::result::Result::Ok(__mabat::__private::json_object(::core::option::Option::Some(#name), #fields))
                        }
                    }
                }
                Some(_) => {
                    let fields = json_fields(&variant.fields, Scope::Row, true);
                    quote! {
                        #tag_value => {
                            let (row, node) = __mabat::__private::variant(row, node, field_index, #name)?;
                            ::core::result::Result::Ok(__mabat::__private::json_object(::core::option::Option::Some(#name), #fields))
                        }
                    }
                }
            }
        })
        .collect();

    let describers = variants.iter().map(|variant| {
        let name = variant.ident.unraw().to_string();
        match &variant.table {
            None => {
                let text = format!("{name}.");
                let fields = variant
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(i, field)| describe_value(field, i, Scope::Prefixed(&text)));
                quote! { #(#fields)* }
            }
            Some(_) => {
                let fields = variant.fields.iter().enumerate().map(|(i, field)| describe_value(field, i, Scope::Row));
                quote! {
                    description.variant_table(field_index, #name, |description: &mut __mabat::__private::Description<__Backend>| {
                        #(#fields)*
                    });
                }
            }
        }
    });

    let arms: Vec<TokenStream2> = arms.collect();
    let tag_values: Vec<&String> = tag_values.collect();
    let json_body = quote! {
        let tag = __mabat::__private::tag(row, node, prefix)?;
        match tag.as_str() {
            #(#json_arms)*
            other => ::core::result::Result::Err(
                __mabat::__private::unknown_tag(node, prefix, other, &[#(#tag_values),*]),
            ),
        }
    };
    let describers: Vec<TokenStream2> = describers.collect();
    let decoders = per_backend(databases, |backend| {
        quote! {
            impl __mabat::EmbeddedDecoder<#backend> for #ident {
                #[allow(unused_variables)]
                fn decode_embedded(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<Self, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    let tag = __mabat::__private::tag(row, node, prefix)?;
                    match tag.as_str() {
                        #(#arms)*
                        other => ::core::result::Result::Err(
                            __mabat::__private::unknown_tag(node, prefix, other, &[#(#tag_values),*]),
                        ),
                    }
                }

                #[allow(unused_variables)]
                fn describe_embedded(
                    description: &mut __mabat::__private::Description<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    description.column::<::std::string::String>(::std::format!("{}$tag", prefix), false);
                    #(#describers)*
                }

                #[allow(unused_variables)]
                fn decode_embedded_json(
                    row: &<#backend as __mabat::__private::Database>::Row,
                    node: &__mabat::__private::Node<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<__mabat::__private::JsonValue, __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #json_body
                }
            }

            impl __mabat::EmbeddedEncoder<#backend> for #ident {
                #[allow(unused_variables, unreachable_code)]
                fn write_embedded(
                    &self,
                    row: &mut __mabat::__private::RowWrite<#backend>,
                    prefix: &str,
                    field_index: usize,
                ) -> ::core::result::Result<(), __mabat::Error> {
                    #[allow(dead_code)]
                    type __Backend = #backend;
                    #write_body
                }
            }
        }
    });

    Ok(quote! {
        impl __mabat::Embedded for #ident {
            fn shape() -> &'static __mabat::__private::EmbeddedShape {
                #(#statics)*
                static VARIANTS: [__mabat::__private::Variant; #variant_count] = [#(#variant_shapes),*];
                static SHAPE: __mabat::__private::EmbeddedShape = __mabat::__private::EmbeddedShape {
                    name: #enum_name,
                    kind: __mabat::__private::EmbeddedKind::Sum(__mabat::__private::SumShape {
                        tag_column: #tag,
                        strategy: #strategy_tokens,
                        lenient: #lenient,
                        variants: &VARIANTS,
                    }),
                };
                &SHAPE
            }
        }

        #decoders
    })
}
