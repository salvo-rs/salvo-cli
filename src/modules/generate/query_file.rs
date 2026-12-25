//! Reads `queries/*.toml`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use toml_edit::DocumentMut;

use super::sql::Sql;

pub struct QueryFile {
    /// `users` for `queries/users.toml`.
    pub name: String,
    /// Relative to `salvo.toml`.
    pub path: String,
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
    pub sql: Sql,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Returns {
    One,
    Many,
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
#[serde(deny_unknown_fields)]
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
    sql: String,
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
        let mut entries: BTreeMap<String, Entry> = toml_edit::de::from_str(source)?;
        // The document keeps the order of the file, the map does not.
        let document: DocumentMut = source.parse()?;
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
        let sql = Sql::parse(&entry.sql)?;
        let mut sources = BTreeMap::new();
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
        let query = Self {
            name: name.to_owned(),
            route,
            returns: entry.returns,
            summary: entry.summary,
            row: entry.row,
            sources,
            allow_private: entry.allow_private,
            login: entry.login,
            sql,
        };
        query.check()?;
        Ok(query)
    }

    fn check(&self) -> Result<()> {
        let find = |name: &str| self.sql.params.iter().find(|param| param.name == name);
        for (name, source) in &self.sources {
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
        if self.route.is_none() && self.login {
            bail!("login only applies to a query with a route");
        }
        if self.route.is_none() && !self.sources.is_empty() {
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

    /// Applies the settings for all queries. Without a route the caller gives every value.
    pub fn apply(&mut self, defaults: &BTreeMap<String, Source>) -> Result<()> {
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

/// Also rules out Rust keywords.
fn is_snake_case(name: &str) -> bool {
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
        let defaults = BTreeMap::from([("user_id".to_owned(), Source::Login)]);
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
