//! `salvo generate --table posts`: writes the first query file for a table. From then on it is the
//! user's.

use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::Result;

use super::super::Failure;
use super::postgres::{ColumnInfo, Database, TableInfo};
use super::query_file::is_snake_case;
use super::render::TAKEN;
use super::types::{Enums, Limits, RustType, rust_name, singular};

/// What the settings say that matters here.
pub struct Context<'a> {
    pub private: &'a [String],
    /// Parameters that clients do not choose, such as `user_id`.
    pub params: Vec<&'a str>,
    /// `[generate.check]`
    pub checks: &'a BTreeMap<String, Limits>,
    /// Whether routes can ask for a login.
    pub has_login: bool,
}

pub struct Draft {
    /// `posts` for `queries/posts.toml`.
    pub name: String,
    pub text: String,
}

/// A column, and what clients call it.
struct Column<'a> {
    client_name: String,
    info: &'a ColumnInfo,
    /// `None` if no Rust type fits.
    ty: Option<RustType>,
}

impl Column<'_> {
    /// `:title`
    fn param(&self) -> String {
        self.cast("")
    }

    /// `:title?`
    fn optional(&self) -> String {
        self.cast("?")
    }

    /// The parameter as the SQL needs it.
    fn cast(&self, mark: &str) -> String {
        let is_citext = self.info.info.to_string().eq_ignore_ascii_case("citext");
        let cast = if is_citext { "::text::citext" } else { "" };
        format!(":{}{mark}{cast}", self.client_name)
    }

    /// For a `select`.
    fn shown(&self) -> String {
        if self.client_name == self.info.name {
            self.info.sql_name.clone()
        } else {
            format!("{} as {}", self.info.sql_name, self.client_name)
        }
    }

    /// Whether the database has a value of its own for a new row.
    fn has_value(&self) -> bool {
        !self.info.not_null || self.info.has_default
    }
}

/// The server sets these.
const TIMES: [&str; 3] = ["created_at", "updated_at", "deleted_at"];

/// Tables of the people who log in.
const PEOPLE: [&str; 4] = ["users", "user", "accounts", "account"];

impl Draft {
    pub async fn new(table: &str, database: &mut Database, context: &Context<'_>) -> Result<Self> {
        let Some(info) = database.table(table).await? else {
            return Err(Failure::error(
                "NO_TABLE",
                format!(
                    "the database in DATABASE_URL has no table {table}. Apply the migrations first"
                ),
            ));
        };
        let columns = columns(&info.columns);
        let no_key = |reason: String| {
            let text = format!(
                "{reason}, so its queries are up to you. `salvo generate --examples` has some to start from"
            );
            Err(Failure::error("NO_KEY", text))
        };
        let mut keys = columns.iter().filter(|column| column.info.is_key);
        let (Some(key), None) = (keys.next(), keys.next()) else {
            return no_key(format!("{table} has no primary key of a single column"));
        };
        if key.ty.is_none() {
            let (name, ty) = (&key.info.name, &key.info.info);
            return no_key(format!(
                "the primary key `{name}` of {table} is {ty}, which has no Rust type here"
            ));
        }
        let name = plain(&info.name);
        let text = Table {
            name: &name,
            info: &info,
            key,
            columns: &columns,
            context,
        }
        .draft();
        // It becomes the name of a Rust module.
        let name = if is_snake_case(&name) {
            name
        } else {
            format!("table_{name}")
        };
        Ok(Self { name, text })
    }
}

/// Lowercase, with `_` for everything that is not a letter or a digit.
fn plain(name: &str) -> String {
    name.to_lowercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

/// Keeps the names that Rust can have, too, and makes up one for each of the others.
fn columns(infos: &[ColumnInfo]) -> Vec<Column<'_>> {
    let is_fine = |name: &str| rust_name(name).is_some();
    let mut names: Vec<_> = infos
        .iter()
        .map(|info| &info.name)
        .filter(|name| is_fine(name))
        .cloned()
        .collect();
    let client_name = |info: &ColumnInfo| {
        if is_fine(&info.name) {
            return info.name.clone();
        }
        let mut name = plain(&info.name);
        if name.trim_matches('_').is_empty() {
            name = "column".into();
        } else if name.starts_with(|c: char| c.is_ascii_digit()) {
            name = format!("n{name}");
        } else if !is_fine(&name) {
            name.push('_');
        }
        let more = (2..).map(|number| format!("{name}_{number}"));
        let mut choices = std::iter::once(name.clone()).chain(more);
        let name = choices.find(|name| !names.contains(name)).unwrap_or(name);
        names.push(name.clone());
        name
    };
    let client_names: Vec<_> = infos.iter().map(client_name).collect();
    let all = client_names.into_iter().zip(infos);
    all.map(|(client_name, info)| Column {
        client_name,
        info,
        ty: RustType::new(&info.info, &mut Enums::new()),
    })
    .collect()
}

struct Table<'a> {
    /// For routes and queries.
    name: &'a str,
    info: &'a TableInfo,
    key: &'a Column<'a>,
    columns: &'a [Column<'a>],
    context: &'a Context<'a>,
}

impl Table<'_> {
    fn is_private(&self, column: &Column) -> bool {
        self.context.private.iter().any(|private| {
            let (table, name) = private.rsplit_once('.').unwrap_or(("", private));
            let table = table.rsplit('.').next().unwrap_or(table);
            let same_table = table.is_empty() || table.eq_ignore_ascii_case(&self.info.name);
            same_table && name.eq_ignore_ascii_case(&column.info.name)
        })
    }

    /// Columns such as `user_id`, which the settings give a value.
    fn is_owner(&self, column: &Column) -> bool {
        let mut params = self.context.params.iter();
        params.any(|name| name.eq_ignore_ascii_case(&column.client_name))
    }

    /// What clients may choose.
    fn is_writable(&self, column: &Column) -> bool {
        let counts_up = column.info.has_default && column.info.default.is_none();
        !TIMES.contains(&column.info.name.as_str())
            && !column.info.is_generated
            && !counts_up
            && !column.info.is_key
            && !self.is_private(column)
            && !self.is_owner(column)
            && column.ty.is_some()
    }

    fn has(&self, name: &str) -> bool {
        self.columns.iter().any(|column| column.info.name == name)
    }

    /// What one should know before anyone can use the routes.
    fn warnings(&self, is_owned: bool) -> String {
        let mut text = String::new();
        if !is_owned {
            let who = if self.context.has_login {
                "Every user who is logged in"
            } else {
                "Everyone"
            };
            let _ = writeln!(
                text,
                "# {who} may read and change all of these rows, because no column says whose they are."
            );
            for column in self.columns {
                let people = column
                    .info
                    .refers_to
                    .as_deref()
                    .filter(|table| PEOPLE.contains(table));
                if let Some(people) = people {
                    let _ = writeln!(
                        text,
                        "# If `{0}` does (it refers to {people}), add `{0} = \"login\"` under [generate.params] in salvo.toml,\n\
                         # delete this file and run the command again.",
                        column.client_name
                    );
                }
            }
            text.push_str(
                "# To let only some do it, give a query a hoop that checks it: `hoops = [\"crate::auth::require_admin\"]`.\n",
            );
            if self.context.has_login {
                text.push_str("# What everyone may read needs no `login = true`.\n");
            }
        }
        for column in self.columns.iter().filter(|column| column.ty.is_none()) {
            let _ = writeln!(
                text,
                "# `{}` is {}, which has no Rust type here. To return it, cast it: `{}::text as {}`.",
                column.info.name, column.info.info, column.info.sql_name, column.client_name
            );
        }
        text
    }

    /// Limits that the table has and the settings do not, and those of the settings that do not
    /// fit.
    fn checks(&self, columns: &[&Column]) -> String {
        let mut text = String::new();
        for column in columns {
            let name = &column.client_name;
            let mut settings = self.context.checks.iter();
            let default = settings.find(|(other, _)| other.eq_ignore_ascii_case(name));
            let default = default.map(|(_, limits)| *limits).unwrap_or_default();
            if column
                .ty
                .as_ref()
                .is_some_and(|ty| !default.is_none() && default.check(ty).is_err())
            {
                let _ = writeln!(text, "check.{name} = {{}}");
            } else if let Some(max) = column.info.max_length
                && !default.is_within(max.into())
            {
                let _ = writeln!(text, "check.{name} = {{ max = {max} }}");
            }
        }
        text
    }

    fn draft(&self) -> String {
        let item = singular(self.name);
        let snake = snake_case(&item);
        let is_free = !TAKEN.contains(&item.as_str()) && rust_name(&item).as_ref() == Some(&item);
        let row = if is_free { item } else { format!("Row{item}") };
        let words = snake.replace('_', " ");
        let route = self.name.replace('_', "-");
        let table = &self.info.sql_name;
        let (key, key_name) = (self.key, &self.key.info.sql_name);
        let owners: Vec<_> = self
            .columns
            .iter()
            .filter(|column| self.is_owner(column))
            .collect();
        let writable: Vec<_> = self
            .columns
            .iter()
            .filter(|column| self.is_writable(column))
            .collect();
        // One row for each user, so there is nothing to choose.
        let is_single = self.is_owner(key);
        let one_route = match is_single {
            true => format!("/{route}/mine"),
            false => format!("/{route}/{{{}}}", key.client_name),
        };

        let shown = self.columns.iter().filter(|column| {
            column.info.name != "deleted_at" && !self.is_private(column) && column.ty.is_some()
        });
        let shown: Vec<_> = shown.map(Column::shown).collect();
        let shown = wrap(&shown);

        // What every query about existing rows has to ask for.
        let equals = |column: &Column| format!("{} = {}", column.info.sql_name, column.param());
        let mut own: Vec<String> = owners.iter().map(|owner| equals(owner)).collect();
        if self.has("deleted_at") {
            own.push("deleted_at is null".into());
        }
        let mut one = own.clone();
        if !is_single {
            one.insert(0, equals(key));
        }
        let one = one.join(" and ");
        // No route should be open to everyone by accident.
        let login = match owners.is_empty() && self.context.has_login {
            true => "login = true\n",
            false => "",
        };
        let mut text = String::from(
            "# Written once by `salvo generate --table`, and yours to change from now on.\n",
        );
        text.push_str(&self.warnings(!owners.is_empty()));

        // Read
        if !is_single {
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
            let direction = if key.ty == Some(RustType::String) {
                ""
            } else {
                "-"
            };
            let _ = write!(
                text,
                "\n[list_{name}]\nroute = \"GET /{route}\"\nreturns = \"page\"\nrow = \"{row}\"\n{login}\
                 # The first is the default. Add more columns that clients can sort by, with an index for each.\n\
                 sort = [\"{direction}{}\"]\nsql = {}\n",
                key.client_name,
                toml_text(&format!("select {shown}\nfrom {table}{filters}")),
                name = self.name,
            );
        }
        let _ = write!(
            text,
            "\n[get_{snake}]\nroute = \"GET {one_route}\"\nreturns = \"one\"\nrow = \"{row}\"\n{login}sql = {}\n",
            toml_text(&format!("select {shown}\nfrom {table} where {one}"))
        );

        // Create
        let missing = self.columns.iter().find(|column| {
            !column.has_value()
                && !TIMES.contains(&column.info.name.as_str())
                && !self.is_owner(column)
                && (self.is_private(column) || column.ty.is_none())
        });
        let new_key = !key.info.has_default && !key.info.is_generated && !is_single;
        if let Some(column) = missing {
            let _ = write!(
                text,
                "\n# There is no query to create a {words}, because the client cannot send `{}`. Without a `route`, a query\n\
                 # is a function for a handler of your own.\n",
                column.info.name
            );
        } else {
            let mut names = Vec::new();
            let mut values = Vec::new();
            if new_key {
                names.push(key_name.clone());
                values.push(key.param());
            }
            for owner in &owners {
                names.push(owner.info.sql_name.clone());
                values.push(owner.param());
            }
            for column in self.columns.iter().filter(|column| !column.has_value()) {
                if TIMES[..2].contains(&column.info.name.as_str()) {
                    names.push(column.info.sql_name.clone());
                    values.push("now()".into());
                }
            }
            for column in &writable {
                names.push(column.info.sql_name.clone());
                values.push(match &column.info.default {
                    Some(default) => format!("coalesce({}, {default})", column.optional()),
                    None if column.has_value() => column.optional(),
                    None => column.param(),
                });
            }
            let id = if new_key && key.ty == Some(RustType::Uuid) {
                format!("params.{} = \"uuidv7\"\n", key.client_name)
            } else {
                String::new()
            };
            let insert = if names.is_empty() {
                format!("insert into {table} default values")
            } else {
                format!(
                    "insert into {table} ({})\nvalues ({})",
                    wrap(&names),
                    wrap(&values)
                )
            };
            let _ = write!(
                text,
                "\n[create_{snake}]\nroute = \"POST /{route}\"\nreturns = \"one\"\nrow = \"{row}\"\n{login}{id}{}sql = {}\n",
                self.checks(&writable),
                toml_text(&format!("{insert}\nreturning {shown}"))
            );
        }

        // Change
        let mut sets: Vec<String> = writable
            .iter()
            .map(|column| {
                let name = &column.info.sql_name;
                if column.info.not_null {
                    format!("{name} = coalesce({}, {name})", column.optional())
                } else {
                    format!(
                        "{name} = case when :{}.sent then {} else {name} end",
                        column.client_name,
                        column.param()
                    )
                }
            })
            .collect();
        if !sets.is_empty() {
            if self.has("updated_at") {
                sets.push("updated_at = now()".into());
            }
            let update = format!(
                "update {table} set\n  {}\nwhere {one}\nreturning {shown}",
                sets.join(",\n  ")
            );
            let _ = write!(
                text,
                "\n# Changes only what the client sends.\n[update_{snake}]\nroute = \"PATCH {one_route}\"\n\
                 returns = \"one\"\nrow = \"{row}\"\n{login}{}sql = {}\n",
                self.checks(&writable),
                toml_text(&update)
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
            "\n[delete_{snake}]\nroute = \"DELETE {one_route}\"\n{login}sql = {}\n",
            toml_text(&delete)
        );
        text
    }

    /// What someone would search for.
    fn search_column(&self) -> Option<&str> {
        ["title", "name"].into_iter().find(|name| {
            self.columns.iter().any(|column| {
                column.info.name == *name
                    && !self.is_private(column)
                    && column.ty == Some(RustType::String)
            })
        })
    }
}

/// As text in TOML, without escapes if possible.
fn toml_text(sql: &str) -> String {
    if !sql.contains("'''") {
        return format!("'''\n{sql}\n'''");
    }
    let escaped = sql.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"\"\"\n{escaped}\n\"\"\"")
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
