//! Shared install/build steps used by `install`, `upgrade`, and `reinstall`.

use anyhow::{bail, Context, Result};
use std::path::Path;
use stout_fetch::BottleSpec;
use stout_index::{Database, Formula, IndexSync};
use stout_install::{
    write_receipt, BuildConfig, BuildResult, HeadBuildConfig, HeadBuildResult, HeadBuilder,
    InstallReceipt, RuntimeDependency, SourceBuilder,
};
use stout_state::Paths;

/// Compiler/job settings for source and HEAD builds.
#[derive(Default, Clone)]
pub struct BuildOptions {
    pub jobs: Option<usize>,
    pub cc: Option<String>,
    pub cxx: Option<String>,
}

/// Resolve a formula's runtime dependencies against the index.
///
/// Dependencies missing from the index are skipped, matching the previous
/// per-command behaviour.
pub fn runtime_dependencies(db: &Database, formula: &Formula) -> Vec<RuntimeDependency> {
    formula
        .runtime_deps()
        .iter()
        .filter_map(|dep| {
            db.get_formula(dep)
                .ok()
                .flatten()
                .map(|info| RuntimeDependency {
                    full_name: dep.clone(),
                    version: info.version,
                    revision: Some(info.revision),
                })
        })
        .collect()
}

/// Fetch a formula and authenticate its JSON against the hash recorded in the
/// signed index database.
///
/// The hash pins the formula document to the same index snapshot that supplied
/// the version and bottle metadata, so a mirror cannot serve a different
/// document than the one the index signed. Formulas without a recorded hash
/// (for example tap formulas) are fetched without that check.
pub async fn fetch_indexed_formula(db: &Database, sync: &IndexSync, name: &str) -> Result<Formula> {
    // Propagate index read errors: treating them as "no hash recorded" would
    // silently downgrade the authenticated fetch to trust-on-first-use.
    let expected_hash = db.get_formula(name)?.and_then(|info| info.json_hash);
    super::mirror_bundle::fetch_formula(sync, name, expected_hash.as_deref())
        .await
        .with_context(|| format!("Failed to fetch formula {}", name))
}

/// Fetch several indexed formulas concurrently, preserving the signed-hash
/// binding for each one.
///
/// Database lookups stay on this thread (they are synchronous), and the JSON
/// fetches are bounded by `concurrency`. Each entry's error is returned
/// alongside its name so callers can report per-package failures.
pub async fn fetch_indexed_formulas(
    db: &Database,
    sync: &IndexSync,
    names: &[String],
    concurrency: usize,
) -> Result<Vec<(String, std::result::Result<Formula, String>)>> {
    use futures_util::stream::{self, StreamExt};

    let mut expected = Vec::with_capacity(names.len());
    for name in names {
        // Propagate index read errors rather than treating them as unhashed.
        expected.push((
            name.clone(),
            db.get_formula(name)?.and_then(|info| info.json_hash),
        ));
    }

    let concurrency = concurrency.max(1);
    let fetched = stream::iter(expected.into_iter().map(|(name, hash)| async move {
        let result = super::mirror_bundle::fetch_formula(sync, &name, hash.as_deref())
            .await
            .map_err(|e| e.to_string());
        (name, result)
    }))
    .buffer_unordered(concurrency)
    .collect::<Vec<_>>()
    .await;

    Ok(fetched)
}

/// Build a [`BottleSpec`] for `platform`, if the formula has a bottle for it.
///
/// When `--mirror` points at an offline bundle that contains this bottle, the
/// bundle's `file://` path and checksum are used instead of the upstream URL.
/// A bottle missing from the bundle falls back to its upstream URL, so a
/// partially-populated bundle still works for the rest of the catalog.
pub fn bottle_spec(
    formula: &Formula,
    name: &str,
    version: &str,
    platform: &str,
) -> Option<BottleSpec> {
    let spec = |url: String, sha256: String| BottleSpec {
        name: name.to_string(),
        version: version.to_string(),
        platform: platform.to_string(),
        url,
        sha256,
    };

    if let Some((url, sha256)) = super::mirror_bundle::bottle(name, platform) {
        return Some(spec(url, sha256));
    }

    formula
        .bottle_for_platform(platform)
        // A Ruby-parsed bottle without a usable download URL cannot be
        // installed; fall back to a source build instead of requesting "".
        .filter(|bottle| !bottle.url.is_empty())
        .map(|bottle| spec(bottle.url.clone(), bottle.sha256.clone()))
}

/// Write the Homebrew-compatible receipt for an installed keg.
pub fn write_install_receipt(
    install_path: &Path,
    formula: &Formula,
    on_request: bool,
    from_source: bool,
    runtime_deps: Vec<RuntimeDependency>,
) -> Result<()> {
    let receipt = if from_source {
        InstallReceipt::new_source(&formula.tap, on_request, runtime_deps)
    } else {
        InstallReceipt::new_bottle(&formula.tap, on_request, runtime_deps)
    };
    write_receipt(install_path, &receipt).map_err(Into::into)
}

/// Build a formula from its stable source URL.
pub async fn build_from_source(
    name: &str,
    formula: &Formula,
    version: &str,
    revision: u32,
    paths: &Paths,
    options: &BuildOptions,
) -> Result<BuildResult> {
    let source = formula
        .urls
        .stable
        .as_ref()
        .with_context(|| format!("No source URL available for {}", name))?;

    if !stout_install::is_safe_component(name) {
        bail!("Refusing to build package with unsafe name '{}'", name);
    }

    // A source tarball is executed by the build system, so it must be
    // authenticated. Refuse to build if the formula does not pin a checksum.
    let source_sha256 = source
        .sha256
        .clone()
        .filter(|sha| !sha.is_empty())
        .with_context(|| format!("Refusing to build {name} from source: formula has no sha256"))?;

    let config = BuildConfig {
        source_url: source.url.clone(),
        sha256: source_sha256,
        name: name.to_string(),
        version: version.to_string(),
        revision,
        prefix: paths.prefix.clone(),
        cellar: paths.cellar.clone(),
        build_deps: formula.build_deps().to_vec(),
        tool_deps: formula.tool_deps(),
        jobs: options.jobs,
        cc: options.cc.clone(),
        cxx: options.cxx.clone(),
    };

    let work_dir = paths.stout_dir.join("build").join(name);
    let builder = SourceBuilder::new(config, &work_dir);
    // Download on the runtime, then run the synchronous extraction/configure/
    // make phase on the blocking pool so a long build cannot park a worker.
    let archive = builder
        .prepare()
        .await
        .with_context(|| format!("Failed to prepare source build for {}", name))?;
    let result = tokio::task::spawn_blocking(move || builder.build_from_archive(&archive))
        .await
        .map_err(|e| anyhow::anyhow!("source build task failed: {}", e))?
        .with_context(|| format!("Failed to build {} from source", name))?;
    let _ = std::fs::remove_dir_all(&work_dir);
    Ok(result)
}

/// Build a formula from its HEAD URL.
pub async fn build_from_head(
    name: &str,
    formula: &Formula,
    paths: &Paths,
    options: &BuildOptions,
) -> Result<HeadBuildResult> {
    let head = formula
        .urls
        .head
        .as_ref()
        .with_context(|| format!("No HEAD URL available for {}", name))?;

    if !stout_install::is_safe_component(name) {
        bail!("Refusing to build package with unsafe name '{}'", name);
    }

    let config = HeadBuildConfig {
        git_url: head.url.clone(),
        branch: head.branch.clone().unwrap_or_else(|| "master".to_string()),
        name: name.to_string(),
        prefix: paths.prefix.clone(),
        cellar: paths.cellar.clone(),
        jobs: options.jobs,
        cc: options.cc.clone(),
        cxx: options.cxx.clone(),
        build_deps: formula.build_deps().to_vec(),
        tool_deps: formula.tool_deps(),
    };

    let work_dir = paths.stout_dir.join("build").join(name);
    let builder = HeadBuilder::new(config, &work_dir);
    // Clone and build are fully synchronous (including the git clone), so run
    // them on the blocking pool.
    let result = tokio::task::spawn_blocking(move || builder.build_blocking())
        .await
        .map_err(|e| anyhow::anyhow!("HEAD build task failed: {}", e))?
        .with_context(|| format!("Failed to build {} from HEAD", name))?;
    let _ = std::fs::remove_dir_all(&work_dir);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottle_spec_ignores_bottles_without_a_url() {
        let src = r#"
class Foo < Formula
  url "https://example.com/foo-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  version "1.2.3"
  bottle do
    sha256 cellar: :any, arm64_sonoma: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  end
end
"#;
        let formula = stout_index::parse_ruby_formula(src, "user/tap", "foo").unwrap();
        assert!(formula.bottles.contains_key("arm64_sonoma"));
        assert!(bottle_spec(&formula, "foo", "1.2.3", "arm64_sonoma").is_none());
    }
}
