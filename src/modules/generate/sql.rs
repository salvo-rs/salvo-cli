//! Turns `:name` parameters into the `$1` that Postgres understands.

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub struct Sql {
    pub text: String,
    /// In the order of `$1`, `$2`, …
    pub params: Vec<Param>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    /// Written as `:name?` at least once.
    pub optional: bool,
}

impl Sql {
    pub fn parse(source: &str) -> Result<Self> {
        let source = source.trim().trim_end_matches(';').trim_end();
        let mut text = String::with_capacity(source.len());
        let mut params: Vec<Param> = Vec::new();
        let mut rest = source;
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
                ':' if rest[1..].starts_with(is_word_start) => {
                    let name = word(&rest[1..]);
                    rest = &rest[1 + name.len()..];
                    let optional = rest.starts_with('?');
                    rest = rest.strip_prefix('?').unwrap_or(rest);
                    let index = params.iter().position(|param| param.name == name);
                    let index = index.unwrap_or_else(|| {
                        params.push(Param {
                            name: name.to_owned(),
                            optional: false,
                        });
                        params.len() - 1
                    });
                    params[index].optional |= optional;
                    text.push_str(&format!("${}", index + 1));
                    continue;
                }
                _ => char.len_utf8(),
            };
            text.push_str(&rest[..length]);
            rest = &rest[length..];
        }
        Ok(Self { text, params })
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
    let tag = word(&text[1..]);
    let open = &text[..tag.len() + 2.min(text.len() - tag.len())];
    if !open.ends_with('$') || open.len() < 2 || tag.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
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
        ] {
            assert_eq!(parse(source), (source.to_owned(), vec![]), "{source}");
        }
        // The word before the quote is not the `e` of an escape string.
        assert_eq!(parse(r"select type'\' || :a").1.len(), 1);
    }

    #[test]
    fn rejects_numbered_parameters() {
        for source in ["select $1", "select $", "select 1 + $"] {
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
