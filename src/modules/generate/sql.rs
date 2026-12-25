//! Reads the SQL of a query: parameters, lists of objects as tables, and lists of rows as columns.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use anyhow::{Result, bail};
use sqlparser::ast::{ObjectName, Query, TableFactor, Visit, Visitor};

use super::nullable::parse;
use super::trace;

#[derive(Debug, Clone, PartialEq)]
pub struct Sql {
    source: String,
    pieces: Vec<Piece>,
    pub params: Vec<Param>,
    /// What `$1`, `$2`, … stand for.
    pub placeholders: Vec<Placeholder>,
    /// Every `array(select …)` that returns several columns.
    pub nested: Vec<Nested>,
}

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String),
    /// Counted from 0.
    Placeholder(usize),
    /// `:posts p` in `from`.
    List {
        param: usize,
        alias: String,
    },
    /// `p.title`, with its placeholder.
    Field {
        alias: String,
        placeholder: usize,
    },
    Nested(usize),
    /// What Postgres calls a column that is just a field, as in `select p.id`. Only needed while
    /// the field is a parameter, because then it has no name.
    Name(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Param {
    pub name: String,
    /// Written as `:name?` at least once.
    pub optional: bool,
    /// The SQL has `:name.sent`, so null and left out are two different things.
    pub clearable: bool,
    /// The objects of a list have these. Empty for a single value.
    pub fields: Vec<Self>,
}

impl Param {
    pub fn is_list(&self) -> bool {
        !self.fields.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placeholder {
    /// The value of the parameter with this index.
    Value(usize),
    /// `:name.sent`: whether there is a value, and be it null.
    Sent(usize),
    /// The values of a field, one for each object in the list.
    Field(usize, usize),
    FieldSent(usize, usize),
}

/// `array(select id, body from comments …) as comments`
#[derive(Debug, Clone, PartialEq)]
pub struct Nested {
    /// Of the column.
    pub name: String,
    /// The names of what it selects.
    pub columns: Vec<String>,
    /// The one around it.
    pub parent: Option<usize>,
    pieces: Vec<Piece>,
}

/// Stands for the `order by` that the client chooses.
pub const SORT: &str = "\"salvo sort\"";

/// Where the last clauses of a query start, outside of parentheses.
#[derive(Debug, Default, PartialEq)]
pub struct Clauses {
    pub order: Option<usize>,
    /// Also `offset` and `fetch`.
    pub limit: Option<usize>,
    /// `for update`
    pub lock: Option<usize>,
    pub returning: Option<usize>,
    /// The semicolon at the end, which only comments follow.
    pub end: Option<usize>,
}

impl Clauses {
    pub fn find(source: &str) -> Result<Self> {
        let tokens = lex(source)?;
        let mut clauses = Self::default();
        let (mut depth, mut offset) = (0, 0);
        let mut is_name = false;
        for (at, token) in tokens.iter().enumerate() {
            let start = offset;
            offset += token.text.len();
            if token.kind == Kind::Space {
                continue;
            }
            // These words are names only here, as in `as limit` and `t.offset`.
            let is_name = std::mem::replace(&mut is_name, token.text == "." || token.is_word("as"));
            match token.text {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if depth > 0 || is_name {
                continue;
            }
            let is = |words: &[&str]| words.iter().any(|word| token.is_word(word));
            let is_order = || next(&tokens, at + 1).is_some_and(|at| tokens[at].is_word("by"));
            let is_last = || {
                let mut rest = tokens[at..].iter();
                rest.all(|token| token.text == ";" || token.kind == Kind::Space)
            };
            let clause = match () {
                () if token.text == ";" && is_last() => &mut clauses.end,
                () if is(&["order"]) && is_order() => &mut clauses.order,
                () if is(&["limit", "offset", "fetch"]) => &mut clauses.limit,
                () if is(&["for"]) => &mut clauses.lock,
                () if is(&["returning"]) => &mut clauses.returning,
                () => continue,
            };
            clause.get_or_insert(start);
        }
        Ok(clauses)
    }
}

pub type ListStyle<'a> = dyn Fn(usize, &str) -> String + 'a;

/// How to write what Postgres does not know.
pub struct Style<'a> {
    /// The table for a list, from the index of the parameter and the alias. Without it every field
    /// is a value of its own, which is how Postgres finds out the types.
    pub list: Option<&'a ListStyle<'a>>,
    /// A list of rows, from its index and the SQL inside.
    pub nested: &'a dyn Fn(usize, String) -> String,
}

impl Sql {
    pub fn parse(source: &str) -> Result<Self> {
        let source = source.trim().trim_end_matches(';').trim_end();
        let tokens = lex(source)?;
        let mut sql = Self {
            source: source.to_owned(),
            pieces: Vec::new(),
            params: Vec::new(),
            placeholders: Vec::new(),
            nested: Vec::new(),
        };
        let (lists, items) = lists(&tokens)?;
        let mut aliases = BTreeMap::new();
        for list in lists.values() {
            let known = aliases.insert(fold(list.alias), list.name);
            if known.is_some_and(|name| name != list.name) {
                bail!("two lists are called `{}`", list.alias);
            }
        }
        let reader = Reader {
            tokens: &tokens,
            lists: &lists,
            aliases: &aliases,
            items: &items,
        };
        sql.pieces = reader.read(0, tokens.len(), None, &mut sql)?;
        sql.check()?;
        for list in lists.values() {
            if sql.has_table(&fold(list.alias)) {
                bail!(
                    "the list `:{}` and a table are both called `{1}`, so `{1}.` could mean either. \
                     Give the list another alias",
                    list.name,
                    list.alias
                );
            }
        }
        Ok(sql)
    }

    /// Whether something that is not a list has this name, anywhere in the statement.
    fn has_table(&self, name: &str) -> bool {
        let text = self.render(&Style {
            list: Some(&|_, alias| format!("\"{LIST}\" {alias}")),
            nested: &|_, inner| format!("array({inner})"),
        });
        let mut found = NamedTable { name, found: false };
        if let Some(statement) = parse(&text.replace(SORT, "")) {
            let _ = statement.visit(&mut found);
        }
        found.found
    }

    fn check(&self) -> Result<()> {
        let is_used = |wanted| self.placeholders.contains(&wanted);
        for (index, param) in self.params.iter().enumerate() {
            let name = &param.name;
            if !param.is_list() && !is_used(Placeholder::Value(index)) {
                if param.clearable {
                    bail!("`:{name}.sent` also needs `:{name}`, the value itself");
                }
                bail!("the list `:{name}` is not used, name fields of its objects");
            }
            if param.is_list() && (is_used(Placeholder::Value(index)) || param.clearable) {
                bail!("`:{name}` is a list of objects in `from`, so it cannot be a value too");
            }
            for (number, field) in param.fields.iter().enumerate() {
                if !is_used(Placeholder::Field(index, number)) {
                    let field = &field.name;
                    bail!("`{field}.sent` also needs `{field}`, the value itself");
                }
            }
        }
        Ok(())
    }

    /// This SQL without its lists of rows, because they do not change how many rows there are. The
    /// parameters are those of `other`, which has all of them.
    pub fn for_counting(&self, other: &Self) -> Self {
        let mut sql = Self {
            source: self.source.clone(),
            pieces: Vec::new(),
            params: other.params.clone(),
            placeholders: Vec::new(),
            nested: Vec::new(),
        };
        let position = |params: &[Param], name: &str| {
            let found = params.iter().position(|param| param.name == name);
            found.unwrap_or_default()
        };
        let param = |index: usize| position(&other.params, &self.params[index].name);
        let field = |list: usize, index: usize| {
            let name = &self.params[list].fields[index].name;
            (
                param(list),
                position(&other.params[param(list)].fields, name),
            )
        };
        let moved = |placeholder: usize| match self.placeholders[placeholder] {
            Placeholder::Value(index) => Placeholder::Value(param(index)),
            Placeholder::Sent(index) => Placeholder::Sent(param(index)),
            Placeholder::Field(list, index) => {
                let (list, index) = field(list, index);
                Placeholder::Field(list, index)
            }
            Placeholder::FieldSent(list, index) => {
                let (list, index) = field(list, index);
                Placeholder::FieldSent(list, index)
            }
        };
        for piece in &self.pieces {
            let piece = match piece {
                Piece::Nested(_) => Piece::Text("null".into()),
                Piece::Placeholder(index) => Piece::Placeholder(sql.placeholder(moved(*index))),
                Piece::Field { alias, placeholder } => Piece::Field {
                    alias: alias.clone(),
                    placeholder: sql.placeholder(moved(*placeholder)),
                },
                Piece::List { param: list, alias } => Piece::List {
                    param: param(*list),
                    alias: alias.clone(),
                },
                Piece::Text(_) | Piece::Name(_) => piece.clone(),
            };
            sql.pieces.push(piece);
        }
        sql
    }

    pub fn render(&self, style: &Style) -> String {
        self.write(&self.pieces, style)
    }

    /// The SQL inside a list of rows.
    pub fn render_nested(&self, index: usize, style: &Style) -> String {
        self.write(&self.nested[index].pieces, style)
    }

    fn write(&self, pieces: &[Piece], style: &Style) -> String {
        let mut text = String::new();
        for piece in pieces {
            match piece {
                Piece::Text(part) => text.push_str(part),
                Piece::Nested(index) => {
                    let inner = self.write(&self.nested[*index].pieces, style);
                    text.push_str(&(style.nested)(*index, inner));
                }
                Piece::List { param, alias } => match style.list {
                    Some(list) => text.push_str(&list(*param, alias)),
                    None => text.push_str(&format!("(select) {alias}")),
                },
                Piece::Name(name) if style.list.is_none() => {
                    text.push_str(&format!(" as {}", quote_always(name)));
                }
                Piece::Name(_) => {}
                Piece::Field { alias, placeholder } if style.list.is_some() => {
                    text.push_str(&format!("{alias}.{}", self.field_name(*placeholder)));
                }
                Piece::Placeholder(index)
                | Piece::Field {
                    placeholder: index, ..
                } => {
                    text.push_str(&format!("${}", index + 1));
                    if let Placeholder::Sent(_) | Placeholder::FieldSent(..) =
                        self.placeholders[*index]
                    {
                        text.push_str("::bool");
                    }
                }
            }
        }
        text
    }

    /// What the column of a list is called in the SQL.
    pub fn field_name(&self, placeholder: usize) -> String {
        match self.placeholders[placeholder] {
            Placeholder::Field(param, field) => quote(&self.params[param].fields[field].name),
            Placeholder::FieldSent(param, field) => {
                format!("\"{}.sent\"", self.params[param].fields[field].name)
            }
            Placeholder::Value(_) | Placeholder::Sent(_) => String::new(),
        }
    }

    /// The line with this position, counted in rendered SQL, the way the user wrote it.
    pub fn line_at<'a>(&'a self, rendered: &'a str, position: usize) -> &'a str {
        let (number, line) = line_at(rendered, position);
        let same_lines = rendered.matches('\n').count() == self.source.matches('\n').count();
        let written = self.source.split('\n').nth(number);
        written.filter(|_| same_lines).map_or(line, str::trim)
    }

    /// What the user wrote for `$1`, `$2`, …
    pub fn written(&self, number: usize) -> Option<String> {
        Some(match self.placeholders.get(number.checked_sub(1)?)? {
            Placeholder::Value(param) | Placeholder::Sent(param) => {
                format!(":{}", self.params[*param].name)
            }
            Placeholder::Field(param, field) | Placeholder::FieldSent(param, field) => {
                let mut pieces = self
                    .pieces
                    .iter()
                    .chain(self.nested.iter().flat_map(|nested| &nested.pieces));
                let alias = pieces.find_map(|piece| match piece {
                    Piece::List { param: list, alias } if list == param => Some(alias),
                    _ => None,
                })?;
                format!("{alias}.{}", self.params[*param].fields[*field].name)
            }
        })
    }

    fn param(&mut self, name: &str) -> usize {
        find_or_add(&mut self.params, name)
    }

    fn placeholder(&mut self, wanted: Placeholder) -> usize {
        let known = self.placeholders.iter().position(|old| *old == wanted);
        known.unwrap_or_else(|| {
            self.placeholders.push(wanted);
            self.placeholders.len() - 1
        })
    }
}

/// Stands in for a list, in SQL that only the parser sees.
const LIST: &str = "a list";

/// Looks for a table, an alias or a common table expression.
struct NamedTable<'a> {
    name: &'a str,
    found: bool,
}

impl Visitor for NamedTable<'_> {
    type Break = ();

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        let name = relation.0.last().and_then(|part| part.as_ident());
        self.found |= name.is_some_and(|name| trace::fold(name) == self.name);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let alias = match factor {
            TableFactor::Table { name, .. } if name.to_string().contains(LIST) => None,
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. } => alias.as_ref(),
            _ => None,
        };
        self.found |= alias.is_some_and(|alias| trace::fold(&alias.name) == self.name);
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let tables = query.with.iter().flat_map(|with| &with.cte_tables);
        for table in tables {
            self.found |= trace::fold(&table.alias.name) == self.name;
        }
        ControlFlow::Continue(())
    }
}

fn find_or_add(params: &mut Vec<Param>, name: &str) -> usize {
    let known = params.iter().position(|param| param.name == name);
    known.unwrap_or_else(|| {
        params.push(Param {
            name: name.to_owned(),
            ..Param::default()
        });
        params.len() - 1
    })
}

/// The number and the text of the line that contains a 1-based character position, as Postgres
/// reports it.
fn line_at(text: &str, position: usize) -> (usize, &str) {
    let offset = text
        .char_indices()
        .nth(position.saturating_sub(1))
        .map_or(text.len(), |(offset, _)| offset);
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    let number = text[..start].matches('\n').count();
    (number, text[start..].lines().next().unwrap_or("").trim())
}

/// Turns tokens into pieces.
struct Reader<'a> {
    tokens: &'a [Token<'a>],
    /// By the index of the token.
    lists: &'a BTreeMap<usize, List<'a>>,
    /// The name of the list for each alias.
    aliases: &'a BTreeMap<String, &'a str>,
    /// The tokens that a column of a result starts with.
    items: &'a BTreeSet<usize>,
}

impl Reader<'_> {
    fn read(
        &self,
        start: usize,
        end: usize,
        parent: Option<usize>,
        sql: &mut Sql,
    ) -> Result<Vec<Piece>> {
        let mut pieces = Vec::new();
        let mut depth = 0;
        let mut at = start;
        // The end of a column and its name.
        let mut column: Option<(usize, String)> = None;
        while at < end {
            if let Some((_, name)) = column.take_if(|(end, _)| *end == at) {
                pieces.push(Piece::Name(name));
            }
            let token = self.tokens[at];
            if let Some(list) = self.lists.get(&at) {
                pieces.push(Piece::List {
                    param: sql.param(list.name),
                    alias: list.alias.to_owned(),
                });
                at = list.end;
                continue;
            }
            if token.kind == Kind::Parameter {
                let param = sql.param(&token.text[1..]);
                let suffix = self.suffix(at + 1);
                sql.params[param].optional |= suffix.optional || suffix.sent;
                sql.params[param].clearable |= suffix.sent;
                let placeholder = sql.placeholder(if suffix.sent {
                    Placeholder::Sent(param)
                } else {
                    Placeholder::Value(param)
                });
                pieces.push(Piece::Placeholder(placeholder));
                at = suffix.end;
                continue;
            }
            if let Some(name) = self.field_of(at) {
                let field = self.tokens.get(at + 2).filter(|field| field.is_name());
                let Some(field) = field else {
                    bail!(
                        "name the fields that `{0}` needs, as in `{0}.id`",
                        token.text
                    );
                };
                let param = sql.param(name);
                let name = fold(field.text);
                let index = find_or_add(&mut sql.params[param].fields, &name);
                let suffix = self.suffix(at + 3);
                if let Some(parentheses) = self.starts_column(at).filter(|_| !suffix.sent) {
                    let end = self.end_of_column(suffix.end, parentheses);
                    column = end.map(|end| (end, name));
                }
                let field = &mut sql.params[param].fields[index];
                field.optional |= suffix.optional || suffix.sent;
                field.clearable |= suffix.sent;
                let placeholder = sql.placeholder(if suffix.sent {
                    Placeholder::FieldSent(param, index)
                } else {
                    Placeholder::Field(param, index)
                });
                pieces.push(Piece::Field {
                    alias: token.text.to_owned(),
                    placeholder,
                });
                at = suffix.end;
                continue;
            }
            if depth == 0
                && let Some(rows) = self.rows(at, end)
                && let Some(columns) = self.columns(&rows)?
            {
                let index = sql.nested.len();
                if sql
                    .nested
                    .iter()
                    .any(|other| other.parent == parent && other.name == rows.name)
                {
                    bail!("two lists of rows are called `{}`", rows.name);
                }
                sql.nested.push(Nested {
                    name: rows.name,
                    columns,
                    parent,
                    pieces: Vec::new(),
                });
                sql.nested[index].pieces = self.read(rows.start, rows.end, Some(index), sql)?;
                pieces.push(Piece::Nested(index));
                at = rows.end + 1;
                continue;
            }
            match token.text {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if let Some(Piece::Text(text)) = pieces.last_mut() {
                text.push_str(token.text);
            } else {
                pieces.push(Piece::Text(token.text.to_owned()));
            }
            at += 1;
        }
        pieces.extend(column.map(|(_, name)| Piece::Name(name)));
        Ok(pieces)
    }

    /// How many parentheses are open before a value, if a column starts with it.
    fn starts_column(&self, mut at: usize) -> Option<usize> {
        let mut parentheses = 0;
        while !self.items.contains(&at) {
            at = self.tokens[..at]
                .iter()
                .rposition(|token| token.kind != Kind::Space)?;
            if self.tokens[at].text != "(" {
                return None;
            }
            parentheses += 1;
        }
        Some(parentheses)
    }

    /// The token after a value and its casts, if the column ends there without a name of its own.
    fn end_of_column(&self, mut end: usize, mut parentheses: usize) -> Option<usize> {
        while let Some(at) = next(self.tokens, end) {
            match self.tokens[at].text {
                "::" => end = self.end_of_type(at + 1)?,
                ")" if parentheses > 0 => {
                    parentheses -= 1;
                    end = at + 1;
                }
                _ => break,
            }
        }
        if parentheses > 0 {
            return None;
        }
        let Some(after) = next(self.tokens, end) else {
            return Some(end);
        };
        let ends = [",", ")"].contains(&self.tokens[after].text)
            || [
                "from",
                "where",
                "group",
                "having",
                "order",
                "limit",
                "offset",
                "fetch",
                "window",
                "union",
                "intersect",
                "except",
                "for",
                "on",
            ]
            .iter()
            .any(|word| self.tokens[after].is_word(word));
        ends.then_some(end)
    }

    /// The token after the name of a type: `uuid`, `auth.level`, `numeric(10, 2)[]`,
    /// `timestamp(3) with time zone`.
    fn end_of_type(&self, start: usize) -> Option<usize> {
        let word = |at: usize| {
            let token = next(self.tokens, at).map(|at| (at + 1, self.tokens[at]));
            token.map_or((at, String::new()), |(end, token)| {
                (end, token.text.to_lowercase())
            })
        };
        let close = |at: usize, bracket: &str| {
            let mut tokens = self.tokens[at..].iter();
            tokens
                .position(|token| token.text == bracket)
                .map(|length| at + length + 1)
        };
        let mut end = next(self.tokens, start).filter(|at| self.tokens[*at].is_name())? + 1;
        let is_interval = self.tokens[end - 1].is_word("interval");
        while self.tokens.get(end).is_some_and(|token| token.text == ".") {
            end = next(self.tokens, end + 1)? + 1;
        }
        loop {
            let (after, text) = word(end);
            end = match text.as_str() {
                "precision" | "varying" | "array" => after,
                "year" | "month" | "day" | "hour" | "minute" | "second" | "to" if is_interval => {
                    after
                }
                "with" | "without" if word(after).1 == "time" => {
                    let (zone, _) = word(after);
                    word(zone).0
                }
                "(" => close(after, ")")?,
                "[" => close(after, "]")?,
                _ => return Some(end),
            };
        }
    }

    /// `?` and `.sent` after a name.
    fn suffix(&self, mut end: usize) -> Suffix {
        let is = |at: usize, text: &str| self.tokens.get(at).is_some_and(|it| it.text == text);
        let optional = is(end, "?");
        end += usize::from(optional);
        let sent = is(end, ".") && is(end + 1, "sent");
        end += 2 * usize::from(sent);
        Suffix {
            optional,
            sent,
            end,
        }
    }

    /// The list that `p.` refers to.
    fn field_of(&self, at: usize) -> Option<&str> {
        let is_dot = |at: usize| self.tokens.get(at).is_some_and(|token| token.text == ".");
        let token = self.tokens[at];
        if !token.is_name() || !is_dot(at + 1) || at.checked_sub(1).is_some_and(is_dot) {
            return None;
        }
        self.aliases.get(&fold(token.text)).copied()
    }

    /// `array(select …) as name`
    fn rows(&self, at: usize, end: usize) -> Option<Rows> {
        let next = |at: usize| next(self.tokens, at + 1).filter(|at| *at < end);
        if !self.tokens[at].is_word("array") {
            return None;
        }
        let open = next(at).filter(|at| self.tokens[*at].text == "(")?;
        let start = next(open)?;
        if !["select", "with"].map(|word| self.tokens[start].is_word(word))[..].contains(&true) {
            return None;
        }
        let mut depth = 0;
        let close = (open..end).find(|at| {
            match self.tokens[*at].text {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        let name = next(close)
            .filter(|at| self.tokens[*at].is_word("as"))
            .and_then(next)
            .map(|at| self.tokens[at])
            .filter(Token::is_name)?;
        Some(Rows {
            start,
            end: close,
            name: fold(name.text),
        })
    }

    /// The names of the columns. `None` for a single one, which makes a plain Postgres array.
    fn columns(&self, rows: &Rows) -> Result<Option<Vec<String>>> {
        // Enough for the parser to see the names.
        let mut text = String::new();
        let mut at = rows.start;
        while at < rows.end {
            if let Some(list) = self.lists.get(&at) {
                text.push_str(&format!("list {}", list.alias));
                at = list.end;
            } else if let Some(inner) = self.rows(at, rows.end) {
                text.push('1');
                at = inner.end + 1;
            } else {
                let token = self.tokens[at];
                if token.kind == Kind::Parameter {
                    text.push_str("$1");
                    at = self.suffix(at + 1).end;
                } else if self.field_of(at).is_some() && at + 2 < rows.end {
                    text.push_str(&format!("{}.{}", token.text, self.tokens[at + 2].text));
                    at = self.suffix(at + 3).end;
                } else {
                    text.push_str(token.text);
                    at += 1;
                }
            }
        }
        let name = &rows.name;
        let Some(names) = parse(&text).and_then(|statement| trace::column_names(&statement)) else {
            return Ok(None);
        };
        if let [Some(only)] = names.as_slice()
            && !only.contains('.')
        {
            return Ok(None);
        }
        if names.len() == 1 && names[0].is_none() {
            return Ok(None);
        }
        let names: Option<Vec<_>> = names.into_iter().collect();
        let Some(names) = names.filter(|names| !names.contains(&"*".to_owned())) else {
            bail!(
                "every column in the list `{name}` needs a name, so write them out instead of `*` and use `as`"
            );
        };
        Ok(Some(names))
    }
}

struct Suffix {
    optional: bool,
    sent: bool,
    end: usize,
}

struct Rows {
    start: usize,
    /// The closing parenthesis.
    end: usize,
    name: String,
}

struct List<'a> {
    name: &'a str,
    alias: &'a str,
    /// The token after it.
    end: usize,
}

/// Lists by the index of their token, and the first token of every column in `select` or
/// `returning`.
type Found<'a> = (BTreeMap<usize, List<'a>>, BTreeSet<usize>);

/// Finds parameters where a table belongs. No other parameter can be there.
fn lists<'a>(tokens: &[Token<'a>]) -> Result<Found<'a>> {
    /// A statement or what is in parentheses.
    #[derive(Clone, Copy, Default)]
    struct Part {
        is_statement: bool,
        /// Between `from` and the next clause, where a comma separates tables.
        in_from: bool,
        /// The next word is a table.
        wants_table: bool,
        /// Between `select` or `returning` and the next clause, where a comma separates columns.
        in_columns: bool,
        /// A column starts here.
        wants_column: bool,
        is_empty: bool,
    }
    let mut found = BTreeMap::new();
    let mut columns = BTreeSet::new();
    let mut part = Part {
        is_statement: true,
        ..Part::default()
    };
    let mut parts = Vec::new();
    let mut previous = "";
    for (at, token) in tokens.iter().enumerate() {
        if token.kind == Kind::Space {
            continue;
        }
        let word = match token.kind {
            Kind::Word => token.text.to_lowercase(),
            _ => String::new(),
        };
        let is_empty = std::mem::take(&mut part.is_empty);
        // `select distinct on (…) id`
        let is_distinct_on = match previous {
            "distinct" => word == "on",
            "distinct on" => token.text == "(",
            _ => false,
        };
        if part.wants_column && !["distinct", "all"].contains(&word.as_str()) && !is_distinct_on {
            part.wants_column = false;
            columns.insert(at);
        }
        match token.text {
            "(" => {
                let inner = Part {
                    is_statement: part.wants_table,
                    in_from: part.wants_table,
                    wants_table: part.wants_table,
                    is_empty: true,
                    ..Part::default()
                };
                part.wants_table = false;
                parts.push(std::mem::replace(&mut part, inner));
            }
            ")" => part = parts.pop().unwrap_or_default(),
            "," => {
                part.wants_table = part.in_from;
                part.wants_column = part.in_columns;
            }
            _ => match word.as_str() {
                "select" | "with" | "insert" | "update" | "delete" | "merge" | "values" => {
                    // `timestamp with time zone`
                    if is_empty || (part.is_statement && word != "with") {
                        part = Part {
                            is_statement: true,
                            in_columns: word == "select",
                            wants_column: word == "select",
                            ..Part::default()
                        };
                    }
                }
                "from" | "using" | "join" if part.is_statement && previous != "distinct" => {
                    part.in_from = true;
                    part.wants_table = true;
                    part.in_columns = false;
                }
                "where" | "group" | "having" | "order" | "limit" | "offset" | "set"
                | "returning" | "window" | "union" | "intersect" | "except" | "when" | "fetch" => {
                    part.in_from = false;
                    part.wants_table = false;
                    part.in_columns = word == "returning";
                    part.wants_column = part.in_columns;
                }
                "lateral" | "only" => {}
                _ if token.kind == Kind::Parameter && part.wants_table => {
                    found.insert(at, list(tokens, at)?);
                    part.wants_table = false;
                }
                _ => part.wants_table = false,
            },
        }
        previous = match word.as_str() {
            "distinct" => "distinct",
            "on" if previous == "distinct" => "distinct on",
            _ => "",
        };
    }
    Ok((found, columns))
}

fn list<'a>(tokens: &[Token<'a>], at: usize) -> Result<List<'a>> {
    let name = &tokens[at].text[1..];
    let mut alias = next(tokens, at + 1);
    if alias.is_some_and(|at| tokens[at].text == "?") {
        bail!(
            "the list `:{name}` cannot be left out, write it without `?`. A client that has nothing sends `[]`"
        );
    }
    if alias.is_some_and(|at| tokens[at].is_word("as")) {
        alias = alias.and_then(|at| next(tokens, at + 1));
    }
    let is_clause = |token: &Token| {
        [
            "on",
            "where",
            "join",
            "inner",
            "left",
            "right",
            "full",
            "cross",
            "natural",
            "group",
            "having",
            "order",
            "limit",
            "offset",
            "returning",
            "window",
            "union",
            "intersect",
            "except",
            "when",
            "fetch",
            "for",
            "using",
            "set",
        ]
        .iter()
        .any(|word| token.is_word(word))
    };
    let alias = alias.filter(|at| tokens[*at].is_name() && !is_clause(&tokens[*at]));
    let Some(at) = alias else {
        bail!(
            "give the list `:{name}` an alias, as in `from :{name} x`, and use its fields, as in `x.id`"
        );
    };
    if next(tokens, at + 1).is_some_and(|at| tokens[at].text == "(") {
        bail!(
            "the fields of `:{name}` are those that the SQL uses, so leave out the names after the alias"
        );
    }
    Ok(List {
        name,
        alias: tokens[at].text,
        end: at + 1,
    })
}

/// The first token from here that is not a space or a comment.
fn next(tokens: &[Token], from: usize) -> Option<usize> {
    (from..tokens.len()).find(|at| tokens[*at].kind != Kind::Space)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// A name, keyword or number.
    Word,
    /// `"name"`
    Quoted,
    Literal,
    /// Also a comment.
    Space,
    /// `:name`
    Parameter,
    /// `::` or a single character.
    Symbol,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
}

impl Token<'_> {
    fn is_word(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    fn is_name(&self) -> bool {
        self.kind == Kind::Quoted
            || (self.kind == Kind::Word && !self.text.starts_with(|c: char| c.is_ascii_digit()))
    }
}

fn lex(source: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut rest = source;
    // The brackets that are open, because `a[1:b]` is a slice and has no parameter.
    let mut open = Vec::new();
    while let Some(char) = rest.chars().next() {
        let last = tokens.last().copied();
        let after_word = last.is_some_and(|token| token.kind == Kind::Word);
        let (kind, length) = match char {
            '\'' => {
                let escapes = last.is_some_and(|token| token.is_word("e"));
                (Kind::Literal, quoted(rest, '\'', escapes))
            }
            '"' => (Kind::Quoted, quoted(rest, '"', false)),
            '-' if rest.starts_with("--") => (Kind::Space, rest.find('\n').unwrap_or(rest.len())),
            '/' if rest.starts_with("/*") => (Kind::Space, comment(rest)),
            '$' if !after_word => match dollar_quoted(rest) {
                Some(length) => (Kind::Literal, length),
                None => bail!("use `:name` for parameters instead of `$1`"),
            },
            ':' if rest.starts_with("::") => (Kind::Symbol, 2),
            ':' if rest[1..].starts_with(is_word_start)
                && !(open.last() == Some(&'[') && ends_with_operand(&tokens)) =>
            {
                (Kind::Parameter, 1 + word(&rest[1..]).len())
            }
            _ if char.is_whitespace() => {
                let end = rest.find(|char: char| !char.is_whitespace());
                (Kind::Space, end.unwrap_or(rest.len()))
            }
            _ if is_word(char) => {
                let end = rest.find(|char: char| !is_word(char));
                (Kind::Word, end.unwrap_or(rest.len()))
            }
            _ => {
                match char {
                    '[' | '(' => open.push(char),
                    ']' | ')' => {
                        open.pop();
                    }
                    _ => {}
                }
                (Kind::Symbol, char.len_utf8())
            }
        };
        let (text, after) = rest.split_at(length);
        tokens.push(Token { kind, text });
        rest = after;
    }
    Ok(tokens)
}

/// Whether the last token is a value, so that a colon after it separates the bounds of a slice.
fn ends_with_operand(tokens: &[Token]) -> bool {
    let mut tokens = tokens
        .iter()
        .rev()
        .filter(|token| token.kind != Kind::Space);
    let Some(token) = tokens.next() else {
        return false;
    };
    match token.kind {
        Kind::Word => ![
            "all", "and", "any", "between", "case", "else", "from", "ilike", "in", "is", "like",
            "not", "or", "select", "some", "then", "when", "where",
        ]
        .iter()
        .any(|keyword| token.is_word(keyword)),
        Kind::Quoted | Kind::Literal | Kind::Parameter => true,
        // `:n?`
        Kind::Symbol if token.text == "?" => {
            tokens.next().is_some_and(|it| it.kind == Kind::Parameter)
        }
        _ => [")", "]"].contains(&token.text),
    }
}

/// The name as it is in the catalog.
fn fold(name: &str) -> String {
    if name.starts_with('"') {
        unquote(name)
    } else {
        name.to_lowercase()
    }
}

fn unquote(name: &str) -> String {
    let inner = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'));
    inner.map_or_else(|| name.to_owned(), |inner| inner.replace("\"\"", "\""))
}

/// The words that Postgres 18 does not take for the name of a column, from `pg_get_keywords()`.
const RESERVED: &str = "\
    all analyse analyze and any array as asc asymmetric authorization binary both case cast check \
    collate collation column concurrently constraint create cross current_catalog current_date \
    current_role current_schema current_time current_timestamp current_user default deferrable \
    desc distinct do else end except false fetch for foreign freeze from full grant group having \
    ilike in initially inner intersect into is isnull join lateral leading left like limit \
    localtime localtimestamp natural not notnull null offset on only or order outer overlaps \
    placing primary references returning right select session_user similar some symmetric \
    system_user table tablesample then to trailing true union unique user using variadic verbose \
    when where window with";

/// With quotes where Postgres needs them.
fn quote(name: &str) -> String {
    let is_plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !RESERVED.split_whitespace().any(|word| word == name);
    if is_plain {
        name.to_owned()
    } else {
        quote_always(name)
    }
}

fn quote_always(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_word_start(char: char) -> bool {
    char.is_ascii_alphabetic() || char == '_'
}

fn is_word(char: char) -> bool {
    char.is_alphanumeric() || char == '_' || char == '$'
}

fn word(text: &str) -> &str {
    let end = text.find(|char: char| !char.is_ascii_alphanumeric() && char != '_');
    &text[..end.unwrap_or(text.len())]
}

/// Length of a literal, where a doubled quote stands for the quote itself.
fn quoted(text: &str, quote: char, escapes: bool) -> usize {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((index, char)) = chars.next() {
        if escapes && char == '\\' {
            chars.next();
        } else if char == quote && chars.next_if(|(_, next)| *next == quote).is_none() {
            return index + 1;
        }
    }
    text.len()
}

/// Comments nest in Postgres.
fn comment(text: &str) -> usize {
    let mut depth = 0;
    let mut index = 0;
    while index < text.len() {
        let rest = &text.as_bytes()[index..];
        if rest.starts_with(b"/*") {
            depth += 1;
            index += 2;
        } else if rest.starts_with(b"*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += 1;
        }
    }
    text.len()
}

/// `$$ … $$` or `$tag$ … $tag$`.
fn dollar_quoted(text: &str) -> Option<usize> {
    let tag = &text[1..1 + text[1..].find('$')?];
    let is_tag = |c: char| c.is_alphanumeric() || c == '_';
    if !tag.chars().all(is_tag) || tag.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let open = &text[..tag.len() + 2];
    let end = text[open.len()..].find(open);
    Some(end.map_or(text.len(), |end| end + 2 * open.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBE: Style = Style {
        list: None,
        nested: &|_, inner| format!("ROWS({inner})"),
    };

    fn typed(sql: &Sql) -> String {
        sql.render(&Style {
            list: Some(&|param, alias| format!("LIST{param} {alias}")),
            nested: &|index, inner| format!("ROWS{index}({inner})"),
        })
    }

    fn parse(source: &str) -> (String, Vec<(String, bool)>) {
        let sql = Sql::parse(source).unwrap();
        let text = sql.render(&PROBE);
        let params = sql.params.into_iter();
        (
            text,
            params.map(|param| (param.name, param.optional)).collect(),
        )
    }

    #[test]
    fn finds_the_last_clauses() {
        let find = |source: &str| {
            let clauses = Clauses::find(source).unwrap();
            [
                clauses.order,
                clauses.limit,
                clauses.lock,
                clauses.returning,
            ]
            .map(|at| at.map(|at| source[at..].split_whitespace().next().unwrap().to_owned()))
        };
        let found =
            |words: [&str; 4]| words.map(|word| (!word.is_empty()).then(|| word.to_owned()));
        for (source, expected) in [
            ("select 1", ["", "", "", ""]),
            (
                "select 'é' as x from t ORDER /* by */ BY 1 limit 3 for update",
                ["ORDER", "limit", "for", ""],
            ),
            (
                "select 1 order by 1 offset 2 limit 3",
                ["order", "offset", "", ""],
            ),
            ("select 1 fetch first row only", ["", "fetch", "", ""]),
            (
                "select row_number() over (order by a) from (select 1 limit 2) t",
                ["", "", "", ""],
            ),
            (
                "select \"order\" by, 'limit', t.offset, 1 as limit -- order by 1\nfrom t",
                ["", "", "", ""],
            ),
            (
                "with x as (select 1 order by 1) select 1 union select 2 order by 1",
                ["order", "", "", ""],
            ),
            ("delete from t returning id", ["", "", "", "returning"]),
        ] {
            assert_eq!(find(source), found(expected), "{source}");
        }
        let end = |source: &str| Clauses::find(source).unwrap().end;
        assert_eq!(end("select ';' ; -- the end;\n ;"), Some(11));
        assert_eq!(end("select 1; select 2"), None);
        let two = "select 1 order by 1 limit 2 offset 3";
        assert_eq!(Clauses::find(two).unwrap().limit, two.find("limit"));
    }

    #[test]
    fn counts_with_the_parameters_of_the_whole_query() {
        let whole = "select array(select x, y from b where y = :first) as list from a where z = :second and w.sent limit :limit";
        let whole = Sql::parse(whole).unwrap();
        let part = Sql::parse(
            "select array(select x, y from b where y = :first) as list from a where z = :second and w.sent",
        );
        let count = part.unwrap().for_counting(&whole);
        assert_eq!(
            typed(&count),
            "select null as list from a where z = $1 and w.sent"
        );
        // The first placeholder is now the second parameter.
        assert_eq!(count.placeholders, [Placeholder::Value(1)]);
        assert_eq!(count.params.len(), 3);
    }

    #[test]
    fn numbers_parameters_and_reuses_repeated_ones() {
        let (text, params) = parse(
            " select id from users where (:keyword?::text is null or name = :keyword) limit :limit;\n",
        );
        assert_eq!(
            text,
            "select id from users where ($1::text is null or name = $1) limit $2"
        );
        assert_eq!(params, [("keyword".into(), true), ("limit".into(), false)]);
    }

    #[test]
    fn leaves_everything_that_only_looks_like_a_parameter() {
        for source in [
            "select 'it''s :a', \"we\"\":a\", e'\\':a', x::text",
            "select 1 -- :a\n, 2 /* :a /* :a */ :a */",
            "select $$ :a $$, $tag$ :a $$ $tag$",
            "select '时间 :a'",
            "select data ? 'key', a[1:2] from t",
            "select $é$ :a $é$, $größe$ :a $größe$",
            "select a[1:upper], a[lower:upper], a[f(1) :upper], b[1][x:y] from t",
        ] {
            assert_eq!(parse(source), (source.to_owned(), vec![]), "{source}");
        }
        // The word before the quote is not the `e` of an escape string.
        assert_eq!(parse(r"select type'\' || :a").1.len(), 1);
    }

    #[test]
    fn finds_parameters_in_brackets() {
        for (source, expected) in [
            ("select a[:n]", "select a[$1]"),
            ("select a[1::n]", "select a[1::n]"),
            ("select a[:n:upper] from t", "select a[$1:upper] from t"),
            ("select a[1: :n]", "select a[1: $1]"),
            (
                "select array[1, :n, x + :n] from t",
                "select array[1, $1, x + $1] from t",
            ),
            (
                "select a[(select b from t limit :n)]",
                "select a[(select b from t limit $1)]",
            ),
            (
                "select array[case when x then :n else :n end]",
                "select array[case when x then $1 else $1 end]",
            ),
        ] {
            assert_eq!(parse(source).0, expected);
        }
    }

    #[test]
    fn knows_whether_a_value_was_sent() {
        let sql = Sql::parse(
            "update a set b = case when :b.sent then :b else b end, c = :c.sentence where :b.sent",
        )
        .unwrap();
        assert_eq!(
            sql.render(&PROBE),
            "update a set b = case when $1::bool then $2 else b end, c = $3.sentence where $1::bool"
        );
        assert_eq!(
            sql.placeholders,
            [
                Placeholder::Sent(0),
                Placeholder::Value(0),
                Placeholder::Value(1)
            ]
        );
        assert!(sql.params[0].optional && sql.params[0].clearable);
        assert!(!sql.params[1].optional && !sql.params[1].clearable);
        assert_eq!(sql.written(2).unwrap(), ":b");
        assert_eq!(sql.written(4), None);
        assert!(Sql::parse("select :a.sent").is_err());
    }

    #[test]
    fn a_list_of_objects_is_a_table() {
        let sql = Sql::parse(
            "insert into posts as t (id, user_id, title, \"order\") \
             select p.id, :user_id, p.title?, p.\"order\" from :posts as p \
             on conflict (id) do update set title = case when p.title.sent then p.title else t.title end",
        )
        .unwrap();
        assert_eq!(
            sql.render(&PROBE),
            "insert into posts as t (id, user_id, title, \"order\") \
             select $1 as \"id\", $2, $3 as \"title\", $4 as \"order\" from (select) p \
             on conflict (id) do update set title = case when $5::bool then $3 else t.title end"
        );
        assert_eq!(
            typed(&sql),
            "insert into posts as t (id, user_id, title, \"order\") \
             select p.id, $2, p.title, p.\"order\" from LIST0 p \
             on conflict (id) do update set title = case when p.\"title.sent\" then p.title else t.title end"
        );
        let list = &sql.params[0];
        let fields: Vec<_> = list
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert_eq!(
            (list.name.as_str(), fields),
            ("posts", vec!["id", "title", "order"])
        );
        assert!(list.fields[1].clearable && list.fields[1].optional && !list.fields[0].optional);
        assert_eq!(sql.written(3).unwrap(), "p.title");
    }

    #[test]
    fn a_field_gives_its_name_to_the_column() {
        for (source, expected) in [
            (
                "with n as (select distinct l.id, l.at?::timestamp with time zone from :l l) select n.id from n",
                "with n as (select distinct $1 as \"id\", $2::timestamp with time zone as \"at\" from (select) l) \
                 select n.id from n",
            ),
            (
                "select l.a::varchar(3)[] , l.b x, l.c as y, l.d + 1, f(l.e, l.f), l.g /* g */ from :l l order by l.a, l.b",
                "select $1::varchar(3)[] as \"a\" , $2 x, $3 as y, $4 + 1, f($5, $6), $7 as \"g\" /* g */ \
                 from (select) l order by $1, $2",
            ),
            (
                "select 1 from (values (l.a, l.b)) v, :l l where exists (select l.a)",
                "select 1 from (values ($1, $2)) v, (select) l where exists (select $1 as \"a\")",
            ),
            (
                "update t set a = l.a, b = l.b from :l l where t.id = l.id returning l.id, t.a",
                "update t set a = $1, b = $2 from (select) l where t.id = $3 returning $3 as \"id\", t.a",
            ),
            (
                "select array(select l.a, l.b from :l l) as x, l.a from :l l",
                "select ROWS(select $1 as \"a\", $2 as \"b\" from (select) l) as x, $1 as \"a\" from (select) l",
            ),
        ] {
            let sql = Sql::parse(source).unwrap();
            assert_eq!(sql.render(&PROBE), expected);
        }
    }

    #[test]
    fn finds_lists_wherever_a_table_can_be() {
        for source in [
            "update a set x = l.x from :l l where a.id = l.id",
            "update a set x = l.x from b join :l l on b.id = l.id where true",
            "delete from a using :l as l where a.id = l.id and a.x = l.x",
            "merge into a using :l l on a.id = l.id when matched then update set x = l.x",
            "with b as (select 1) insert into a select l.id, l.x from b, :l l",
            "with b as (insert into a select l.id from :l l) select l.x from :l l where l.id = 1",
            "select l.id, l.x from (b cross join :l l)",
            "select l.id, l.x from b join c on b.id = c.id, lateral (select 1) d, :l l",
            "select (select l.x from :l l where l.id = b.id) from b",
            "select l.id, L.x from b left join /* the list */ :l\n  L on true",
        ] {
            let sql = Sql::parse(source).unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(sql.params.len(), 1, "{source}");
            assert_eq!(sql.params[0].fields.len(), 2, "{source}");
        }
        for source in [
            "select id, :tag tag from a",
            "select a.id from a where a.x is distinct from :x and a.y = 1",
            "select extract(year from :day::date), substring(a.x from :start for 3) from a",
            "select a.id from a order by a.id, :x",
            "insert into a (x) select 1 from b on conflict (x) do update set x = 1, y = :y",
            "select a.id from f(:x, :y) a",
            "select 1 from a join b on a.x = b.x and f(a.x, :x)",
            "delete from a where id = any(:ids)",
        ] {
            let sql = Sql::parse(source).unwrap_or_else(|error| panic!("{source}: {error}"));
            assert!(!sql.params.iter().any(Param::is_list), "{source}");
        }
    }

    #[test]
    fn explains_what_a_list_needs() {
        for (source, expected) in [
            ("select 1 from :posts", "an alias"),
            ("select 1 from :posts where true", "an alias"),
            ("select 1 from :posts p", "name fields"),
            ("select p.* from :posts p", "name the fields"),
            ("select p.id from :posts p (id)", "leave out the names"),
            ("select p.id, :posts from :posts p", "cannot be a value too"),
            (
                "select p.id from :a p, (select p.id from :b p) x",
                "two lists",
            ),
            ("select p.id.sent from :posts p", "the value itself"),
            (
                "select p.id from :posts p join people p on true",
                "another alias",
            ),
            (
                "select (select p.id from people as P) from :posts p",
                "another alias",
            ),
            (
                "with p as (select 1) select p.id from :posts p",
                "another alias",
            ),
            (
                "insert into p (id) select p.id from :posts p",
                "another alias",
            ),
        ] {
            let error = Sql::parse(source).unwrap_err().to_string();
            assert!(error.contains(expected), "{source}: {error}");
        }
    }

    #[test]
    fn a_list_of_rows_is_a_column() {
        let sql = Sql::parse(
            "select p.id, array(select c.id, u.name as \"author.name\", \
             array(select id, kind from likes where comment_id = c.id and kind = :kind) as likes \
             from comments c join users u on true) as comments, \
             array(select tag from tags) as tags from posts p where p.id = :id",
        )
        .unwrap();
        assert_eq!(
            typed(&sql),
            "select p.id, ROWS0(select c.id, u.name as \"author.name\", \
             ROWS1(select id, kind from likes where comment_id = c.id and kind = $1) as likes \
             from comments c join users u on true) as comments, \
             array(select tag from tags) as tags from posts p where p.id = $2"
        );
        assert_eq!(sql.nested[0].columns, ["id", "author.name", "likes"]);
        assert_eq!(sql.nested[0].name, "comments");
        assert_eq!(
            (sql.nested[1].name.as_str(), sql.nested[1].parent),
            ("likes", Some(0))
        );
        assert!(Sql::parse("select array(select a.*, 1 as b from a) as b").is_err());
        assert!(Sql::parse("select array(select 1 + 1, id from a) as b").is_err());
        assert!(Sql::parse("select array(select 1 + 1 from a) as b").is_ok());
    }

    #[test]
    fn rejects_numbered_parameters() {
        for source in ["select $1", "select $1 + $2", "select $", "select 1 + $"] {
            assert!(Sql::parse(source).is_err(), "{source}");
        }
    }

    #[test]
    fn unfinished_literals_do_not_panic() {
        for source in [
            "select 'a",
            "select \"",
            "select /* a",
            "select $a$ b",
            "select e'\\",
        ] {
            Sql::parse(source).unwrap();
        }
    }

    #[test]
    fn finds_the_line_of_an_error() {
        let sql = "select 'é',\n  title\nfrom users";
        assert_eq!(line_at(sql, 15), (1, "title"));
        assert_eq!(line_at(sql, 1), (0, "select 'é',"));
        assert_eq!(line_at(sql, 999), (2, "from users"));
        let sql = Sql::parse("select id,\n  :a?\nfrom users").unwrap();
        assert_eq!(sql.line_at("select id,\n  $1\nfrom users", 14), ":a?");
        assert_eq!(sql.line_at("select $1", 8), "select $1");
    }
}
