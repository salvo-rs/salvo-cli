//! Asks Postgres for the types of a query. The query is prepared but never executed.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgConnection, PgDatabaseError, PgErrorPosition, PgStatement, PgTypeInfo};
use sqlx::{AssertSqlSafe, Column, Connection, Either, Executor, SqlSafeStr, Statement};

use super::super::Failure;
use super::sql::Sql;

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
    pub columns: Vec<String>,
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

    /// The outer error means that the database is gone, the inner one that the query is wrong.
    pub async fn describe(&mut self, sql: &Sql) -> Result<Result<Description, String>> {
        let text = AssertSqlSafe(sql.text.as_str()).into_sql_str();
        let statement: PgStatement = match (&mut self.connection).prepare(text).await {
            Ok(statement) => statement,
            Err(error) => {
                let Some(error) = error
                    .as_database_error()
                    .and_then(|error| error.try_downcast_ref::<PgDatabaseError>())
                else {
                    return Err(error.into());
                };
                return Ok(Err(explain(error, sql)));
            }
        };

        let origins = self.origins(&statement).await?;
        Ok(Ok(Description {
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
        }))
    }

    /// Every column of the tables that the result comes from, and whether it is `not null`.
    async fn origins(
        &mut self,
        statement: &PgStatement,
    ) -> Result<BTreeMap<(u32, i16), (TableColumn, bool)>> {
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

    /// All tables and views, apart from those of Postgres itself.
    pub async fn tables(&mut self) -> Result<Vec<Table>> {
        let rows: Vec<(String, String, bool, Vec<String>)> = sqlx::query_as(
            "select nspname::text, relname::text, pg_catalog.pg_table_is_visible(c.oid), \
             array_agg(attname::text order by attnum) \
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
            .map(|(schema, name, is_visible, columns)| Table {
                schema,
                name,
                is_visible,
                columns,
            })
            .collect())
    }
}

fn explain(error: &PgDatabaseError, sql: &Sql) -> String {
    let mut text = error.message().to_owned();
    if let Some(PgErrorPosition::Original(position)) = error.position() {
        text.push_str(&format!(", in `{}`", sql.line_at(position)));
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
            .and_then(|number| sql.param(number))
    {
        text.push_str(&format!(
            ". Add a cast to `:{0}`, e.g. `:{0}::text`",
            param.name
        ));
    }
    text
}
