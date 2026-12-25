//! Which Rust type stands for a Postgres type.

use std::collections::BTreeMap;

use serde::Deserialize;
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
    /// A struct that only exists for this query.
    Struct(Struct),
}

/// An object in a row, or one of a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Struct {
    pub name: String,
    pub fields: Vec<Field>,
    pub presence: Presence,
}

/// How to tell whether an object is there, after an outer join that may find no row for it.
#[derive(Debug, Clone, PartialEq)]
pub enum Presence {
    Always,
    /// If this field is not null, by its Rust name. Without the object it would be null, and never
    /// otherwise.
    Key(String),
    /// If one of these columns is not null.
    Any(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// The Rust name.
    pub name: String,
    /// What Postgres calls it. Empty for an object, which has columns inside, and for parameters.
    pub column: String,
    pub ty: RustType,
    pub optional: bool,
    /// Null and left out are two different things.
    pub clearable: bool,
    /// A private column, which is there for Rust code and not for clients.
    pub hidden: bool,
    /// What a request may have in it.
    pub limits: Limits,
}

/// How long a text or a list may be, or how big a number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub min: Option<Number>,
    pub max: Option<Number>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(untagged, expecting = "expected a number")]
pub enum Number {
    Integer(i64),
    Float(f64),
}

impl std::fmt::Display for Number {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(number) => number.fmt(f),
            Self::Float(number) => number.fmt(f),
        }
    }
}

impl Number {
    fn value(self) -> f64 {
        match self {
            #[allow(clippy::cast_precision_loss, reason = "only for comparisons")]
            Self::Integer(number) => number as f64,
            Self::Float(number) => number,
        }
    }

    /// As a Rust literal of this type. `None` if it has no such value.
    fn literal(self, ty: &RustType) -> Option<String> {
        let within = |min: i64, max: i64| match self {
            Self::Integer(number) if (min..=max).contains(&number) => Some(number.to_string()),
            _ => None,
        };
        match ty {
            RustType::I16 => within(i16::MIN.into(), i16::MAX.into()),
            RustType::I32 => within(i32::MIN.into(), i32::MAX.into()),
            RustType::I64 => within(i64::MIN, i64::MAX),
            RustType::F32 | RustType::F64 => Some(format!("{:?}", self.value())),
            RustType::Decimal => {
                let text = self.to_string();
                let scale = text.split_once('.').map_or(0, |(_, digits)| digits.len());
                let digits: i64 = text.replace('.', "").parse().ok()?;
                Some(format!("Decimal::new({digits}, {scale})"))
            }
            // How many characters or items.
            _ => within(0, u32::MAX.into()),
        }
    }
}

impl Limits {
    pub fn is_none(self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    /// Whether nothing above `max` is allowed.
    pub fn is_within(self, max: i64) -> bool {
        #[allow(clippy::cast_precision_loss, reason = "only for comparisons")]
        self.max.is_some_and(|limit| limit.value() <= max as f64)
    }

    /// Fails if a value of this type has no such limits.
    pub fn check(self, ty: &RustType) -> Result<(), String> {
        let is_number = match ty {
            RustType::I16 | RustType::I32 | RustType::I64 | RustType::F32 | RustType::F64 => true,
            RustType::Decimal => true,
            RustType::String | RustType::Vec(_) => false,
            _ => return Err("only texts, numbers and lists can have limits".into()),
        };
        for number in self.min.iter().chain(&self.max) {
            if number.literal(ty).is_none() {
                return Err(match ty {
                    _ if is_number => format!("{number} does not fit into its type"),
                    RustType::String => format!("{number} is not a number of characters"),
                    _ => format!("{number} is not a number of items"),
                });
            }
        }
        match (self.min, self.max) {
            (Some(min), Some(max)) if min.value() > max.value() => {
                Err(format!("no value is at least {min} and at most {max}"))
            }
            _ => Ok(()),
        }
    }

    /// `!(1..=5).contains(&value)` and the like. `None` if every value is fine.
    pub fn violated(self, value: &str, is_reference: bool, ty: &RustType) -> Option<String> {
        let literal = |number: Option<Number>| number.and_then(|number| number.literal(ty));
        let (min, max) = (literal(self.min), literal(self.max));
        match ty {
            RustType::String => {
                let min = min.filter(|min| min != "0").map(|min| match min.as_str() {
                    // Spaces alone say nothing.
                    "1" => format!("{value}.trim().is_empty()"),
                    _ => format!("{value}.trim().chars().count() < {min}"),
                });
                let max = max.map(|max| format!("{value}.chars().count() > {max}"));
                let parts: Vec<_> = min.into_iter().chain(max).collect();
                (!parts.is_empty()).then(|| parts.join(" || "))
            }
            RustType::Vec(_) => match (min.filter(|min| min != "0"), max) {
                (Some(min), Some(max)) => {
                    Some(format!("!({min}..={max}).contains(&{value}.len())"))
                }
                (Some(min), None) if min == "1" => Some(format!("{value}.is_empty()")),
                (Some(min), None) => Some(format!("{value}.len() < {min}")),
                (None, Some(max)) => Some(format!("{value}.len() > {max}")),
                (None, None) => None,
            },
            _ => {
                let (star, and) = if is_reference { ("*", "") } else { ("", "&") };
                match (min, max) {
                    (Some(min), Some(max)) => {
                        Some(format!("!({min}..={max}).contains({and}{value})"))
                    }
                    (Some(min), None) => Some(format!("{star}{value} < {min}")),
                    (None, Some(max)) => Some(format!("{star}{value} > {max}")),
                    (None, None) => None,
                }
            }
        }
    }

    /// For the client: `needs 1 to 200 characters`.
    pub fn describe(self, ty: &RustType) -> String {
        let range = match (self.min, self.max) {
            (Some(min), Some(max)) if min == max => min.to_string(),
            (Some(min), Some(max)) => format!("{min} to {max}"),
            (Some(min), None) => format!("at least {min}"),
            (None, Some(max)) => format!("at most {max}"),
            (None, None) => String::new(),
        };
        let unit = match ty {
            RustType::String => "character",
            RustType::Vec(_) => "item",
            _ if self.min.is_some() && self.max.is_some() && self.min != self.max => {
                return format!("must be from {range}");
            }
            _ => return format!("must be {range}"),
        };
        let last = self.max.or(self.min);
        let plural = if last == Some(Number::Integer(1)) {
            ""
        } else {
            "s"
        };
        format!("needs {range} {unit}{plural}")
    }

    /// The same for the API docs. A decimal is text there.
    pub fn documented(self, ty: &RustType) -> Vec<String> {
        let (min, max) = match ty {
            RustType::Decimal => return Vec::new(),
            RustType::String => ("min_length", "max_length"),
            RustType::Vec(_) => ("min_items", "max_items"),
            _ => ("minimum", "maximum"),
        };
        let part = |name: &str, number: Option<Number>| {
            let literal = number.and_then(|number| number.literal(ty))?;
            Some(format!("{name} = {literal}"))
        };
        part(min, self.min)
            .into_iter()
            .chain(part(max, self.max))
            .collect()
    }
}

impl Field {
    pub fn owned(&self) -> String {
        let ty = self.ty.owned(self.optional);
        if self.clearable {
            format!("Option<{ty}>")
        } else {
            ty
        }
    }

    /// The type without `Vec` around it, or those of an object.
    pub fn types(&self) -> Vec<&RustType> {
        let item = self.ty.item();
        match item {
            RustType::Struct(object) => object.fields.iter().flat_map(Self::types).collect(),
            _ => vec![item],
        }
    }
}

/// Also for a domain over an array.
pub fn is_array(info: &PgTypeInfo) -> bool {
    match info.kind() {
        PgTypeKind::Array(_) => true,
        PgTypeKind::Domain(base) => is_array(base),
        _ => false,
    }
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
        !matches!(
            self,
            Self::String | Self::Bytes | Self::Json | Self::Vec(_) | Self::Struct(_)
        )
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
            Self::Enum(name) | Self::Struct(Struct { name, .. }) => name,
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

    /// The fields of an object, or of those in a list.
    pub fn fields(&self) -> &[Field] {
        match self.item() {
            Self::Struct(object) => &object.fields,
            _ => &[],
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

/// `None` when not even `r#` makes it a name.
pub fn rust_name(name: &str) -> Option<String> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    [name.to_owned(), format!("r#{name}")]
        .into_iter()
        .find(|name| syn::parse_str::<syn::Ident>(name).is_ok())
}

/// The struct for one of `comments` is a `Comment`.
pub fn singular(name: &str) -> String {
    let lower = name.to_lowercase();
    let cut = |length: usize| pascal_case(&name[..name.len() - length]);
    let ends = |endings: &[&str]| endings.iter().any(|ending| lower.ends_with(ending));
    if !name.is_ascii() || lower.len() < 3 {
        pascal_case(name) + "Item"
    } else if ends(&["ies"]) && lower.len() > 4 {
        cut(3) + "y"
    } else if ends(&["xes", "ches", "shes", "sses"]) {
        cut(2)
    } else if ends(&["s"]) && !ends(&["ss", "us", "is"]) {
        cut(1)
    } else {
        pascal_case(name) + "Item"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_say_what_is_wrong() {
        let limits = |min: Option<i64>, max: Option<i64>| Limits {
            min: min.map(Number::Integer),
            max: max.map(Number::Integer),
        };
        let list = RustType::Vec(Box::new(RustType::String));
        for (limits, ty, condition, problem) in [
            (
                limits(Some(1), Some(9)),
                &RustType::String,
                "v.trim().is_empty() || v.chars().count() > 9",
                "needs 1 to 9 characters",
            ),
            (
                limits(Some(2), None),
                &RustType::String,
                "v.trim().chars().count() < 2",
                "needs at least 2 characters",
            ),
            (
                limits(None, Some(1)),
                &RustType::String,
                "v.chars().count() > 1",
                "needs at most 1 character",
            ),
            (
                limits(Some(1), Some(9)),
                &list,
                "!(1..=9).contains(&v.len())",
                "needs 1 to 9 items",
            ),
            (
                limits(Some(1), None),
                &list,
                "v.is_empty()",
                "needs at least 1 item",
            ),
            (
                limits(Some(3), Some(3)),
                &list,
                "!(3..=3).contains(&v.len())",
                "needs 3 items",
            ),
            (
                limits(Some(1), Some(5)),
                &RustType::I32,
                "!(1..=5).contains(&v)",
                "must be from 1 to 5",
            ),
            (
                limits(None, Some(-5)),
                &RustType::I64,
                "v > -5",
                "must be at most -5",
            ),
            (
                limits(Some(5), None),
                &RustType::Decimal,
                "v < Decimal::new(5, 0)",
                "must be at least 5",
            ),
            (
                limits(Some(5), None),
                &RustType::F64,
                "v < 5.0",
                "must be at least 5",
            ),
        ] {
            assert_eq!(limits.check(ty), Ok(()));
            assert_eq!(limits.violated("v", false, ty).as_deref(), Some(condition));
            assert_eq!(limits.describe(ty), problem);
        }
        // At least nothing is no limit.
        for ty in [&RustType::String, &list] {
            assert_eq!(limits(Some(0), None).violated("v", false, ty), None);
        }
        let price = Limits {
            min: Some(Number::Float(-0.05)),
            max: None,
        };
        let condition = price.violated("v", true, &RustType::Decimal);
        assert_eq!(condition.as_deref(), Some("*v < Decimal::new(-5, 2)"));
        assert!(price.check(&RustType::I32).is_err());
        assert!(limits(Some(1), None).check(&RustType::Uuid).is_err());
    }

    #[test]
    fn a_list_has_items() {
        for (list, item) in [
            ("comments", "Comment"),
            ("order_lines", "OrderLine"),
            ("categories", "Category"),
            ("boxes", "Box"),
            ("addresses", "Address"),
            ("images", "Image"),
            ("news", "New"),
            ("status", "StatusItem"),
            ("access", "AccessItem"),
            ("children", "ChildrenItem"),
            ("ties", "Tie"),
            ("xs", "XsItem"),
            ("s", "SItem"),
        ] {
            assert_eq!(singular(list), item, "{list}");
        }
    }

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
