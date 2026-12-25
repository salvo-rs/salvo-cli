//! `salvo generate --table posts`: writes the first query file for a table. From then on it is the
//! user's.

use std::fmt::Write;

use anyhow::Result;

use super::super::Failure;
use super::postgres::{ColumnInfo, Database};
use super::render::TAKEN;
use super::types::{Enums, RustType, rust_name, singular};

/// What the settings say that matters here.
pub struct Context<'a> {
    pub private: &'a [String],
    /// Parameters that clients do not choose, such as `user_id`.
    pub params: Vec<&'a str>,
    /// Whether routes can ask for a login.
    pub has_login: bool,
}

pub struct Draft {
    /// `posts` for `queries/posts.toml`.
    pub name: String,
    pub text: String,
}

/// A column that clients read, write or both.
struct Column<'a> {
    /// As the SQL has it, with quotes if it needs them.
    name: String,
    /// `:title`, with a cast where Postgres needs one.
    param: String,
    info: &'a ColumnInfo,
}

/// The server sets these.
const TIMES: [&str; 3] = ["created_at", "updated_at", "deleted_at"];

impl Draft {
    pub async fn new(table: &str, database: &mut Database, context: &Context<'_>) -> Result<Self> {
        let columns = database.columns(table).await?;
        if columns.is_empty() {
            return Err(Failure::error(
                "NO_TABLE",
                format!(
                    "the database in DATABASE_URL has no table {table}. Apply the migrations first"
                ),
            ));
        }
        let mut keys = columns.iter().filter(|column| column.is_key);
        let (Some(key), None) = (keys.next(), keys.next()) else {
            return Err(Failure::error(
                "NO_KEY",
                format!(
                    "{table} has no primary key of a single column, so its queries are up to you. \
                     `salvo generate --examples` has some to start from"
                ),
            ));
        };
        let plain = table.rsplit('.').next().unwrap_or(table).trim_matches('"');
        let name = plain
            .to_lowercase()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let text = Table {
            sql_name: if table.contains('"') || is_plain(&table.replace('.', "_")) {
                table.to_owned()
            } else {
                quote(table)
            },
            name: &name,
            key,
            columns: &columns,
            context,
        }
        .draft();
        Ok(Self { name, text })
    }
}

struct Table<'a> {
    sql_name: String,
    name: &'a str,
    key: &'a ColumnInfo,
    columns: &'a [ColumnInfo],
    context: &'a Context<'a>,
}

impl Table<'_> {
    fn is_private(&self, column: &ColumnInfo) -> bool {
        self.context.private.iter().any(|private| {
            let (table, name) = private.rsplit_once('.').unwrap_or(("", private));
            let same_table = table.is_empty() || table.rsplit('.').next() == Some(self.name);
            same_table && name.eq_ignore_ascii_case(&column.name)
        })
    }

    fn is_known(column: &ColumnInfo) -> bool {
        RustType::new(&column.info, &mut Enums::new()).is_some()
    }

    fn column<'c>(&self, info: &'c ColumnInfo) -> Column<'c> {
        let param = info
            .name
            .to_lowercase()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        Column {
            name: if is_plain(&info.name) {
                info.name.clone()
            } else {
                quote(&info.name)
            },
            param: format!(":{param}"),
            info,
        }
    }

    /// Columns such as `user_id`, which the settings give a value.
    fn owners(&self) -> Vec<Column<'_>> {
        let is_owner = |column: &&ColumnInfo| {
            self.context
                .params
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&column.name))
        };
        self.columns
            .iter()
            .filter(is_owner)
            .map(|column| self.column(column))
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.columns.iter().any(|column| column.name == name)
    }

    /// What clients may choose.
    fn writable(&self) -> Vec<Column<'_>> {
        let is_writable = |column: &&ColumnInfo| {
            !TIMES.contains(&column.name.as_str())
                && !column.is_generated
                // Counts up by itself.
                && !(column.has_default && column.default.is_none())
                && !column.is_key
                && !self.is_private(column)
                && Self::is_known(column)
                && !self.context.params.iter().any(|name| name.eq_ignore_ascii_case(&column.name))
        };
        self.columns
            .iter()
            .filter(is_writable)
            .map(|column| self.column(column))
            .collect()
    }

    fn draft(&self) -> String {
        let item = singular(self.name);
        let snake = snake_case(&item);
        let row = if TAKEN.contains(&item.as_str()) {
            format!("{item}Row")
        } else {
            item
        };
        let words = snake.replace('_', " ");
        let route = self.name.replace('_', "-");
        let table = &self.sql_name;
        let key = self.column(self.key);
        let (key_name, key_param) = (&key.name, &key.param);
        let owners = self.owners();
        let writable = self.writable();

        let is_shown = |column: &&ColumnInfo| {
            column.name != "deleted_at" && !self.is_private(column) && Self::is_known(column)
        };
        let shown = self.columns.iter().filter(is_shown).map(|info| {
            let column = self.column(info);
            match rust_name(&info.name) {
                Some(_) => column.name,
                None => format!("{} as {}", column.name, &column.param[1..]),
            }
        });
        let shown: Vec<_> = shown.collect();
        let shown = wrap(&shown);

        // What every query about existing rows has to ask for.
        let mut own: Vec<String> = owners
            .iter()
            .map(|owner| format!("{} = {}", owner.name, cast(owner)))
            .collect();
        if self.has("deleted_at") {
            own.push("deleted_at is null".into());
        }
        let one = [vec![format!("{key_name} = {}", cast(&key))], own.clone()]
            .concat()
            .join(" and ");
        // A route that changes something should not be open to everyone by accident.
        let login = match owners.is_empty() && self.context.has_login {
            true => "login = true\n",
            false => "",
        };
        let mut text = String::from(
            "# Written once by `salvo generate --table`, and yours to change from now on.\n",
        );
        if owners.is_empty() {
            let who = if self.context.has_login {
                "Every user who is logged in"
            } else {
                "Everyone"
            };
            let _ = writeln!(
                text,
                "# {who} may change these rows, because no column says whose they are. To let only some do it, give the\n\
                 # queries that write a hoop that checks it: `hoops = [\"crate::auth::require_admin\"]`"
            );
        }
        for column in self.columns.iter().filter(|column| !Self::is_known(column)) {
            let _ = writeln!(
                text,
                "# `{}` is {}, which has no Rust type here. To return it, cast it: `{0}::text as {0}`.",
                column.name, column.info
            );
        }

        // Read
        let mut filters = own;
        if let Some(name) = self.search_column() {
            filters.insert(
                0,
                format!("(:keyword?::text is null or {name} ilike '%' || :keyword || '%')"),
            );
        }
        let filters = match filters.is_empty() {
            true => String::new(),
            false => format!("\nwhere {}", filters.join("\n  and ")),
        };
        let is_text = RustType::new(&self.key.info, &mut Enums::new()) == Some(RustType::String);
        let direction = if is_text { "" } else { "-" };
        let _ = write!(
            text,
            "\n[list_{name}]\nroute = \"GET /{route}\"\nreturns = \"page\"\nrow = \"{row}\"\n\
             # The first is the default. Add more columns that clients can sort by, with an index for each.\n\
             sort = [\"{direction}{}\"]\nsql = '''\nselect {shown}\nfrom {table}{filters}\n'''\n",
            self.key.name,
            name = self.name,
        );
        let _ = write!(
            text,
            "\n[get_{snake}]\nroute = \"GET /{route}/{{{}}}\"\nreturns = \"one\"\nrow = \"{row}\"\nsql = '''\n\
             select {shown}\nfrom {table} where {one}\n'''\n",
            &key_param[1..]
        );

        // Create
        let missing = self.columns.iter().find(|column| {
            column.not_null
                && !column.has_default
                && !TIMES.contains(&column.name.as_str())
                && (self.is_private(column) || !Self::is_known(column))
        });
        let new_key = !self.key.has_default && !self.key.is_generated;
        let is_uuid = RustType::new(&self.key.info, &mut Enums::new()) == Some(RustType::Uuid);
        if let Some(column) = missing {
            let _ = write!(
                text,
                "\n# There is no query to create a {words}, because the client cannot send `{}`. Without a `route`, a query\n\
                 # is a function for a handler of your own.\n",
                column.name
            );
        } else {
            let mut columns = Vec::new();
            let mut values = Vec::new();
            if new_key {
                columns.push(key_name.clone());
                values.push(cast(&key));
            }
            for owner in &owners {
                columns.push(owner.name.clone());
                values.push(cast(owner));
            }
            for name in TIMES.iter().take(2) {
                let mut found = self.columns.iter();
                let found = found.find(|column| column.name == *name);
                if found.is_some_and(|column| column.not_null && !column.has_default) {
                    columns.push((*name).to_owned());
                    values.push("now()".into());
                }
            }
            for column in &writable {
                let value = cast(&Column {
                    name: column.name.clone(),
                    param: match column.info.not_null && !column.info.has_default {
                        true => column.param.clone(),
                        false => format!("{}?", column.param),
                    },
                    info: column.info,
                });
                columns.push(column.name.clone());
                values.push(match &column.info.default {
                    Some(default) if column.info.has_default => {
                        format!("coalesce({value}, {default})")
                    }
                    _ => value,
                });
            }
            let id = if new_key && is_uuid {
                format!("params.{} = \"uuidv7\"\n", &key_param[1..])
            } else {
                String::new()
            };
            let insert = if columns.is_empty() {
                format!("insert into {table} default values")
            } else {
                format!(
                    "insert into {table} ({})\nvalues ({})",
                    wrap(&columns),
                    wrap(&values)
                )
            };
            let _ = write!(
                text,
                "\n[create_{snake}]\nroute = \"POST /{route}\"\nreturns = \"one\"\nrow = \"{row}\"\n{login}{id}{}sql = '''\n\
                 {insert}\nreturning {shown}\n'''\n",
                checks(&writable)
            );
        }

        // Change
        let mut sets: Vec<String> = writable
            .iter()
            .map(|column| {
                let (name, param) = (&column.name, &column.param);
                let value = |param: String| {
                    cast(&Column {
                        name: name.clone(),
                        param,
                        info: column.info,
                    })
                };
                if column.info.not_null {
                    format!("{name} = coalesce({}, {name})", value(format!("{param}?")))
                } else {
                    format!(
                        "{name} = case when {param}.sent then {} else {name} end",
                        value(param.clone())
                    )
                }
            })
            .collect();
        if !sets.is_empty() {
            if self.has("updated_at") {
                sets.push("updated_at = now()".into());
            }
            let _ = write!(
                text,
                "\n# Changes only what the client sends.\n[update_{snake}]\nroute = \"PATCH /{route}/{{{}}}\"\n\
                 returns = \"one\"\nrow = \"{row}\"\n{login}{}sql = '''\nupdate {table} set\n  {}\nwhere {one}\n\
                 returning {shown}\n'''\n",
                &key_param[1..],
                checks(&writable),
                sets.join(",\n  ")
            );
        }

        // Delete
        let delete = if self.has("deleted_at") {
            format!("update {table} set deleted_at = now() where {one}")
        } else {
            format!("delete from {table} where {one}")
        };
        let _ = write!(
            text,
            "\n[delete_{snake}]\nroute = \"DELETE /{route}/{{{}}}\"\n{login}sql = \"{}\"\n",
            &key_param[1..],
            delete.replace('\\', "\\\\").replace('"', "\\\"")
        );
        text
    }

    /// What someone would search for.
    fn search_column(&self) -> Option<String> {
        let is_text = |column: &&ColumnInfo| {
            !self.is_private(column)
                && RustType::new(&column.info, &mut Enums::new()) == Some(RustType::String)
        };
        let mut names = ["title", "name"].into_iter();
        names
            .find(|name| {
                self.columns
                    .iter()
                    .filter(is_text)
                    .any(|column| column.name == *name)
            })
            .map(str::to_owned)
    }
}

/// `check.title = { max = 200 }` for a `varchar(200)`.
fn checks(columns: &[Column]) -> String {
    let mut text = String::new();
    for column in columns {
        if let Some(max) = column.info.max_length {
            let _ = writeln!(text, "check.{} = {{ max = {max} }}", &column.param[1..]);
        }
    }
    text
}

/// The parameter as the SQL needs it.
fn cast(column: &Column) -> String {
    let is_citext = column.info.info.to_string().eq_ignore_ascii_case("citext");
    format!(
        "{}{}",
        column.param,
        if is_citext { "::text::citext" } else { "" }
    )
}

/// With line breaks, so that no line gets too long.
fn wrap(parts: &[String]) -> String {
    let mut text = String::new();
    let mut length = 0;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            text.push(',');
            if length + part.len() > 90 {
                text.push_str("\n  ");
                length = 0;
            } else {
                text.push(' ');
            }
        }
        text.push_str(part);
        length += part.len() + 2;
    }
    text
}

/// Whether Postgres reads it as the same name without quotes.
fn is_plain(name: &str) -> bool {
    let is_word = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    is_word && !RESERVED.contains(&name)
}

/// Words that Postgres does not take as the name of a column.
/// <https://www.postgresql.org/docs/current/sql-keywords-appendix.html>
const RESERVED: [&str; 77] = [
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "column",
    "constraint",
    "create",
    "current_catalog",
    "current_date",
    "current_role",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "from",
    "grant",
    "group",
    "having",
    "in",
    "initially",
    "intersect",
    "into",
    "lateral",
    "leading",
    "limit",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "placing",
    "primary",
    "references",
    "returning",
    "select",
    "session_user",
    "some",
    "symmetric",
    "system_user",
    "table",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "when",
    "where",
    "window",
];

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `OrderLine` to `order_line`.
fn snake_case(name: &str) -> String {
    let mut text = String::new();
    for (index, c) in name.char_indices() {
        if c.is_uppercase() && index > 0 {
            text.push('_');
        }
        text.extend(c.to_lowercase());
    }
    text
}
