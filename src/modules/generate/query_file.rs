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
    /// Parameters that do not come from the client.
    pub sources: BTreeMap<String, Source>,
    pub sql: Sql,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Returns {
    One,
    Many,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The id of the user who is logged in.
    Login,
    /// A new id.
    Uuidv7,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    summary: Option<String>,
    route: Option<String>,
    returns: Option<Returns>,
    row: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, Source>,
    sql: String,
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
            let Some(length) = rest[start..].find('}') else {
                bail!("the path of the route has an unclosed brace");
            };
            // `{*rest}`, `{id:num}` and `{id|[0-9]+}` are Salvo's other forms.
            let inner = rest[start + 1..start + length].trim_start_matches(['*', '+', '?']);
            let name = inner.split([':', '|']).next().unwrap_or("");
            params.push(name.to_owned());
            rest = &rest[start + length + 1..];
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

    /// Two routes with the same shape answer the same requests.
    pub fn shape(&self) -> String {
        let segments = self.path.trim_matches('/').split('/');
        let segments = segments.map(|segment| if segment.contains('{') { "{}" } else { segment });
        format!(
            "{} /{}",
            self.method,
            segments.collect::<Vec<_>>().join("/")
        )
    }

    /// Whether this route, when it comes first, takes requests that are meant for `other`.
    pub fn hides(&self, other: &Self) -> bool {
        let mut segments = self.path.trim_matches('/').split('/');
        let mut others = other.path.trim_matches('/').split('/');
        self.method == other.method
            && loop {
                match (segments.next(), others.next()) {
                    (Some(segment), Some(_)) if segment.starts_with("{*") => break true,
                    (Some(segment), Some(other)) => {
                        // `{id:num}` might not match, so give it the benefit of the doubt.
                        let any = segment.starts_with('{') && !segment.contains([':', '|']);
                        if !any && segment != other {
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
        path.trim_matches('/')
            .split('/')
            .map(|segment| match segment {
                _ if segment.starts_with("{*") => (3, segment),
                _ if segment.starts_with('{') && !segment.contains([':', '|']) => (2, segment),
                _ if segment.contains('{') => (1, segment),
                _ => (0, segment),
            })
            .collect()
    }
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
        if !is_snake_case(name) || ["pool", "router"].contains(&name) {
            bail!("the name becomes a Rust function, use lowercase letters, digits and `_`");
        }
        if let Some(row) = &entry.row
            && (!row.starts_with(|c: char| c.is_ascii_uppercase())
                || !row.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            bail!("row becomes a Rust struct, use a name like `User`");
        }
        let route = entry.route.as_deref().map(Route::parse).transpose()?;
        let sql = Sql::parse(&entry.sql)?;
        let query = Self {
            name: name.to_owned(),
            route,
            returns: entry.returns,
            summary: entry.summary,
            row: entry.row,
            sources: entry.params,
            sql,
        };
        query.check()?;
        Ok(query)
    }

    fn check(&self) -> Result<()> {
        let find = |name: &str| self.sql.params.iter().find(|param| param.name == name);
        for name in self.sources.keys() {
            if find(name).is_none() {
                bail!("params.{name} is not used in the SQL as `:{name}`");
            }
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
            if param.optional {
                bail!("`:{name}?` is part of the path, so it cannot be optional");
            }
            if self.sources.contains_key(name) {
                bail!("`{name}` is in the path and in params, keep one of them");
            }
        }
        Ok(())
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
        let route = Route::parse("GET /a/{id}/{n:num}/{x|[a-z]+}/{**rest}").unwrap();
        assert_eq!(route.params, ["id", "n", "x", "rest"]);
        assert_eq!(route.shape(), "GET /a/{}/{}/{}/{}");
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
            ("[fn]\nsql = 'select 1'", "Rust function"),
            ("[a]\nsql = 'select 1'\nrow = 'user'", "Rust struct"),
        ] {
            let problem = problem(source);
            assert!(problem.contains(expected), "{source}: {problem}");
        }
    }
}
