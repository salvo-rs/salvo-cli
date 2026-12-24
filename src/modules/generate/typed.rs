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
use super::sql::{Param, Placeholder, Sql, Style};
use super::trace;
use super::types::{Enums, Field, RustType, Struct, pascal_case, rust_name, singular};

/// A query and what the database says about it.
pub struct Typed<'a> {
    pub query: &'a Query,
    /// The SQL for Postgres.
    pub text: String,
    /// One for each parameter of the query.
    pub params: Vec<Field>,
    /// What is in a row.
    pub columns: Vec<Field>,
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
        let sql = &query.sql;
        let mut text = sql.render(&Style {
            list: None,
            nested: &|_, rows| format!("(select null::json from ({rows}) x)"),
        });
        let mut found = database.describe(sql, &text).await?;
        let types = std::mem::take(&mut found.params);
        let params = params(query, &types, enums)?;

        let table = |param: usize, alias: &str| list_table(sql, &types, param, alias);
        let mut lists = Vec::new();
        if !sql.nested.is_empty() {
            lists = rows_in_lists(sql, &table, database, rules, enums).await?;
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
            found = database.describe(sql, &text).await?;
        }

        let hidden = rules.check(query, &text, &found)?;
        let leaves = leaves(sql, &table, &found, &hidden, enums)?;
        let typed = Self {
            query,
            text,
            params,
            columns: fields(&prefix(query), &all(&leaves), &lists, 0, false)?,
        };
        typed.check()?;
        Ok(typed)
    }

    fn check(&self) -> Result<(), String> {
        match (self.query.returns, self.columns.is_empty()) {
            (None, false) => {
                return Err("the SQL returns columns, set `returns` to \"one\" or \"many\"".into());
            }
            (Some(Returns::Count), false) => {
                return Err(
                    "`returns = \"count\"` says how many rows changed, so the SQL must not return columns. \
                     Remove `returning`, or set `returns` to \"many\""
                        .into(),
                );
            }
            (Some(Returns::One | Returns::Many), true) => {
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

    pub fn needs_login(&self) -> bool {
        self.query.sources.values().any(Source::is_caller)
    }

    /// Whether the query function takes a struct instead of a single value.
    pub fn takes_struct(&self) -> bool {
        self.params.len() > 1 || self.params.iter().any(|field| field.clearable)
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
        self.query
            .row
            .clone()
            .unwrap_or_else(|| format!("{}Row", self.type_name()))
    }
}

/// How the names of the structs in a row start: `PostAuthor` is in `Post`, and `GetPostAuthor` in
/// `GetPostRow`.
fn prefix(query: &Query) -> String {
    let row = query.row.clone();
    row.unwrap_or_else(|| pascal_case(&query.name))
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
            key: None,
        };
        params.push(Field {
            name,
            column: String::new(),
            ty: RustType::Vec(Box::new(RustType::Struct(item))),
            optional: false,
            clearable: false,
            hidden: false,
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
                if let Some(item) = ty.strip_suffix("[]") {
                    has_arrays = true;
                    arrays.push(format!("${number}::jsonb[]"));
                    columns.push(format!(
                        "(select v from jsonb_to_record(jsonb_build_object('v', {short})) as r (v {item}[])) as {name}"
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
    let hints = hints(&text, found.columns.len());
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
    sql: &Sql,
    table: &dyn Fn(usize, &str) -> String,
    database: &mut Database,
    rules: &Rules,
    enums: &mut Enums,
) -> Result<Vec<Vec<Leaf>>, Problem> {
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
    let found = database.describe(sql, &text).await?;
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
        let mut leaves = Vec::new();
        for ((number, name), hint) in list.columns.iter().enumerate().zip(hints) {
            let content = match list_in(sql, index, number) {
                Some(inner) => Content::Rows(inner),
                None => {
                    let alias = alias(index, number);
                    let column = found.columns.iter().find(|column| column.name == alias);
                    let column = column.ok_or_else(|| {
                        format!("the list `{}` has to be a column of the result", list.name)
                    })?;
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
                ..Leaf::new(name, content)?
            });
        }
        lists.push(leaves);
    }
    Ok(lists)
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
        };
        let plain = name.trim_start_matches("r#");
        if is_object {
            let name = format!("{prefix}{}", pascal_case(plain));
            let parts = leaves.iter().copied();
            let parts = parts
                .filter(|part| part.path.len() > depth + 1 && part.path[depth] == leaf.path[depth]);
            let parts: Vec<_> = parts.collect();
            let key = key(&parts, depth + 1);
            field.column = String::new();
            field.optional = key.is_some();
            field.hidden = false;
            field.ty = RustType::Struct(Struct {
                fields: self::fields(&name, &parts, lists, depth + 1, key.is_some())?,
                name,
                key,
            });
        } else {
            field.ty = match &leaf.content {
                Content::Value(ty) => ty.clone(),
                Content::Rows(index) => {
                    let name = format!("{prefix}{}", singular(plain));
                    RustType::Vec(Box::new(RustType::Struct(Struct {
                        fields: self::fields(&name, &all(&lists[*index]), lists, 0, false)?,
                        name,
                        key: None,
                    })))
                }
            };
        }
        fields.push(field);
    }
    Ok(fields)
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
                let key = object
                    .fields
                    .iter()
                    .find(|it| Some(&it.name) == object.key.as_ref());
                match key {
                    Some(key) => format!("case when x.{} is not null then {value} end", key.column),
                    None => value,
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
