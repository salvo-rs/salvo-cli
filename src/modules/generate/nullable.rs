//! Which columns can be null for reasons the table definition does not show.
//!
//! Postgres says which table column a result comes from, and the catalog says whether that column
//! is `not null`. An outer join can still make it null, and expressions have no table column at
//! all.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use sqlparser::ast::{
    Delete, Expr, FromTable, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinOperator,
    MergeClauseKind, ObjectName, OutputClause, Query, SelectItem, SetExpr, Statement, TableFactor,
    TableObject, TableWithJoins, UpdateTableFromKind, Value, Visit, Visitor,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

#[derive(Debug, Clone, PartialEq)]
pub enum Hint {
    /// The table definition is right.
    AsInTable,
    /// It is right, too, unless an outer join finds no row in the table with this name. Then all
    /// its columns are null.
    Unmatched(String),
    MaybeNull,
    NeverNull,
}

/// One hint per result column. Says `MaybeNull` whenever it is not sure.
pub fn hints(sql: &str, columns: usize) -> Vec<Hint> {
    hints_inside(sql, sql, columns)
}

/// The same for a query that is only a part of the statement and can use its common table
/// expressions.
pub fn hints_inside(statement: &str, sql: &str, columns: usize) -> Vec<Hint> {
    let words = words(statement);
    // `old.id` and `new.id` can be null for the same reason, that there is no such row.
    let outer_join = words.windows(3).any(|window| {
        (["LEFT", "RIGHT", "FULL"].contains(&window[0].as_str())
            && (window[1] == "JOIN" || (window[1] == "OUTER" && window[2] == "JOIN")))
            || (["OLD", "NEW"].contains(&window[0].as_str()) && window[1].is_empty())
    });
    let grouping_sets = words
        .iter()
        .any(|word| ["ROLLUP", "CUBE", "GROUPING"].contains(&word.as_str()));

    let mut expressions = Expressions::default();
    if let Some(statement) = parse(statement) {
        let _ = statement.visit(&mut expressions);
    }
    let query = parse(sql);
    let result = query.as_ref().and_then(|query| {
        let mut tables = Tables {
            outer_join,
            expressions: expressions.0,
            ..Tables::default()
        };
        let items = tables.read(query)?;
        Some((tables, items))
    });
    let Some((tables, items)) = result else {
        return vec![Hint::MaybeNull; columns];
    };

    let wildcards = items.iter().filter(|item| is_wildcard(item)).count();
    if wildcards > 1 || items.len() > columns + wildcards {
        let hint = tables.unqualified(grouping_sets);
        return vec![hint; columns];
    }
    items
        .iter()
        .flat_map(|item| {
            if is_wildcard(item) {
                let width = columns + 1 - items.len();
                return vec![tables.unqualified(grouping_sets); width];
            }
            let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item
            else {
                return vec![Hint::MaybeNull];
            };
            vec![match expr {
                _ if never_null(expr) => Hint::NeverNull,
                _ if grouping_sets => Hint::MaybeNull,
                Expr::CompoundIdentifier(parts) => tables.qualified(parts),
                _ => tables.unqualified(false),
            }]
        })
        .collect()
}

/// `None` for SQL that Postgres understands and this parser does not.
pub fn parse(sql: &str) -> Option<Statement> {
    let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql);
    statements.ok()?.pop()
}

fn words(sql: &str) -> Vec<String> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql)
        .tokenize()
        .unwrap_or_default();
    let mut words: Vec<_> = tokens
        .into_iter()
        .filter_map(|token| match token {
            Token::Word(word) if word.quote_style.is_none() => Some(word.value.to_uppercase()),
            Token::Whitespace(_) => None,
            _ => Some(String::new()),
        })
        .collect();
    // So that a window of three reaches the last words.
    words.extend([String::new(), String::new()]);
    words
}

/// The names of all common table expressions, wherever they are.
#[derive(Default)]
struct Expressions(Vec<String>);

impl Visitor for Expressions {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let tables = query.with.iter().flat_map(|with| &with.cte_tables);
        self.0.extend(tables.map(|table| lower(&table.alias.name)));
        ControlFlow::Continue(())
    }
}

fn is_wildcard(item: &SelectItem) -> bool {
    matches!(
        item,
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
    )
}

/// The tables a statement reads from, and whether their columns are as null as the catalog says.
#[derive(Default)]
struct Tables {
    /// There is an outer join somewhere in the statement.
    outer_join: bool,
    /// Names of common table expressions, which look like tables.
    expressions: Vec<String>,
    trusted: BTreeMap<String, Trust>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Trust {
    Full,
    /// A table on the far side of an outer join.
    IfMatched,
    None,
}

impl Tables {
    /// Returns the items in `select` or `returning`.
    fn read<'a>(&mut self, statement: &'a Statement) -> Option<&'a [SelectItem]> {
        match statement {
            Statement::Query(query) => self.read_query(query),
            Statement::Insert(insert) => {
                let TableObject::TableName(name) = &insert.table else {
                    return None;
                };
                self.add(vec![(last(name), Trust::Full)]);
                if let Some(alias) = &insert.table_alias {
                    self.add(vec![(lower(&alias.alias), Trust::Full)]);
                }
                insert.returning.as_deref()
            }
            Statement::Update(update) => {
                let mut tables = self.from(&update.table);
                if let Some(
                    UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                ) = &update.from
                {
                    tables.extend(from.iter().flat_map(|table| self.from(table)));
                }
                self.add(tables);
                update.returning.as_deref()
            }
            Statement::Delete(Delete {
                from,
                using,
                returning,
                ..
            }) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = from;
                let tables = from.iter().chain(using.iter().flatten());
                let tables: Vec<_> = tables.flat_map(|table| self.from(table)).collect();
                self.add(tables);
                returning.as_deref()
            }
            Statement::Merge(merge) => {
                let mut tables = self.factor(&merge.source);
                let mut clauses = merge.clauses.iter();
                if clauses.any(|clause| clause.clause_kind == MergeClauseKind::NotMatchedBySource) {
                    unless_matched(&mut tables);
                }
                tables.extend(self.factor(&merge.table));
                self.add(tables);
                match &merge.output {
                    Some(OutputClause::Returning { select_items, .. }) => Some(select_items),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn read_query<'a>(&mut self, query: &'a Query) -> Option<&'a [SelectItem]> {
        match query.body.as_ref() {
            SetExpr::Select(select) => {
                let tables: Vec<_> = select
                    .from
                    .iter()
                    .flat_map(|table| self.from(table))
                    .collect();
                self.add(tables);
                Some(&select.projection)
            }
            SetExpr::Query(query) => self.read_query(query),
            SetExpr::Insert(statement)
            | SetExpr::Update(statement)
            | SetExpr::Delete(statement) => self.read(statement),
            _ => None,
        }
    }

    fn add(&mut self, tables: Vec<(String, Trust)>) {
        for (name, trusted) in tables {
            let entry = self.trusted.entry(name).or_insert(trusted);
            if *entry != trusted {
                *entry = Trust::None;
            }
        }
    }

    fn from(&self, table: &TableWithJoins) -> Vec<(String, Trust)> {
        let mut left = self.factor(&table.relation);
        for join in &table.joins {
            let mut right = self.factor(&join.relation);
            let (null_left, null_right) = match &join.join_operator {
                JoinOperator::Join(_)
                | JoinOperator::Inner(_)
                | JoinOperator::CrossJoin(_)
                | JoinOperator::CrossApply => (false, false),
                JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => (false, true),
                JoinOperator::Right(_) | JoinOperator::RightOuter(_) => (true, false),
                _ => (true, true),
            };
            if null_left {
                unless_matched(&mut left);
            }
            if null_right {
                unless_matched(&mut right);
            }
            left.extend(right);
        }
        left
    }

    fn factor(&self, factor: &TableFactor) -> Vec<(String, Trust)> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let is_expression = name.0.len() == 1 && self.expressions.contains(&last(name));
                let shown = alias
                    .as_ref()
                    .map_or_else(|| last(name), |alias| lower(&alias.name));
                // An outer join inside the expression cannot be told apart from here.
                vec![(shown, self.unless_outer_join(is_expression))]
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => self.from(table_with_joins),
            TableFactor::Derived {
                alias: Some(alias), ..
            } => vec![(lower(&alias.name), self.unless_outer_join(true))],
            _ => vec![(String::new(), self.unless_outer_join(true))],
        }
    }

    fn unless_outer_join(&self, is_query: bool) -> Trust {
        if is_query && self.outer_join {
            Trust::None
        } else {
            Trust::Full
        }
    }

    /// `name` or `*`, which can come from any of the tables.
    fn unqualified(&self, grouping_sets: bool) -> Hint {
        if !grouping_sets && self.trusted.values().all(|trusted| *trusted == Trust::Full) {
            Hint::AsInTable
        } else {
            Hint::MaybeNull
        }
    }

    /// `u.name`. Unknown names include `old` and `new`, which are null for inserted and deleted
    /// rows.
    fn qualified(&self, parts: &[Ident]) -> Hint {
        let table = parts.iter().rev().nth(1).map(lower);
        let trusted = table.as_ref().and_then(|table| self.trusted.get(table));
        match (trusted, table) {
            (Some(Trust::Full), _) => Hint::AsInTable,
            (Some(Trust::IfMatched), Some(table)) => Hint::Unmatched(table),
            _ => Hint::MaybeNull,
        }
    }
}

/// The other side of the join may have no row for these.
fn unless_matched(tables: &mut [(String, Trust)]) {
    for (_, trusted) in tables {
        if *trusted == Trust::Full {
            *trusted = Trust::IfMatched;
        }
    }
}

fn lower(ident: &Ident) -> String {
    ident.value.to_lowercase()
}

fn last(name: &ObjectName) -> String {
    let ident = name.0.last().and_then(|part| part.as_ident());
    ident.map(lower).unwrap_or_default()
}

fn never_null(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => !matches!(value.value, Value::Null | Value::Placeholder(_)),
        Expr::Nested(inner) => never_null(inner),
        Expr::Cast { expr, .. } => never_null(expr),
        // `array(select …)` is empty without rows.
        Expr::Function(function)
            if matches!(function.args, FunctionArguments::Subquery(_))
                && last(&function.name) == "array" =>
        {
            true
        }
        Expr::Exists { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..) => true,
        Expr::Function(function) if function.name.0.len() == 1 => {
            let name = last(&function.name);
            match name.as_str() {
                "count" | "row_number" | "rank" | "dense_rank" | "now" | "uuidv7"
                | "gen_random_uuid" => true,
                "coalesce" => match &function.args {
                    FunctionArguments::List(list) => list.args.iter().any(|argument| {
                        matches!(
                            argument,
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) if never_null(expr)
                        )
                    }),
                    _ => false,
                },
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::Hint::{AsInTable, MaybeNull, NeverNull};
    use super::*;

    #[track_caller]
    fn check(sql: &str, expected: &[Hint]) {
        assert_eq!(hints(sql, expected.len()), expected, "{sql}");
    }

    #[test]
    fn trusts_the_table_without_an_outer_join() {
        check(
            "select id, u.name, * from users u join teams t on true",
            &vec![AsInTable; 5],
        );
        check(
            "insert into users (id) values ($1) returning id, name",
            &vec![AsInTable; 2],
        );
        check("select left(name, 3), id from users", &vec![AsInTable; 2]);
    }

    fn unmatched(table: &str) -> Hint {
        Hint::Unmatched(table.into())
    }

    #[test]
    fn the_far_side_of_an_outer_join_can_be_null() {
        check(
            "select u.id, t.name, name from users u left join teams t on t.id = u.team_id",
            &[AsInTable, unmatched("t"), MaybeNull],
        );
        check(
            "select u.id, t.name from users u right outer join teams t on t.id = u.team_id",
            &[unmatched("u"), AsInTable],
        );
        check(
            "select a.x, b.x, c.x from a join b on true full join c on true",
            &[unmatched("a"), unmatched("b"), unmatched("c")],
        );
        // The same table on both sides.
        check(
            "select u.name, boss.name from users u left join users boss on boss.id = u.boss_id",
            &[AsInTable, unmatched("boss")],
        );
        check(
            "select a.x, b.x, c.x from a left join (b join c on true) on true",
            &[AsInTable, unmatched("b"), unmatched("c")],
        );
        check(
            "select u.*, t.name from users u left join teams t on true",
            &[MaybeNull, MaybeNull, unmatched("t")],
        );
    }

    #[test]
    fn sees_outer_joins_inside_subqueries() {
        let inner = "select t.name from users u left join teams t on true";
        check(&format!("select name from ({inner}) x"), &[MaybeNull]);
        check(
            &format!("with x as ({inner}) select x.name from x"),
            &[MaybeNull],
        );
        // Only filters by it, so the column still comes straight from the table.
        check(
            &format!("select id from users where name in ({inner})"),
            &[AsInTable],
        );
        check(
            &format!("insert into names (name) {inner} returning id"),
            &[AsInTable],
        );
    }

    #[test]
    fn a_part_of_a_statement_depends_on_the_rest() {
        let part = "select x.team_id, t.id from x join teams t on true";
        let hints = |with: &str| {
            let statement = format!("with x as ({with}) select array({part}) as list from users");
            hints_inside(&statement, part, 2)
        };
        let inner = "select t.id as team_id from users u join teams t on true";
        assert_eq!(hints(inner), [AsInTable, AsInTable]);
        let outer = "select t.id as team_id from users u left join teams t on true";
        assert_eq!(hints(outer), [MaybeNull, AsInTable]);
        // Null for a row that is new.
        let old = "insert into users (id) values (1) returning old.team_id";
        assert_eq!(hints(old), [MaybeNull, AsInTable]);
    }

    #[test]
    fn knows_both_sides_of_a_merge() {
        let merge = "merge into items i using stock s on s.id = i.id \
                     when matched then update set n = s.n";
        check(
            &format!("{merge} returning i.id, s.id, merge_action()"),
            &vec![AsInTable; 3],
        );
        check(
            &format!("{merge} when not matched by source then delete returning i.id, s.id"),
            &[AsInTable, unmatched("s")],
        );
    }

    #[test]
    fn knows_expressions_that_are_never_null() {
        check(
            "select count(*), coalesce(max(bio), ''), max(bio), exists(select 1), 1::int8 from users",
            &[NeverNull, NeverNull, AsInTable, NeverNull, NeverNull],
        );
        check("select count(*) from a left join b on true", &[NeverNull]);
    }

    #[test]
    fn other_sources_of_null() {
        check(
            "select team, count(*) from users group by rollup (team)",
            &[MaybeNull, NeverNull],
        );
        check(
            "update users set name = $1 returning old.name, name",
            &[MaybeNull, AsInTable],
        );
        check("this is not sql left join", &vec![MaybeNull; 2]);
    }
}
