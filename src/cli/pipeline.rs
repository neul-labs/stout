//! Shared install/build steps used by `install`, `upgrade`, and `reinstall`.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use stout_fetch::{
    bottle_download_identity, BottleManifest, BottleSpec, DownloadClient, ProgressReporter,
};
use stout_index::{Database, Formula, IndexSync};
use stout_install::{
    link_package, unlink_package, write_receipt, BottleInfo, BuildConfig, BuildResult,
    HeadBuildConfig, HeadBuildResult, HeadBuilder, InstallReceipt, LinkResult, ParallelInstaller,
    PendingBottle, RelocationReport, RuntimeDependency, SourceBuilder,
};
use stout_state::{Config, Paths};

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

/// Write the install receipt for `formula`, resolving its runtime dependency
/// versions against the index first.
///
/// All install/upgrade/reinstall phases use this so receipt contents and error
/// handling cannot drift between commands.
pub fn record_install(
    db: &Database,
    install_path: &Path,
    formula: &Formula,
    requested: bool,
    from_source: bool,
    relocation: Option<&RelocationReport>,
    manifest: Option<&BottleManifest>,
) -> Result<()> {
    let runtime_deps = runtime_dependencies(db, formula);
    write_install_receipt(
        install_path,
        formula,
        requested,
        from_source,
        runtime_deps,
        relocation,
        manifest,
    )
}

/// A downloaded and extracted bottle whose commit is still pending.
pub struct ExtractedBottle {
    /// Cached bottle archive, retained for post-install cleanup.
    pub bottle_path: PathBuf,
    pub pending: PendingBottle,
    /// Manifest used for relocation, retained for the install receipt.
    pub manifest: Option<BottleManifest>,
}

/// Download bottles and extract each one as soon as its transfer completes.
///
/// Downloads stream through a bounded channel while extraction runs on a
/// bounded task set, so network transfer and CPU-bound extraction overlap
/// without letting either side run unbounded. Results are returned in input
/// order; a failed download or extraction only affects its own index. Dropping
/// an `ExtractedBottle` without committing rolls its keg back.
pub async fn download_and_extract_bottles(
    client: &DownloadClient,
    specs: Vec<BottleSpec>,
    installer: &ParallelInstaller,
    cellar: &Path,
    prefix: &Path,
    progress: Arc<ProgressReporter>,
    cancel: Arc<AtomicBool>,
) -> Vec<Result<ExtractedBottle>> {
    let total = specs.len();
    if total == 0 {
        return Vec::new();
    }

    let capacity = installer.max_concurrent_extractions();
    let mut downloads =
        client.download_bottles_channel(specs.clone(), progress, Arc::clone(&cancel), capacity);

    // Downloads are already running; fetching manifests now keeps that work
    // overlapped without delaying the first extraction by a full download.
    let manifests: Vec<Option<BottleManifest>> = if cancel.load(Ordering::Acquire) {
        vec![None; total]
    } else {
        client
            .fetch_bottle_manifests_parallel(&specs)
            .await
            .into_iter()
            .map(|result| match result {
                Ok(manifest) => manifest,
                Err(e) => {
                    tracing::debug!("Bottle manifest unavailable: {}", e);
                    None
                }
            })
            .collect()
    };

    let mut slots: Vec<Option<Result<ExtractedBottle>>> = (0..total).map(|_| None).collect();
    let mut extractions = tokio::task::JoinSet::new();
    let mut owners: HashMap<String, usize> = HashMap::new();

    while let Some(event) = downloads.recv().await {
        let index = event.index;
        let path = match event.result {
            Ok(path) => path,
            Err(e) => {
                slots[index] = Some(Err(e.into()));
                continue;
            }
        };

        if cancel.load(Ordering::Acquire) {
            slots[index] = Some(Err(anyhow!("download cancelled")));
            continue;
        }

        // Duplicate specs shared a transfer; extract only the first index so
        // two workers never stage the same keg concurrently.
        let identity = bottle_download_identity(&specs[index]);
        if let Some(first) = owners.get(&identity) {
            slots[index] = Some(Err(anyhow!(
                "duplicate bottle request for {} (already handled as index {})",
                specs[index].name,
                first
            )));
            continue;
        }
        owners.insert(identity, index);

        let bottle = BottleInfo {
            name: specs[index].name.clone(),
            version: specs[index].version.clone(),
            bottle_path: path.clone(),
        };
        let manifest = manifests.get(index).cloned().flatten();
        let installer = installer.clone();
        let cellar = cellar.to_path_buf();
        let prefix = prefix.to_path_buf();

        extractions.spawn(async move {
            let result = installer
                .extract_bottle_with_manifest(bottle, manifest.clone(), &cellar, &prefix)
                .await;
            (index, result, path, manifest)
        });

        if extractions.len() >= capacity {
            collect_extraction(&mut extractions, &mut slots).await;
        }
    }

    while !extractions.is_empty() {
        collect_extraction(&mut extractions, &mut slots).await;
    }

    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| {
                Err(anyhow!(
                    "bottle {} was not downloaded or extracted",
                    specs[index].name
                ))
            })
        })
        .collect()
}

async fn collect_extraction(
    extractions: &mut tokio::task::JoinSet<(
        usize,
        stout_install::Result<PendingBottle>,
        PathBuf,
        Option<BottleManifest>,
    )>,
    slots: &mut [Option<Result<ExtractedBottle>>],
) {
    let Some(joined) = extractions.join_next().await else {
        return;
    };
    match joined {
        Ok((index, Ok(pending), bottle_path, manifest)) => {
            slots[index] = Some(Ok(ExtractedBottle {
                bottle_path,
                pending,
                manifest,
            }));
        }
        Ok((index, Err(e), _, _)) => {
            slots[index] = Some(Err(e.into()));
        }
        Err(e) => {
            tracing::warn!("Bottle extraction task failed: {}", e);
        }
    }
}

/// Replace the links of `old_install` with those of `new_install`.
///
/// The old version is unlinked only after the new keg exists. If linking the
/// new keg fails, the old links are restored so the package is not left
/// partially unlinked. Callers still own the new keg: a failure should drop or
/// remove it.
pub fn relink_package(old_install: &Path, new_install: &Path, prefix: &Path) -> Result<LinkResult> {
    if old_install.exists() {
        unlink_package(old_install, prefix)
            .with_context(|| format!("unlink old version {}", old_install.display()))?;
    }

    match link_package(new_install, prefix, true) {
        Ok(result) => Ok(result),
        Err(e) => {
            if old_install.exists() {
                if let Err(restore) = link_package(old_install, prefix, true) {
                    tracing::warn!(
                        "Failed to restore links for {}: {}",
                        old_install.display(),
                        restore
                    );
                }
            }
            Err(e).with_context(|| format!("link new version {}", new_install.display()))
        }
    }
}

/// Refresh the index, reopen it, and re-fetch `name` bound to the fresh signed
/// hash. Used by install and upgrade after detecting stale formula JSON.
pub async fn refresh_and_refetch_formula(
    name: &str,
    config: &Config,
    paths: &Paths,
    sync: &IndexSync,
) -> Result<(Database, Formula)> {
    super::mirror_bundle::refresh_index(config, paths)
        .await
        .context("Auto-update failed. Try running 'stout update' manually.")?;
    refetch_indexed_formula(name, paths, sync).await
}

/// Reopen the (possibly replaced) index and re-fetch `name` bound to the fresh
/// signed hash.
pub async fn refetch_indexed_formula(
    name: &str,
    paths: &Paths,
    sync: &IndexSync,
) -> Result<(Database, Formula)> {
    let db = Database::open(paths.index_db()).context("Failed to re-open index after update")?;
    let formula = fetch_indexed_formula(&db, sync, name)
        .await
        .with_context(|| format!("Failed to re-fetch formula {name}"))?;
    Ok((db, formula))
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
        version: stout_state::bare_version(version).to_string(),
        revision: formula.revision,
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
    relocation: Option<&RelocationReport>,
    manifest: Option<&BottleManifest>,
) -> Result<()> {
    let mut receipt = if from_source {
        InstallReceipt::new_source(&formula.tap, on_request, runtime_deps)
    } else {
        InstallReceipt::new_bottle(&formula.tap, on_request, runtime_deps)
    };
    receipt.set_source_version(stout_state::version_string(
        &formula.version,
        formula.revision,
    ));
    // built_prefix/padded_prefix come from the bottle manifest (sh.brew.tab)
    // when one was available; leave them unset rather than guessing.
    if let Some(manifest) = manifest {
        receipt.set_manifest(manifest);
    }
    if let Some(report) = relocation {
        receipt.set_relocation(report);
    }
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
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    fn make_bottle(name: &str, version: &str) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let data = format!("#!/bin/sh\necho {name}\n");
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("{name}/{version}/bin/{name}"),
                data.as_bytes(),
            )
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn spec(name: &str, version: &str, path: &Path, bytes: &[u8]) -> BottleSpec {
        BottleSpec {
            name: name.to_string(),
            version: version.to_string(),
            revision: 0,
            platform: "arm64_sonoma".to_string(),
            url: format!("file://{}", path.display()),
            sha256: hex::encode(Sha256::digest(bytes)),
        }
    }

    async fn run(
        tmp: &std::path::Path,
        specs: Vec<BottleSpec>,
        cancel: bool,
    ) -> (std::path::PathBuf, Vec<Result<ExtractedBottle>>) {
        let prefix = tmp.join("prefix");
        std::fs::create_dir_all(prefix.join("Cellar")).unwrap();
        let client =
            DownloadClient::new(stout_fetch::DownloadCache::new(tmp.join("cache")), 2).unwrap();
        let results = download_and_extract_bottles(
            &client,
            specs,
            &ParallelInstaller::new(),
            &prefix.join("Cellar"),
            &prefix,
            Arc::new(ProgressReporter::new()),
            Arc::new(AtomicBool::new(cancel)),
        )
        .await;
        (prefix, results)
    }

    #[tokio::test]
    async fn failed_download_does_not_abort_other_extractions() {
        let tmp = tempdir().unwrap();
        stout_fetch::allow_local_source_root(tmp.path());

        let good_bytes = make_bottle("good", "1.0");
        let good_path = tmp.path().join("good.tar.gz");
        std::fs::write(&good_path, &good_bytes).unwrap();

        let missing = spec(
            "missing",
            "1.0",
            &tmp.path().join("does-not-exist.tar.gz"),
            b"x",
        );
        let good = spec("good", "1.0", &good_path, &good_bytes);

        let (_prefix, results) = run(tmp.path(), vec![missing, good], false).await;
        assert_eq!(results.len(), 2);
        assert!(results[0].is_err());
        let extracted = results[1].as_ref().unwrap();
        let keg = extracted.pending.path().to_path_buf();
        assert!(keg.exists());

        // Dropping without commit rolls the successful keg back.
        drop(results);
        assert!(!keg.exists());
    }

    #[tokio::test]
    async fn cancellation_is_reported_per_item() {
        let tmp = tempdir().unwrap();
        stout_fetch::allow_local_source_root(tmp.path());
        let bytes = make_bottle("foo", "1.0");
        let path = tmp.path().join("foo.tar.gz");
        std::fs::write(&path, &bytes).unwrap();
        let specs = vec![
            spec("foo", "1.0", &path, &bytes),
            spec("foo", "1.0", &path, &bytes),
        ];

        let (prefix, results) = run(tmp.path(), specs, true).await;
        assert_eq!(results.len(), 2);
        for result in &results {
            let error = result.as_ref().err().unwrap();
            assert!(error.to_string().contains("cancelled"), "{error}");
        }
        assert!(!prefix.join("Cellar/foo").exists());
    }

    #[tokio::test]
    async fn corrupt_bottle_fails_only_its_own_slot() {
        let tmp = tempdir().unwrap();
        stout_fetch::allow_local_source_root(tmp.path());

        let good_bytes = make_bottle("good", "1.0");
        let good_path = tmp.path().join("good.tar.gz");
        std::fs::write(&good_path, &good_bytes).unwrap();

        let corrupt_bytes = b"not a gzip stream".to_vec();
        let corrupt_path = tmp.path().join("corrupt.tar.gz");
        std::fs::write(&corrupt_path, &corrupt_bytes).unwrap();

        let specs = vec![
            spec("good", "1.0", &good_path, &good_bytes),
            spec("corrupt", "1.0", &corrupt_path, &corrupt_bytes),
        ];
        let (prefix, results) = run(tmp.path(), specs, false).await;
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        assert!(prefix.join("Cellar/corrupt").exists() == false);
    }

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

    #[test]
    fn bottle_spec_carries_revision_and_normalizes_the_version() {
        let src = r#"
class Foo < Formula
  url "https://example.com/foo-1.2.3.tar.gz"
  sha256 "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  version "1.2.3"
  revision 2
  bottle do
    sha256 cellar: :any, arm64_sonoma: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    url "https://example.com/foo-1.2.3.arm64_sonoma.bottle.tar.gz"
  end
end
"#;
        let formula = stout_index::parse_ruby_formula(src, "user/tap", "foo").unwrap();
        // The caller may pass an already-suffixed version; the cache keys the
        // revision separately, so the spec must carry the bare version.
        let spec = bottle_spec(&formula, "foo", "1.2.3_2", "arm64_sonoma").unwrap();
        assert_eq!(spec.version, "1.2.3");
        assert_eq!(spec.revision, 2);
    }
}
