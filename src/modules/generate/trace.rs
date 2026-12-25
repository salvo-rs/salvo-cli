//! Finds out what may be inside each column of a result.
//!
//! Resolves names the way Postgres does, one scope for each query. Everything here returns `None`
//! for SQL that it does not understand, and then the result may contain anything.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::rc::Rc;

use sqlparser::ast::{
    BinaryOperator, Delete, Expr, FromTable, FunctionArg, FunctionArgExpr, FunctionArgOperator,
    FunctionArguments, Ident, JoinConstraint, JoinOperator, ObjectName, OutputClause, Query,
    Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableAlias,
    TableFactor, TableObject, TableWithJoins, UpdateTableFromKind, Visit, Visitor,
};

/// What a value may contain, directly or as the result of an expression.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Content {
    /// The names of private columns.
    pub private: BTreeSet<String>,
    /// All columns of this table, whichever it has. `*` for those that a `*` stands for.
    pub row: Option<String>,
}

impl Content {
    fn add(&mut self, other: &Self) {
        self.private.extend(other.private.iter().cloned());
        self.row = self.row.take().or_else(|| other.row.clone());
    }

    fn all<'a>(contents: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut all = Self::default();
        contents.into_iter().for_each(|content| all.add(content));
        all
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// `None` when only Postgres knows what it calls the column.
    pub name: Option<String>,
    pub content: Content,
    /// Nobody wrote its name: it is in a table, and a `*` stands for it.
    pub from_wildcard: bool,
    /// Comes straight from a table column that is `not null`. An outer join can still make it
    /// null.
    pub not_null: bool,
}

/// What the database has.
pub trait Catalog {
    /// The columns of a table or view, in their order.
    fn table(&self, schema: Option<&str>, name: &str) -> Option<Vec<Column>>;

    /// Whether a column with this name is private in some table.
    fn is_private(&self, column: &str) -> bool;
}

/// What the columns of a query are called. `*` for a wildcard.
pub fn column_names(statement: &Statement) -> Option<Vec<Option<String>>> {
    let Statement::Query(query) = statement else {
        return None;
    };
    let mut body = query.body.as_ref();
    let select = loop {
        match body {
            SetExpr::Select(select) => break select,
            SetExpr::Query(query) => body = &query.body,
            SetExpr::SetOperation { left, .. } => body = left,
            _ => return None,
        }
    };
    let names = select.projection.iter().map(|item| match item {
        SelectItem::UnnamedExpr(expr) => column_name(expr),
        SelectItem::ExprWithAlias { alias, .. } => Some(fold(alias)),
        _ => Some("*".into()),
    });
    Some(names.collect())
}

/// The columns that a statement returns.
pub fn results(statement: &Statement, catalog: &dyn Catalog) -> Option<Vec<Column>> {
    let mut tracer = Tracer {
        catalog,
        expressions: Vec::new(),
    };
    tracer.statement(statement, None)
}

/// Something in `from`.
#[derive(Clone)]
struct Relation {
    /// The alias if it has one.
    name: String,
    schema: Option<String>,
    columns: Rc<Vec<Column>>,
    /// What columns contain that are not in the list, for a function.
    others: Option<Content>,
    is_table: bool,
}

impl Relation {
    /// The value of `u` in `to_jsonb(u)`.
    fn row(&self) -> Content {
        let mut row = Content::all(self.columns.iter().map(|column| &column.content));
        if let Some(others) = &self.others {
            row.add(others);
        }
        if self.is_table {
            row.row = Some(self.name.clone());
        } else if self.columns.iter().any(|column| column.from_wildcard) {
            row.row = Some("*".into());
        }
        row
    }

    fn column(&self, name: &str) -> Option<Content> {
        let mut columns = self.columns.iter();
        let mut found = columns.find(|column| column.name.as_deref() == Some(name));
        found.take().map(|column| column.content.clone())
    }

    /// What a column may contain that is not in the list by its name.
    fn unknown(&self) -> Option<Content> {
        let nameless = self.columns.iter().filter(|column| column.name.is_none());
        let mut nameless = nameless.map(|column| &column.content).peekable();
        if nameless.peek().is_none() && self.others.is_none() {
            return None;
        }
        Some(Content::all(nameless.chain(&self.others)))
    }

    fn renamed(mut self, alias: Option<&TableAlias>) -> Self {
        if let Some(alias) = alias {
            self.name = fold(&alias.name);
            self.schema = None;
            self.columns = Rc::new(self.take_names(alias));
        }
        self
    }

    /// `x (a, b)` gives new names to the first columns. A function may not have had any.
    fn take_names(&self, alias: &TableAlias) -> Vec<Column> {
        let mut columns = self.columns.to_vec();
        for (index, given) in alias.columns.iter().enumerate() {
            let name = Some(fold(&given.name));
            match (columns.get_mut(index), &self.others) {
                (Some(column), _) => column.name = name,
                (None, Some(others)) => columns.push(Column {
                    name,
                    content: others.clone(),
                    from_wildcard: false,
                    not_null: false,
                }),
                (None, None) => {}
            }
        }
        columns
    }
}

/// The relations that an expression can name, and those of the queries around it.
#[derive(Default)]
struct Scope<'a> {
    relations: Vec<Relation>,
    /// `join … using` makes one column of two, so a `*` has another order.
    is_merged: bool,
    outer: Option<&'a Scope<'a>>,
}

impl<'a> Scope<'a> {
    fn inside(outer: Option<&'a Scope<'a>>) -> Self {
        Self {
            outer,
            ..Self::default()
        }
    }

    fn levels(&self) -> impl Iterator<Item = &Scope<'a>> {
        std::iter::successors(Some(self), |scope| scope.outer)
    }

    fn relation(&self, name: &ObjectName) -> Option<&Relation> {
        let parts = names(name)?;
        let (table, schema) = parts.split_last()?;
        self.levels()
            .flat_map(|level| &level.relations)
            .find(|relation| {
                relation.name == *table
                    && schema
                        .last()
                        .is_none_or(|schema| relation.schema.as_ref() == Some(schema))
            })
    }

    /// `name`, which is a column if there is one, and otherwise a whole row.
    fn unqualified(&self, name: &str, catalog: &dyn Catalog) -> Option<Content> {
        let mut possible: Option<Content> = None;
        for level in self.levels() {
            let found: Vec<_> = level
                .relations
                .iter()
                .filter_map(|relation| relation.column(name))
                .collect();
            if !found.is_empty() {
                return Some(Content::all(found.iter().chain(&possible)));
            }
            for unknown in level.relations.iter().filter_map(Relation::unknown) {
                possible.get_or_insert_default().add(&unknown);
            }
        }
        let mut relations = self.levels().flat_map(|level| &level.relations);
        if let Some(relation) = relations.find(|relation| relation.name == name) {
            return Some(Content::all([relation.row()].iter().chain(&possible)));
        }
        if is_system_column(name) {
            return Some(Content::default());
        }
        let mut possible = possible?;
        if catalog.is_private(name) {
            possible.private.insert(name.to_owned());
        }
        Some(possible)
    }

    /// `u.name`
    fn qualified(&self, parts: &[Ident], catalog: &dyn Catalog) -> Option<Content> {
        let (column, table) = parts.split_last()?;
        let column = fold(column);
        let relation = self.relation(&ObjectName::from(table.to_vec()))?;
        if let Some(content) = relation.column(&column) {
            return Some(content);
        }
        if relation.is_table && is_system_column(&column) {
            return Some(Content::default());
        }
        match relation.unknown() {
            Some(mut content) => {
                if catalog.is_private(&column) {
                    content.private.insert(column);
                }
                Some(content)
            }
            // `u.full_name` can also mean `full_name(u)`.
            None => Some(relation.row()),
        }
    }
}

fn is_system_column(name: &str) -> bool {
    ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"].contains(&name)
}

struct Tracer<'a> {
    catalog: &'a dyn Catalog,
    /// The common table expressions that are visible here, the innermost last. Without columns
    /// while they are not known yet.
    expressions: Vec<(String, Option<Rc<Vec<Column>>>)>,
}

impl Tracer<'_> {
    fn statement(
        &mut self,
        statement: &Statement,
        outer: Option<&Scope<'_>>,
    ) -> Option<Vec<Column>> {
        let mut scope = Scope::inside(outer);
        let returning = match statement {
            Statement::Query(query) => return self.query(query, outer),
            Statement::Insert(insert) => {
                let TableObject::TableName(name) = &insert.table else {
                    return None;
                };
                let mut table = self.table(name)?;
                if let Some(alias) = &insert.table_alias {
                    table.name = fold(&alias.alias);
                    table.schema = None;
                }
                scope.relations.push(table);
                insert.returning.as_deref()
            }
            Statement::Update(update) => {
                self.joined(&update.table, &mut scope)?;
                if let Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) = &update.from
                {
                    for table in from {
                        self.joined(table, &mut scope)?;
                    }
                }
                update.returning.as_deref()
            }
            Statement::Delete(Delete {
                from,
                using,
                returning,
                ..
            }) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = from;
                for table in from.iter().chain(using.iter().flatten()) {
                    self.joined(table, &mut scope)?;
                }
                returning.as_deref()
            }
            Statement::Merge(merge) => {
                self.factor(&merge.table, &mut scope)?;
                self.factor(&merge.source, &mut scope)?;
                match &merge.output {
                    Some(OutputClause::Returning { select_items, .. }) => Some(&**select_items),
                    Some(OutputClause::Output { .. }) => return None,
                    None => None,
                }
            }
            _ => return None,
        };
        // `old` and `new` are the row before and after the change.
        let changed = scope.relations.first()?;
        let row = |name: &str| {
            let mut columns = changed.columns.to_vec();
            // A new row has no old one, and a deleted row no new one.
            columns
                .iter_mut()
                .for_each(|column| column.not_null = false);
            Relation {
                name: name.into(),
                schema: None,
                columns: Rc::new(columns),
                ..changed.clone()
            }
        };
        let versions = Scope {
            relations: vec![row("old"), row("new")],
            is_merged: false,
            outer,
        };
        let scope = Scope {
            outer: Some(&versions),
            relations: scope.relations,
            is_merged: scope.is_merged,
        };
        self.projection(returning.unwrap_or_default(), &scope)
    }

    fn query(&mut self, query: &Query, outer: Option<&Scope<'_>>) -> Option<Vec<Column>> {
        let visible = self.expressions.len();
        let columns = self.query_with(query, outer);
        self.expressions.truncate(visible);
        columns
    }

    fn query_with(&mut self, query: &Query, outer: Option<&Scope<'_>>) -> Option<Vec<Column>> {
        if let Some(with) = &query.with {
            let first = self.expressions.len();
            if with.recursive {
                let names = with.cte_tables.iter().map(|table| fold(&table.alias.name));
                self.expressions.extend(names.map(|name| (name, None)));
            }
            for (index, table) in with.cte_tables.iter().enumerate() {
                if with.recursive {
                    self.recursive(first + index, &table.query, &table.alias, outer)?;
                } else {
                    let columns = self.query(&table.query, outer)?;
                    let columns = named(columns, &table.alias);
                    let name = fold(&table.alias.name);
                    self.expressions.push((name, Some(Rc::new(columns))));
                }
            }
        }
        self.body(&query.body, outer)
    }

    /// Starts with the part that does not refer to itself, until nothing new turns up.
    fn recursive(
        &mut self,
        index: usize,
        query: &Query,
        alias: &TableAlias,
        outer: Option<&Scope<'_>>,
    ) -> Option<()> {
        if let SetExpr::SetOperation { left, .. } = query.body.as_ref()
            && query.with.is_none()
        {
            let start = named(self.body(left, outer)?, alias);
            self.expressions[index].1 = Some(Rc::new(start));
        }
        loop {
            let columns = named(self.query(query, outer)?, alias);
            let known = self.expressions[index].1.replace(Rc::new(columns.clone()));
            let size = |columns: &[Column]| {
                let contents = columns.iter().map(|column| &column.content);
                let sizes = contents
                    .map(|content| content.private.len() + usize::from(content.row.is_some()));
                sizes.sum::<usize>()
            };
            if known.is_none_or(|known| size(&known) >= size(&columns)) {
                return Some(());
            }
        }
    }

    fn body(&mut self, body: &SetExpr, outer: Option<&Scope<'_>>) -> Option<Vec<Column>> {
        match body {
            SetExpr::Select(select) => self.select(select, outer),
            SetExpr::Query(query) => self.query(query, outer),
            SetExpr::SetOperation { left, right, .. } => {
                let left = self.body(left, outer)?;
                merged(left, &self.body(right, outer)?)
            }
            SetExpr::Values(values) => {
                let scope = Scope::inside(outer);
                let mut rows = Vec::new();
                for row in &values.rows {
                    let mut columns = Vec::new();
                    for (index, expr) in row.content.iter().enumerate() {
                        columns.push(Column {
                            name: Some(format!("column{}", index + 1)),
                            content: self.value(expr, &scope)?,
                            from_wildcard: false,
                            not_null: false,
                        });
                    }
                    rows.push(columns);
                }
                let mut rows = rows.into_iter();
                let first = rows.next()?;
                rows.try_fold(first, |all, row| merged(all, &row))
            }
            SetExpr::Insert(statement)
            | SetExpr::Update(statement)
            | SetExpr::Delete(statement)
            | SetExpr::Merge(statement) => self.statement(statement, outer),
            // This parser forgets whether the name had quotes.
            SetExpr::Table(_) => None,
        }
    }

    fn select(&mut self, select: &Select, outer: Option<&Scope<'_>>) -> Option<Vec<Column>> {
        let mut scope = Scope::inside(outer);
        for table in &select.from {
            self.joined(table, &mut scope)?;
        }
        self.projection(&select.projection, &scope)
    }

    fn joined(&mut self, table: &TableWithJoins, scope: &mut Scope<'_>) -> Option<()> {
        self.factor(&table.relation, scope)?;
        for join in &table.joins {
            self.factor(&join.relation, scope)?;
            match &join.join_operator {
                JoinOperator::Join(constraint)
                | JoinOperator::Inner(constraint)
                | JoinOperator::Left(constraint)
                | JoinOperator::LeftOuter(constraint)
                | JoinOperator::Right(constraint)
                | JoinOperator::RightOuter(constraint)
                | JoinOperator::FullOuter(constraint)
                | JoinOperator::CrossJoin(constraint) => match constraint {
                    JoinConstraint::On(_) | JoinConstraint::None => {}
                    JoinConstraint::Using(_) | JoinConstraint::Natural => scope.is_merged = true,
                    JoinConstraint::UsingAlias(..) => return None,
                },
                _ => return None,
            }
        }
        Some(())
    }

    /// Adds a relation. It can refer to those before it, as `lateral` allows.
    fn factor(&mut self, factor: &TableFactor, scope: &mut Scope<'_>) -> Option<()> {
        let (relation, alias) = match factor {
            TableFactor::Table {
                name,
                args: None,
                alias,
                ..
            } => (self.table(name)?, alias),
            TableFactor::Table {
                name,
                args: Some(arguments),
                alias,
                ..
            } => {
                let content = self.arguments(&arguments.args, scope)?;
                (function(names(name)?.pop()?, content), alias)
            }
            TableFactor::Function {
                name, args, alias, ..
            } => {
                let content = self.arguments(args, scope)?;
                (function(names(name)?.pop()?, content), alias)
            }
            TableFactor::UNNEST {
                array_exprs, alias, ..
            } => {
                let mut content = Content::default();
                for expr in array_exprs {
                    content.add(&self.value(expr, scope)?);
                }
                (function("unnest".into(), content), alias)
            }
            TableFactor::JsonTable {
                json_expr, alias, ..
            } => {
                let content = self.value(json_expr, scope)?;
                (function("json_table".into(), content), alias)
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let columns = self.query(subquery, Some(scope))?;
                (subselect(String::new(), Rc::new(columns)), alias)
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.joined(table_with_joins, scope),
            _ => return None,
        };
        scope.relations.push(relation.renamed(alias.as_ref()));
        Some(())
    }

    /// A table, view or common table expression.
    fn table(&self, name: &ObjectName) -> Option<Relation> {
        let mut parts = names(name)?;
        let name = parts.pop()?;
        let schema = parts.pop();
        if schema.is_none() {
            let mut expressions = self.expressions.iter().rev();
            if let Some((_, columns)) = expressions.find(|(other, _)| *other == name) {
                return Some(subselect(name, columns.clone()?));
            }
        }
        // One that is not in the catalog belongs to Postgres itself.
        let columns = self.catalog.table(schema.as_deref(), &name);
        Some(Relation {
            name,
            schema,
            is_table: columns.is_some(),
            others: columns.is_none().then(Content::default),
            columns: Rc::new(columns.unwrap_or_default()),
        })
    }

    fn projection(&mut self, items: &[SelectItem], scope: &Scope<'_>) -> Option<Vec<Column>> {
        let mut columns = Vec::new();
        for item in items {
            let (name, expr) = match item {
                SelectItem::UnnamedExpr(expr) => (column_name(expr), expr),
                SelectItem::ExprWithAlias { expr, alias } => (Some(fold(alias)), expr),
                SelectItem::Wildcard(_) if !scope.is_merged => {
                    for relation in &scope.relations {
                        columns.extend(everything(relation)?);
                    }
                    continue;
                }
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) => {
                    columns.extend(everything(scope.relation(name)?)?);
                    continue;
                }
                _ => return None,
            };
            columns.push(Column {
                name,
                content: self.value(expr, scope)?,
                from_wildcard: false,
                not_null: self.not_null(expr, scope),
            });
        }
        Some(columns)
    }

    /// Only for the tables of this query. A join in the query around it can make a column null, and
    /// that is not visible from here.
    fn not_null(&mut self, expr: &Expr, scope: &Scope<'_>) -> bool {
        let in_table = |relation: &Relation, name: &str| {
            let mut columns = relation.columns.iter();
            let column = columns.find(|column| column.name.as_deref() == Some(name));
            column.map(|column| column.not_null)
        };
        let own = &scope.relations;
        match expr {
            Expr::Nested(expr) => self.not_null(expr, scope),
            Expr::Identifier(name) => {
                let name = fold(name);
                let mut found = own.iter().filter_map(|table| in_table(table, &name));
                found.next() == Some(true) && found.all(|not_null| not_null)
            }
            Expr::CompoundIdentifier(parts) => {
                let Some((column, table)) = parts.split_last() else {
                    return false;
                };
                let table = scope.relation(&ObjectName::from(table.to_vec()));
                let table = table.filter(|table| own.iter().any(|own| std::ptr::eq(own, *table)));
                table.and_then(|table| in_table(table, &fold(column))) == Some(true)
            }
            // Any other subquery is null when it finds no row.
            Expr::Subquery(query) if is_from_list(query) => {
                let columns = self.query(query, Some(scope)).unwrap_or_default();
                matches!(columns.as_slice(), [only] if only.not_null)
            }
            _ => false,
        }
    }

    fn arguments(&mut self, arguments: &[FunctionArg], scope: &Scope<'_>) -> Option<Content> {
        let mut content = Content::default();
        for argument in arguments {
            let (FunctionArg::Named { arg, .. }
            | FunctionArg::ExprNamed { arg, .. }
            | FunctionArg::Unnamed(arg)) = argument;
            // In `json_object(key: value)` both are values, `f(name => value)` only names a
            // parameter.
            if let FunctionArg::ExprNamed { name, operator, .. } = argument
                && matches!(
                    operator,
                    FunctionArgOperator::Colon | FunctionArgOperator::Value
                )
            {
                content.add(&self.value(name, scope)?);
            }
            content.add(&match arg {
                FunctionArgExpr::Expr(expr) => self.value(expr, scope)?,
                FunctionArgExpr::QualifiedWildcard(name) => scope.relation(name)?.row(),
                _ => return None,
            });
        }
        Some(content)
    }

    fn value(&mut self, expr: &Expr, scope: &Scope<'_>) -> Option<Content> {
        let mut value = Value {
            tracer: self,
            scope,
            skipping: 0,
            content: Content::default(),
        };
        match expr.visit(&mut value) {
            ControlFlow::Continue(()) => Some(value.content),
            ControlFlow::Break(()) => None,
        }
    }
}

/// The alias for a list of rows, in SQL that asks what one of its columns can be. The answer is
/// about the rows that there are.
pub const ROWS: &str = "rows of a list";

fn is_from_list(query: &Query) -> bool {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    let mut relations = select.from.iter().map(|table| &table.relation);
    relations.any(|relation| {
        matches!(relation, TableFactor::Derived { alias: Some(alias), .. } if alias.name.value == ROWS)
    })
}

fn subselect(name: String, columns: Rc<Vec<Column>>) -> Relation {
    Relation {
        name,
        schema: None,
        columns,
        others: None,
        is_table: false,
    }
}

/// A function can return whatever it is given.
fn function(name: String, content: Content) -> Relation {
    Relation {
        name,
        schema: None,
        columns: Rc::default(),
        others: Some(content),
        is_table: false,
    }
}

/// What a `*` stands for.
fn everything(relation: &Relation) -> Option<impl Iterator<Item = Column> + '_> {
    let columns = relation.columns.iter().map(|column| Column {
        from_wildcard: relation.is_table || column.from_wildcard,
        ..column.clone()
    });
    relation.others.is_none().then_some(columns)
}

fn named(columns: Vec<Column>, alias: &TableAlias) -> Vec<Column> {
    subselect(String::new(), Rc::new(columns)).take_names(alias)
}

/// The rows of both, one below the other. The first gives the names.
fn merged(mut columns: Vec<Column>, others: &[Column]) -> Option<Vec<Column>> {
    if columns.len() != others.len() {
        return None;
    }
    for (column, other) in columns.iter_mut().zip(others) {
        column.content.add(&other.content);
        column.from_wildcard |= other.from_wildcard;
        column.not_null &= other.not_null;
    }
    Some(columns)
}

/// Goes through an expression and collects what its value may contain.
struct Value<'t, 'c, 's> {
    tracer: &'t mut Tracer<'c>,
    scope: &'s Scope<'s>,
    /// How many of the surrounding expressions need no look inside.
    skipping: usize,
    content: Content,
}

impl Value<'_, '_, '_> {
    /// Adds what is in the expression, unless it needs no more than a look at its parts.
    fn look(&mut self, expr: &Expr) -> Option<()> {
        let content = match expr {
            Expr::Identifier(name) => self.scope.unqualified(&fold(name), self.tracer.catalog)?,
            Expr::CompoundIdentifier(parts) => self.scope.qualified(parts, self.tracer.catalog)?,
            Expr::QualifiedWildcard(name, _) => self.scope.relation(name)?.row(),
            Expr::Wildcard(_) => return None,
            Expr::Subquery(query) => self.query(query)?,
            Expr::CompoundFieldAccess { root, .. } => self.tracer.value(root, self.scope)?,
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                let results = conditions.iter().map(|case| &case.result);
                let mut content = Content::default();
                for result in results.chain(else_result.as_deref()) {
                    content.add(&self.tracer.value(result, self.scope)?);
                }
                content
            }
            Expr::Function(function) => match &function.args {
                _ if names(&function.name)? == ["count"] => return Some(()),
                FunctionArguments::None => return Some(()),
                FunctionArguments::Subquery(query) => self.query(query)?,
                FunctionArguments::List(list) => self.tracer.arguments(&list.args, self.scope)?,
            },
            _ => return Some(()),
        };
        self.content.add(&content);
        Some(())
    }

    fn query(&mut self, query: &Query) -> Option<Content> {
        let columns = self.tracer.query(query, Some(self.scope))?;
        // `array(select * from …)`
        Some(subselect(String::new(), Rc::new(columns)).row())
    }
}

impl Visitor for Value<'_, '_, '_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if self.skipping == 0 && self.look(expr).is_none() {
            return ControlFlow::Break(());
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
/// its values, like a comparison, or `Value::look` has picked the parts that it returns.
fn is_done(expr: &Expr) -> bool {
    use BinaryOperator::*;
    match expr {
        Expr::Subquery(_)
        | Expr::Case { .. }
        | Expr::Function(_)
        | Expr::CompoundFieldAccess { .. } => true,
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

/// What Postgres calls a column without an alias, if that is certain.
fn column_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(name) => Some(fold(name)),
        Expr::CompoundIdentifier(parts) => parts.last().map(fold),
        Expr::Function(function) => names(&function.name)?.pop(),
        Expr::Cast { expr, .. } | Expr::Nested(expr) => column_name(expr),
        _ => None,
    }
}

/// The name as it is in the catalog.
pub fn fold(ident: &Ident) -> String {
    match ident.quote_style {
        Some(_) => ident.value.clone(),
        None => ident.value.to_lowercase(),
    }
}

fn names(name: &ObjectName) -> Option<Vec<String>> {
    let parts = name.0.iter();
    parts.map(|part| part.as_ident().map(fold)).collect()
}
