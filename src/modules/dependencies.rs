//! Adds crates and features to `Cargo.toml`, following how the project already declares them.

use std::path::Path;

use anyhow::{Context, Result};
use semver::{Version, VersionReq};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};

use super::Failure;
use super::detect::{Package, Workspace};
use super::plan::Plan;
use super::registry::Dependency;

/// Fails with every version conflict at once, before anything is planned.
pub fn check_versions<'a>(
    package: &Package,
    wanted: impl Iterator<Item = (&'a String, &'a Dependency)>,
) -> Result<()> {
    let mut problems: Vec<_> = wanted
        .flat_map(|(name, wanted)| {
            package
                .dependencies(name)
                .filter_map(move |found| conflict(name, &found.req, wanted))
        })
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
        .filter(|found| found.kind.is_none() || (dev && found.kind.as_deref() == Some("dev")))
        .collect();
    let missing: Vec<&str> = wanted
        .features
        .iter()
        .map(String::as_str)
        .filter(|feature| {
            !available.iter().any(|found| {
                let has = |feature: &str| found.features.iter().any(|item| item == feature);
                has(feature) || (name == "tokio" && has("full"))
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
    let mut manifest = read_manifest(plan, &package.manifest_path)?;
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
    let lowest = required.comparators.first()?;
    let mut version = Version::new(
        lowest.major,
        lowest.minor.unwrap_or(0),
        lowest.patch.unwrap_or(0),
    );
    version.pre = lowest.pre.clone();
    (!wanted.supports.matches(&version)).then(|| {
        format!(
            "{name} is {required} here, the module needs {}",
            wanted.supports
        )
    })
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
