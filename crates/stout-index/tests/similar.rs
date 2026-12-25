use stout_index::{Database, FormulaInfo};

fn formula(name: &str) -> FormulaInfo {
    FormulaInfo {
        name: name.to_string(),
        version: "1".into(),
        revision: 0,
        desc: None,
        homepage: None,
        license: None,
        tap: "core".into(),
        deprecated: false,
        disabled: false,
        has_bottle: false,
        json_hash: None,
    }
}

#[test]
fn similar_formula_suggestions_include_typos() {
    let mut db = Database::open_memory().unwrap();
    let tx = db.transaction().unwrap();
    for name in ["jq", "ripgrep", "curl"] {
        tx.upsert_formula(&formula(name)).unwrap();
    }
    tx.commit().unwrap();

    assert!(db
        .find_similar("jqq", 3)
        .unwrap()
        .contains(&"jq".to_string()));
    assert!(db
        .find_similar("ripgrp", 3)
        .unwrap()
        .contains(&"ripgrep".to_string()));
}
