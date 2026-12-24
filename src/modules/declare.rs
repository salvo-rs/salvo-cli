//! Adds `mod x;` to an existing Rust file without reformatting anything else in it.

use anyhow::{Context, Result};
use syn::spanned::Spanned;

/// Inserts `declaration` after the last `mod x;`, or before the first item when there is none.
pub fn insert(source: &str, declaration: &str) -> Result<String> {
    let file = syn::parse_file(source)?;
    let last_mod = file
        .items
        .iter()
        .rev()
        .find(|item| matches!(item, syn::Item::Mod(item) if item.content.is_none()));

    let mut lines: Vec<&str> = source.lines().collect();
    match (last_mod, file.items.first()) {
        (Some(item), _) => lines.insert(item.span().end().line, declaration),
        (None, Some(first)) => {
            let line = first.span().start().line - 1;
            lines.splice(line..line, [declaration, ""]);
        }
        (None, None) => lines.push(declaration),
    }
    let mut result = lines.join("\n");
    result.push('\n');
    syn::parse_file(&result).context("adding a mod declaration broke the file")?;
    Ok(result)
}

pub fn declares(source: &str, name: &str) -> Result<bool> {
    Ok(syn::parse_file(source)?
        .items
        .iter()
        .any(|item| matches!(item, syn::Item::Mod(item) if item.ident == name)))
}

/// Whether the module's code is right here, as in `mod x { … }`, so that no file belongs to it.
pub fn is_inline(source: &str, name: &str) -> Result<bool> {
    Ok(syn::parse_file(source)?.items.iter().any(
        |item| matches!(item, syn::Item::Mod(item) if item.ident == name && item.content.is_some()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_after_the_last_mod() {
        let source = "//! Docs.\n\nmod a;\n#[cfg(unix)]\nmod b;\n\nuse a::X;\n\nmod inline {}\n";
        assert_eq!(
            insert(source, "pub mod c;").unwrap(),
            "//! Docs.\n\nmod a;\n#[cfg(unix)]\nmod b;\npub mod c;\n\nuse a::X;\n\nmod inline {}\n"
        );
    }

    #[test]
    fn goes_before_the_first_item_and_its_attributes() {
        let source = "#![allow(\n    unused\n)]\n\n/// Entry.\n#[inline]\nfn main() {}\n";
        assert_eq!(
            insert(source, "mod c;").unwrap(),
            "#![allow(\n    unused\n)]\n\nmod c;\n\n/// Entry.\n#[inline]\nfn main() {}\n"
        );
    }

    #[test]
    fn handles_files_without_items() {
        assert_eq!(insert("", "mod c;").unwrap(), "mod c;\n");
        assert_eq!(
            insert("//! Docs.\n", "mod c;").unwrap(),
            "//! Docs.\nmod c;\n"
        );
    }
}
