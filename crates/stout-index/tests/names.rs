use stout_index::{Database, FormulaInfo};

#[test]
fn lists_all_formula_names() {
    let mut db = Database::open_memory().unwrap();
    let tx = db.transaction().unwrap();
    for name in ["z", "a"] {
        tx.upsert_formula(&FormulaInfo {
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
        })
        .unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(db.all_formula_names().unwrap(), vec!["a", "z"]);
}
