//! Adds crates and features to `Cargo.toml`, following how the project already declares them.

use std::path::Path;

use anyhow::{Context, Result};
use semver::{Op, Version, VersionReq};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};

use super::Failure;
use super::detect::{Package, Workspace};
use super::plan::Plan;
use super::registry::Dependency;

/// Fails with everything at once that the project's own entries make impossible, before anything is
/// planned. The flag says whether only the tests need the crate.
pub fn check<'a>(
    package: &Package,
    wanted: impl Iterator<Item = (&'a String, &'a Dependency, bool)>,
) -> Result<()> {
    let mut problems: Vec<_> = wanted
        .flat_map(|(name, wanted, dev)| {
            package.dependencies(name).flat_map(move |found| {
                let optional = (found.optional && !dev).then(|| {
                    format!(
                        "{name} is optional here, but the added code always needs it. \
                         Remove `optional = true` in Cargo.toml"
                    )
                });
                [conflict(name, &found.req, wanted), optional]
            })
        })
        .flatten()
        .collect();
    problems.sort();
    problems.dedup();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(unsupported(&problems.join("; ")))
    }
}

/// Returns what was added, or `None` when the project already has everything.
pub fn require(
    plan: &mut Plan,
    workspace: &Workspace,
    package: &Package,
    name: &str,
    wanted: &Dependency,
    dev: bool,
) -> Result<Option<String>> {
    let available: Vec<_> = package
        .dependencies(name)
        .filter(|found| match found.kind.as_deref() {
            None => !found.optional,
            Some(kind) => dev && kind == "dev",
        })
        .collect();
    let missing: Vec<&str> = wanted
        .features
        .iter()
        .map(String::as_str)
        .filter(|feature| {
            !available.iter().any(|found| {
                let has = |feature: &str| found.features.iter().any(|item| item == feature);
                // Some features bring others along.
                let implied = match *feature {
                    "rt" => has("full") || has("rt-multi-thread"),
                    _ => has("full"),
                };
                has(feature) || (name == "tokio" && implied)
            })
        })
        .collect();
    if !available.is_empty() && missing.is_empty() {
        return Ok(None);
    }

    let table = if dev {
        "dev-dependencies"
    } else {
        "dependencies"
    };
    let manifest = read_manifest(plan, &package.manifest_path)?;
    let mut entry = match declared(&manifest, table, name) {
        Some(entry) => entry,
        // A dev-dependency repeats where the crate comes from and adds only features.
        None => match declared(&manifest, "dependencies", name) {
            Some(mut entry) => {
                for key in ["features", "optional", "default-features"] {
                    entry.remove(key);
                }
                entry
            }
            None => new_entry(plan, workspace, name, wanted)?,
        },
    };
    add_features(&mut entry, &missing)?;

    // Again, because a new entry in `[workspace.dependencies]` may have changed this very file.
    let mut manifest = read_manifest(plan, &package.manifest_path)?;
    let item = manifest
        .entry(table)
        .or_insert_with(|| Item::Table(Table::new()));
    let table = item
        .as_table_like_mut()
        .with_context(|| format!("`{table}` in Cargo.toml must be a table"))?;
    put(table, name, entry);
    plan.write(package.manifest_path.clone(), manifest.to_string())?;

    Ok(Some(if missing.is_empty() {
        name.to_owned()
    } else {
        format!("{name} [{}]", missing.join(", "))
    }))
}

fn conflict(name: &str, required: &VersionReq, wanted: &Dependency) -> Option<String> {
    // `*`, git and path dependencies name no version to check.
    let lowest = (!required.comparators.is_empty()).then(|| lowest(required))?;
    (!wanted.supports.matches(&lowest)).then(|| {
        format!(
            "{name} is {required} here, the module needs {}",
            wanted.supports
        )
    })
}

/// The lowest version that a requirement allows, or 0.0.0 if it only names an upper limit.
fn lowest(required: &VersionReq) -> Version {
    let limits = required.comparators.iter().filter_map(|item| {
        let mut version =
            Version::new(item.major, item.minor.unwrap_or(0), item.patch.unwrap_or(0));
        version.pre = item.pre.clone();
        match (item.op, item.minor, item.patch) {
            (Op::Less | Op::LessEq, ..) => return None,
            // `>1` starts at 2.0.0, and `>1.2` at 1.3.0.
            (Op::Greater, None, _) => version.major += 1,
            (Op::Greater, _, None) => version.minor += 1,
            (Op::Greater, ..) if version.pre.is_empty() => version.patch += 1,
            _ => {}
        }
        Some(version)
    });
    limits.max().unwrap_or(Version::new(0, 0, 0))
}

fn unsupported(problems: &str) -> anyhow::Error {
    Failure::error(
        "UNSUPPORTED_VERSION",
        format!("{problems}. Nothing was changed"),
    )
}

/// Uses `[workspace.dependencies]` when the workspace has that table, and adds the crate there if
/// needed.
fn new_entry(
    plan: &mut Plan,
    workspace: &Workspace,
    name: &str,
    wanted: &Dependency,
) -> Result<InlineTable> {
    let mut entry = InlineTable::new();
    let path = workspace.workspace_root.join("Cargo.toml");
    let mut root = read_manifest(plan, &path)?;
    let shared = root
        .get_mut("workspace")
        .and_then(|item| item.get_mut("dependencies"))
        .and_then(Item::as_table_like_mut);
    let Some(shared) = shared else {
        entry.insert("version", wanted.version.as_str().into());
        return Ok(entry);
    };
    if let Some(item) = shared.get(name) {
        let problem = to_inline(item).and_then(|item| {
            let required = VersionReq::parse(item.get("version")?.as_str()?).ok()?;
            conflict(name, &required, wanted)
        });
        if let Some(problem) = problem {
            return Err(unsupported(&problem));
        }
    } else {
        shared.insert(name, value(wanted.version.as_str()));
        plan.write(path, root.to_string())?;
    }
    entry.insert("workspace", true.into());
    Ok(entry)
}

fn read_manifest(plan: &Plan, path: &Path) -> Result<DocumentMut> {
    plan.read(path)?
        .with_context(|| format!("{} does not exist", path.display()))?
        .parse()
        .with_context(|| format!("cannot read {}", path.display()))
}

fn declared(manifest: &DocumentMut, table: &str, name: &str) -> Option<InlineTable> {
    to_inline(manifest.get(table)?.as_table_like()?.get(name)?)
}

/// `"1"`, `{ version = "1" }` and `[dependencies.x]` all become the same shape.
fn to_inline(item: &Item) -> Option<InlineTable> {
    if let Some(version) = item.as_str() {
        let mut entry = InlineTable::new();
        entry.insert("version", version.into());
        return Some(entry);
    }
    item.clone().into_table().ok().map(Table::into_inline_table)
}

fn add_features(entry: &mut InlineTable, missing: &[&str]) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let features = entry
        .get_or_insert("features", Array::new())
        .as_array_mut()
        .context("`features` in Cargo.toml must be an array")?;
    // Something earlier in the same plan may have added some already.
    let present: Vec<String> = features
        .iter()
        .filter_map(|feature| feature.as_str().map(str::to_owned))
        .collect();
    features.extend(
        missing
            .iter()
            .copied()
            .filter(|feature| !present.iter().any(|item| item == feature)),
    );
    Ok(())
}

/// Keeps the position, comments and dotted style of an existing entry where possible.
fn put(table: &mut dyn TableLike, name: &str, mut entry: InlineTable) {
    entry.fmt();
    let only_version = (entry.len() == 1)
        .then(|| entry.get("version").cloned())
        .flatten();
    let new = Item::Value(only_version.unwrap_or(Value::InlineTable(entry)));
    let Some(item) = table.get_mut(name) else {
        table.insert(name, new);
        return;
    };
    if let (Some(old), Item::Value(mut new)) = (item.as_value(), new.clone()) {
        *new.decor_mut() = old.decor().clone();
        *item = Item::Value(new);
    } else {
        *item = new;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_everything_a_requirement_says() {
        let wanted = Dependency {
            version: "2.0.0-rc.3".into(),
            supports: VersionReq::parse(">=2.0.0-rc.3, <3").unwrap(),
            features: Vec::new(),
        };
        for (required, fits) in [
            ("2.0.0-rc.3", true),
            ("=2.0.0-rc.4", true),
            ("2", true),
            ("2.*", true),
            ("*", true),
            (">1", true),
            (">=2, <2.5", true),
            ("<2.5, >=2", true),
            ("1.3", false),
            ("<2", false),
            ("<=2.0", false),
            (">1.2", false),
            (">=1, <3", false),
            ("2.0.0-rc.2", false),
            ("3", false),
        ] {
            let conflict = conflict("salvo", &VersionReq::parse(required).unwrap(), &wanted);
            assert_eq!(conflict.is_none(), fits, "{required}");
        }
    }
}
