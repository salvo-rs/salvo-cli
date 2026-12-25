//! What a query takes and returns, as Rust types.
//!
//! Postgres knows neither lists of objects nor lists of rows. It is asked with something simpler in
//! their place, and with the types that it answers they become `unnest` and `json_agg`.

use std::collections::BTreeMap;

use sqlx::postgres::PgTypeInfo;

use super::nullable::{Hint, hints, hints_inside, parse};
use super::postgres::{Database, Description, Problem, ResultColumn};
use super::private::Rules;
use super::query_file::{Query, Returns, Source};
use super::sql::{Nested, Param, Placeholder, SORT, Sql, Style};
use super::trace;
use super::types::{
    Enums, Field, Limits, Presence, RustType, Struct, is_array, pascal_case, rust_name, singular,
};

/// A query and what the database says about it.
pub struct Typed<'a> {
    pub query: &'a Query,
    /// The SQL for Postgres. With `SORT` in it if there are orders.
    pub text: String,
    /// What the client can sort by, starting with the default.
    pub orders: Vec<Order>,
    /// Counts the rows on all pages.
    pub count: Option<String>,
    /// One for each parameter of the query.
    pub params: Vec<Field>,
    /// What is in a row.
    pub columns: Vec<Field>,
}

/// One way to sort.
pub struct Order {
    /// What the client sends: `title` or `-title`.
    pub label: String,
    /// In the enum: `Title` or `TitleDesc`.
    pub variant: String,
    /// `order by "title"`
    pub sql: String,
}

/// A function of Postgres takes no more arguments, and each column needs two.
const MAX_COLUMNS: usize = 50;

impl<'a> Typed<'a> {
    pub async fn new(
        query: &'a Query,
        database: &mut Database,
        rules: &Rules,
        enums: &mut Enums,
    ) -> Result<Self, Problem> {
        if !query.sort.is_empty() && !matches!(query.returns, Some(Returns::Many | Returns::Page)) {
            return Err(Problem::Query(
                "sort is for `returns = \"many\"` and `returns = \"page\"`".into(),
            ));
        }
        let sql = &query.sql;
        let mut text = sql.render(&Style {
            list: None,
            nested: &|_, rows| format!("(select null::json from ({rows}) x)"),
        });
        let mut found = database.describe(sql, &text.replace(SORT, "")).await?;
        let types = std::mem::take(&mut found.params);
        let mut params = params(query, &types, enums)?;
        set_limits(query, &mut params)?;

        let table = |param: usize, alias: &str| list_table(sql, &types, param, alias);
        let mut lists = Vec::new();
        if !sql.nested.is_empty() {
            lists = rows_in_lists(query, &table, database, rules, enums).await?;
        }
        if !sql.nested.is_empty() || sql.params.iter().any(Param::is_list) {
            let aggregates: Vec<String> = lists
                .iter()
                .map(|leaves| Ok(as_json(&fields("", &all(leaves), &lists, 0, false)?)))
                .collect::<Result<_, String>>()?;
            text = sql.render(&Style {
                list: Some(&table),
                nested: &|index, rows| {
                    let names = short_names(sql.nested[index].columns.len());
                    let aggregate = &aggregates[index];
                    format!(
                        "(select coalesce(json_agg({aggregate}), '[]') from ({rows}) x ({names}))"
                    )
                },
            });
            found = database.describe(sql, &text.replace(SORT, "")).await?;
        }

        let hidden = rules.check(query, &text.replace(SORT, ""), &found)?;
        let leaves = leaves(sql, &table, &found, &hidden, enums)?;
        let orders = orders(query, &leaves)?;
        for order in orders.iter().filter(|order| !order.label.starts_with('-')) {
            let text = text.replace(SORT, &order.sql);
            let problem = |problem| match problem {
                Problem::Query(text) => Problem::Query(format!("sort `{}`: {text}", order.label)),
                Problem::Database(_) => problem,
            };
            database.describe(sql, &text).await.map_err(problem)?;
        }
        let count = match &query.count {
            Some(count) => Some(count_text(count, sql, &types, database).await?),
            None => None,
        };
        let typed = Self {
            query,
            text,
            orders,
            count,
            params,
            columns: fields(&row_name(query), &all(&leaves), &lists, 0, false)?,
        };
        typed.check()?;
        Ok(typed)
    }

    fn check(&self) -> Result<(), String> {
        match (self.query.returns, self.columns.is_empty()) {
            (None, false) => {
                return Err(
                    "the SQL returns columns, set `returns` to \"one\", \"many\" or \"page\""
                        .into(),
                );
            }
            (Some(Returns::Count), false) => {
                return Err(
                    "`returns = \"count\"` says how many rows changed, so the SQL must not return columns. \
                     Remove `returning`, or set `returns` to \"many\""
                        .into(),
                );
            }
            (Some(Returns::One | Returns::Many | Returns::Page), true) => {
                return Err(
                    "the SQL returns no columns, remove `returns` or set it to \"count\"".into(),
                );
            }
            _ => {}
        }
        if self.query.row.is_some() && self.columns.is_empty() {
            return Err("the SQL returns no columns, remove `row`".into());
        }
        for (param, field) in self.query.sql.params.iter().zip(&self.params) {
            self.check_source(&param.name, param, field)?;
            for (item, field) in param.fields.iter().zip(field.ty.fields()) {
                self.check_source(&format!("{}.{}", param.name, item.name), item, field)?;
            }
            let is_new = |field: &Param| {
                let name = format!("{}.{}", param.name, field.name);
                self.query.sources.contains_key(&name)
            };
            if param.is_list() && param.fields.iter().all(is_new) {
                return Err(format!(
                    "the client would send nothing in `:{}`, use a field that it chooses",
                    param.name
                ));
            }
        }
        Ok(())
    }

    fn check_source(&self, name: &str, param: &Param, field: &Field) -> Result<(), String> {
        match self.query.sources.get(name) {
            Some(Source::Uuidv7) if field.ty != RustType::Uuid => Err(format!(
                "params.{name} is \"uuidv7\", but `{}` is not a uuid",
                param.name
            )),
            Some(_) if param.optional => Err(format!(
                "`{}` always has a value, write it without `?`",
                param.name
            )),
            _ => Ok(()),
        }
    }

    pub fn uses(&self, source: &Source) -> bool {
        self.query.sources.values().any(|used| used == source)
    }

    /// The type of the user's id, for code that imports nothing.
    pub fn login_type(&self) -> Option<String> {
        let mut params = self.query.sql.params.iter().zip(&self.params);
        let (_, field) = params
            .find(|(param, _)| self.query.sources.get(&param.name) == Some(&Source::Login))?;
        Some(match field.ty {
            RustType::Uuid => "sqlx::types::Uuid".into(),
            RustType::I16 | RustType::I32 | RustType::I64 | RustType::String => {
                field.ty.owned(false)
            }
            _ => return None,
        })
    }

    pub fn needs_login(&self) -> bool {
        self.query.needs_login()
    }

    /// Whether the query function takes a struct instead of a single value.
    pub fn takes_struct(&self) -> bool {
        self.params.len() > 1
            || !self.orders.is_empty()
            || self.params.iter().any(|field| field.clearable)
    }

    /// Every type in the code for this query, apart from its own structs.
    pub fn types(&self) -> Vec<&RustType> {
        let fields = self.params.iter().chain(&self.columns);
        fields.flat_map(Field::types).collect()
    }

    /// Whether values travel as JSON between Postgres and Rust.
    pub fn uses_json(&self) -> bool {
        let fields = self.params.iter().flat_map(|param| param.ty.fields());
        let mut fields = fields.map(|field| &field.ty);
        !self.query.sql.nested.is_empty() || fields.any(|ty| matches!(ty, RustType::Vec(_)))
    }

    pub fn type_name(&self) -> String {
        pascal_case(&self.query.name)
    }

    pub fn row_name(&self) -> String {
        row_name(self.query)
    }
}

/// The limits from the query file, for the parameters that have them.
fn set_limits(query: &Query, params: &mut [Field]) -> Result<(), String> {
    let set = |name: &str, field: &mut Field| {
        let Some(limits) = query.checks.get(name) else {
            return Ok(());
        };
        field.limits = *limits;
        if limits.is_none() {
            return Ok(());
        }
        limits.check(&field.ty).map_err(|problem| {
            let mut text = format!("check.{name}: {problem}");
            if query.default_checks.contains(name) {
                text.push_str(&format!(
                    ". This is from [generate.check] in salvo.toml, and `check.{name} = {{}}` turns it off here"
                ));
            }
            text
        })
    };
    for (param, field) in query.sql.params.iter().zip(params) {
        set(&param.name, field)?;
        let RustType::Vec(item) = &mut field.ty else {
            continue;
        };
        if let RustType::Struct(object) = &mut **item {
            for (param_field, field) in param.fields.iter().zip(&mut object.fields) {
                set(&format!("{}.{}", param.name, param_field.name), field)?;
            }
        }
    }
    Ok(())
}

/// Two for each column that the client can sort by.
fn orders(query: &Query, leaves: &[Leaf]) -> Result<Vec<Order>, String> {
    let mut parts = Vec::new();
    for key in &query.sort {
        let shown = |leaf: &&Leaf| shown(&leaf.column) == key.column;
        let leaf = leaves.iter().find(shown).ok_or_else(|| {
            format!(
                "sort has `{}`, but the SQL returns no column with this name",
                key.column
            )
        })?;
        if let Content::Rows(_) = leaf.content {
            return Err(format!(
                "sort has `{}`, but that is a list of rows",
                key.column
            ));
        }
        let name = leaf.column.replace('"', "\"\"");
        // Postgres would put null first in descending order.
        let last = if leaf.is_optional(false) {
            " nulls last"
        } else {
            ""
        };
        parts.push((key, format!("\"{name}\""), last));
    }
    let Some((default, default_name, default_last)) = parts.first() else {
        return Ok(Vec::new());
    };
    let mut orders: Vec<Order> = Vec::new();
    for (key, name, last) in &parts {
        for descending in [key.descending, !key.descending] {
            let (minus, suffix, direction, last, default_last) = if descending {
                ("-", "Desc", " desc", *last, *default_last)
            } else {
                ("", "", "", "", "")
            };
            let mut sql = format!("order by {name}{direction}{last}");
            if key != default {
                // In the same direction, so that one index on both columns serves both ways.
                sql.push_str(&format!(", {default_name}{direction}{default_last}"));
            }
            let variant = format!("{}{suffix}", pascal_case(&key.column));
            if rust_name(&variant).as_ref() != Some(&variant)
                || orders.iter().any(|order| order.variant == variant)
            {
                return Err(format!(
                    "sort: `{}` cannot become a Rust name of its own, rename the column with `as`",
                    key.column
                ));
            }
            orders.push(Order {
                label: format!("{minus}{}", key.column),
                variant,
                sql,
            });
        }
    }
    Ok(orders)
}

/// The query for the number of rows on all pages. The types are those of `sql`.
async fn count_text(
    count: &Sql,
    sql: &Sql,
    types: &[PgTypeInfo],
    database: &mut Database,
) -> Result<String, Problem> {
    let types: Vec<_> = count
        .placeholders
        .iter()
        .filter_map(|wanted| type_of(sql, types, *wanted).cloned())
        .collect();
    let table = |param: usize, alias: &str| list_table(count, &types, param, alias);
    let rows = count.render(&Style {
        list: Some(&table),
        nested: &|_, _| "null".into(),
    });
    let text = format!("select count(*) from (\n{rows}\n) as every_row");
    database.describe(count, &text).await?;
    Ok(text)
}

/// Also how the names of the structs in it start: `PostAuthor` is in `Post`.
fn row_name(query: &Query) -> String {
    let row = query.row.clone();
    row.unwrap_or_else(|| format!("{}Row", pascal_case(&query.name)))
}

/// `CreatePostsPost` for `:posts` in `create_posts`.
fn item_name(query: &Query, list: &str) -> String {
    let item = singular(list);
    // The query has these for itself.
    let suffix = match item.as_str() {
        "Row" | "Body" | "Params" => "Item",
        _ => "",
    };
    format!("{}{item}{suffix}", pascal_case(&query.name))
}

fn params(query: &Query, types: &[PgTypeInfo], enums: &mut Enums) -> Result<Vec<Field>, String> {
    let sql = &query.sql;
    let mut params = Vec::new();
    for (index, param) in sql.params.iter().enumerate() {
        let name = &param.name;
        if !param.is_list() {
            let written = format!(":{name}");
            let info = type_of(sql, types, Placeholder::Value(index));
            let info = info.ok_or_else(|| format!("the database does not know `{written}`"))?;
            // A Rust string is sent as text, which would turn off the case-insensitive comparison.
            if info.to_string().eq_ignore_ascii_case("citext") {
                return Err(format!(
                    "`{written}` is citext, write `{written}::text::citext`"
                ));
            }
            params.push(param_field(param, &written, info, enums)?);
            continue;
        }
        let mut fields = Vec::new();
        for (number, field) in param.fields.iter().enumerate() {
            let placeholder = Placeholder::Field(index, number);
            let position = sql.placeholders.iter().position(|it| *it == placeholder);
            let written = position.and_then(|position| sql.written(position + 1));
            let written = written.unwrap_or_else(|| field.name.clone());
            let info = type_of(sql, types, placeholder);
            let info = info.ok_or_else(|| format!("the database does not know `{written}`"))?;
            let field = param_field(field, &written, info, enums)?;
            if field.ty == RustType::Vec(Box::new(RustType::Bytes)) {
                return Err(format!(
                    "`{written}` is an array of bytea, which cannot be in a list of objects"
                ));
            }
            fields.push(field);
        }
        let name = rust_name(name).ok_or_else(|| format!("`:{name}` cannot be a Rust name"))?;
        let item = Struct {
            name: item_name(query, &param.name),
            fields,
            presence: Presence::Always,
        };
        params.push(Field {
            name,
            column: String::new(),
            ty: RustType::Vec(Box::new(RustType::Struct(item))),
            optional: false,
            clearable: false,
            hidden: false,
            limits: Limits::default(),
        });
    }
    Ok(params)
}

fn param_field(
    param: &Param,
    written: &str,
    info: &PgTypeInfo,
    enums: &mut Enums,
) -> Result<Field, String> {
    Ok(Field {
        name: rust_name(&param.name).ok_or_else(|| format!("`{written}` cannot be a Rust name"))?,
        column: String::new(),
        ty: RustType::new(info, enums).ok_or_else(|| {
            format!(
                "`{written}` has the type {info}, which has no Rust type here. Cast it, e.g. `{written}::text`"
            )
        })?,
        optional: param.optional,
        clearable: param.clearable,
        hidden: false,
        limits: Limits::default(),
    })
}

fn type_of<'t>(sql: &Sql, types: &'t [PgTypeInfo], wanted: Placeholder) -> Option<&'t PgTypeInfo> {
    let mut placeholders = sql.placeholders.iter().zip(types);
    let found = placeholders.find(|(placeholder, _)| **placeholder == wanted);
    found.map(|(_, info)| info)
}

/// The table for a list of objects: one array for each field, and from these a row for each object.
fn list_table(sql: &Sql, types: &[PgTypeInfo], param: usize, alias: &str) -> String {
    let (mut arrays, mut names, mut columns) = (Vec::new(), Vec::new(), Vec::new());
    let mut has_arrays = false;
    for (index, (placeholder, info)) in sql.placeholders.iter().zip(types).enumerate() {
        let number = index + 1;
        let name = sql.field_name(index);
        let ty = type_name(info);
        match placeholder {
            Placeholder::Field(of, _) if *of == param => {
                let short = format!("a{number}");
                // The arrays of `unnest` have no arrays inside, because Postgres would join them.
                if is_array(info) {
                    has_arrays = true;
                    arrays.push(format!("${number}::jsonb[]"));
                    columns.push(format!(
                        "(select v from jsonb_to_record(jsonb_build_object('v', {short})) as r (v {ty})) as {name}"
                    ));
                } else {
                    arrays.push(format!("${number}::{ty}[]"));
                    columns.push(format!("{short} as {name}"));
                }
                names.push((short, name));
            }
            Placeholder::FieldSent(of, _) if *of == param => {
                let short = format!("a{number}");
                arrays.push(format!("${number}::bool[]"));
                columns.push(format!("{short} as {name}"));
                names.push((short, name));
            }
            _ => {}
        }
    }
    let arrays = arrays.join(", ");
    let list = |names: Vec<String>| names.join(", ");
    let (short, names): (Vec<_>, Vec<_>) = names.into_iter().unzip();
    if has_arrays {
        format!(
            "(select {} from unnest({arrays}) as u ({})) as {alias}",
            list(columns),
            list(short)
        )
    } else {
        format!("unnest({arrays}) as {alias} ({})", list(names))
    }
}

/// The name for a cast.
fn type_name(info: &PgTypeInfo) -> String {
    use sqlx::TypeInfo;
    let name = info.name();
    match name {
        "CHAR" => "bpchar".to_owned(),
        // sqlx has its own spelling for what comes with Postgres.
        _ if !name.contains(|c: char| c.is_lowercase() || c == '"') => name.to_lowercase(),
        _ => name.to_owned(),
    }
}

/// `c1, c2, …`
fn short_names(count: usize) -> String {
    let names: Vec<_> = (1..=count).map(|number| format!("c{number}")).collect();
    names.join(", ")
}

/// A column that is not in a list, before the dots in the names make objects.
struct Leaf {
    /// `author`, `name` for `"author.name"`.
    path: Vec<String>,
    /// What Postgres calls it.
    column: String,
    content: Content,
    not_null: bool,
    hint: Hint,
    /// `!` or `?` at the end of the name.
    overruled: Option<bool>,
    hidden: bool,
}

#[derive(Clone)]
enum Content {
    Value(RustType),
    /// The list of rows with this index.
    Rows(usize),
}

impl Leaf {
    /// Fails if there is no Rust name for it.
    fn new(name: &str, content: Content) -> Result<Self, String> {
        let shown = shown(name);
        let path: Option<Vec<_>> = shown.split('.').map(rust_name).collect();
        let path = path.ok_or_else(|| {
            format!("a column is called `{shown}`, name it with `as`, e.g. `count(*) as total`")
        })?;
        Ok(Self {
            path,
            column: name.to_owned(),
            content,
            not_null: false,
            hint: Hint::MaybeNull,
            overruled: match name.chars().last() {
                Some('!') => Some(false),
                Some('?') => Some(true),
                _ => None,
            },
            hidden: false,
        })
    }

    fn value(name: &str, info: &PgTypeInfo, enums: &mut Enums) -> Result<Content, String> {
        let shown = shown(name);
        RustType::new(info, enums).map(Content::Value).ok_or_else(|| {
            let last = shown.rsplit('.').next().unwrap_or(shown);
            let alias = if last == shown { last.to_owned() } else { format!("\"{shown}\"") };
            format!(
                "column `{shown}` has the type {info}, which has no Rust type here. Cast it, e.g. `{last}::text as {alias}`"
            )
        })
    }

    /// `is_matched` when it is in an object that is only there if the outer join found a row.
    fn is_optional(&self, is_matched: bool) -> bool {
        match (&self.content, self.overruled, &self.hint) {
            (Content::Rows(_), ..) => false,
            (_, Some(optional), _) => optional,
            (_, _, Hint::NeverNull) => false,
            (_, _, Hint::AsInTable) => !self.not_null,
            (_, _, Hint::Unmatched(_)) => !(is_matched && self.not_null),
            (_, _, Hint::MaybeNull) => true,
        }
    }
}

/// Without the mark that overrules whether the column can be null.
fn shown(name: &str) -> &str {
    name.trim_end_matches(['!', '?'])
}

fn all(leaves: &[Leaf]) -> Vec<&Leaf> {
    leaves.iter().collect()
}

/// The columns of the result.
fn leaves(
    sql: &Sql,
    table: &dyn Fn(usize, &str) -> String,
    found: &Description,
    hidden: &[bool],
    enums: &mut Enums,
) -> Result<Vec<Leaf>, String> {
    // Without what is in the lists, because outer joins there have nothing to do with these
    // columns.
    let text = sql.render(&Style {
        list: Some(table),
        nested: &|_, _| "null::json".into(),
    });
    let hints = hints(&text.replace(SORT, ""), found.columns.len());
    let rows = |name: &str| {
        let mut lists = sql.nested.iter();
        lists.position(|list| list.parent.is_none() && list.name == name)
    };
    for list in sql.nested.iter().filter(|list| list.parent.is_none()) {
        if !found.columns.iter().any(|column| column.name == list.name) {
            return Err(format!(
                "the list `{}` has to be a column of the result",
                list.name
            ));
        }
    }
    let columns = found.columns.iter().zip(hints).zip(hidden);
    let leaf = |((column, hint), hidden): ((&ResultColumn, Hint), &bool)| {
        let content = match rows(&column.name) {
            Some(index) => Content::Rows(index),
            None => Leaf::value(&column.name, &column.info, enums)?,
        };
        Ok(Leaf {
            not_null: column.not_null,
            hint,
            hidden: *hidden,
            ..Leaf::new(&column.name, content)?
        })
    };
    columns.map(leaf).collect()
}

/// The columns of every list of rows. Postgres is asked for all of them at once, in a query that
/// has them as columns of its own.
async fn rows_in_lists(
    query: &Query,
    table: &dyn Fn(usize, &str) -> String,
    database: &mut Database,
    rules: &Rules,
    enums: &mut Enums,
) -> Result<Vec<Vec<Leaf>>, Problem> {
    let sql = &query.sql;
    for list in &sql.nested {
        if list.columns.len() > MAX_COLUMNS {
            return Err(Problem::Query(format!(
                "the list `{}` has more than {MAX_COLUMNS} columns",
                list.name
            )));
        }
    }
    let alias = |list: usize, column: usize| format!("salvo {list} {column}");
    let text = sql.render(&Style {
        list: Some(table),
        nested: &|top, _| {
            let mut columns = Vec::new();
            for (index, list) in sql.nested.iter().enumerate() {
                for column in 0..list.columns.len() {
                    let (above, value) = value_in_list(sql, table, index, column);
                    if above == top && list_in(sql, index, column).is_none() {
                        columns.push(format!("{value} as \"{}\"", alias(index, column)));
                    }
                }
            }
            columns.push("null::json".into());
            columns.join(", ")
        },
    });
    let text = text.replace(SORT, "");
    let found = database.describe(sql, &text).await?;
    let private = rules.private_columns(&text, &found);
    let traced = parse(&text).and_then(|statement| trace::results(&statement, rules));
    let not_null: BTreeMap<_, _> = traced
        .iter()
        .flatten()
        .filter_map(|column| Some((column.name.clone()?, column.not_null)))
        .collect();

    let mut lists = Vec::new();
    for (index, list) in sql.nested.iter().enumerate() {
        let rows = sql.render_nested(
            index,
            &Style {
                list: Some(table),
                nested: &|_, _| "null::json".into(),
            },
        );
        let hints = hints_inside(&text, &rows, list.columns.len());
        let is_allowed = query.allow_private.contains(&outermost(sql, index).name);
        let mut leaves = Vec::new();
        for ((number, name), hint) in list.columns.iter().enumerate().zip(hints) {
            let mut hidden = false;
            let content = match list_in(sql, index, number) {
                Some(inner) => Content::Rows(inner),
                None => {
                    let alias = alias(index, number);
                    let mut columns = found.columns.iter().zip(&private);
                    let column = columns.find(|(column, _)| column.name == alias);
                    let (column, is_private) = column.ok_or_else(|| {
                        format!("the list `{}` has to be a column of the result", list.name)
                    })?;
                    hidden = *is_private && !is_allowed;
                    Leaf::value(name, &column.info, enums)?
                }
            };
            if let Content::Value(ty) = &content
                && *ty.item() == RustType::Bytes
            {
                return Err(Problem::Query(format!(
                    "`{}` is bytea, which cannot be in the list `{}`. Use `encode({0}, 'base64')`",
                    shown(name),
                    list.name
                )));
            }
            leaves.push(Leaf {
                column: format!("c{}", number + 1),
                not_null: not_null.get(&alias(index, number)) == Some(&true),
                hint,
                hidden,
                ..Leaf::new(name, content)?
            });
        }
        lists.push(leaves);
    }
    Ok(lists)
}

/// The list around all others that this one is in, or the list itself.
fn outermost(sql: &Sql, list: usize) -> &Nested {
    let list = &sql.nested[list];
    list.parent.map_or(list, |parent| outermost(sql, parent))
}

/// The list that is this column of another list.
fn list_in(sql: &Sql, list: usize, column: usize) -> Option<usize> {
    let name = &sql.nested[list].columns[column];
    let mut lists = sql.nested.iter();
    lists.position(|inner| inner.parent == Some(list) && inner.name == *name)
}

/// One column from the first row of a list, and the outermost list around it.
fn value_in_list(
    sql: &Sql,
    table: &dyn Fn(usize, &str) -> String,
    list: usize,
    column: usize,
) -> (usize, String) {
    let first = |list: usize, column: usize, inner: Option<(usize, &str)>| {
        let rows = sql.render_nested(
            list,
            &Style {
                list: Some(table),
                nested: &|index, _| match inner {
                    Some((wanted, value)) if wanted == index => value.to_owned(),
                    _ => "null::json".into(),
                },
            },
        );
        let names = short_names(sql.nested[list].columns.len());
        let alias = trace::ROWS;
        format!(
            "(select c{} from ({rows}) \"{alias}\" ({names}) limit 1)",
            column + 1
        )
    };
    let mut value = first(list, column, None);
    let mut top = list;
    while let Some(parent) = sql.nested[top].parent {
        let mut columns = sql.nested[parent].columns.iter();
        let column = columns.position(|name| *name == sql.nested[top].name);
        value = first(parent, column.unwrap_or_default(), Some((top, &value)));
        top = parent;
    }
    (top, value)
}

/// Turns names with dots into objects. `depth` is how many names are done already.
fn fields(
    prefix: &str,
    leaves: &[&Leaf],
    lists: &[Vec<Leaf>],
    depth: usize,
    is_matched: bool,
) -> Result<Vec<Field>, String> {
    let mut fields: Vec<Field> = Vec::new();
    for leaf in leaves {
        let name = &leaf.path[depth];
        let is_object = leaf.path.len() > depth + 1;
        let known = fields.iter().find(|field| field.name == *name);
        if let Some(known) = known {
            if is_object && matches!(known.ty, RustType::Struct(_)) {
                continue;
            }
            return Err(format!(
                "two columns are called `{}`, rename one with `as`",
                leaf.path[..=depth].join(".")
            ));
        }
        let mut field = Field {
            name: name.clone(),
            column: leaf.column.clone(),
            ty: RustType::Bool,
            optional: leaf.is_optional(is_matched),
            clearable: false,
            hidden: leaf.hidden,
            limits: Limits::default(),
        };
        let plain = name.trim_start_matches("r#");
        if is_object {
            let name = format!("{prefix}{}", pascal_case(plain));
            let parts = leaves.iter().copied();
            let parts = parts
                .filter(|part| part.path.len() > depth + 1 && part.path[depth] == leaf.path[depth]);
            let parts: Vec<_> = parts.collect();
            let presence = presence(&parts, depth + 1);
            field.column = String::new();
            field.optional = presence != Presence::Always;
            field.hidden = false;
            field.ty = RustType::Struct(Struct {
                fields: self::fields(
                    &name,
                    &parts,
                    lists,
                    depth + 1,
                    matches!(presence, Presence::Key(_)),
                )?,
                name,
                presence,
            });
        } else {
            field.ty = match &leaf.content {
                Content::Value(ty) => ty.clone(),
                Content::Rows(index) => {
                    let name = format!("{prefix}{}", singular(plain));
                    RustType::Vec(Box::new(RustType::Struct(Struct {
                        fields: self::fields(&name, &all(&lists[*index]), lists, 0, false)?,
                        name,
                        presence: Presence::Always,
                    })))
                }
            };
        }
        fields.push(field);
    }
    Ok(fields)
}

fn presence(parts: &[&Leaf], depth: usize) -> Presence {
    if let Some(key) = key(parts, depth) {
        return Presence::Key(key);
    }
    let is_value = |part: &&&Leaf| matches!(part.content, Content::Value(_));
    // Only an outer join makes a column null that the table says is never null.
    let may_be_missing = parts.iter().filter(is_value).any(|part| {
        part.path.len() == depth + 1
            && part.not_null
            && part.overruled.is_none()
            && part.is_optional(false)
    });
    let mut values = parts.iter().filter(is_value);
    if may_be_missing && values.all(|part| part.is_optional(false)) {
        let values = parts.iter().filter(is_value);
        Presence::Any(values.map(|part| part.column.clone()).collect())
    } else {
        Presence::Always
    }
}

/// The field that says whether an object is there. All of the object comes from one table, in which
/// an outer join may find no row, and this column of it is never null otherwise.
fn key(parts: &[&Leaf], depth: usize) -> Option<String> {
    let mut table = None;
    let mut key = None;
    let direct = parts
        .iter()
        .filter(|part| part.path.len() == depth + 1 && matches!(part.content, Content::Value(_)));
    for part in direct {
        let Hint::Unmatched(name) = &part.hint else {
            return None;
        };
        if *table.get_or_insert(name) != name {
            return None;
        }
        if part.not_null && part.overruled != Some(true) {
            key.get_or_insert_with(|| part.path[depth].clone());
        }
    }
    key
}

/// Makes an object from the columns of `x`.
fn as_json(fields: &[Field]) -> String {
    let parts = fields.iter().map(|field| {
        let column = format!("x.{}", field.column);
        let value = match &field.ty {
            RustType::Struct(object) => {
                let value = as_json(&object.fields);
                let columns = match &object.presence {
                    Presence::Always => Vec::new(),
                    Presence::Key(key) => {
                        let fields = object.fields.iter().filter(|field| field.name == *key);
                        fields.map(|field| field.column.clone()).collect()
                    }
                    Presence::Any(columns) => columns.clone(),
                };
                let columns: Vec<_> = columns.iter().map(|column| format!("x.{column}")).collect();
                match columns.as_slice() {
                    [] => value,
                    [only] => format!("case when {only} is not null then {value} end"),
                    _ => {
                        let columns = columns.join(", ");
                        format!("case when num_nonnulls({columns}) > 0 then {value} end")
                    }
                }
            }
            // Many readers of JSON would turn a number into one with less precision.
            RustType::Decimal => format!("{column}::text"),
            RustType::Vec(item) if **item == RustType::Decimal => format!("{column}::text[]"),
            _ => column,
        };
        format!("'{}', {value}", field.name.trim_start_matches("r#"))
    });
    format!(
        "json_build_object({})",
        parts.collect::<Vec<_>>().join(", ")
    )
}
