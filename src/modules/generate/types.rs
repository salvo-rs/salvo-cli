//! Which Rust type stands for a Postgres type.

use std::collections::BTreeMap;

use sqlx::TypeInfo;
use sqlx::postgres::{PgTypeInfo, PgTypeKind};

#[derive(Debug, Clone, PartialEq)]
pub enum RustType {
    Bool,
    I16,
    I32,
    I64,
    F32,
    F64,
    String,
    Bytes,
    Uuid,
    Json,
    DateTime,
    NaiveDateTime,
    NaiveDate,
    NaiveTime,
    Decimal,
    /// A type generated from `create type … as enum`.
    Enum(String),
    Vec(Box<Self>),
}

/// By the name of the Rust type.
pub type Enums = BTreeMap<String, Enum>;

#[derive(Debug, PartialEq)]
pub struct Enum {
    /// As Postgres writes it, with the schema where that is needed.
    pub name: String,
    pub labels: Vec<String>,
}

impl RustType {
    /// Collects the enums it finds. `None` when there is no matching Rust type.
    pub fn new(info: &PgTypeInfo, enums: &mut Enums) -> Option<Self> {
        match info.kind() {
            PgTypeKind::Enum(labels) => {
                let last = info.name().rsplit('.').next().unwrap_or_default();
                let name = pascal_case(last);
                let new = Enum {
                    name: info.name().to_owned(),
                    labels: labels.to_vec(),
                };
                let known = enums.entry(name.clone()).or_insert_with(|| Enum {
                    name: new.name.clone(),
                    labels: new.labels.clone(),
                });
                return (*known == new).then_some(Self::Enum(name));
            }
            PgTypeKind::Array(item) => {
                return Self::new(item, enums)
                    .filter(|item| !matches!(item, Self::Vec(_)))
                    .map(|item| Self::Vec(Box::new(item)));
            }
            PgTypeKind::Domain(base) => return Self::new(base, enums),
            PgTypeKind::Simple => {}
            _ => return None,
        }
        Some(match info.name().to_ascii_uppercase().as_str() {
            "BOOL" => Self::Bool,
            "INT2" => Self::I16,
            "INT4" => Self::I32,
            "INT8" => Self::I64,
            "FLOAT4" => Self::F32,
            "FLOAT8" => Self::F64,
            "TEXT" | "VARCHAR" | "CHAR" | "NAME" | "CITEXT" => Self::String,
            "BYTEA" => Self::Bytes,
            "UUID" => Self::Uuid,
            "JSON" | "JSONB" => Self::Json,
            "TIMESTAMPTZ" => Self::DateTime,
            "TIMESTAMP" => Self::NaiveDateTime,
            "DATE" => Self::NaiveDate,
            "TIME" => Self::NaiveTime,
            "NUMERIC" => Self::Decimal,
            _ => return None,
        })
    }

    pub fn is_copy(&self) -> bool {
        !matches!(self, Self::String | Self::Bytes | Self::Json | Self::Vec(_))
    }

    pub fn owned(&self, optional: bool) -> String {
        let name = match self {
            Self::Bool => "bool",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::String => "String",
            Self::Bytes => "Vec<u8>",
            Self::Uuid => "Uuid",
            Self::Json => "Value",
            Self::DateTime => "DateTime<Utc>",
            Self::NaiveDateTime => "NaiveDateTime",
            Self::NaiveDate => "NaiveDate",
            Self::NaiveTime => "NaiveTime",
            Self::Decimal => "Decimal",
            Self::Enum(name) => name,
            Self::Vec(item) => &format!("Vec<{}>", item.owned(false)),
        };
        wrap(name, optional)
    }

    /// The type to show in the API docs, when Salvo does not know this one.
    pub fn documented(&self, optional: bool) -> Option<String> {
        (*self.item() == Self::NaiveTime)
            .then(|| self.owned(optional).replace("NaiveTime", "String"))
    }

    /// As a function argument.
    pub fn borrowed(&self, optional: bool) -> String {
        let name = match self {
            Self::String => "&str".to_owned(),
            Self::Bytes => "&[u8]".to_owned(),
            Self::Vec(item) => format!("&[{}]", item.owned(false)),
            Self::Json => "&Value".to_owned(),
            _ => self.owned(false),
        };
        wrap(&name, optional)
    }

    /// Passes a field to an argument of the borrowed type.
    pub fn borrow(&self, field: &str, optional: bool) -> String {
        match self {
            _ if self.is_copy() => field.to_owned(),
            Self::Json if optional => format!("{field}.as_ref()"),
            _ if optional => format!("{field}.as_deref()"),
            _ => format!("&{field}"),
        }
    }

    /// The type itself, or that of the items.
    pub fn item(&self) -> &Self {
        match self {
            Self::Vec(item) => item,
            _ => self,
        }
    }
}

fn wrap(name: &str, optional: bool) -> String {
    if optional {
        format!("Option<{name}>")
    } else {
        name.to_owned()
    }
}

/// `user_role`, `userRole`, `USER_ROLE` and `user-role` all become `UserRole`.
pub fn pascal_case(name: &str) -> String {
    let shouting = !name.contains(|c: char| c.is_lowercase());
    name.split(|c: char| !c.is_alphanumeric())
        .flat_map(|word| {
            let (first, rest) = word
                .char_indices()
                .nth(1)
                .map_or((word, ""), |(at, _)| word.split_at(at));
            let rest = if shouting {
                rest.to_lowercase()
            } else {
                rest.to_owned()
            };
            [first.to_uppercase(), rest]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_rust_conventions() {
        for name in [
            "user_role",
            "userRole",
            "USER_ROLE",
            "user-role",
            "\"user role\"",
        ] {
            assert_eq!(pascal_case(name), "UserRole", "{name}");
        }
        assert_eq!(pascal_case("in progress"), "InProgress");
        assert_eq!(pascal_case("OK"), "Ok");
    }

    #[test]
    fn arguments_borrow_only_what_is_worth_it() {
        let ids = RustType::Vec(Box::new(RustType::Uuid));
        assert_eq!(ids.owned(true), "Option<Vec<Uuid>>");
        assert_eq!(ids.borrowed(true), "Option<&[Uuid]>");
        assert_eq!(ids.borrow("body.ids", true), "body.ids.as_deref()");
        assert_eq!(RustType::Uuid.borrowed(false), "Uuid");
        assert_eq!(RustType::Uuid.borrow("body.id", false), "body.id");
        assert_eq!(RustType::String.borrow("body.name", false), "&body.name");
    }
}
