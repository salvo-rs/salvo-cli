//! Turns `:name` parameters into the `$1` that Postgres understands.

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub struct Sql {
    pub text: String,
    pub params: Vec<Param>,
    /// What `$1`, `$2`, … stand for.
    pub placeholders: Vec<Placeholder>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placeholder {
    /// The value of the parameter with this index.
    Value(usize),
    /// `:name.sent`: whether there is a value, and be it null.
    Sent(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    /// Written as `:name?` at least once.
    pub optional: bool,
    /// The SQL has `:name.sent`, so null and left out are two different things.
    pub clearable: bool,
}

impl Sql {
    pub fn parse(source: &str) -> Result<Self> {
        let source = source.trim().trim_end_matches(';').trim_end();
        let mut text = String::with_capacity(source.len());
        let mut params: Vec<Param> = Vec::new();
        let mut placeholders: Vec<Placeholder> = Vec::new();
        let mut rest = source;
        // The brackets that are open, because `a[1:b]` is a slice and has no parameter.
        let mut open = Vec::new();
        while let Some(char) = rest.chars().next() {
            let after_word = text.ends_with(is_word);
            let length = match char {
                '\'' => {
                    let escapes =
                        text.ends_with(['e', 'E']) && !text[..text.len() - 1].ends_with(is_word);
                    quoted(rest, '\'', escapes)
                }
                '"' => quoted(rest, '"', false),
                '-' if rest.starts_with("--") => rest.find('\n').unwrap_or(rest.len()),
                '/' if rest.starts_with("/*") => comment(rest),
                '$' if !after_word => match dollar_quoted(rest) {
                    Some(length) => length,
                    None => bail!("use `:name` for parameters instead of `$1`"),
                },
                ':' if rest.starts_with("::") => 2,
                ':' if rest[1..].starts_with(is_word_start)
                    && !(open.last() == Some(&'[') && ends_with_operand(&text)) =>
                {
                    let name = word(&rest[1..]);
                    rest = &rest[1 + name.len()..];
                    let optional = rest.starts_with('?');
                    rest = rest.strip_prefix('?').unwrap_or(rest);
                    let after = rest.strip_prefix(".sent");
                    let after = after.filter(|after| !after.starts_with(is_word));
                    rest = after.unwrap_or(rest);
                    let index = params.iter().position(|param| param.name == name);
                    let index = index.unwrap_or_else(|| {
                        params.push(Param {
                            name: name.to_owned(),
                            optional: false,
                            clearable: false,
                        });
                        params.len() - 1
                    });
                    params[index].optional |= optional || after.is_some();
                    params[index].clearable |= after.is_some();
                    let new = match after {
                        Some(_) => Placeholder::Sent(index),
                        None => Placeholder::Value(index),
                    };
                    let known = placeholders.iter().position(|old| *old == new);
                    let number = known.unwrap_or_else(|| {
                        placeholders.push(new);
                        placeholders.len() - 1
                    });
                    text.push_str(&format!("${}", number + 1));
                    if after.is_some() {
                        text.push_str("::bool");
                    }
                    continue;
                }
                _ => {
                    match char {
                        '[' | '(' => open.push(char),
                        ']' | ')' => {
                            open.pop();
                        }
                        _ => {}
                    }
                    char.len_utf8()
                }
            };
            text.push_str(&rest[..length]);
            rest = &rest[length..];
        }
        for (index, param) in params.iter().enumerate() {
            if !placeholders.contains(&Placeholder::Value(index)) {
                bail!(
                    "`:{0}.sent` also needs `:{0}`, the value itself",
                    param.name
                );
            }
        }
        Ok(Self {
            text,
            params,
            placeholders,
        })
    }

    /// The parameter that `$1`, `$2`, … got its value from.
    pub fn param(&self, number: usize) -> Option<&Param> {
        let (Placeholder::Value(index) | Placeholder::Sent(index)) =
            self.placeholders.get(number.checked_sub(1)?)?;
        self.params.get(*index)
    }

    /// The line that contains a 1-based character position, as Postgres reports it.
    pub fn line_at(&self, position: usize) -> &str {
        let offset = self
            .text
            .char_indices()
            .nth(position.saturating_sub(1))
            .map_or(self.text.len(), |(offset, _)| offset);
        let start = self.text[..offset].rfind('\n').map_or(0, |at| at + 1);
        self.text[start..].lines().next().unwrap_or("").trim()
    }
}

/// Whether the text ends with a value, so that a colon after it separates the bounds of a slice.
fn ends_with_operand(text: &str) -> bool {
    let text = text.trim_end();
    let start = text.trim_end_matches(is_word).len();
    let word = &text[start..];
    if word.is_empty() {
        return text.ends_with([')', ']', '\'', '"']);
    }
    ![
        "all", "and", "any", "between", "case", "else", "from", "ilike", "in", "is", "like", "not",
        "or", "select", "some", "then", "when", "where",
    ]
    .iter()
    .any(|keyword| word.eq_ignore_ascii_case(keyword))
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

    fn parse(source: &str) -> (String, Vec<(String, bool)>) {
        let sql = Sql::parse(source).unwrap();
        let params = sql.params.into_iter();
        (
            sql.text,
            params.map(|param| (param.name, param.optional)).collect(),
        )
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
            sql.text,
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
        assert_eq!(sql.param(2).unwrap().name, "b");
        assert_eq!(sql.param(4), None);
        assert!(Sql::parse("select :a.sent").is_err());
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
        let sql = Sql::parse("select 'é',\n  title\nfrom users").unwrap();
        assert_eq!(sql.line_at(15), "title");
        assert_eq!(sql.line_at(1), "select 'é',");
        assert_eq!(sql.line_at(999), "from users");
    }
}
