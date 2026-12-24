//! Asks Postgres for the types of a query. The query is prepared but never executed.

use std::collections::BTreeSet;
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

        let not_null = self.not_null(&statement).await?;
        Ok(Ok(Description {
            params: match statement.parameters() {
                Some(Either::Left(params)) => params.to_vec(),
                _ => Vec::new(),
            },
            columns: statement
                .columns()
                .iter()
                .map(|column| ResultColumn {
                    name: column.name().to_owned(),
                    info: column.type_info().clone(),
                    not_null: column
                        .relation_id()
                        .zip(column.relation_attribute_no())
                        .is_some_and(|(table, number)| not_null.contains(&(table.0, number))),
                })
                .collect(),
        }))
    }

    async fn not_null(&mut self, statement: &PgStatement) -> Result<BTreeSet<(u32, i16)>> {
        let tables: Vec<Oid> = statement
            .columns()
            .iter()
            .filter_map(|column| column.relation_id())
            .collect();
        if tables.is_empty() {
            return Ok(BTreeSet::new());
        }
        let rows: Vec<(Oid, i16)> = sqlx::query_as(
            "select attrelid, attnum from pg_catalog.pg_attribute \
             where attnotnull and attrelid = any($1)",
        )
        .bind(tables)
        .fetch_all(&mut self.connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(table, number)| (table.0, number))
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
            .and_then(|number| sql.params.get(number.checked_sub(1)?))
    {
        text.push_str(&format!(
            ". Add a cast to `:{0}`, e.g. `:{0}::text`",
            param.name
        ));
    }
    text
}
