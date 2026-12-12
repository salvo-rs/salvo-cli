#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use crate::Project;
    use crate::templates::classic;
    use crate::templates::classic::selection::{DbLib, DbType, Selected};

    fn render_project(name: String, lang: &str, user_selected: Selected) -> String {
        let proj = Project {
            name,
            lang: lang.to_string(),
        };
        println!("Testing combination: {:?}", proj.name);
        let path_str = format!("target/{}", proj.name);
        fs::remove_dir_all(&path_str).unwrap_or(());
        let path = Path::new(&path_str);
        classic::create_files(path, user_selected, &proj)
            .unwrap_or_else(|e| panic!("project '{}' should render: {e}", proj.name));
        path_str
    }

    fn cleanup(path_str: &str) {
        fs::remove_dir_all(path_str).unwrap_or(());
    }

    #[test]
    fn generated_projects_have_independent_private_jwt_keys() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let mut keys = Vec::new();
        for name in ["jwt_first", "jwt_second"] {
            let path = render_project(
                name.to_owned(),
                "en",
                Selected::Sql {
                    db_type: DbType::Sqlite,
                    db_lib: DbLib::Sqlx,
                },
            );
            let private = fs::read_to_string(format!("{path}/.jwt.toml")).unwrap();
            let key = private
                .lines()
                .nth(1)
                .unwrap()
                .strip_prefix("secret = \"")
                .unwrap()
                .strip_suffix('"')
                .unwrap();
            keys.push(URL_SAFE_NO_PAD.decode(key).unwrap());
            let config = fs::read_to_string(format!("{path}/config.toml")).unwrap();
            assert!(!config.contains(key));
            let repo = git2::Repository::init(&path).unwrap();
            assert!(repo.status_should_ignore(Path::new(".jwt.toml")).unwrap());
            drop(repo);
            cleanup(&path);
        }
        assert!(keys.iter().all(|key| key.len() == 32));
        assert!(keys[0] != keys[1]);
    }

    #[test]
    fn project_language_controls_the_generated_readme() {
        for (lang, heading) in [
            ("en", "Introduction"),
            ("zh_CN", "介绍"),
            ("ja", "はじめに"),
        ] {
            let path = render_project(format!("locale_{lang}"), lang, Selected::Mongodb);
            let readme = fs::read_to_string(format!("{path}/README.md")).unwrap();
            assert!(
                readme.lines().any(|line| line == format!("# {heading}")),
                "{lang}"
            );
            cleanup(&path);
        }
    }

    #[test]
    fn render_every_menu_choice() {
        let mut outputs = std::collections::BTreeSet::new();
        for choice in Selected::all() {
            let (lib, db) = choice.names();
            assert!(outputs.insert((lib, db)));
            let path = render_project(format!("render_{lib}_{db}"), "en", choice);
            for file in ["Cargo.toml", "src/main.rs", ".jwt.toml", ".gitignore"] {
                assert!(Path::new(&path).join(file).is_file(), "{path}/{file}");
            }
            cleanup(&path);
        }
        assert_eq!(outputs.len(), 13);
    }

    #[test]
    fn check_projects_without_external_database() {
        for choice in Selected::all().filter(|choice| {
            matches!(
                choice,
                Selected::Mongodb
                    | Selected::Sql {
                        db_type: DbType::Sqlite,
                        ..
                    }
            )
        }) {
            let (db_lib, db_type) = choice.names();
            let path_str = render_project(format!("test_{db_type}_{db_lib}"), "zh", choice);

            let output = std::process::Command::new("cargo")
                .arg("test")
                .current_dir(&path_str)
                .output()
                .expect("failed to execute process");
            if !output.status.success() {
                eprintln!(
                    "Failed on combination: db_type={:?}, db_lib={:?}",
                    db_type, db_lib
                );
                eprintln!("{}", String::from_utf8_lossy(&output.stderr));
                panic!();
            }

            cleanup(&path_str);
        }
    }

    #[test]
    fn test_seaorm_templates_render_project_and_migration_docs_correctly() {
        let cases = [
            (DbType::Sqlite, "sqlx-sqlite"),
            (DbType::Mysql, "sqlx-mysql"),
            (DbType::Postgres, "sqlx-postgres"),
        ];

        for (db_type, driver_feature) in cases {
            let path_str = render_project(
                format!("test_{:?}_SeaOrm_docs", db_type),
                "en",
                Selected::Sql {
                    db_type,
                    db_lib: DbLib::SeaOrm,
                },
            );

            let root_readme = fs::read_to_string(format!("{path_str}/README.md"))
                .expect("root README should exist");
            assert!(
                !root_readme.contains("# Running Migrator CLI"),
                "SeaORM root README should use the base project instructions"
            );
            assert!(
                root_readme.contains("## seaorm_cli"),
                "SeaORM root README should include the base SeaORM setup guide"
            );

            let migration_readme = fs::read_to_string(format!("{path_str}/migration/README.md"))
                .expect("migration README should exist");
            assert!(
                migration_readme.contains("Run these commands from the `migration/` directory."),
                "SeaORM migration README should clarify where to run migration commands"
            );

            let migration_cargo = fs::read_to_string(format!("{path_str}/migration/Cargo.toml"))
                .expect("migration Cargo.toml should exist");
            assert!(
                migration_cargo.contains(driver_feature),
                "SeaORM migration crate should enable the correct driver feature for {db_type:?}"
            );

            cleanup(&path_str);
        }
    }

    #[test]
    fn initialization_instructions_match_the_database() {
        for db_lib in [DbLib::Sqlx, DbLib::SeaOrm, DbLib::Diesel, DbLib::Rbatis] {
            for db_type in [DbType::Sqlite, DbType::Postgres, DbType::Mysql] {
                let path = render_project(
                    format!("setup_{db_lib}_{db_type}"),
                    "en",
                    Selected::Sql { db_type, db_lib },
                );
                let readme = fs::read_to_string(format!("{path}/README.md")).unwrap();
                let sqlite_message = rust_i18n::t!("seleted_sqlite");
                assert_eq!(
                    readme.contains(sqlite_message.as_ref()),
                    db_type == DbType::Sqlite
                );
                cleanup(&path);
            }
        }
    }

    #[test]
    #[ignore = "requires sqlx-cli and a disposable MySQL database at SALVO_CLI_TEST_MYSQL_URL"]
    fn generated_mysql_project_migrates_and_compiles() {
        use std::process::Command;

        let url = std::env::var("SALVO_CLI_TEST_MYSQL_URL").unwrap();
        let path = render_project(
            "mysql_scaffold_contract".into(),
            "en",
            Selected::Sql {
                db_type: DbType::Mysql,
                db_lib: DbLib::Sqlx,
            },
        );
        for (program, args) in [
            ("sqlx", &["migrate", "run"][..]),
            ("cargo", &["check", "--all-targets"][..]),
        ] {
            let status = Command::new(program)
                .args(args)
                .current_dir(&path)
                .env("DATABASE_URL", &url)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "{program} failed on the generated MySQL project"
            );
        }
        cleanup(&path);
    }
}
