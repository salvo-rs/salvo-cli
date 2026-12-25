//! Reads `queries/*.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use toml_edit::DocumentMut;

use super::sql::{Clauses, SORT, Sql};
use super::types::{Limits, Number};

pub struct QueryFile {
    /// `users` for `queries/users.toml`.
    pub name: String,
    /// Relative to `salvo.toml`.
    pub path: String,
    /// For the router of the whole file, as Rust expressions.
    pub hoops: Vec<String>,
    pub queries: Vec<Query>,
}

pub struct Query {
    pub name: String,
    pub route: Option<Route>,
    pub returns: Option<Returns>,
    /// For the function and the API docs.
    pub summary: Option<String>,
    /// Name of the struct for a row. Queries that share it must return the same columns.
    pub row: Option<String>,
    /// Parameters that do not come from the client. `posts.id` for a field in a list.
    pub sources: BTreeMap<String, Source>,
    /// Private columns that clients of this route may see.
    pub allow_private: Vec<String>,
    /// The route needs a login, also when the SQL does not ask who it is.
    pub login: bool,
    /// For the route of this query, as Rust expressions.
    pub hoops: Vec<String>,
    /// What clients may send. `posts.title` for a field in a list.
    pub checks: BTreeMap<String, Limits>,
    /// Those of them that are, at least in part, from the settings.
    pub default_checks: BTreeSet<String>,
    /// Columns that the client can sort by. The first is the default.
    pub sort: Vec<SortKey>,
    pub page: Page,
    pub sql: Sql,
    /// The SQL without order and limit, for the number of all rows. Only with pages.
    pub count: Option<Sql>,
}

/// `-created_at`
#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub column: String,
    pub descending: bool,
}

/// How many rows are on a page.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Page {
    /// Unless the client says how many.
    pub size: i64,
    pub max: i64,
}

impl Default for Page {
    fn default() -> Self {
        Self { size: 20, max: 100 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Returns {
    One,
    Many,
    /// Some of the rows, and how many there are in all.
    Page,
    /// How many rows changed.
    Count,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// The id of the user who is logged in.
    Login,
    /// Something else about the caller, from a function of the project.
    Function(String),
    /// A new id.
    Uuidv7,
    /// Only says that the setting for all queries does not apply here.
    Client,
    /// `limit` or `offset`, from the number and the size of the page.
    Page,
}

/// Settings for all queries.
#[derive(Default)]
pub struct Defaults {
    pub sources: BTreeMap<String, Source>,
    pub checks: BTreeMap<String, Limits>,
}

impl Source {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "login" => Self::Login,
            "uuidv7" => Self::Uuidv7,
            "client" => Self::Client,
            _ if text.contains("::") && syn::parse_str::<syn::Path>(text).is_ok() => {
                Self::Function(text.to_owned())
            }
            _ => bail!(
                "{text:?} is not \"login\", \"uuidv7\", \"client\" or the path of a function like \"crate::auth::tenant_id\""
            ),
        })
    }

    /// Whether there is no value without a login.
    pub fn is_caller(&self) -> bool {
        matches!(self, Self::Login | Self::Function(_))
    }
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "expected a query such as `[list_users]`. Before the first one there can only be `hoops`"
)]
struct Entry {
    summary: Option<String>,
    route: Option<String>,
    returns: Option<Returns>,
    row: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, Setting>,
    #[serde(default)]
    allow_private: Vec<String>,
    #[serde(default)]
    login: bool,
    #[serde(default)]
    hoops: Vec<String>,
    #[serde(default)]
    check: BTreeMap<String, BTreeMap<String, Check>>,
    #[serde(default)]
    sort: Vec<String>,
    page: Option<Page>,
    sql: String,
}

/// `check.title = { max = 200 }`, or `check.posts.title = { max = 200 }` for a field in a list.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "expected a number, or limits like `{ min = 1, max = 200 }` for a field of a list"
)]
enum Check {
    Limit(Number),
    Field(Limits),
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "expected text like \"login\", or `params.posts.id = \"uuidv7\"` for a list"
)]
enum Setting {
    Value(String),
    /// For the fields of a list.
    Fields(BTreeMap<String, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// `GET`, `POST`, `PUT`, `PATCH` or `DELETE`.
    pub method: String,
    /// As written, with the leading slash.
    pub path: String,
    /// The names in braces.
    pub params: Vec<String>,
}

impl Route {
    fn parse(text: &str) -> Result<Self> {
        let Some((method, path)) = text.split_once(' ') else {
            bail!("route must look like \"GET /users/{{id}}\"");
        };
        let path = path.trim();
        if !["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&method) {
            bail!("route must start with GET, POST, PUT, PATCH or DELETE");
        }
        if !path.starts_with('/') || path.contains(char::is_whitespace) {
            bail!("the path of a route must start with a slash and have no spaces");
        }
        let mut params = Vec::new();
        let mut rest = path;
        while let Some(start) = rest.find('{') {
            let Some(param) = PathParam::parse(&rest[start..]) else {
                bail!("the path of the route has an unclosed brace");
            };
            params.push(param.name.to_owned());
            rest = &rest[start + param.length..];
        }
        Ok(Self {
            method: method.to_owned(),
            path: path.to_owned(),
            params,
        })
    }

    pub fn has_body(&self) -> bool {
        matches!(self.method.as_str(), "POST" | "PUT" | "PATCH")
    }

    /// The path without the names of its parameters. Two routes with the same shape answer the same
    /// requests.
    pub fn shape(&self) -> String {
        let mut shape = format!("{} /", self.method);
        let mut rest = self.path.trim_matches('/');
        while let Some(start) = rest.find('{') {
            let Some(param) = PathParam::parse(&rest[start..]) else {
                break;
            };
            shape.push_str(&rest[..start]);
            shape.push_str(&format!("{{{}{}}}", param.wildcard, param.constraint));
            rest = &rest[start + param.length..];
        }
        shape + rest
    }

    /// Whether this route, when it comes first, takes requests that are meant for `other`.
    pub fn hides(&self, other: &Self) -> bool {
        let mut segments = self::segments(&self.path).into_iter();
        let mut others = self::segments(&other.path).into_iter();
        self.method == other.method
            && loop {
                match (segments.next(), others.next()) {
                    (Some(segment), Some(_)) if segment.starts_with("{*") => break true,
                    (Some(segment), Some(other)) => {
                        // `{id:num}` might not match, so give it the benefit of the doubt.
                        if !takes_anything(segment) && segment != other {
                            break false;
                        }
                    }
                    (None, None) => break true,
                    _ => break false,
                }
            }
    }

    /// Sorts `users/me` before `users/{id}`, because Salvo takes the first route that matches.
    pub fn order(path: &str) -> Vec<(u8, &str)> {
        segments(path)
            .into_iter()
            .map(|segment| match segment {
                _ if segment.starts_with("{*") => (3, segment),
                _ if takes_anything(segment) => (2, segment),
                _ if segment.contains('{') => (1, segment),
                _ => (0, segment),
            })
            .collect()
    }
}

/// `{id}`, or one of Salvo's other forms: `{*rest}`, `{id:num}` and `{id|[0-9]+}`.
struct PathParam<'a> {
    wildcard: &'a str,
    name: &'a str,
    /// With the `:` or `|`.
    constraint: &'a str,
    /// Including the braces.
    length: usize,
}

impl<'a> PathParam<'a> {
    /// Reads the one at the start of the text. A regular expression can have braces of its own.
    fn parse(text: &'a str) -> Option<Self> {
        let mut depth = 0;
        let mut escaped = false;
        let end = text.find(|c: char| {
            match c {
                _ if escaped => {}
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            escaped = c == '\\' && !escaped;
            depth == 0
        })?;
        let inner = &text[1..end];
        let named = inner.trim_start_matches(['*', '+', '?']);
        let (wildcard, _) = inner.split_at(inner.len() - named.len());
        let (name, constraint) = named.split_at(named.find([':', '|']).unwrap_or(named.len()));
        Some(Self {
            wildcard,
            name,
            constraint,
            length: end + 1,
        })
    }
}

/// Splits a path at the slashes outside of braces.
fn segments(path: &str) -> Vec<&str> {
    let mut rest = path.trim_matches('/');
    let mut segments = Vec::new();
    let mut length = 0;
    while let Some(c) = rest[length..].chars().next() {
        match c {
            '/' => {
                segments.push(&rest[..length]);
                rest = &rest[length + 1..];
                length = 0;
            }
            '{' => {
                length += PathParam::parse(&rest[length..]).map_or(1, |param| param.length);
            }
            _ => length += c.len_utf8(),
        }
    }
    segments.push(rest);
    segments
}

/// Whether a segment is just `{id}`.
fn takes_anything(segment: &str) -> bool {
    segment.starts_with('{')
        && PathParam::parse(segment)
            .is_some_and(|param| param.length == segment.len() && param.constraint.is_empty())
}

impl QueryFile {
    /// Adds every problem in the file to `problems`.
    pub fn read(directory: &Path, path: &Path, problems: &mut Vec<String>) -> Result<Self> {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let shown = super::super::add::relative(directory, path);
        let mut file = Self {
            name: stem.into_owned(),
            path: shown,
            hoops: Vec::new(),
            queries: Vec::new(),
        };
        if !is_snake_case(&file.name) {
            problems.push(format!(
                "{}: the file name becomes a Rust module, use lowercase letters, digits and `_`",
                file.path
            ));
        }
        if let Err(error) = file.parse(&source, problems) {
            problems.push(format!("{}: {error:#}", file.path));
        }
        Ok(file)
    }

    fn parse(&mut self, source: &str, problems: &mut Vec<String>) -> Result<()> {
        // The document keeps the order of the file, the map does not.
        let mut document: DocumentMut = source.parse()?;
        // It can also be a query with this name.
        let has_hoops = document.get("hoops").is_some_and(|item| item.is_value());
        if let Some(hoops) = has_hoops.then(|| document.remove("hoops")).flatten() {
            let hoops = toml_edit::de::from_str::<BTreeMap<String, Vec<String>>>(&format!(
                "hoops = {hoops}"
            ))
            .context("hoops")?;
            self.hoops = hoops.into_values().flatten().collect();
            check_hoops(&self.hoops)?;
        }
        // From the text if possible, because then errors show the line.
        let mut entries: BTreeMap<String, Entry> = if self.hoops.is_empty() {
            toml_edit::de::from_str(source)?
        } else {
            toml_edit::de::from_document(document.clone())?
        };
        for (name, _) in document.iter() {
            let Some(entry) = entries.remove(name) else {
                continue;
            };
            match Query::new(name, entry) {
                Ok(query) => self.queries.push(query),
                Err(error) => problems.push(format!("{} [{name}]: {error:#}", self.path)),
            }
        }
        Ok(())
    }
}

impl Query {
    fn new(name: &str, entry: Entry) -> Result<Self> {
        if !is_snake_case(name) {
            bail!("the name becomes a Rust function, use lowercase letters, digits and `_`");
        }
        if ["pool", "router"].contains(&name) {
            bail!("the generated code has its own function `{name}`, choose another name");
        }
        if let Some(row) = &entry.row
            && (!row.starts_with(|c: char| c.is_ascii_uppercase())
                || !row.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            bail!("row becomes a Rust struct, use a name like `User`");
        }
        let route = entry.route.as_deref().map(Route::parse).transpose()?;
        let sort = sort_keys(&entry.sort)?;
        let is_page = entry.returns == Some(Returns::Page);
        let (sql, count) = read_sql(&entry.sql, !sort.is_empty(), is_page)?;
        let mut sources = BTreeMap::new();
        if is_page {
            sources.insert("limit".to_owned(), Source::Page);
            sources.insert("offset".to_owned(), Source::Page);
        }
        for (name, setting) in entry.params {
            let settings = match setting {
                Setting::Value(source) => vec![(name, source)],
                Setting::Fields(fields) => fields
                    .into_iter()
                    .map(|(field, source)| (format!("{name}.{field}"), source))
                    .collect(),
            };
            for (name, source) in settings {
                let source = Source::parse(&source).with_context(|| format!("params.{name}"))?;
                sources.insert(name, source);
            }
        }
        let mut checks = BTreeMap::new();
        for (name, parts) in entry.check {
            let mut limits = Limits::default();
            let is_off = parts.is_empty();
            for (part, check) in parts {
                match (part.as_str(), check) {
                    ("min", Check::Limit(number)) => limits.min = Some(number),
                    ("max", Check::Limit(number)) => limits.max = Some(number),
                    (_, Check::Limit(_)) => {
                        bail!("check.{name}: there is `min` and `max`, but no `{part}`")
                    }
                    (_, Check::Field(limits)) => {
                        checks.insert(format!("{name}.{part}"), limits);
                    }
                }
            }
            // `check.posts.title` says nothing about the list itself.
            if is_off || !limits.is_none() {
                checks.insert(name, limits);
            }
        }
        check_hoops(&entry.hoops)?;
        let page = entry.page.unwrap_or_default();
        if entry.page.is_some() && !is_page {
            bail!("page only applies to `returns = \"page\"`");
        }
        if page.size < 1 || page.size > page.max {
            bail!(
                "page.size has to be at least 1 and at most page.max, which is {}",
                page.max
            );
        }
        let query = Self {
            name: name.to_owned(),
            route,
            returns: entry.returns,
            summary: entry.summary,
            row: entry.row,
            sources,
            allow_private: entry.allow_private,
            login: entry.login,
            hoops: entry.hoops,
            checks,
            default_checks: BTreeSet::new(),
            sort,
            page,
            sql,
            count,
        };
        query.check()?;
        Ok(query)
    }

    fn check(&self) -> Result<()> {
        let find = |name: &str| self.sql.params.iter().find(|param| param.name == name);
        let is_reserved = |name: &str| match name {
            "sort" => !self.sort.is_empty(),
            "page" | "size" => self.returns == Some(Returns::Page),
            _ => false,
        };
        if let Some(param) = self
            .sql
            .params
            .iter()
            .find(|param| is_reserved(&param.name))
        {
            bail!(
                "`:{0}` is in the SQL, but the client already sends `{0}` for {1}. Give the parameter another name",
                param.name,
                if param.name == "sort" {
                    "the order"
                } else {
                    "the page"
                }
            );
        }
        for (name, source) in self
            .sources
            .iter()
            .filter(|(_, source)| **source != Source::Page)
        {
            let Some((list, field)) = name.split_once('.') else {
                match find(name) {
                    None => bail!("params.{name} is not used in the SQL as `:{name}`"),
                    Some(param) if param.is_list() => bail!(
                        "`:{name}` is a list of objects. Set its fields, e.g. `params.{name}.id = \"uuidv7\"`"
                    ),
                    Some(_) => continue,
                }
            };
            let mut fields = find(list).into_iter().flat_map(|param| &param.fields);
            if !fields.any(|known| known.name == field) {
                bail!("params.{name}: the SQL has no list `:{list}` with a field `{field}`");
            }
            if source.is_caller() {
                bail!(
                    "params.{name} would be the same for every object in the list. \
                     Use a parameter of its own in the SQL, e.g. `:{field}`"
                );
            }
        }
        let list = self.sql.params.iter().find(|param| param.is_list());
        if let Some((list, route)) = list.zip(self.route.as_ref())
            && !route.has_body()
        {
            bail!(
                "`:{}` is a list of objects, which needs a JSON body. Use POST, PUT or PATCH",
                list.name
            );
        }
        self.check_limits()?;
        if self.route.is_none() {
            for (key, is_used) in [
                ("login", self.login),
                ("hoops", !self.hoops.is_empty()),
                ("check", !self.checks.is_empty()),
            ] {
                if is_used {
                    bail!("{key} only applies to a query with a route");
                }
            }
        }
        if self.route.is_none() && self.sources.values().any(|source| *source != Source::Page) {
            bail!(
                "params only applies to a query with a route, others get every value from the caller"
            );
        }
        for name in self.route.iter().flat_map(|route| &route.params) {
            let Some(param) = find(name) else {
                bail!("the path has {{{name}}}, but the SQL does not use `:{name}`");
            };
            if param.is_list() {
                bail!("`:{name}` is a list of objects, so it cannot be in the path");
            }
            if param.optional {
                bail!("`:{name}?` is part of the path, so it cannot be optional");
            }
            if self
                .sources
                .get(name)
                .is_some_and(|source| *source != Source::Client)
            {
                bail!("`{name}` is in the path and in params, keep one of them");
            }
        }
        if let Some(route) = self.route.as_ref().filter(|route| !route.has_body())
            && let Some(param) = self.sql.params.iter().find(|param| param.clearable)
        {
            bail!(
                "`:{0}.sent` is for JSON bodies. A {1} request cannot send null, so `:{0}? is not null` says the same",
                param.name,
                route.method
            );
        }
        Ok(())
    }

    /// Whether every check is about something that the client sends.
    fn check_limits(&self) -> Result<()> {
        for name in self.checks.keys() {
            let (list, field) = match name.split_once('.') {
                Some((list, field)) => (list, Some(field)),
                None => (name.as_str(), None),
            };
            let param = self.sql.params.iter().find(|param| param.name == list);
            let param = param.filter(|param| {
                field.is_none_or(|name| param.fields.iter().any(|field| field.name == name))
            });
            let sent = |name: &str| {
                self.sources
                    .get(name)
                    .is_none_or(|source| *source == Source::Client)
            };
            match (param, field) {
                (None, None) => bail!("check.{name} is not used in the SQL as `:{name}`"),
                (None, Some(field)) => {
                    bail!("check.{name}: the SQL has no list `:{list}` with a field `{field}`")
                }
                _ if self.is_in_path(name) => {
                    bail!(
                        "check.{name}: `{name}` is in the path, where a wrong value finds nothing"
                    )
                }
                _ if !sent(name) => bail!("check.{name}: the client does not send `{name}`"),
                _ => {}
            }
        }
        Ok(())
    }

    /// Applies the settings for all queries. Without a route the caller gives every value.
    pub fn apply(&mut self, defaults: &Defaults) -> Result<()> {
        self.apply_sources(&defaults.sources)?;
        // Again, now that it is clear what else the client does not send.
        self.check_limits()?;
        if self.route.as_ref().is_none_or(|route| !route.has_body()) {
            return Ok(());
        }
        let mut names = Vec::new();
        for param in &self.sql.params {
            let fields = param
                .fields
                .iter()
                .map(|field| format!("{}.{}", param.name, field.name));
            names.extend(fields);
            if !self.is_in_path(&param.name) {
                names.push(param.name.clone());
            }
        }
        for name in names {
            let last = name.rsplit('.').next().unwrap_or(&name);
            let default = defaults.checks.iter();
            let mut default = default.filter(|(other, _)| other.eq_ignore_ascii_case(last));
            let Some((_, limits)) = default.next() else {
                continue;
            };
            let is_sent = self
                .sources
                .get(&name)
                .is_none_or(|source| *source == Source::Client);
            let own = self.checks.get(&name).copied();
            // `check.title = {}` turns it off.
            if !is_sent || own.is_some_and(Limits::is_none) {
                continue;
            }
            let own = own.unwrap_or_default();
            let both = Limits {
                min: own.min.or(limits.min),
                max: own.max.or(limits.max),
            };
            if both != own {
                self.checks.insert(name.clone(), both);
                self.default_checks.insert(name);
            }
        }
        Ok(())
    }

    fn apply_sources(&mut self, defaults: &BTreeMap<String, Source>) -> Result<()> {
        // Someone who writes `:USER_ID` means the same.
        let default = |name: &str| {
            let mut defaults = defaults.iter();
            let found = defaults.find(|(other, _)| other.eq_ignore_ascii_case(name));
            found.map(|(_, source)| source)
        };
        if self.route.is_some() {
            for param in &self.sql.params {
                let name = &param.name;
                for field in param.fields.iter().map(|field| &field.name) {
                    if default(field).is_some()
                        && !self.sources.contains_key(&format!("{name}.{field}"))
                    {
                        bail!(
                            "[generate.params] in salvo.toml says where `:{field}` comes from, but in the list \
                             `:{name}` the client would choose it. Write `:{field}` instead, or \
                             `params.{name}.{field} = \"client\"` if the client may choose it"
                        );
                    }
                }
                let Some(source) = default(name) else {
                    continue;
                };
                if self.sources.contains_key(name) {
                    continue;
                }
                if param.is_list() {
                    bail!(
                        "[generate.params] in salvo.toml says where `:{name}` comes from, but here it is a list. \
                         Give the list another name"
                    );
                }
                let choice =
                    format!("or write `params.{name} = \"client\"` if the client may choose it");
                if self.is_in_path(name) {
                    bail!(
                        "[generate.params] in salvo.toml says where `:{name}` comes from, but it is in the path. \
                         Give it another name there, {choice}"
                    );
                }
                if param.optional {
                    bail!(
                        "`:{name}` always has a value because of [generate.params] in salvo.toml. \
                         Write it without `?` or `.sent`, {choice}"
                    );
                }
                self.sources.insert(name.clone(), source.clone());
            }
        }
        self.sources.retain(|_, source| *source != Source::Client);
        Ok(())
    }

    /// Whether the route answers 401 without a login.
    pub fn needs_login(&self) -> bool {
        self.login || self.sources.values().any(Source::is_caller)
    }

    pub fn is_in_path(&self, param: &str) -> bool {
        let route = self.route.as_ref();
        route.is_some_and(|route| route.params.iter().any(|name| name == param))
    }
}

fn sort_keys(names: &[String]) -> Result<Vec<SortKey>> {
    let mut keys: Vec<SortKey> = Vec::new();
    for name in names {
        let column = name.strip_prefix('-').unwrap_or(name);
        if keys.iter().any(|key| key.column == column) {
            bail!("sort has `{column}` twice, but clients can always turn the order around");
        }
        keys.push(SortKey {
            column: column.to_owned(),
            descending: name.starts_with('-'),
        });
    }
    Ok(keys)
}

/// The SQL with a place for the order and with a limit, and the one that counts all rows.
fn read_sql(source: &str, is_sorted: bool, is_page: bool) -> Result<(Sql, Option<Sql>)> {
    if !is_sorted && !is_page {
        return Ok((Sql::parse(source)?, None));
    }
    let clauses = Clauses::find(source)?;
    let source = source[..clauses.end.unwrap_or(source.len())].trim_end();
    let key = if is_sorted {
        "sort"
    } else {
        "`returns = \"page\"`"
    };
    if clauses.returning.is_some() {
        bail!("{key} is for `select`");
    }
    if is_sorted && clauses.order.is_some() {
        bail!("sort writes the `order by`, so remove it from the SQL");
    }
    if is_page && clauses.limit.is_some() {
        bail!("`returns = \"page\"` adds `limit` and `offset`, so remove them from the SQL");
    }
    if is_page && !is_sorted && clauses.order.is_none() {
        bail!(
            "without an order, rows can be on two pages or on none. Add `sort = [\"-id\"]`, or an `order by` that \
             ends with something unique"
        );
    }
    let limit = [clauses.limit, clauses.lock].into_iter().flatten().min();
    let end = limit.unwrap_or(source.len());
    let (before, after) = source.split_at(end);
    let mut text = source.to_owned();
    if is_sorted {
        text = format!("{}\n{SORT}", before.trim_end());
        if !after.is_empty() {
            text = format!("{text}\n{after}");
        }
    }
    if !is_page {
        return Ok((Sql::parse(&text)?, None));
    }
    let own = Sql::parse(source)?;
    if let Some(param) = own
        .params
        .iter()
        .find(|param| ["limit", "offset"].contains(&param.name.as_str()))
    {
        bail!(
            "`returns = \"page\"` has a `:{}` of its own, give yours another name",
            param.name
        );
    }
    text.push_str("\nlimit :limit offset :offset");
    let sql = Sql::parse(&text)?;
    let start = clauses.order.or(clauses.lock).unwrap_or(source.len());
    let count = Sql::parse(source[..start].trim_end())?.for_counting(&sql);
    Ok((sql, Some(count)))
}

/// Paths and calls, which work wherever the generated code is.
fn check_hoops(hoops: &[String]) -> Result<()> {
    for hoop in hoops {
        let is_path = |expression: &syn::Expr| match expression {
            syn::Expr::Path(path) => path.path.segments.len() > 1,
            _ => false,
        };
        let is_fine = match syn::parse_str::<syn::Expr>(hoop) {
            Ok(syn::Expr::Call(call)) => is_path(&call.func),
            Ok(expression) => is_path(&expression),
            Err(_) => false,
        };
        // A comment would hide what comes after it.
        let is_whole = syn::parse_str::<syn::Expr>(&format!("f({hoop})")).is_ok();
        if !is_fine || !is_whole {
            bail!(
                "hoops: {hoop:?} is not a path like \"crate::auth::require_admin\" or a call like \
                 \"crate::hoops::rate_limit::per_minute(60)\""
            );
        }
    }
    Ok(())
}

/// Also rules out Rust keywords.
pub fn is_snake_case(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && syn::parse_str::<syn::Ident>(name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(source: &str) -> String {
        let mut file = QueryFile {
            name: "users".into(),
            path: "queries/users.toml".into(),
            hoops: Vec::new(),
            queries: Vec::new(),
        };
        let mut problems = Vec::new();
        if let Err(error) = file.parse(source, &mut problems) {
            problems.push(format!("{error:#}"));
        }
        problems.join("\n")
    }

    #[test]
    fn reads_names_from_every_form_of_path_parameter() {
        let route = Route::parse(r"GET /a/{id}/v{n:num}/{x|[a-z/]{2}\}}.json/{**rest}").unwrap();
        assert_eq!(route.params, ["id", "n", "x", "rest"]);
        assert_eq!(route.shape(), r"GET /a/{}/v{:num}/{|[a-z/]{2}\}}.json/{**}");
        assert_eq!(
            segments(&route.path),
            ["a", "{id}", "v{n:num}", r"{x|[a-z/]{2}\}}.json", "{**rest}"]
        );
        assert!(Route::parse("GET /a/{x|[a-z]{2}").is_err());
    }

    #[test]
    fn fixed_paths_come_before_parameters() {
        let mut paths = [
            "/users/{**rest}",
            "/users/{id}",
            "/users",
            "/users/{id:num}",
            "/users/me",
        ];
        paths.sort_by_key(|path| Route::order(path));
        assert_eq!(
            paths,
            [
                "/users",
                "/users/me",
                "/users/{id:num}",
                "/users/{id}",
                "/users/{**rest}"
            ]
        );
    }

    #[test]
    fn a_parameter_hides_fixed_paths() {
        let hides = |first: &str, second: &str| {
            Route::parse(first)
                .unwrap()
                .hides(&Route::parse(second).unwrap())
        };
        assert!(hides("GET /users/{id}", "GET /users/me"));
        assert!(hides("GET /files/{**path}", "GET /files/a/b"));
        assert!(!hides("GET /users/me", "GET /users/{id}"));
        assert!(!hides("GET /users/{id}", "POST /users/me"));
        assert!(!hides("GET /users/{id}", "GET /users/{id}/orders"));
        assert!(!hides("GET /users/{id:num}", "GET /users/me"));
        assert!(!hides("GET /users/{id}.json", "GET /users/me"));
    }

    #[test]
    fn settings_for_all_queries_can_be_overruled_but_not_forgotten() {
        let defaults = Defaults {
            sources: BTreeMap::from([("user_id".to_owned(), Source::Login)]),
            ..Defaults::default()
        };
        let sources = |entry: &str| {
            let mut entries: BTreeMap<String, Entry> = toml_edit::de::from_str(entry).unwrap();
            let mut query = Query::new("a", entries.remove("a").unwrap()).unwrap();
            query
                .apply(&defaults)
                .map(|()| query.sources)
                .map_err(|error| error.to_string())
        };
        let login = Ok(BTreeMap::from([("user_id".to_owned(), Source::Login)]));
        let nothing = Ok(BTreeMap::new());
        let shouted = sources("[a]\nsql = 'select :USER_ID'\nroute = 'GET /a'");
        assert_eq!(
            shouted,
            Ok(BTreeMap::from([("USER_ID".to_owned(), Source::Login)]))
        );
        let sql = "sql = 'select :user_id'";
        assert_eq!(sources(&format!("[a]\n{sql}\nroute = 'GET /a'")), login);
        assert_eq!(sources(&format!("[a]\n{sql}")), nothing);
        assert_eq!(sources("[a]\nsql = 'select 1'\nroute = 'GET /a'"), nothing);
        for route in ["GET /a", "GET /a/{user_id}"] {
            let entry = format!("[a]\n{sql}\nroute = '{route}'\nparams.user_id = 'client'");
            assert_eq!(sources(&entry), nothing);
        }
        let in_path = sources(&format!("[a]\n{sql}\nroute = 'GET /a/{{user_id}}'"));
        assert!(in_path.unwrap_err().contains("it is in the path"));
        let optional = sources("[a]\nsql = 'select :user_id?'\nroute = 'GET /a'");
        assert!(optional.unwrap_err().contains("always has a value"));
    }

    #[test]
    fn explains_what_is_wrong() {
        for (source, expected) in [
            ("[a]\nsql = 'select 1'\nrout = 'x'", "rout"),
            (
                "[a]\nsql = 'select 1'\nroute = 'FETCH /a'",
                "must start with GET",
            ),
            (
                "[a]\nsql = 'select 1'\nroute = 'GET /a/{id}'",
                "does not use `:id`",
            ),
            (
                "[a]\nsql = 'select :id?'\nroute = 'GET /a/{id}'",
                "cannot be optional",
            ),
            (
                "[a]\nsql = 'select 1'\nroute = 'GET /a'\nparams.id = 'login'",
                "not used in the SQL",
            ),
            (
                "[a]\nsql = 'select :id'\nparams.id = 'login'",
                "with a route",
            ),
            ("[a]\nsql = 'select 1'\nparams.id = 'cookie'", "cookie"),
            (
                "[a]\nsql = 'select :id'\nroute = 'GET /a'\nparams.id = 'crate::1'",
                "path of a function",
            ),
            (
                "[a]\nsql = 'select :x::int, :x.sent'\nroute = 'GET /a'",
                "is for JSON bodies",
            ),
            ("[fn]\nsql = 'select 1'", "Rust function"),
            ("[a]\nsql = 'select 1'\nrow = 'user'", "Rust struct"),
        ] {
            let problem = problem(source);
            assert!(problem.contains(expected), "{source}: {problem}");
        }
    }
}
