//! Formulae and casks list commands

use anyhow::{bail, Result};
use clap::Args as ClapArgs;
use stout_index::Database;
use stout_state::Paths;

#[derive(ClapArgs)]
pub struct Args {}

pub async fn run_formulae(_args: Args) -> Result<()> {
    let db = Database::open(Paths::default().index_db())?;
    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }
    for name in db.all_formula_names()? {
        println!("{}", name);
    }
    Ok(())
}

pub async fn run_casks(_args: Args) -> Result<()> {
    let db = Database::open(Paths::default().index_db())?;
    if !db.is_initialized()? {
        bail!("Index not initialized. Run 'stout update' first.");
    }
    for name in db.all_cask_names()? {
        println!("{}", name);
    }
    Ok(())
}
