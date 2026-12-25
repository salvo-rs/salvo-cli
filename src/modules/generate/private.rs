//! What a query must not let out: private columns, and columns that nobody named.

use anyhow::{Result, bail};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};

use super::nullable::parse;
use super::postgres::{Description, Table, TableColumn};
use super::query_file::Query;
use super::trace::{self, Catalog, Column, Content};

/// `column`, `table.column` or `schema.table.column`.
#[derive(Debug, Clone, PartialEq)]
struct Private {
    schema: Option<String>,
    table: Option<String>,
    column: String,
}

impl Private {
    fn parse(text: &str) -> Result<Self> {
        let mut parts: Vec<_> = text.split('.').map(str::to_owned).collect();
        if parts.len() > 3 || parts.iter().any(String::is_empty) {
            bail!("{text:?} must look like \"password_hash\" or \"users.password_hash\"");
        }
        Ok(Self {
            column: parts.pop().unwrap_or_default(),
            table: parts.pop(),
            schema: parts.pop(),
        })
    }

    fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        self.column == column
            && self.table.as_ref().is_none_or(|name| name == table)
            && self.schema.as_ref().is_none_or(|name| name == schema)
    }
}

/// The rules for all queries.
pub struct Rules {
    private: Vec<Private>,
    /// Everything in the database.
    tables: Vec<Table>,
}

impl Catalog for Rules {
    fn table(&self, schema: Option<&str>, name: &str) -> Option<Vec<Column>> {
        let mut tables = self.tables.iter();
        let table = tables.find(|table| {
            table.name == name && schema.map_or(table.is_visible, |schema| table.schema == schema)
        })?;
        let columns = table.columns.iter().map(|(column, not_null)| Column {
            name: Some(column.clone()),
            content: Content {
                private: self
                    .covers(&table.schema, &table.name, column)
                    .then(|| column.clone())
                    .into_iter()
                    .collect(),
                row: None,
            },
            from_wildcard: false,
            not_null: *not_null,
        });
        Some(columns.collect())
    }

    fn is_private(&self, column: &str) -> bool {
        self.private.iter().any(|private| private.column == column)
    }
}

/// What to do about a column of the result.
#[derive(Debug, Clone, Default, PartialEq)]
struct Finding {
    content: Content,
    /// Nobody knows what is in it.
    is_unclear: bool,
}

impl Finding {
    fn is_private(&self) -> bool {
        self.is_unclear || !self.content.private.is_empty()
    }
}

impl Rules {
    /// Fails if a name does not exist, because then it protects nothing.
    pub fn new(private: &[String], tables: Vec<Table>) -> Result<Self> {
        let mut rules = Self {
            private: Vec::new(),
            tables,
        };
        for text in private {
            let private = Private::parse(text)?;
            let exists = rules.tables.iter().any(|table| {
                let mut columns = table.columns.iter();
                columns.any(|(column, _)| private.covers(&table.schema, &table.name, column))
            });
            if !exists {
                bail!("the database has no column {text:?}");
            }
            rules.private.push(private);
        }
        Ok(rules)
    }

    fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        let mut private = self.private.iter();
        private.any(|private| private.covers(schema, table, column))
    }

    /// What each column has inside, and whether a `*` stands for some of them.
    fn findings(&self, sql: &str, origins: &[Option<&TableColumn>]) -> (Vec<Finding>, bool) {
        let traced = parse(sql).and_then(|statement| trace::results(&statement, self));
        let traced = traced.filter(|columns| columns.len() == origins.len());
        let has_wildcard = match &traced {
            Some(columns) => columns.iter().any(|column| column.from_wildcard),
            None => has_wildcard(sql),
        };
        let findings = origins.iter().enumerate().map(|(index, origin)| {
            // Postgres knows best.
            if let Some(TableColumn {
                schema,
                table,
                name,
            }) = origin
            {
                let is_private = self.covers(schema, table, name);
                return Finding {
                    content: Content {
                        private: is_private.then(|| name.clone()).into_iter().collect(),
                        row: None,
                    },
                    is_unclear: false,
                };
            }
            match &traced {
                Some(columns) => Finding {
                    content: columns[index].content.clone(),
                    is_unclear: false,
                },
                None => Finding {
                    content: Content::default(),
                    is_unclear: !self.private.is_empty(),
                },
            }
        });
        (findings.collect(), has_wildcard)
    }

    /// Whether each column of the result may have something private inside.
    pub fn private_columns(&self, text: &str, description: &Description) -> Vec<bool> {
        let columns = description.columns.iter();
        let origins: Vec<_> = columns.map(|column| column.origin.as_ref()).collect();
        let (findings, _) = self.findings(text, &origins);
        findings.iter().map(Finding::is_private).collect()
    }

    /// Whether each column of the result has to stay on the server. Fails if a client would get it.
    pub fn check(
        &self,
        query: &Query,
        text: &str,
        description: &Description,
    ) -> Result<Vec<bool>, String> {
        let columns = &description.columns;
        // Without the suffix that overrules whether the column can be null.
        let names: Vec<&str> = columns
            .iter()
            .map(|column| column.name.trim_end_matches(['!', '?']))
            .collect();
        let origins: Vec<_> = columns
            .iter()
            .map(|column| column.origin.as_ref())
            .collect();
        let (findings, has_wildcard) = self.findings(text, &origins);

        for allowed in &query.allow_private {
            let mut results = names.iter().zip(&findings);
            if !results.any(|(name, finding)| name == allowed && finding.is_private()) {
                return Err(format!(
                    "allow_private has `{allowed}`, but the query returns no private column with this name"
                ));
            }
        }
        let is_allowed = |name: &str| query.allow_private.iter().any(|allowed| allowed == name);
        if query.route.is_some() {
            if has_wildcard {
                let public = names.iter().zip(&findings);
                let public = public.filter(|(_, finding)| !finding.is_private());
                let public: Vec<_> = public.map(|(name, _)| *name).collect();
                return Err(format!(
                    "a route has to name what it returns, or a column that is added later would show up too. \
                     Instead of `*`, choose from: {}",
                    public.join(", ")
                ));
            }
            for (name, finding) in names.iter().zip(&findings) {
                if let Some(problem) = problem(name, finding, is_allowed(name)) {
                    return Err(problem);
                }
            }
        }
        let hidden = names.iter().zip(&findings);
        Ok(hidden
            .map(|(name, finding)| finding.is_private() && !is_allowed(name))
            .collect())
    }
}

/// Why a route cannot return the column.
fn problem(name: &str, finding: &Finding, is_allowed: bool) -> Option<String> {
    if let Some(table) = &finding.content.row {
        let (what, example) = match table.as_str() {
            "*" => ("everything that a `*` stands for".to_owned(), "id".into()),
            _ => (format!("whole rows of `{table}`"), format!("{table}.id")),
        };
        return Some(format!(
            "`{name}` has {what}, so a column that is added later would show up too. \
             Name the columns, e.g. with `jsonb_build_object('id', {example})`"
        ));
    }
    if is_allowed || !finding.is_private() {
        return None;
    }
    let private = &finding.content.private;
    if private.is_empty() {
        return Some(format!(
            "`salvo generate` cannot follow this SQL, so `{name}` might have a private column inside. \
             Write it in a simpler way, or add `allow_private = [{name:?}]` if everyone who can call this route may \
             see it"
        ));
    }
    let names: Vec<_> = private.iter().map(|name| format!("`{name}`")).collect();
    let names = names.join(" and ");
    let what = match private.len() {
        1 if private.contains(name) => format!("{names}, which is"),
        1 => format!("{names} as `{name}`, but {names} is"),
        _ => format!("{names} as `{name}`, but {names} are"),
    };
    Some(format!(
        "the route returns {what} private in salvo.toml. Leave it out, or add `allow_private = [{name:?}]` if everyone \
         who can call this route may see it"
    ))
}

/// For SQL that cannot be followed. A `*` between two values is a multiplication.
fn has_wildcard(sql: &str) -> bool {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize();
    let mut tokens = tokens.unwrap_or_default();
    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
    let is_keyword =
        |token: &Token, keyword| matches!(token, Token::Word(word) if word.keyword == keyword);
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Mul if depth == 0 => match tokens.get(index + 1) {
                None | Some(Token::Comma) => return true,
                Some(next) if is_keyword(next, Keyword::FROM) => return true,
                _ => {}
            },
            _ => {}
        }
    }
    tokens
        .first()
        .is_some_and(|token| is_keyword(token, Keyword::TABLE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables() -> Vec<Table> {
        [
            ("public", "users", &["id", "name", "password_hash"][..]),
            ("public", "posts", &["id", "user_id", "title", "note"]),
            ("public", "tasks", &["id", "note"]),
            ("archive", "posts", &["id", "note"]),
            // A table with a column of the same name.
            ("public", "status", &["status"]),
        ]
        .map(|(schema, name, columns)| Table {
            schema: schema.into(),
            name: name.into(),
            is_visible: schema == "public",
            columns: columns
                .iter()
                .map(|column| ((*column).to_owned(), true))
                .collect(),
        })
        .into()
    }

    fn rules() -> Rules {
        let private = ["password_hash".to_owned(), "public.posts.note".to_owned()];
        Rules::new(&private, tables()).unwrap()
    }

    /// What is in the last column, as if Postgres had not found a table column behind it.
    #[track_caller]
    fn last(sql: &str) -> Content {
        let statement = parse(sql).unwrap_or_else(|| panic!("cannot parse {sql}"));
        let columns = trace::results(&statement, &rules());
        let columns = columns.unwrap_or_else(|| panic!("cannot follow {sql}"));
        columns.last().unwrap().content.clone()
    }

    #[track_caller]
    fn private(column: &str, statements: &[&str]) {
        for sql in statements {
            let names: Vec<_> = last(sql).private.into_iter().collect();
            assert_eq!(names, [column], "{sql}");
        }
    }

    #[track_caller]
    fn public(statements: &[&str]) {
        for sql in statements {
            assert_eq!(last(sql), Content::default(), "{sql}");
        }
    }

    #[test]
    fn knows_which_columns_of_a_list_are_never_null() {
        let is_not_null = |list: &str| {
            let rows = trace::ROWS;
            let sql = format!(
                "with x as (select id, max(name) as name from users group by id) \
                 select (select c1 from ({list}) \"{rows}\" (c1) limit 1) \
                 from users u left join posts p on p.user_id = u.id"
            );
            let columns = trace::results(&parse(&sql).unwrap(), &rules()).unwrap();
            columns[0].not_null
        };
        for list in [
            "select t.id from tasks t",
            "select (id) from tasks",
            "select t.id from (select id from tasks) t",
            "select x.id from x",
        ] {
            assert!(is_not_null(list), "{list}");
        }
        for list in [
            // Finds nothing, perhaps.
            "select (select id from tasks where id = 1)",
            "select (select c1 from (select id from tasks) x (c1) limit 1)",
            // The left join in the query around the list decides about these.
            "select p.id from tasks t",
            "select (p.id) from tasks t",
            "select title from tasks t",
            "select t.id from (select p.id) t",
            "select x.name from x",
            "select max(t.id) from tasks t",
            "select t.id from tasks t union select null",
        ] {
            assert!(!is_not_null(list), "{list}");
        }
    }

    #[test]
    fn names_everything_that_an_exception_would_let_out() {
        let finding = Finding {
            content: Content {
                private: ["email".to_owned(), "secret".to_owned()].into(),
                row: None,
            },
            is_unclear: false,
        };
        let problem = super::problem("people", &finding, false).unwrap();
        assert!(
            problem.contains("`email` and `secret` as `people`"),
            "{problem}"
        );
    }

    #[test]
    fn finds_private_columns_in_lists() {
        private(
            "password_hash",
            &[
                "select (select coalesce(json_agg(json_build_object('id', x.c1, 'o', case when x.c1 is not null then \
                 json_build_object('p', x.c2) end)), '[]') from (select id, password_hash from users) x (c1, c2))",
                "select (select json_agg(json_build_object('l', x.c1)) from (select (select json_agg(json_build_object(\
                 'p', x.c1)) from (select u.password_hash from users u) x (c1)) from posts) x (c1))",
            ],
        );
        public(&[
            "select (select json_agg(json_build_object('id', x.c1)) from (select id, password_hash from users) x (c1, c2))",
            "select p.title from unnest($1::uuid[], $2::text[]) as p (id, title)",
        ]);
    }

    #[test]
    fn finds_private_columns_in_expressions() {
        private(
            "password_hash",
            &[
                "select coalesce(password_hash, '') from users",
                "select upper(u.password_hash) as x from users u",
                "select 'x' || (password_hash) from users",
                "select jsonb_build_object('h', u.password_hash) from users u",
                "select json_object('h': password_hash) from users",
                "select case when true then password_hash end from users",
                "select case when id = 1 then '' else password_hash end from users",
                "select (select password_hash from users limit 1)",
                "select array(select password_hash from users)",
                "select array_agg(password_hash order by id) from users",
                "select array[password_hash] from users",
                "select name from users union select password_hash from users",
                "insert into users (id) values (1) returning lower(password_hash)",
                "update users set name = '' returning new.password_hash || ''",
                "delete from posts using users where true returning password_hash || ''",
                "select \"password_hash\" || '' from users",
                "select (u).password_hash || '' from users u",
                "select upper(public.users.password_hash) from public.users",
                "select x.password_hash || '' from get_user(1) x",
                "values ('x'), ((select password_hash from users limit 1))",
            ],
        );
    }

    #[test]
    fn follows_subqueries() {
        private(
            "password_hash",
            &[
                "with x as (select upper(password_hash) as h from users) select h from x",
                "with x (h) as (select upper(password_hash) from users) select y.h from x y",
                "with x as (select password_hash from users) select upper(y.h) from x as y (h)",
                "select max(x.h) from (select password_hash as h from users) x",
                "select upper(x.h) from (select *, password_hash as h from users) x",
                "select upper(y.h) from (select * from (select password_hash as h from users) x) y",
                "select upper(c) from (select * from users) x (a, b, c)",
                "select upper(c) from users as x (a, b, c)",
                "select upper(x.\"?column?\") from (select password_hash || '' from users) x",
                "with x as (select * from users) select x.password_hash || '' from x",
                "with recursive x as (select 1 as n, password_hash as h from users \
                 union all select n + 1, h from x) select max(h) from x",
                // Only the third row has it.
                "with recursive x (a, b, c) as (select '', '', password_hash from users \
                 union all select b, c, c from x) select max(a) from x",
                "select json_agg(x) from (select id, password_hash from users) x",
                "with x as (delete from users returning password_hash as h) select max(h) from x",
                "with users as (select id, upper(password_hash) as h from users) select h from users",
                "select max(x.column1) from (values ((select password_hash from users))) x",
                "select max(a) from (values ((select password_hash from users))) x (a)",
                "select y.h || '' from users u, lateral (select u.password_hash as h) y",
            ],
        );
        public(&[
            "with x as (select * from users) select x.name || '' from x",
            "with x as (select password_hash as h, name from users) select max(name) from x",
            "select json_agg(x) from (select id, name from users) x",
            "select json_agg(y) from (select * from (select id, name from users) x) y",
            "select json_agg(x order by x.id) from (select id from users where password_hash = '') x",
            "with recursive x as (select 1 as n union all select n + 1 from x) select max(n) from x",
            "select upper(b) from (select * from users) x (a, b, c)",
        ]);
    }

    #[test]
    fn follows_functions_in_from() {
        private(
            "password_hash",
            &[
                "select max(e) from users u, unnest(array[u.password_hash]) e",
                "select e.v || '' from users u, unnest(array[u.password_hash]) e (v)",
                "select max(v) from users u, unnest(array[u.password_hash]) e (v)",
                "select max(e) from users, regexp_split_to_table(password_hash, '') e",
                "select unnest || '' from users, unnest(array[password_hash])",
                "select max(value) from users u, jsonb_each_text(jsonb_build_object('h', u.password_hash))",
                "select max(value) from users u, jsonb_each_text(to_jsonb(u))",
            ],
        );
        public(&[
            "select max(e) from users u, unnest(array[u.name]) e where u.password_hash = ''",
            "select json_agg(x) from unnest(array[1]) x",
            "select n + 1 from generate_series(1, 3) n",
            "select upper(x.name) from jsonb_to_recordset($1) as x (id int, name text)",
        ]);
    }

    #[test]
    fn a_question_about_a_private_column_is_not_the_column() {
        public(&[
            "select password_hash is not null from users",
            "select password_hash = $1 as is_right from users",
            "select count(password_hash) from users",
            "select count(*) from users",
            "select exists(select * from users)",
            "select case when password_hash is null then 'new' else name end from users",
            "select max(name) filter (where password_hash <> '') from users",
            "select row_number() over (partition by password_hash order by id) from users",
            "select '***' as password_hash from users",
            "select current_date, now() - make_interval(days => 3) from users",
            "select ctid::text, u.xmin::text from users u",
        ]);
    }

    #[test]
    fn a_name_means_what_it_means_to_postgres() {
        private(
            "note",
            &[
                "select upper(p.note) from posts p, tasks t",
                "select upper(note) from posts",
                "select upper(public.posts.note) from public.posts",
                "select (select upper(p.note) from tasks x limit 1) from posts p",
                "select (select upper(title || p.note) from tasks x limit 1) from posts p",
            ],
        );
        public(&[
            "select upper(t.note) from posts p, tasks t",
            "select upper(note) from tasks",
            "select upper(p.note) from archive.posts p",
            "select upper(archive.posts.note) from archive.posts",
            // The inner `x` and the inner `note`.
            "select (select upper(x.note) from tasks x limit 1) as note from posts x",
            "select (select upper(note) from tasks limit 1) as note from posts",
            "with posts as (select id, id::text as note from tasks) select upper(note) from posts",
        ]);
    }

    #[test]
    fn finds_whole_rows() {
        for (sql, table) in [
            ("select to_jsonb(u) from users u", "u"),
            ("select json_agg(tasks) from tasks", "tasks"),
            ("select json_agg(t.*) from tasks t", "t"),
            ("select json_agg(status.*) from status", "status"),
            ("select (select json_agg(t) from tasks t)", "t"),
            ("delete from tasks returning to_jsonb(old)", "old"),
            ("select t.to_jsonb from tasks t", "t"),
            ("select json_agg(x) from (select * from tasks) x", "*"),
            ("select array(select * from status)", "*"),
            (
                "select max(value) from tasks t, jsonb_each_text(to_jsonb(t))",
                "t",
            ),
            (
                "merge into tasks t using users u on true when matched then delete returning to_jsonb(t)",
                "t",
            ),
        ] {
            assert_eq!(last(sql).row.as_deref(), Some(table), "{sql}");
        }
        public(&[
            "select upper(status) from status",
            "select count(t) from tasks t",
        ]);
        // Both, so that allowing one does not hide the other.
        let both = last("select jsonb_build_array(password_hash, to_jsonb(t)) from users, tasks t");
        assert!(both.private.contains("password_hash"));
        assert_eq!(both.row.as_deref(), Some("t"));
        // A private column in a whole row.
        private("password_hash", &["select to_jsonb(u) from users u"]);
    }

    #[test]
    fn many_subqueries_with_the_same_names_take_no_time() {
        let chain = |first: &str| {
            let mut sql = format!("with a0 as (select {first} as v from users)");
            for index in 1..40 {
                let before = index - 1;
                sql += &format!(
                    ", a{index} as (select upper(x.v || y.v) as v from a{before} x, a{before} y)"
                );
            }
            sql + " select max(v) from a39"
        };
        public(&[&chain("name")]);
        private("password_hash", &[&chain("password_hash")]);
    }

    #[test]
    fn what_it_cannot_follow_counts_as_private() {
        for sql in [
            "select upper(x) from users natural join (select * from tasks natural join posts) y (x)",
            "select upper(nobody_knows) from users",
            "select x from users, xmltable('/a' passing name columns x text) y",
            "select max(e) from (table users) x (a, b, e)",
            "this is not sql",
        ] {
            let (findings, _) = rules().findings(sql, &[None]);
            assert!(findings[0].is_unclear, "{sql}");
            assert!(problem("x", &findings[0], false).is_some());
            assert_eq!(problem("x", &findings[0], true), None);
        }
        // Without private columns there is nothing to look for.
        let nothing = Rules::new(&[], tables()).unwrap();
        let (findings, _) = nothing.findings("this is not sql", &[None]);
        assert!(!findings[0].is_private());
    }

    #[test]
    fn a_wildcard_is_fine_when_a_subquery_has_the_names() {
        let origins = [None, None];
        for (sql, expected) in [
            ("select * from tasks", true),
            ("select t.* from tasks t", true),
            ("select * from (select * from tasks) x", true),
            ("select * from (select id, note from tasks) x", false),
            (
                "with x as (select id, note from tasks) select * from x",
                false,
            ),
            ("insert into tasks (id) values (1) returning *", true),
            ("table tasks", true),
            ("select * from get_task(1)", true),
            ("select * from tasks what is this", true),
            ("this is not sql returning a.*, 1", true),
            ("select a * b from (select * from users) x what", false),
        ] {
            assert_eq!(rules().findings(sql, &origins).1, expected, "{sql}");
        }
    }

    #[test]
    fn rejects_names_that_protect_nothing() {
        for name in ["password", "tasks.password_hash", "a.b.c.d", "users."] {
            assert!(Rules::new(&[name.into()], tables()).is_err(), "{name}");
        }
        for name in ["note", "tasks.note", "archive.posts.note"] {
            assert!(Rules::new(&[name.into()], tables()).is_ok(), "{name}");
        }
    }
}
