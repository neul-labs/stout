//! Tests for stout-index

use crate::cask::CaskInfo;
use crate::db::Database;
use crate::error::Error;
use crate::formula::{DependencyType, FormulaInfo};
use crate::ruby_cask::parse_ruby_cask;
use crate::ruby_formula::parse_ruby_formula;
use tempfile::tempdir;

/// Build a minimal [`FormulaInfo`] for tests.
fn formula(name: &str, desc: Option<&str>) -> FormulaInfo {
    FormulaInfo {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        revision: 0,
        version_scheme: 0,
        desc: desc.map(|d| d.to_string()),
        homepage: None,
        license: None,
        tap: "homebrew/core".to_string(),
        deprecated: false,
        disabled: false,
        has_bottle: true,
        json_hash: None,
    }
}

#[test]
fn test_database_creation() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let db = Database::open(&db_path).unwrap();

    assert!(!db.is_initialized().unwrap());
    assert_eq!(db.formula_count().unwrap(), 0);
}

#[test]
fn test_database_formula_operations() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    // Insert a formula
    {
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&FormulaInfo {
            name: "wget".to_string(),
            version: "1.24.5".to_string(),
            revision: 0,
            version_scheme: 2,
            desc: Some("Internet file retriever".to_string()),
            homepage: Some("https://www.gnu.org/software/wget/".to_string()),
            license: Some("GPL-3.0-or-later".to_string()),
            tap: "homebrew/core".to_string(),
            deprecated: false,
            disabled: false,
            has_bottle: true,
            json_hash: Some("abc123".to_string()),
        })
        .unwrap();

        tx.insert_dependency("wget", "openssl@3", DependencyType::Runtime)
            .unwrap();
        tx.insert_dependency("wget", "pkg-config", DependencyType::Build)
            .unwrap();
        tx.insert_bottle("wget", "arm64_sonoma").unwrap();
        tx.insert_bottle("wget", "x86_64_linux").unwrap();
        tx.set_meta("version", "2024.01.01").unwrap();
        tx.commit().unwrap();
    }

    // Verify formula was inserted
    let formula = db.get_formula("wget").unwrap().unwrap();
    assert_eq!(formula.name, "wget");
    assert_eq!(formula.version, "1.24.5");
    assert_eq!(formula.version_scheme, 2);
    assert_eq!(formula.desc, Some("Internet file retriever".to_string()));

    // Verify version is set
    assert_eq!(db.version().unwrap(), Some("2024.01.01".to_string()));
    assert!(db.is_initialized().unwrap());

    // Verify dependencies
    let deps = db.get_dependencies("wget").unwrap();
    assert_eq!(deps.len(), 2);
    assert!(deps
        .iter()
        .any(|d| d.name == "openssl@3" && d.dep_type == DependencyType::Runtime));
    assert!(deps
        .iter()
        .any(|d| d.name == "pkg-config" && d.dep_type == DependencyType::Build));

    // Verify bottles
    let platforms = db.get_platforms("wget").unwrap();
    assert!(platforms.contains(&"arm64_sonoma".to_string()));
    assert!(platforms.contains(&"x86_64_linux".to_string()));
}

#[test]
fn test_database_search() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    // Insert test formulas
    {
        let tx = db.transaction().unwrap();

        for (name, desc) in [
            ("jq", "Command-line JSON processor"),
            ("jless", "Command-line JSON viewer"),
            ("gojq", "Pure Go implementation of jq"),
            ("wget", "Internet file retriever"),
        ] {
            tx.upsert_formula(&FormulaInfo {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: Some(desc.to_string()),
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
        }

        tx.set_meta("version", "test").unwrap();
        tx.commit().unwrap();
    }

    // Search for JSON-related
    let results = db.search("json", 10).unwrap();
    assert!(!results.is_empty());
    assert!(results
        .iter()
        .any(|f| f.name == "jq" || f.name == "jless" || f.name == "gojq"));

    // Search for specific name
    let results = db.search("wget", 10).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "wget");
}

#[test]
fn test_database_find_similar() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    {
        let tx = db.transaction().unwrap();

        for name in ["node", "neotest", "nextest", "wget", "curl"] {
            tx.upsert_formula(&FormulaInfo {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: None,
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
        }

        tx.commit().unwrap();
    }

    // Find similar to "nod" (should suggest "node")
    let suggestions = db.find_similar("nod", 5).unwrap();
    assert!(suggestions.contains(&"node".to_string()));

    // Find similar to "neo" (should suggest "neotest")
    let suggestions = db.find_similar("neo", 5).unwrap();
    assert!(suggestions.contains(&"neotest".to_string()));
}

#[test]
fn test_database_list_formulas() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    {
        let tx = db.transaction().unwrap();

        for name in ["aaa", "bbb", "ccc", "ddd", "eee"] {
            tx.upsert_formula(&FormulaInfo {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: None,
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
        }

        tx.commit().unwrap();
    }

    // List all
    let all = db.list_formulas(0, 100).unwrap();
    assert_eq!(all.len(), 5);

    // List with pagination
    let page1 = db.list_formulas(0, 2).unwrap();
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].name, "aaa");
    assert_eq!(page1[1].name, "bbb");

    let page2 = db.list_formulas(2, 2).unwrap();
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].name, "ccc");
    assert_eq!(page2[1].name, "ddd");
}

#[test]
fn test_query_interface() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    {
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&FormulaInfo {
            name: "wget".to_string(),
            version: "1.24.5".to_string(),
            revision: 0,
            version_scheme: 2,
            desc: Some("Internet file retriever".to_string()),
            homepage: None,
            license: None,
            tap: "homebrew/core".to_string(),
            deprecated: false,
            disabled: false,
            has_bottle: true,
            json_hash: None,
        })
        .unwrap();
        tx.set_meta("version", "test").unwrap();
        tx.commit().unwrap();
    }

    // Test get
    let formula = db.get_formula("wget").unwrap().unwrap();
    assert_eq!(formula.name, "wget");

    let found = db.get_formula("wget").unwrap();
    assert!(found.is_some());

    let not_found = db.get_formula("nonexistent").unwrap();
    assert!(not_found.is_none());

    // Test count
    assert_eq!(db.formula_count().unwrap(), 1);
}

#[test]
fn test_formula_info_serialization() {
    let info = FormulaInfo {
        name: "wget".to_string(),
        version: "1.24.5".to_string(),
        revision: 1,
        version_scheme: 3,
        desc: Some("Test description".to_string()),
        homepage: Some("https://example.com".to_string()),
        license: Some("MIT".to_string()),
        tap: "homebrew/core".to_string(),
        deprecated: false,
        disabled: false,
        has_bottle: true,
        json_hash: Some("abc123".to_string()),
    };

    let json = serde_json::to_string(&info).unwrap();
    let parsed: FormulaInfo = serde_json::from_str(&json).unwrap();

    assert_eq!(parsed.name, info.name);
    assert_eq!(parsed.version, info.version);
    assert_eq!(parsed.revision, info.revision);
    assert_eq!(parsed.version_scheme, 3);
}

#[test]
fn test_get_dependents() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("test.db");
    let mut db = Database::open(&db_path).unwrap();

    // Insert formulas and dependencies: curl -> openssl@3, wget -> openssl@3 (runtime), wget -> pkg-config (build)
    {
        let tx = db.transaction().unwrap();
        for name in ["openssl@3", "wget", "curl", "pkg-config"] {
            tx.upsert_formula(&FormulaInfo {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                revision: 0,
                version_scheme: 0,
                desc: None,
                homepage: None,
                license: None,
                tap: "homebrew/core".to_string(),
                deprecated: false,
                disabled: false,
                has_bottle: true,
                json_hash: None,
            })
            .unwrap();
        }
        tx.insert_dependency("wget", "openssl@3", DependencyType::Runtime)
            .unwrap();
        tx.insert_dependency("wget", "pkg-config", DependencyType::Build)
            .unwrap();
        tx.insert_dependency("curl", "openssl@3", DependencyType::Runtime)
            .unwrap();
        tx.insert_dependency("curl", "pkg-config", DependencyType::Optional)
            .unwrap();
        tx.commit().unwrap();
    }

    // Test: who depends on openssl@3? (wget runtime, curl runtime)
    let dependents = db.get_dependents("openssl@3", &[]).unwrap();
    assert_eq!(dependents.len(), 2);
    assert!(dependents
        .iter()
        .any(|d| d.formula == "wget" && d.dep_type == DependencyType::Runtime));
    assert!(dependents
        .iter()
        .any(|d| d.formula == "curl" && d.dep_type == DependencyType::Runtime));

    // Test: filter by dep_type = Runtime only
    let runtime_only = db
        .get_dependents("openssl@3", &[DependencyType::Runtime])
        .unwrap();
    assert_eq!(runtime_only.len(), 2);

    // Test: filter by dep_type = Build (no build deps on openssl@3)
    let build_only = db
        .get_dependents("openssl@3", &[DependencyType::Build])
        .unwrap();
    assert_eq!(build_only.len(), 0);

    // Test: who depends on pkg-config? (wget build, curl optional)
    let pkg_config_deps = db.get_dependents("pkg-config", &[]).unwrap();
    assert_eq!(pkg_config_deps.len(), 2);

    // Test: filter pkg-config dependents by Build type only
    let pkg_config_build = db
        .get_dependents("pkg-config", &[DependencyType::Build])
        .unwrap();
    assert_eq!(pkg_config_build.len(), 1);
    assert_eq!(pkg_config_build[0].formula, "wget");

    // Test: no dependents
    let no_deps = db.get_dependents("nonexistent", &[]).unwrap();
    assert!(no_deps.is_empty());
}

#[test]
fn test_fts_stays_in_sync_on_upsert() {
    let mut db = Database::open_memory().unwrap();

    // Fresh row.
    {
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&formula("foo", Some("original zebra term")))
            .unwrap();
        tx.commit().unwrap();
    }

    // Upsert the same formula with a different description. A naive
    // INSERT OR REPLACE deletes the conflicting row without firing the AFTER
    // DELETE trigger (recursive_triggers is off by default), leaving stale
    // tokens in the external-content FTS index. ON CONFLICT DO UPDATE fires
    // the AFTER UPDATE trigger instead.
    {
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&formula("foo", Some("replacement marmot term")))
            .unwrap();
        tx.commit().unwrap();
    }

    {
        assert_eq!(db.search("zebra", 10).unwrap().len(), 0);
        assert_eq!(db.search("marmot", 10).unwrap().len(), 1);
    }

    // Delete the row, then reuse the freed rowid for a different formula.
    // Stale tokens left behind by REPLACE would match the new row here.
    {
        let tx = db.transaction().unwrap();
        tx.clear_all().unwrap();
        tx.upsert_formula(&formula("bar", Some("gamma delta")))
            .unwrap();
        tx.commit().unwrap();
    }

    assert_eq!(
        db.search("zebra", 10).unwrap().len(),
        0,
        "stale 'zebra' token leaked into the FTS index"
    );
    assert_eq!(db.search("marmot", 10).unwrap().len(), 0);
    assert_eq!(db.search("gamma", 10).unwrap().len(), 1);
    assert_eq!(db.formula_count().unwrap(), 1);
}

#[test]
fn test_import_casks_imports_dependencies() {
    let mut source = Database::open_memory().unwrap();
    {
        let tx = source.transaction().unwrap();
        tx.upsert_cask(&CaskInfo {
            token: "docker".to_string(),
            name: Some("Docker".to_string()),
            version: "1.0.0".to_string(),
            desc: Some("Container platform".to_string()),
            homepage: None,
            tap: "homebrew/cask".to_string(),
            deprecated: false,
            disabled: false,
            artifact_type: Some("app".to_string()),
            json_hash: None,
        })
        .unwrap();
        tx.insert_cask_dependency("docker", "docker-cli", "formula")
            .unwrap();
        tx.commit().unwrap();
    }

    let mut db = Database::open_memory().unwrap();
    let imported = db.import_casks_from(&source).unwrap();
    assert_eq!(imported, 1);

    assert!(db.get_cask("docker").unwrap().is_some());
    let dependents = db.get_cask_dependents("docker-cli").unwrap();
    assert!(dependents.contains(&"docker".to_string()));
}

#[test]
fn test_verify_cask_count_rejects_truncated_index_before_import() {
    let mut source = Database::open_memory().unwrap();
    {
        let tx = source.transaction().unwrap();
        tx.upsert_cask(&CaskInfo {
            token: "docker".to_string(),
            name: Some("Docker".to_string()),
            version: "1.0.0".to_string(),
            desc: None,
            homepage: None,
            tap: "homebrew/cask".to_string(),
            deprecated: false,
            disabled: false,
            artifact_type: Some("app".to_string()),
            json_hash: None,
        })
        .unwrap();
        tx.commit().unwrap();
    }

    assert!(crate::sync::verify_cask_count(&source, 1).is_ok());
    let err = crate::sync::verify_cask_count(&source, 2).unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch(_)));
}

#[test]
fn test_ruby_formula_preserves_non_ascii() {
    let src = r#"
class Cafe < Formula
  desc "café — naïve ünïcode"
  homepage "https://exämple.com/ü"
  url "https://exämple.com/cafe-1.0.tar.gz"
  version "1.0.0"
  license "MIT"
  def install
    system "make"
  end
end
"#;
    let f = parse_ruby_formula(src, "user/tap", "cafe").unwrap();
    assert_eq!(f.desc.as_deref(), Some("café — naïve ünïcode"));
    assert_eq!(f.homepage.as_deref(), Some("https://exämple.com/ü"));
    assert_eq!(f.license.as_deref(), Some("MIT"));
}

#[test]
fn test_ruby_cask_preserves_non_ascii() {
    let src = r##"
cask "cafe" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://exämple.com/café-#{version}.zip"
  name "Café"
  desc "café — naïve ünïcode"
  homepage "https://exämple.com/ü"
  app "Café.app"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "cafe").unwrap();
    assert_eq!(c.desc.as_deref(), Some("café — naïve ünïcode"));
    assert_eq!(c.homepage.as_deref(), Some("https://exämple.com/ü"));
}

#[test]
fn test_ruby_cask_body_survives_end_inside_strings() {
    let src = r##"
cask "toolkit" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/toolkit.zip"
  name "Toolkit"
  desc "Front-end toolkit"
  homepage "https://example.com/toolkit"
  app "Toolkit.app"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "toolkit").unwrap();
    assert_eq!(c.desc.as_deref(), Some("Front-end toolkit"));
    assert_eq!(c.homepage.as_deref(), Some("https://example.com/toolkit"));
    assert!(
        c.artifacts.iter().any(|a| a.artifact_type == "app"),
        "stanzas after desc were dropped: {:?}",
        c.artifacts
    );
}

#[test]
fn test_ruby_formula_caveats_survive_end_inside_strings() {
    let src = r#"
class Foo < Formula
  desc "foo"
  homepage "https://example.com"
  url "https://example.com/foo-1.2.3.tar.gz"
  version "1.2.3"

  def caveats
    "This is end-to-end."
  end
end
"#;
    let f = parse_ruby_formula(src, "user/tap", "foo").unwrap();
    assert_eq!(f.caveats.as_deref(), Some("This is end-to-end."));
}

#[test]
fn test_ruby_cask_rejects_cyclic_variable() {
    let src = r##"
cask "cycle" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/cycle.zip"
  name "Cycle"
  homepage "https://example.com"
  myvar = "#{other}"
  other = "#{myvar}"
  artifact "Cycle.app", target: myvar
end
"##;
    let err = parse_ruby_cask(src, "user/tap", "cycle").unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "got {:?}", err);
}

#[test]
fn test_ruby_cask_quoted_literal_target() {
    let src = r##"
cask "quoted" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/quoted.zip"
  name "Quoted"
  homepage "https://example.com"
  artifact "Quoted.app", target: "/Applications/Quoted.app"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "quoted").unwrap();
    let stanza = c.artifacts.iter().find_map(|a| a.stanza.as_ref()).unwrap();
    assert_eq!(stanza[0]["target"], "/Applications/Quoted.app");
}

#[test]
fn test_ruby_cask_interpolated_quoted_target() {
    let src = r##"
cask "interp" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/interp.zip"
  name "Interp"
  homepage "https://example.com"
  artifact "Interp.app", target: "#{HOMEBREW_PREFIX}/share/interp"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "interp").unwrap();
    let stanza = c.artifacts.iter().find_map(|a| a.stanza.as_ref()).unwrap();
    assert_eq!(stanza[0]["target"], "#{HOMEBREW_PREFIX}/share/interp");
}

#[test]
fn test_ruby_cask_resolves_valid_variable() {
    let src = r##"
cask "ok" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/ok.zip"
  name "Ok"
  homepage "https://example.com"
  install_dir = "#{HOMEBREW_PREFIX}/share/ok"
  artifact "Ok.app", target: install_dir
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "ok").unwrap();
    let stanza = c.artifacts.iter().find_map(|a| a.stanza.as_ref()).unwrap();
    assert_eq!(stanza[0]["target"], "$HOMEBREW_PREFIX/share/ok");
}

#[test]
fn test_ruby_cask_uninstall_stanza() {
    let src = r##"
cask "teams" do
  version "1.2.3"
  sha256 "deadbeef"
  url "https://example.com/teams.pkg"
  name "Teams"
  homepage "https://example.com"
  pkg "Teams.pkg"

  uninstall delete: [
              "/Applications/Teams.app",
              "/Library/Application Support/Teams",
            ],
            pkgutil: [
              "com.example.teams",
              "com.example.teams.helper",
            ],
            launchctl: "com.example.teams.daemon",
            quit: "com.example.teams"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "teams").unwrap();
    let artifact = c
        .artifacts
        .iter()
        .find(|a| a.artifact_type == "uninstall")
        .expect("uninstall stanza should be parsed");
    let stanza = &artifact.stanza.as_ref().unwrap()[0];

    let delete: Vec<&str> = stanza["delete"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        delete,
        vec![
            "/Applications/Teams.app",
            "/Library/Application Support/Teams"
        ]
    );
    let pkgutil: Vec<&str> = stanza["pkgutil"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        pkgutil,
        vec!["com.example.teams", "com.example.teams.helper"]
    );
    assert_eq!(stanza["launchctl"], "com.example.teams.daemon");
    assert_eq!(stanza["quit"], "com.example.teams");
}

#[test]
fn test_ruby_cask_uninstall_stanza_interpolates_version() {
    let src = r##"
cask "interp-uninstall" do
  version "1.2.3"
  sha256 "deadbeef"
  url "https://example.com/i.zip"
  name "Interp Uninstall"
  homepage "https://example.com"
  uninstall delete: "/Library/Logs/#{token}-#{version}/x.log"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "interp-uninstall").unwrap();
    let artifact = c
        .artifacts
        .iter()
        .find(|a| a.artifact_type == "uninstall")
        .unwrap();
    let stanza = &artifact.stanza.as_ref().unwrap()[0];
    assert_eq!(
        stanza["delete"],
        "/Library/Logs/interp-uninstall-1.2.3/x.log"
    );
}

#[test]
fn test_ruby_cask_uninstall_stanza_handles_non_ascii() {
    let src = r##"
cask "accents" do
  version "1.0.0"
  sha256 "deadbeef"
  url "https://example.com/a.zip"
  name "Accents"
  homepage "https://example.com"
  uninstall delete: "/Library/Café/Ünïcode.app", quit: "com.example.accents"
end
"##;
    let c = parse_ruby_cask(src, "user/tap", "accents").unwrap();
    let artifact = c
        .artifacts
        .iter()
        .find(|a| a.artifact_type == "uninstall")
        .unwrap();
    let stanza = &artifact.stanza.as_ref().unwrap()[0];
    assert_eq!(stanza["delete"], "/Library/Café/Ünïcode.app");
    assert_eq!(stanza["quit"], "com.example.accents");
}

#[test]
fn opening_an_old_index_adds_version_scheme() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("old.db");

    // Simulate an index published before `version_scheme` existed.
    let old_schema =
        crate::schema::CREATE_SCHEMA.replace("    version_scheme INTEGER DEFAULT 0,\n", "");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(&old_schema).unwrap();
    drop(conn);

    let mut db = Database::open(&db_path).unwrap();
    {
        let tx = db.transaction().unwrap();
        tx.upsert_formula(&FormulaInfo {
            name: "wget".to_string(),
            version: "1.24.5".to_string(),
            revision: 0,
            version_scheme: 4,
            desc: None,
            homepage: None,
            license: None,
            tap: "homebrew/core".to_string(),
            deprecated: false,
            disabled: false,
            has_bottle: true,
            json_hash: None,
        })
        .unwrap();
        tx.commit().unwrap();
    }

    assert_eq!(db.get_formula("wget").unwrap().unwrap().version_scheme, 4);
}
