//! Asks Postgres for the types of a query. The query is prepared but never executed.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgConnection, PgDatabaseError, PgErrorPosition, PgStatement, PgTypeInfo};
use sqlx::{AssertSqlSafe, Column, Connection, Either, Executor, SqlSafeStr, Statement};

use super::super::Failure;
use super::sql::{SORT, Sql};

/// Why there is no answer.
pub enum Problem {
    /// The SQL is wrong.
    Query(String),
    /// The database is gone.
    Database(anyhow::Error),
}

impl From<String> for Problem {
    fn from(problem: String) -> Self {
        Self::Query(problem)
    }
}

impl From<sqlx::Error> for Problem {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error.into())
    }
}

pub struct Database {
    connection: PgConnection,
}

pub struct Description {
    pub params: Vec<PgTypeInfo>,
    pub columns: Vec<ResultColumn>,
}

pub struct ResultColumn {
    pub name: String,
    pub info: PgTypeInfo,
    /// Comes straight from a table column that is `not null`.
    pub not_null: bool,
    /// The table column it comes straight from, also through subqueries and under another name.
    pub origin: Option<TableColumn>,
}

pub struct Table {
    pub schema: String,
    pub name: String,
    /// Whether the name alone means this table, and not one in another schema.
    pub is_visible: bool,
    /// Their names, and whether they are `not null`.
    pub columns: Vec<(String, bool)>,
}

/// What a query file for a table needs to know.
pub struct TableInfo {
    /// Without the schema.
    pub name: String,
    /// As the SQL needs it: with quotes and the schema if they are necessary.
    pub sql_name: String,
    pub columns: Vec<ColumnInfo>,
}

pub struct ColumnInfo {
    pub name: String,
    /// With quotes if they are necessary.
    pub sql_name: String,
    pub info: PgTypeInfo,
    pub not_null: bool,
    /// Also when it counts up by itself.
    pub has_default: bool,
    /// The expression, if there is one that a query can use too.
    pub default: Option<String>,
    /// Nothing else can set it.
    pub is_generated: bool,
    /// Part of the primary key.
    pub is_key: bool,
    /// For `varchar(200)`.
    pub max_length: Option<i32>,
    /// The name of the table whose rows it refers to.
    pub refers_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableColumn {
    pub schema: String,
    pub table: String,
    pub name: String,
}

impl Database {
    pub async fn connect(url: &str) -> Result<Self> {
        let unavailable = |reason: String| {
            Failure::error(
                "DATABASE_UNAVAILABLE",
                format!("cannot connect to the database in DATABASE_URL: {reason}"),
            )
        };
        let connecting = PgConnection::connect(url);
        match tokio::time::timeout(Duration::from_secs(10), connecting).await {
            Ok(Ok(connection)) => Ok(Self { connection }),
            Ok(Err(error)) => Err(unavailable(error.to_string())),
            Err(_) => Err(unavailable("no answer within 10 seconds".into())),
        }
    }

    /// Prepares the text, which has been rendered from the SQL of a query.
    pub async fn describe(&mut self, sql: &Sql, text: &str) -> Result<Description, Problem> {
        let rendered = text;
        let text = AssertSqlSafe(text).into_sql_str();
        let statement: PgStatement = match (&mut self.connection).prepare(text).await {
            Ok(statement) => statement,
            Err(error) => {
                let Some(error) = error
                    .as_database_error()
                    .and_then(|error| error.try_downcast_ref::<PgDatabaseError>())
                else {
                    return Err(error.into());
                };
                return Err(Problem::Query(explain(error, sql, rendered)));
            }
        };

        let origins = self.origins(&statement).await?;
        Ok(Description {
            params: match statement.parameters() {
                Some(Either::Left(params)) => params.to_vec(),
                _ => Vec::new(),
            },
            columns: statement
                .columns()
                .iter()
                .map(|column| {
                    let origin = column
                        .relation_id()
                        .zip(column.relation_attribute_no())
                        .and_then(|(table, number)| origins.get(&(table.0, number)));
                    ResultColumn {
                        name: column.name().to_owned(),
                        info: column.type_info().clone(),
                        not_null: origin.is_some_and(|(_, not_null)| *not_null),
                        origin: origin.map(|(column, _)| column.clone()),
                    }
                })
                .collect(),
        })
    }

    /// Every column of the tables that the result comes from, and whether it is `not null`.
    async fn origins(
        &mut self,
        statement: &PgStatement,
    ) -> Result<BTreeMap<(u32, i16), (TableColumn, bool)>, sqlx::Error> {
        let tables: Vec<Oid> = statement
            .columns()
            .iter()
            .filter_map(|column| column.relation_id())
            .collect();
        if tables.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows: Vec<(Oid, i16, String, String, String, bool)> = sqlx::query_as(
            "select attrelid, attnum, nspname::text, relname::text, attname::text, attnotnull \
             from pg_catalog.pg_attribute \
             join pg_catalog.pg_class c on c.oid = attrelid \
             join pg_catalog.pg_namespace n on n.oid = relnamespace \
             where attrelid = any($1)",
        )
        .bind(tables)
        .fetch_all(&mut self.connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(relation, number, schema, table, name, not_null)| {
                let column = TableColumn {
                    schema,
                    table,
                    name,
                };
                ((relation.0, number), (column, not_null))
            })
            .collect())
    }

    /// The table with this name, as one writes it in SQL. Quotes can be left out.
    pub async fn table(&mut self, name: &str) -> Result<Option<TableInfo>> {
        let table: Option<(Oid, String, String)> = sqlx::query_as(
            "select oid, relname::text, oid::regclass::text from pg_catalog.pg_class \
             where oid = coalesce(to_regclass($1), to_regclass(quote_ident($1))) \
             and relkind = any('{r,p,v,m,f}')",
        )
        .bind(name)
        .fetch_optional(&mut self.connection)
        .await
        .or_else(|error| match error.as_database_error() {
            // Not a name at all.
            Some(_) => Ok(None),
            None => Err(error),
        })?;
        let Some((oid, name, sql_name)) = table else {
            return Ok(None);
        };
        type Row = (
            String,
            String,
            Option<String>,
            bool,
            bool,
            Option<String>,
            bool,
            bool,
            Option<i32>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "select attname::text, quote_ident(attname), \
             (select min(relname::text) from pg_catalog.pg_constraint join pg_catalog.pg_class c on c.oid = confrelid \
               where conrelid = attrelid and contype = 'f' and conkey = array[attnum]), \
             attnotnull, atthasdef or attidentity <> '', pg_catalog.pg_get_expr(adbin, adrelid), \
             attgenerated <> '' or attidentity = 'a', \
             exists (select from pg_catalog.pg_constraint \
               where conrelid = attrelid and contype = 'p' and attnum = any(conkey)), \
             case when atttypid = any('{varchar,bpchar}'::regtype[]) and atttypmod > 4 then atttypmod - 4 end \
             from pg_catalog.pg_attribute \
             left join pg_catalog.pg_attrdef on adrelid = attrelid and adnum = attnum \
             where attnum > 0 and not attisdropped and attrelid = $1 order by attnum",
        )
        .bind(oid)
        .fetch_all(&mut self.connection)
        .await?;
        let text = AssertSqlSafe(format!("select * from {sql_name}")).into_sql_str();
        let statement: PgStatement = (&mut self.connection).prepare(text).await?;
        let columns = rows.into_iter().zip(statement.columns());
        let columns = columns.map(|(row, column)| {
            let (
                name,
                sql_name,
                refers_to,
                not_null,
                has_default,
                default,
                is_generated,
                is_key,
                max_length,
            ) = row;
            ColumnInfo {
                name,
                sql_name,
                refers_to,
                info: column.type_info().clone(),
                not_null,
                has_default,
                default,
                is_generated,
                is_key,
                max_length,
            }
        });
        Ok(Some(TableInfo {
            columns: columns.collect(),
            name,
            sql_name,
        }))
    }

    /// All tables and views, apart from those of Postgres itself.
    pub async fn tables(&mut self) -> Result<Vec<Table>> {
        type Row = (String, String, bool, Vec<String>, Vec<bool>);
        let rows: Vec<Row> = sqlx::query_as(
            "select nspname::text, relname::text, pg_catalog.pg_table_is_visible(c.oid), \
             array_agg(attname::text order by attnum), array_agg(attnotnull order by attnum) \
             from pg_catalog.pg_attribute \
             join pg_catalog.pg_class c on c.oid = attrelid \
             join pg_catalog.pg_namespace n on n.oid = relnamespace \
             where attnum > 0 and not attisdropped and relkind = any('{r,p,v,m,f}') \
             and nspname <> 'information_schema' and nspname not like 'pg\\_%' \
             group by nspname, relname, c.oid",
        )
        .fetch_all(&mut self.connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(schema, name, is_visible, columns, not_null)| Table {
                schema,
                name,
                is_visible,
                columns: columns.into_iter().zip(not_null).collect(),
            })
            .collect())
    }
}

/// The type that Postgres expected, when it found text.
fn instead_of_text(message: &str) -> Option<&str> {
    let ty = if let Some(operands) = message.strip_prefix("operator does not exist: ") {
        let mut operands = operands.splitn(3, ' ');
        match (operands.next()?, operands.nth(1)?) {
            ("text", ty) | (ty, "text") => ty,
            _ => return None,
        }
    } else {
        let types = message.split_once(" is of type ")?.1;
        types.strip_suffix(" but expression is of type text")?
    };
    (ty != "text").then_some(ty)
}

fn explain(error: &PgDatabaseError, sql: &Sql, rendered: &str) -> String {
    let mut text = error.message().to_owned();
    if let Some(PgErrorPosition::Original(position)) = error.position() {
        let line = sql.line_at(rendered, position);
        if !line.contains(SORT) {
            text.push_str(&format!(", in `{line}`"));
        }
    }
    if let Some(hint) = error.hint() {
        text.push_str(&format!(". {hint}"));
    }
    // `could not determine data type of parameter $1`
    if error.code() == "42P18"
        && let Some(param) = error
            .message()
            .rsplit('$')
            .next()
            .and_then(|number| number.parse::<usize>().ok())
            .and_then(|number| sql.written(number))
    {
        text.push_str(&format!(". Add a cast to `{param}`, e.g. `{param}::text`"));
    }
    if !sql.params.is_empty()
        && let Some(ty) = instead_of_text(error.message())
    {
        text.truncate(text.trim_end_matches('.').len());
        text.push_str(&format!(
            ". Postgres takes a parameter for text if nothing next to it tells the type, for example in the `select` \
             of a subquery. There, write the type: `:name::{ty}`, or `p.name::{ty}` for a field of a list"
        ));
    }
    if error.message() == "subquery must return only one column" {
        text.push_str(
            ". For a list of rows, write out its columns instead of `*`. `array(select …) as name` has to be a \
             column of the result itself, and not inside another expression or a common table expression",
        );
    }
    text
}
