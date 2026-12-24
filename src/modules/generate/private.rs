//! What a query must not let out: private columns, and columns that nobody named.
//!
//! Postgres says which table column a result comes from, also through subqueries and under another
//! name. Only for expressions, which come from no column, this reads the SQL.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use anyhow::{Result, bail};
use sqlparser::ast::{
    BinaryOperator, Delete, Expr, FromTable, FunctionArg, FunctionArgExpr, FunctionArguments,
    Ident, ObjectName, Query, SelectItem, SetExpr, Statement, TableAlias, TableFactor, TableObject,
    Visit, Visitor,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};

use super::nullable::parse;
use super::postgres::{Description, TableColumn};
use super::query_file;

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

    fn covers(&self, column: &TableColumn) -> bool {
        self.column == column.name
            && self.table.as_ref().is_none_or(|it| *it == column.table)
            && self.schema.as_ref().is_none_or(|it| *it == column.schema)
    }
}

/// The rules for all queries.
pub struct Rules {
    private: Vec<Private>,
    /// Every column in the database.
    columns: Vec<TableColumn>,
}

impl Rules {
    /// Fails if a name does not exist, because then it protects nothing.
    pub fn new(private: &[String], columns: Vec<TableColumn>) -> Result<Self> {
        let private = private
            .iter()
            .map(|text| {
                let private = Private::parse(text)?;
                if !columns.iter().any(|column| private.covers(column)) {
                    bail!("the database has no column {text:?}");
                }
                Ok(private)
            })
            .collect::<Result<_>>()?;
        Ok(Self { private, columns })
    }

    /// Whether each column of the result has to stay on the server. Fails if a client would get it.
    pub fn check(
        &self,
        query: &query_file::Query,
        description: &Description,
    ) -> Result<Vec<bool>, String> {
        let columns = &description.columns;
        let statement = parse(&query.sql.text);
        let items = statement.as_ref().and_then(results);
        let wildcard = match &items {
            Some(rows) => rows.iter().flatten().any(Cell::is_wildcard),
            None => has_wildcard(&query.sql.text),
        };
        let mut scan = Scan::new(self, statement.as_ref());
        let mut leaks: Vec<Option<Leak>> = Vec::new();
        for (index, column) in columns.iter().enumerate() {
            let private = |name: &str| self.private.iter().any(|private| private.column == name);
            leaks.push(match (&column.origin, &items) {
                (Some(origin), _) => self
                    .private
                    .iter()
                    .any(|private| private.covers(origin))
                    .then(|| Leak::Column(origin.name.clone())),
                (None, Some(rows)) if !wildcard => {
                    scan.seen.clear();
                    for cell in rows.iter().filter_map(|row| row.get(index)) {
                        scan.cell(*cell);
                    }
                    scan.leak.take()
                }
                (None, Some(_)) => private(shown(&column.name))
                    .then(|| Leak::Column(shown(&column.name).to_owned())),
                // This cannot tell what the expression is, only what the statement is about.
                (None, None) => mentioned(&query.sql.text)
                    .into_iter()
                    .find(|name| private(name))
                    .map(Leak::Column),
            });
        }

        let is_allowed = |name: &str| query.allow_private.iter().any(|allowed| allowed == name);
        for allowed in &query.allow_private {
            let mut leaking = columns.iter().zip(&leaks);
            if !leaking.any(|(column, leak)| {
                shown(&column.name) == allowed && matches!(leak, Some(Leak::Column(_)))
            }) {
                return Err(format!(
                    "allow_private has `{allowed}`, but the query returns no private column with this name"
                ));
            }
        }
        if query.route.is_some() {
            if wildcard {
                let names: Vec<_> = columns
                    .iter()
                    .zip(&leaks)
                    .filter(|(_, leak)| leak.is_none())
                    .map(|(column, _)| column.name.as_str())
                    .collect();
                return Err(format!(
                    "a route has to name what it returns, or a column that is added later would show up too. \
                     Instead of `*`, choose from: {}",
                    names.join(", ")
                ));
            }
            for (column, leak) in columns.iter().zip(&leaks) {
                let name = shown(&column.name);
                match leak {
                    Some(Leak::Column(private)) if !is_allowed(name) => {
                        let what = if private == name {
                            format!("`{name}`, which is")
                        } else {
                            format!("`{private}` as `{name}`, but `{private}` is")
                        };
                        return Err(format!(
                            "the route returns {what} private in salvo.toml. Leave it out, or add \
                             `allow_private = [{name:?}]` if everyone who can call this route may see it"
                        ));
                    }
                    Some(Leak::Row(table)) => {
                        let (what, example) = match table.as_str() {
                            "*" => ("everything that a `*` stands for".to_owned(), "id"),
                            _ => (format!("whole rows of `{table}`"), &*format!("{table}.id")),
                        };
                        return Err(format!(
                            "`{name}` has {what}, so a column that is added later would show up too. \
                             Name the columns, e.g. with `jsonb_build_object('id', {example})`"
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(columns
            .iter()
            .zip(&leaks)
            .map(|(column, leak)| {
                matches!(leak, Some(Leak::Column(_))) && !is_allowed(shown(&column.name))
            })
            .collect())
    }
}

/// The name without the suffix that overrules whether the column can be null.
fn shown(name: &str) -> &str {
    name.trim_end_matches(['!', '?'])
}

/// One value in a result.
#[derive(Clone, Copy)]
enum Cell<'a> {
    Item(&'a SelectItem),
    /// In `values`.
    Expr(&'a Expr),
}

impl Cell<'_> {
    fn is_wildcard(&self) -> bool {
        matches!(
            self,
            Self::Item(SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..))
        )
    }
}

/// What a statement returns. Several rows for the sides of a `union`. `None` if that is not clear.
fn results(statement: &Statement) -> Option<Vec<Vec<Cell<'_>>>> {
    let returning = match statement {
        Statement::Query(query) => return query_results(&query.body),
        Statement::Insert(insert) => &insert.returning,
        Statement::Update(update) => &update.returning,
        Statement::Delete(delete) => &delete.returning,
        _ => return None,
    };
    let row = returning.iter().flatten().map(Cell::Item).collect();
    Some(vec![row])
}

fn query_results(body: &SetExpr) -> Option<Vec<Vec<Cell<'_>>>> {
    match body {
        SetExpr::Select(select) => Some(vec![select.projection.iter().map(Cell::Item).collect()]),
        SetExpr::Query(query) => query_results(&query.body),
        SetExpr::SetOperation { left, right, .. } => {
            let mut rows = query_results(left)?;
            rows.extend(query_results(right)?);
            Some(rows)
        }
        SetExpr::Values(values) => {
            let rows = values.rows.iter();
            Some(
                rows.map(|row| row.content.iter().map(Cell::Expr).collect())
                    .collect(),
            )
        }
        SetExpr::Insert(statement) | SetExpr::Update(statement) | SetExpr::Delete(statement) => {
            results(statement)
        }
        SetExpr::Merge(_) | SetExpr::Table(_) => None,
    }
}

fn tokens(sql: &str) -> Vec<Token> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize();
    let mut tokens = tokens.unwrap_or_default();
    tokens.retain(|token| !matches!(token, Token::Whitespace(_)));
    tokens
}

/// Every name in the statement, and the keywords too.
fn mentioned(sql: &str) -> Vec<String> {
    tokens(sql)
        .into_iter()
        .filter_map(|token| match token {
            Token::Word(word) if word.quote_style.is_some() => Some(word.value),
            Token::Word(word) => Some(word.value.to_lowercase()),
            _ => None,
        })
        .collect()
}

/// For SQL that the parser does not know. A `*` between two values is a multiplication.
fn has_wildcard(sql: &str) -> bool {
    let tokens = tokens(sql);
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

#[derive(Debug, Clone, PartialEq)]
enum Leak {
    /// The value of this private column.
    Column(String),
    /// All columns of this table.
    Row(String),
}

/// Something in the statement that has columns.
#[derive(Clone)]
enum Relation {
    Table(String),
    /// A subquery or common table expression.
    Query(Rc<Subquery>),
    /// A function in `from`, with its arguments.
    Function(Rc<Vec<Expr>>),
}

struct Subquery {
    query: Query,
    /// As in `with x (a, b) as …`.
    columns: Vec<String>,
}

/// Follows the values in a result back to columns.
struct Scan<'a> {
    rules: &'a Rules,
    /// By the name they have in the statement. Does not know which part of it can see them.
    relations: BTreeMap<String, Vec<Relation>>,
    /// How many of the surrounding expressions say something about a value without returning it.
    skipping: usize,
    /// The relations and columns that need no second look. `with recursive` even refers to itself.
    seen: BTreeSet<(*const (), String)>,
    leak: Option<Leak>,
}

impl<'a> Scan<'a> {
    fn new(rules: &'a Rules, statement: Option<&Statement>) -> Self {
        let mut relations = Relations::default();
        if let Some(statement) = statement {
            let _ = statement.visit(&mut relations);
        }
        Self {
            rules,
            relations: relations.0,
            skipping: 0,
            seen: BTreeSet::new(),
            leak: None,
        }
    }

    fn found(&mut self, leak: Leak) {
        self.leak.get_or_insert(leak);
    }

    fn cell(&mut self, cell: Cell) {
        match cell {
            Cell::Expr(expr)
            | Cell::Item(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => {
                self.value(expr);
            }
            Cell::Item(_) => self.found(Leak::Row("*".into())),
        }
    }

    /// Everything that the expression returns.
    fn value(&mut self, expr: &Expr) {
        let skipping = std::mem::take(&mut self.skipping);
        let _ = expr.visit(self);
        self.skipping = skipping;
    }

    fn query(&mut self, query: &Query) {
        match query_results(&query.body) {
            Some(rows) => rows.into_iter().flatten().for_each(|cell| self.cell(cell)),
            None => self.found(Leak::Row("*".into())),
        }
    }

    /// Runs `follow` the first time.
    fn once<T>(&mut self, relation: &Rc<T>, column: &str, follow: impl FnOnce(&mut Self)) {
        let step = (Rc::as_ptr(relation).cast(), column.to_owned());
        if self.seen.insert(step) {
            follow(self);
        }
    }

    /// A function can return whatever it is given.
    fn arguments(&mut self, arguments: &Rc<Vec<Expr>>) {
        self.once(arguments, "*", |scan| {
            arguments.iter().for_each(|argument| scan.value(argument));
        });
    }

    /// `name` or `table.name`.
    fn column(&mut self, table: Option<&str>, name: &str) {
        let everything = || self.relations.values().flatten().cloned().collect();
        let relations: Vec<Relation> = match table {
            None => everything(),
            Some(table) => match self.relations.get(table) {
                Some(relations) => relations.clone(),
                None => vec![Relation::Table(table.to_owned())],
            },
        };
        let mut exists = false;
        for relation in &relations {
            match relation {
                Relation::Table(table) => {
                    let rules = self.rules;
                    let columns = rules.columns.iter();
                    for column in columns.filter(|it| it.table == *table && it.name == name) {
                        exists = true;
                        if rules.private.iter().any(|private| private.covers(column)) {
                            self.found(Leak::Column(name.to_owned()));
                        }
                    }
                }
                Relation::Query(subquery) => exists |= self.column_of(subquery, name),
                Relation::Function(_) => {}
            }
        }
        if exists {
            return;
        }
        if table.is_none()
            && let Some(relations) = self.relations.get(name).cloned()
        {
            for relation in &relations {
                match relation {
                    Relation::Table(_) => self.found(Leak::Row(name.to_owned())),
                    Relation::Query(subquery) => {
                        self.once(subquery, "*", |scan| scan.query(&subquery.query));
                    }
                    Relation::Function(arguments) => self.arguments(arguments),
                }
            }
            return;
        }
        // From a function, or from somewhere this does not see.
        let mut private = self.rules.private.iter();
        if private.any(|private| private.column == name) {
            self.found(Leak::Column(name.to_owned()));
        }
        for relation in &relations {
            if let Relation::Function(arguments) = relation {
                self.arguments(arguments);
            }
        }
    }

    /// Returns whether the subquery has such a column.
    fn column_of(&mut self, subquery: &Rc<Subquery>, name: &str) -> bool {
        let rows = query_results(&subquery.query.body)
            .filter(|rows| !rows.iter().flatten().any(Cell::is_wildcard));
        let Some(rows) = rows else {
            // As in `(select * from users) as x (a, b)`, which hides what `b` was.
            let is_renamed = subquery.columns.iter().any(|column| column == name);
            if is_renamed {
                self.found(Leak::Row("*".into()));
            }
            return is_renamed;
        };
        // The first part of a `union` names the columns.
        let first = rows.first().map(Vec::as_slice).unwrap_or_default();
        let position = first.iter().enumerate().position(|(index, cell)| {
            let given = subquery.columns.get(index).cloned();
            given.or_else(|| cell_name(*cell, index)).as_deref() == Some(name)
        });
        let Some(position) = position else {
            return false;
        };
        self.once(subquery, name, |scan| {
            for cell in rows.iter().filter_map(|row| row.get(position)) {
                scan.cell(*cell);
            }
        });
        true
    }
}

impl Visitor for Scan<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.skipping == 0 {
            match expr {
                Expr::Identifier(name) => self.column(None, &fold(name)),
                Expr::CompoundIdentifier(parts) => {
                    if let [.., table, name] = parts.as_slice() {
                        self.column(Some(&fold(table)), &fold(name));
                    }
                }
                Expr::QualifiedWildcard(name, _) => self.column(None, &last(name)),
                Expr::Subquery(query) => self.query(query),
                Expr::Case {
                    conditions,
                    else_result,
                    ..
                } => {
                    let results = conditions.iter().map(|case| &case.result);
                    for result in results.chain(else_result.as_deref()) {
                        self.value(result);
                    }
                }
                Expr::Function(function) if last(&function.name) != "count" => {
                    match &function.args {
                        FunctionArguments::None => {}
                        FunctionArguments::Subquery(query) => self.query(query),
                        FunctionArguments::List(list) => {
                            let values = values(&list.args);
                            values.iter().for_each(|value| self.value(value));
                        }
                    }
                }
                _ => {}
            }
        }
        self.skipping += usize::from(is_done(expr));
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        self.skipping -= usize::from(is_done(expr));
        ControlFlow::Continue(())
    }
}

/// Whether nothing inside the expression needs another look: either it only says something about
/// its values, like a comparison, or `pre_visit_expr` has picked the parts that it returns.
fn is_done(expr: &Expr) -> bool {
    use BinaryOperator::*;
    match expr {
        Expr::Subquery(_) | Expr::Case { .. } | Expr::Function(_) => true,
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..)
        | Expr::In { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::SimilarTo { .. }
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. }
        | Expr::Exists { .. } => true,
        Expr::BinaryOp { op, .. } => matches!(
            op,
            Eq | NotEq
                | Lt
                | LtEq
                | Gt
                | GtEq
                | PGRegexMatch
                | PGRegexIMatch
                | PGRegexNotMatch
                | PGRegexNotIMatch
        ),
        _ => false,
    }
}

/// Collects the tables and subqueries of a statement.
#[derive(Default)]
struct Relations(BTreeMap<String, Vec<Relation>>);

impl Relations {
    fn add(&mut self, name: String, relation: Relation) {
        self.0.entry(name).or_default().push(relation);
    }

    fn add_query(&mut self, alias: &TableAlias, query: &Query) {
        let subquery = Subquery {
            query: query.clone(),
            columns: alias
                .columns
                .iter()
                .map(|column| fold(&column.name))
                .collect(),
        };
        self.add(fold(&alias.name), Relation::Query(Rc::new(subquery)));
    }

    fn add_function(&mut self, alias: Option<&TableAlias>, name: String, arguments: Vec<Expr>) {
        let name = alias.map_or(name, |alias| fold(&alias.name));
        self.add(name, Relation::Function(Rc::new(arguments)));
    }
}

fn values(arguments: &[FunctionArg]) -> Vec<Expr> {
    arguments
        .iter()
        .filter_map(|argument| match argument {
            FunctionArg::Named { arg, .. }
            | FunctionArg::ExprNamed { arg, .. }
            | FunctionArg::Unnamed(arg) => match arg {
                FunctionArgExpr::Expr(expr) => Some(expr.clone()),
                // A whole row, just like the name alone.
                FunctionArgExpr::QualifiedWildcard(name) => {
                    let name = name.0.last()?.as_ident()?;
                    Some(Expr::Identifier(name.clone()))
                }
                _ => None,
            },
        })
        .collect()
}

impl Visitor for Relations {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        let table = match statement {
            Statement::Insert(insert) => match &insert.table {
                TableObject::TableName(name) => {
                    let table = Relation::Table(last(name));
                    let alias = insert.table_alias.as_ref();
                    let shown = alias.map_or_else(|| last(name), |alias| fold(&alias.alias));
                    self.add(shown, table.clone());
                    Some(table)
                }
                _ => None,
            },
            Statement::Update(update) => table(&update.table.relation),
            Statement::Delete(Delete { from, .. }) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = from;
                from.first().and_then(|from| table(&from.relation))
            }
            _ => None,
        };
        if let Some(table) = table {
            self.add("old".into(), table.clone());
            self.add("new".into(), table);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        for expression in query.with.iter().flat_map(|with| &with.cte_tables) {
            self.add_query(&expression.alias, &expression.query);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: Some(arguments),
                ..
            } => self.add_function(alias.as_ref(), last(name), values(&arguments.args)),
            TableFactor::Function {
                name, args, alias, ..
            } => self.add_function(alias.as_ref(), last(name), values(args)),
            TableFactor::UNNEST {
                alias, array_exprs, ..
            } => self.add_function(alias.as_ref(), "unnest".into(), array_exprs.clone()),
            TableFactor::JsonTable {
                json_expr, alias, ..
            } => self.add_function(alias.as_ref(), "json_table".into(), vec![json_expr.clone()]),
            TableFactor::Table { name, alias, .. } => {
                let Some(table) = table(factor) else {
                    return ControlFlow::Continue(());
                };
                let known = self.0.get(&last(name)).and_then(|relations| {
                    let mut relations = relations.iter();
                    relations.find(|relation| matches!(relation, Relation::Query(_)))
                });
                let known = known.filter(|_| name.0.len() == 1).cloned();
                match (alias, known) {
                    (Some(alias), known) => self.add(fold(&alias.name), known.unwrap_or(table)),
                    (None, None) => self.add(last(name), table),
                    (None, Some(_)) => {}
                }
            }
            TableFactor::Derived {
                subquery,
                alias: Some(alias),
                ..
            } => self.add_query(alias, subquery),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// `None` for a function, which looks like a table with arguments.
fn table(factor: &TableFactor) -> Option<Relation> {
    match factor {
        TableFactor::Table {
            name, args: None, ..
        } => Some(Relation::Table(last(name))),
        _ => None,
    }
}

/// The name that Postgres gives to a column without an alias.
fn cell_name(cell: Cell, index: usize) -> Option<String> {
    fn name(expr: &Expr) -> Option<String> {
        match expr {
            Expr::Identifier(name) => Some(fold(name)),
            Expr::CompoundIdentifier(parts) => parts.last().map(fold),
            Expr::Function(function) => Some(last(&function.name)),
            Expr::Cast { expr, .. } | Expr::Nested(expr) => name(expr),
            Expr::Array(_) => Some("array".into()),
            Expr::Case { else_result, .. } => {
                let name = else_result.as_deref().and_then(name);
                Some(name.unwrap_or_else(|| "case".into()))
            }
            Expr::Subquery(query) => {
                let rows = query_results(&query.body)?;
                cell_name(*rows.first()?.first()?, 0)
            }
            _ => None,
        }
    }
    match cell {
        Cell::Expr(_) => Some(format!("column{}", index + 1)),
        Cell::Item(SelectItem::ExprWithAlias { alias, .. }) => Some(fold(alias)),
        Cell::Item(SelectItem::UnnamedExpr(expr)) => name(expr),
        Cell::Item(_) => None,
    }
}

/// The name as it is in the catalog.
fn fold(ident: &Ident) -> String {
    match ident.quote_style {
        Some(_) => ident.value.clone(),
        None => ident.value.to_lowercase(),
    }
}

fn last(name: &ObjectName) -> String {
    let ident = name.0.last().and_then(|part| part.as_ident());
    ident.map(fold).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> Rules {
        let columns = [
            ("users", "id"),
            ("users", "name"),
            ("users", "password_hash"),
            ("posts", "id"),
            ("posts", "user_id"),
            ("posts", "title"),
            ("posts", "note"),
            ("tasks", "id"),
            ("tasks", "note"),
            // A table with a column of the same name.
            ("status", "status"),
        ];
        let columns = columns.map(|(table, name)| TableColumn {
            schema: "public".into(),
            table: table.into(),
            name: name.into(),
        });
        let private = ["password_hash".to_owned(), "posts.note".to_owned()];
        Rules::new(&private, columns.into()).unwrap()
    }

    /// The leak in the first column, as if Postgres had not found a table column behind it.
    fn leak(sql: &str) -> Option<Leak> {
        let rules = rules();
        let statement = parse(sql).unwrap_or_else(|| panic!("cannot parse {sql}"));
        let mut scan = Scan::new(&rules, Some(&statement));
        for row in results(&statement).unwrap() {
            scan.cell(row[0]);
        }
        scan.leak
    }

    #[track_caller]
    fn check(sql: &str, private: &str) {
        assert_eq!(leak(sql), Some(Leak::Column(private.into())), "{sql}");
    }

    #[test]
    fn finds_private_columns_in_expressions() {
        for sql in [
            "select coalesce(password_hash, '') from users",
            "select upper(u.password_hash) as x from users u",
            "select 'x' || (password_hash) from users",
            "select jsonb_build_object('h', u.password_hash) from users u",
            "select case when true then password_hash end from users",
            "select case when id = 1 then '' else password_hash end from users",
            "select (select password_hash from users limit 1)",
            "select array(select password_hash from users)",
            "select array_agg(password_hash order by id) from users",
            "select array[password_hash] from users",
            "select name from users union select password_hash from users",
            "insert into users (id) values (1) returning lower(password_hash)",
            "update users set name = '' returning new.password_hash || ''",
            "select password_hash || '' from get_user(1)",
            "select \"password_hash\" || '' from users",
            "values ('x'), ((select password_hash from users limit 1))",
            "select max(e) from users u, unnest(array[u.password_hash]) e",
            "select e.v || '' from users u, unnest(array[u.password_hash]) e (v)",
            "select max(v) from users u, unnest(array[u.password_hash]) e (v)",
            "select max(e) from users, regexp_split_to_table(password_hash, '') e",
            "select unnest || '' from users, unnest(array[password_hash])",
            "select max(value) from users u, jsonb_each_text(jsonb_build_object('h', u.password_hash))",
        ] {
            check(sql, "password_hash");
        }
    }

    #[test]
    fn follows_subqueries() {
        for sql in [
            "with x as (select upper(password_hash) as h from users) select h from x",
            "with x (h) as (select upper(password_hash) from users) select y.h from x y",
            "select max(x.h) from (select password_hash as h from users) x",
            "with x as (select * from users) select x.password_hash || '' from x",
            "with recursive x as (select 1 as n, password_hash as h from users \
             union all select n + 1, h from x) select max(h) from x",
            "select json_agg(x) from (select id, password_hash from users) x",
            "with x as (delete from users returning password_hash as h) select max(h) from x",
            "with users as (select id, upper(password_hash) as h from users) select h from users",
            "select max(x.column1) from (values ((select password_hash from users))) x",
            "select max(a) from (values ((select password_hash from users))) x (a)",
        ] {
            check(sql, "password_hash");
        }
        for sql in [
            "with x as (select * from users) select x.name || '' from x",
            "with x as (select password_hash as h, name from users) select max(name) from x",
            "select json_agg(x) from (select id, name from users) x",
            "select json_agg(x order by x.id) from (select id from users where password_hash = '') x",
            "with recursive x as (select 1 as n union all select n + 1 from x) select max(n) from x",
        ] {
            assert_eq!(leak(sql), None, "{sql}");
        }
    }

    #[test]
    fn many_subqueries_with_the_same_names_take_no_time() {
        let chain = |first: &str| {
            let mut sql = format!("with a0 as (select {first} as v from users)");
            for index in 1..40 {
                sql += &format!(", a{index} as (select upper(v) as v from a{})", index - 1);
            }
            leak(&(sql + " select max(v) from a39"))
        };
        assert_eq!(chain("name"), None);
        let private = Leak::Column("password_hash".into());
        assert_eq!(chain("password_hash"), Some(private));
    }

    #[test]
    fn a_question_about_a_private_column_is_not_the_column() {
        for sql in [
            "select password_hash is not null from users",
            "select password_hash = $1 as is_right from users",
            "select count(password_hash) from users",
            "select count(*) from users",
            "select exists(select * from users)",
            "select case when password_hash is null then 'new' else name end from users",
            "select max(name) filter (where password_hash <> '') from users",
            "select '***' as password_hash from users",
            "select max(e) from users u, unnest(array[u.name]) e where u.password_hash = ''",
        ] {
            assert_eq!(leak(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_private_column_belongs_to_its_table() {
        check("select upper(p.note) from posts p, tasks t", "note");
        check("select upper(note) from posts", "note");
        check("select upper(public.posts.note) from posts", "note");
        assert_eq!(leak("select upper(t.note) from posts p, tasks t"), None);
        assert_eq!(leak("select upper(note) from tasks"), None);
    }

    #[test]
    fn finds_whole_rows() {
        for (sql, table) in [
            ("select to_jsonb(u) from users u", "u"),
            ("select json_agg(tasks) from tasks", "tasks"),
            ("select json_agg(t.*) from tasks t", "t"),
            ("select (select json_agg(t) from tasks t)", "t"),
            ("delete from tasks returning to_jsonb(old)", "old"),
            ("select json_agg(x) from (select * from tasks) x", "*"),
            ("select max(b) from (select * from tasks) x (a, b)", "*"),
            ("with x (a, b) as (table tasks) select max(b) from x", "*"),
            (
                "select max(value) from tasks t, jsonb_each_text(to_jsonb(t))",
                "t",
            ),
        ] {
            assert_eq!(leak(sql), Some(Leak::Row(table.into())), "{sql}");
        }
        assert_eq!(leak("select upper(status) from status"), None);
        assert_eq!(leak("select count(t) from tasks t"), None);
        assert_eq!(leak("select json_agg(x) from unnest(array[1]) x"), None);
    }

    #[test]
    fn finds_a_wildcard_in_sql_it_cannot_read() {
        for (sql, expected) in [
            ("select * from users what is this", true),
            ("merge into a using b on true returning a.*, 1", true),
            ("merge into a using b on true returning b.x, a.*", true),
            ("table users", true),
            ("select a * b from (select * from users) x", false),
        ] {
            assert_eq!(has_wildcard(sql), expected, "{sql}");
        }
    }

    #[test]
    fn rejects_names_that_protect_nothing() {
        for name in ["password", "tasks.password_hash", "a.b.c.d", "users."] {
            assert!(
                Rules::new(&[name.into()], rules().columns).is_err(),
                "{name}"
            );
        }
        for name in ["note", "tasks.note", "public.tasks.note"] {
            assert!(
                Rules::new(&[name.into()], rules().columns).is_ok(),
                "{name}"
            );
        }
    }
}
