use anyhow::Result;
use dialoguer::Select;
use dialoguer::console::Style;
use dialoguer::theme::ColorfulTheme;
use rust_i18n::t;
use strum::VariantArray;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Selected {
    Sql { db_lib: DbLib, db_type: DbType },
    Mongodb,
}

impl Selected {
    pub fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Sql { db_lib, db_type } => (db_lib.into(), db_type.into()),
            Self::Mongodb => ("mongodb", "mongodb"),
        }
    }

    #[cfg(test)]
    pub fn all() -> impl Iterator<Item = Self> {
        DbLib::VARIANTS
            .iter()
            .flat_map(|&db_lib| {
                DbType::VARIANTS
                    .iter()
                    .map(move |&db_type| Self::Sql { db_lib, db_type })
            })
            .chain([Self::Mongodb])
    }
}

pub fn get_selected() -> Result<Selected> {
    let theme = ColorfulTheme {
        defaults_style: Style::new().blue(),
        prompt_style: Style::new().green().bold(),
        active_item_style: Style::new().blue().bold(),
        values_style: Style::new().blue().dim(),
        ..ColorfulTheme::default()
    };
    let db_libs: Vec<_> = DbLib::VARIANTS
        .iter()
        .map(|&lib| match lib {
            DbLib::Sqlx => t!("db_lib_sqlx"),
            DbLib::SeaOrm => t!("db_lib_seaorm"),
            DbLib::Diesel => t!("db_lib_diesel"),
            DbLib::Rbatis => t!("db_lib_rbatis"),
        })
        .chain([t!("db_lib_mongodb")])
        .collect();
    let index = Select::with_theme(&theme)
        .with_prompt(t!("select_db_lib").replace(r"\n", "\n"))
        .default(0)
        .items(&db_libs)
        .interact()?;
    let Some(&db_lib) = DbLib::VARIANTS.get(index) else {
        return Ok(Selected::Mongodb);
    };

    let db_types: Vec<_> = DbType::VARIANTS
        .iter()
        .map(|&db| match db {
            DbType::Sqlite => t!("db_type_sqlite"),
            DbType::Postgres => t!("db_type_postgres"),
            DbType::Mysql => t!("db_type_mysql"),
        })
        .collect();
    let index = Select::with_theme(&theme)
        .with_prompt(t!("select_db_type").replace(r"\n", "\n"))
        .default(0)
        .items(&db_types)
        .interact()?;
    Ok(Selected::Sql {
        db_type: DbType::VARIANTS[index],
        db_lib,
    })
}

#[derive(Debug, PartialEq, Clone, Copy, VariantArray, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum DbType {
    Sqlite,
    Postgres,
    Mysql,
}

#[derive(Debug, PartialEq, Clone, Copy, VariantArray, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum DbLib {
    Sqlx,
    SeaOrm,
    Diesel,
    Rbatis,
}
