//! Shared derivation of the paths a cask installs.
//!
//! The set of destinations depends on the platform (Homebrew's prefix on
//! macOS, `~/.local` for Linux AppImages), so callers describe them with
//! [`Destinations`] and this module applies the same artifact-type rules.

use crate::state::InstalledArtifact;
use std::path::{Path, PathBuf};
use stout_index::Cask;
use tracing::warn;

/// Where a platform installs cask artifacts.
pub(crate) struct Destinations {
    /// Homebrew-style installation prefix (`$HOMEBREW_PREFIX`).
    pub prefix: PathBuf,
    /// Directory for `binary` artifacts.
    pub bin_dir: PathBuf,
    /// Application directory for `app` artifacts.
    pub appdir: PathBuf,
    /// Home directory, when per-user locations apply.
    pub home: Option<PathBuf>,
    /// For uninstall targets: only consider the `~/Applications` fallback when
    /// the primary appdir path is absent.
    pub home_fallback_only_if_missing: bool,
    /// Artifacts installed regardless of the cask's artifact stanzas, such as a
    /// container AppImage and its wrapper.
    pub canonical: Vec<InstalledArtifact>,
    /// Whether destinations should also be derived from `cask.artifacts`.
    pub derive_stanzas: bool,
}

/// Derive the paths a cask would install without actually installing it.
pub(crate) fn derive_installed_artifacts(
    cask: &Cask,
    destinations: &Destinations,
) -> Vec<InstalledArtifact> {
    let mut out = destinations.canonical.clone();
    if !destinations.derive_stanzas {
        return out;
    }

    for artifact in &cask.artifacts {
        let Some(source) = artifact.source.as_deref() else {
            continue;
        };
        let name = source_name(source);
        match artifact.artifact_type.as_str() {
            "app" => {
                if let Some(name) = name {
                    let app_path = destinations.appdir.join(&name);
                    let app_exists = app_path.exists();
                    record(&mut out, "app", source, app_path.clone());
                    // Homebrew falls back to ~/Applications when /Applications
                    // is not writable. When deriving uninstall targets, only
                    // consider that fallback if the primary path is absent:
                    // otherwise a same-named but unrelated bundle in
                    // ~/Applications would be deleted too.
                    if let Some(home) = &destinations.home {
                        let home_app = home.join("Applications").join(&name);
                        if home_app != app_path
                            && (!destinations.home_fallback_only_if_missing || !app_exists)
                            && home_app.exists()
                        {
                            record(&mut out, "app", source, home_app);
                        }
                    }
                }
            }
            "binary" => {
                if let Some(name) = name {
                    record(
                        &mut out,
                        "binary",
                        source,
                        destinations.bin_dir.join(name),
                    );
                }
            }
            "font" => {
                if let (Some(home), Some(name)) = (&destinations.home, name) {
                    record(
                        &mut out,
                        "font",
                        source,
                        home.join("Library/Fonts").join(name),
                    );
                }
            }
            "prefpane" | "qlplugin" | "mdimporter" | "dictionary" | "colorpicker"
            | "input_method" | "internet_plugin" | "audio_unit_plugin" | "vst_plugin"
            | "vst3_plugin" | "screen_saver" | "service" | "keyboard_layout" => {
                let subdir = match artifact.artifact_type.as_str() {
                    "prefpane" => "Library/PreferencePanes",
                    "qlplugin" => "Library/QuickLook",
                    "mdimporter" => "Library/Spotlight",
                    "dictionary" => "Library/Dictionaries",
                    "colorpicker" => "Library/ColorPickers",
                    "input_method" => "Library/Input Methods",
                    "internet_plugin" => "Library/Internet Plug-Ins",
                    "audio_unit_plugin" => "Library/Audio/Plug-Ins/Components",
                    "vst_plugin" => "Library/Audio/Plug-Ins/VST",
                    "vst3_plugin" => "Library/Audio/Plug-Ins/VST3",
                    "screen_saver" => "Library/Screen Savers",
                    "service" => "Library/Services",
                    "keyboard_layout" => "Library/Keyboard Layouts",
                    _ => unreachable!(),
                };
                if let (Some(home), Some(name)) = (&destinations.home, name) {
                    record(
                        &mut out,
                        &artifact.artifact_type,
                        source,
                        home.join(subdir).join(name),
                    );
                }
            }
            "artifact" | "suite" => {
                let target = extract_target_from_stanza(&artifact.stanza).or_else(|| {
                    infer_share_target(cask, &destinations.prefix, &destinations.appdir)
                        .map(|path| path.to_string_lossy().to_string())
                });
                if let Some(target) = target {
                    let dest = PathBuf::from(expand_vars(
                        &target,
                        &destinations.prefix,
                        &destinations.appdir,
                    ));
                    record(&mut out, &artifact.artifact_type, source, dest);
                }
            }
            "pkg" => {
                warn!(
                    "cannot derive installed files for pkg artifact '{}' without stout metadata",
                    source
                );
            }
            _ => {}
        }
    }

    out
}

fn record(out: &mut Vec<InstalledArtifact>, artifact_type: &str, source: &str, path: PathBuf) {
    out.push(InstalledArtifact {
        artifact_type: artifact_type.to_string(),
        source: source.to_string(),
        installed_path: path,
        preexisting: false,
    });
}

fn source_name(source: &str) -> Option<String> {
    Path::new(source)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
}

/// Expand `$HOMEBREW_PREFIX` / `${HOMEBREW_PREFIX}` / `#{HOMEBREW_PREFIX}`,
/// `$HOME` and `#{appdir}` (the configured application directory).
pub(crate) fn expand_vars(s: &str, prefix: &Path, appdir: &Path) -> String {
    let mut out = s.to_string();
    let prefix_str = prefix.to_string_lossy().to_string();
    for pat in [
        "$HOMEBREW_PREFIX",
        "${HOMEBREW_PREFIX}",
        "#{HOMEBREW_PREFIX}",
    ] {
        out = out.replace(pat, &prefix_str);
    }
    if out.contains("$HOME") || out.contains("${HOME}") || out.contains("#{HOME}") {
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy().to_string();
            for pat in ["$HOME", "${HOME}", "#{HOME}"] {
                out = out.replace(pat, &home_str);
            }
        }
    }
    // `#{appdir}` must resolve to the configured application directory, not a
    // hardcoded /Applications, so generic artifacts land in the right place
    // under a custom appdir.
    out = out.replace("#{appdir}", &appdir.to_string_lossy());
    // staged_path is the extraction dir — empty for expanded targets
    out = out.replace("#{staged_path}", "");
    // Clean double slashes
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    out
}

pub(crate) fn extract_target_from_stanza(stanza: &Option<Vec<serde_json::Value>>) -> Option<String> {
    let vals = stanza.as_ref()?;
    for v in vals {
        if let Some(obj) = v.as_object() {
            if let Some(t) = obj.get("target").and_then(|x| x.as_str()) {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// Infer the generic artifact target from binary sources that share a common
/// prefix like `$HOMEBREW_PREFIX/share/.../latest/bin/X`.
pub(crate) fn infer_share_target(cask: &Cask, prefix: &Path, appdir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for artifact in &cask.artifacts {
        if artifact.artifact_type != "binary" {
            continue;
        }
        if let Some(src) = &artifact.source {
            if src.contains("share/") || src.contains("/share") {
                let expanded = expand_vars(src, prefix, appdir);
                let p = PathBuf::from(&expanded);
                // Expect pattern .../bin/<file> → target is grandparent of bin
                if let Some(parent) = p.parent() {
                    if parent.file_name().map(|n| n == "bin").unwrap_or(false) {
                        if let Some(grand) = parent.parent() {
                            candidates.push(grand.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    // Check all candidates agree; otherwise pick first
    candidates.first().cloned()
}
