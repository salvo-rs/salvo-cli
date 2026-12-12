use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use liquid::model::Object;
use rust_i18n::t;

use crate::printer::{gray, warning};
use crate::{Project, git};

pub(crate) mod selection;
use selection::Selected;

#[derive(rust_embed::RustEmbed)]
#[folder = "./templates/classic"]
struct Template;

pub fn generate(proj: &Project) -> Result<()> {
    let config = selection::get_selected()?;
    publish_project(Path::new(&proj.name), |path| {
        create_files(path, config, proj)?;
        if let Err(error) = git::init_repository(path) {
            warning(t!("warning_init_git", error = error).replace(r"\n", "\n"));
        }
        Ok(())
    })
}

// Keep the staging directory on the destination filesystem. If rendering or
// publication fails, TempDir removes only files written by this invocation.
fn publish_project(destination: &Path, render: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".salvo-")
        .tempdir_in(parent)?;
    render(staging.path())?;
    publish_directory(staging.path(), destination)
        .with_context(|| format!("failed to publish project at {}", destination.display()))?;
    // The directory moved. Do not let cleanup act on a reused staging name.
    let _ = staging.into_path();
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn publish_directory(staging: &Path, destination: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, staging, CWD, destination, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
)))]
fn publish_directory(staging: &Path, destination: &Path) -> std::io::Result<()> {
    // A plain POSIX rename can replace an empty directory created by somebody
    // else. Reserve our own empty destination before replacing it in one move.
    fs::create_dir(destination)?;
    if let Err(error) = fs::rename(staging, destination) {
        let _ = fs::remove_dir(destination);
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
fn publish_directory(staging: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let from = wide(staging);
    let to = wide(destination);
    // SAFETY: both buffers are NUL-terminated and alive for the call.
    // MoveFileW refuses an existing destination, including an empty directory.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn create_files(project_path: &Path, selected: Selected, proj: &Project) -> Result<()> {
    let (db_lib, db_type) = selected.names();
    let [bind_1, bind_2, bind_3] = if db_type == "mysql" {
        ["?", "?", "?"]
    } else {
        ["$1", "$2", "$3"]
    };
    let mut data = liquid::object!({
        "project_name": proj.name,
        "db_type":db_type,
        "db_lib":db_lib,
        "bind_1": bind_1,
        "bind_2": bind_2,
        "bind_3": bind_3,
    });
    for key in [
        "main_log_message",
        "config_error_no_exits",
        "config_error_read",
        "config_error_parse",
        "config_error_read_failed",
        "username",
        "password",
        "incorrect_password",
        "login",
        "user",
        "add_user",
        "lang",
        "rbatis_website",
        "account",
        "you_wont_be_able_to_revert_this",
        "search_placeholder",
        "search",
        "previous_page",
        "page",
        "total_records",
        "page_size",
        "update",
        "delete",
        "next_page",
        "talk_to_me_lang",
        "salvo_cli_welcome",
        "user_list",
        "are_you_sure_you_want_to_delete",
        "page_not_found",
        "contact_support",
        "return_to_homepage",
        "yes",
        "cancel",
        "open_api_page",
        "login_page",
        "operation",
        "create_success_seaorm__mysql_or_pgsql_install_seaorm",
        "is_starting",
        "listen_on",
        "database_connection_failed",
        "user_does_not_exist",
        "rust_version_tip",
        "introduction_title",
        "introduction_content",
        "seleted_sqlite",
        "run_the_project",
        "run_the_tests",
        "sqlx_cli",
        "about_salvo",
        "about_salvo_text",
        "tip_title",
        "password_tip",
        "config_tip",
        "orm_title",
        "sqlx_website",
        "seaorm_website",
        "diesel_website",
        "mongodb_website",
        "mongodb_usage_import_user_data",
        "initialization",
        "onion_model_middleware",
        "skip_remaining_handlers",
        "pre_processing_middleware",
        "post_processing_middleware",
        "acme_support",
        "users_loading",
        "users_load_failed",
        "users_empty",
        "users_retry",
    ] {
        data.insert(
            key.into(),
            liquid::model::Value::scalar(t!(key).into_owned()),
        );
    }
    for key in [
        "create_success_mysql_or_pgsql_fist_use",
        "create_success_seaorm__mysql_or_pgsql_fist_use",
        "create_success_diesel__mysql_or_pgsql_fist_use",
        "initialization_sqlx_cli_not_sqlite",
        "initialization_seaorm_cli_not_sqlite",
        "initialization_diesel_cli_not_sqlite",
        "initialization_rbatis_cli_not_sqlite",
        "seaorm_cli_website",
        "diesel_cli_website",
        "rust_tip",
    ] {
        data.insert(
            key.into(),
            liquid::model::Value::scalar(t!(key).replace(r"\n", "\n")),
        );
    }

    let parser = liquid::ParserBuilder::with_stdlib().build()?;
    let driver = format!("{db_lib}/");
    for filename in Template::iter() {
        let relative = if let Some(relative) = filename.strip_prefix("_base/") {
            relative
        } else if filename.starts_with("_data/")
            && db_type == "sqlite"
            && filename.contains(db_lib)
            && filename.ends_with(".sqlite")
        {
            &filename[1..]
        } else if let Some(relative) = filename.strip_prefix(&driver) {
            relative
        } else {
            continue;
        };
        let file = Template::get(filename.as_ref()).context("missing template file")?;
        write_file(&parser, &file.data, &project_path.join(relative), &data)
            .with_context(|| format!("failed to generate {relative}"))?;
    }

    git::write_ignore_file(project_path)?;
    write_jwt_key(project_path)
}

fn write_jwt_key(project_path: &Path) -> Result<()> {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key)?;
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(project_path.join(".jwt.toml"))?;
    writeln!(file, "[jwt]\nsecret = \"{}\"", URL_SAFE_NO_PAD.encode(key))?;
    Ok(())
}

fn write_file(parser: &liquid::Parser, tmpl: &[u8], file_path: &Path, data: &Object) -> Result<()> {
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if file_path.extension() == Some(OsStr::new("liquid")) {
        let msg = t!("rendering_liquid_file").replace(r"\n", "\n") + &format!(" {:?}", file_path);
        gray(msg);
        let template = parser.parse(std::str::from_utf8(tmpl)?)?;
        let rendered = template.render(data)?;
        let mut target_file = File::create_new(file_path.with_extension(""))?;
        target_file.write_all(rendered.as_bytes())?;
    } else {
        let mut target_file = File::create_new(file_path)?;
        target_file.write_all(tmpl)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_render_leaves_no_partial_destination_and_can_be_retried() {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("demo");
        let result = publish_project(&dest, |stage| {
            fs::write(stage.join("partial"), "partial")?;
            anyhow::bail!("simulated failure")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
        publish_project(&dest, |stage| {
            fs::write(stage.join("complete"), "ready")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(dest.join("complete")).unwrap(), "ready");
    }

    #[test]
    fn publication_never_replaces_a_concurrent_destination() {
        for empty in [true, false] {
            let parent = tempfile::tempdir().unwrap();
            let dest = parent.path().join("demo");
            let result = publish_project(&dest, |stage| {
                fs::write(stage.join("ours"), "ours")?;
                fs::create_dir(&dest)?;
                if !empty {
                    fs::write(dest.join("theirs"), "theirs")?;
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
            assert!(!dest.join("ours").exists());
            if !empty {
                assert_eq!(fs::read_to_string(dest.join("theirs")).unwrap(), "theirs");
            }
        }
    }
}
