//! Windows registration and setup-guide staging for the companion Chromium
//! extension.
//!
//! One click in Settings lands the already-packed `tiri.crx` by writing
//! `HKCU\Software\<Vendor>\...\Extensions\<id>` with `path` and `version`
//! REG_SZ values. That is only a *registration request*: Chromium may block a
//! locally built CRX, and registry state can never confirm that a browser
//! loaded or enabled the extension. Status therefore reports `registered`,
//! never "installed".
//!
//! Structure is deliberate, mirroring the TypeScript implementation:
//! [`build_reg_commands`] and [`parse_reg_sz`] are pure, all real registry
//! side effects go through the [`RegistryWriter`] trait, and every
//! Windows-only path no-ops cleanly on other platforms. Tests inject a fake
//! writer and never touch the real registry.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

/// File written by `packExtension.mjs` holding the signed extension ID.
pub const EXTENSION_ID_FILE: &str = "extension-id.txt";
/// The packed CRX shipped beside the unpacked extension.
pub const CRX_FILE_NAME: &str = "tiri.crx";
/// Directory below the app data dir that registry entries must point at.
pub const EXTENSION_DIR_NAME: &str = "extension";
/// Desktop folder the manual-install walkthrough is staged into.
pub const SETUP_FOLDER_NAME: &str = "Moth Chrome Extension Setup";
/// Guide files copied next to the unpacked extension.
pub const SETUP_GUIDE_FILES: [&str; 4] =
    ["INSTALL.html", "step-1.svg", "step-2.svg", "step-3.svg"];

/// Chromium browsers Moth can register its companion extension with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserId {
    Chrome,
    Edge,
    Brave,
}

impl BrowserId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Edge => "edge",
            Self::Brave => "brave",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "chrome" => Some(Self::Chrome),
            "edge" => Some(Self::Edge),
            "brave" => Some(Self::Brave),
            _ => None,
        }
    }
}

impl fmt::Display for BrowserId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Static facts about one Chromium-family browser.
pub struct BrowserDef {
    pub id: BrowserId,
    pub label: &'static str,
    /// Registry root below HKCU holding the per-extension keys.
    pub registry_root: &'static str,
    /// User-data directory relative to `%LOCALAPPDATA%`.
    pub user_data_segments: &'static [&'static str],
}

pub const BROWSER_DEFS: &[BrowserDef] = &[
    BrowserDef {
        id: BrowserId::Chrome,
        label: "Chrome",
        registry_root: r"Software\Google\Chrome\Extensions",
        user_data_segments: &["Google", "Chrome", "User Data"],
    },
    BrowserDef {
        id: BrowserId::Edge,
        label: "Microsoft Edge",
        registry_root: r"Software\Microsoft\Edge\Extensions",
        user_data_segments: &["Microsoft", "Edge", "User Data"],
    },
    // Brave moved off Chrome's key with brave/brave-browser#37939; very old
    // Brave builds read Software\Google\Chrome\Extensions instead and will not
    // see this entry. Chrome itself must never be written for Brave's sake.
    BrowserDef {
        id: BrowserId::Brave,
        label: "Brave",
        registry_root: r"Software\BraveSoftware\Brave\Extensions",
        user_data_segments: &["BraveSoftware", "Brave-Browser", "User Data"],
    },
];

pub fn browser_def(browser: BrowserId) -> &'static BrowserDef {
    BROWSER_DEFS
        .iter()
        .find(|def| def.id == browser)
        .expect("every BrowserId has a definition")
}

/// `%LOCALAPPDATA%` on Windows; an empty path elsewhere.
pub fn default_local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Where `browser` keeps its user-data directory. Pure.
pub fn user_data_dir(def: &BrowserDef, local_app_data: &Path) -> PathBuf {
    let mut path = local_app_data.to_path_buf();
    for segment in def.user_data_segments {
        path.push(segment);
    }
    path
}

/// Which known browsers look installed. `exists` is injected for tests so the
/// check never depends on the machine running the test.
pub fn detect_browsers(
    local_app_data: &Path,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<BrowserId> {
    BROWSER_DEFS
        .iter()
        .filter(|def| exists(&user_data_dir(def, local_app_data)))
        .map(|def| def.id)
        .collect()
}

// --- registry -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegValue {
    pub name: &'static str,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegCommand {
    pub browser: BrowserId,
    /// Full key in `reg.exe` notation, e.g.
    /// `HKCU\Software\Google\Chrome\Extensions\<id>`.
    pub key: String,
    pub values: Vec<RegValue>,
}

/// Minimal registry surface. The real implementation shells out to
/// `reg.exe`; tests supply an in-memory map so no test ever writes the
/// machine's registry.
pub trait RegistryWriter {
    fn write_value(&mut self, key: &str, name: &str, value: &str) -> Result<(), String>;
    fn read_value(&mut self, key: &str, name: &str) -> Result<Option<String>, String>;
}

/// The real registry, through `reg.exe` (the same mechanism as the
/// TypeScript app). Windows-only at runtime; other platforms report
/// unsupported before reaching this type.
#[derive(Debug, Default)]
pub struct RegExeWriter;

impl RegExeWriter {
    pub fn new() -> Self {
        Self
    }
}

/// True only for `HKCU\<documented browser root>\<valid extension id>`.
/// [`RegExeWriter`] refuses anything else, so the app can never write an
/// unrelated registry key.
pub fn is_documented_registry_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix(r"HKCU\") else {
        return false;
    };
    BROWSER_DEFS.iter().any(|def| {
        rest.strip_prefix(def.registry_root)
            .and_then(|suffix| suffix.strip_prefix('\\'))
            .is_some_and(|id| validate_extension_id(id).is_ok())
    })
}

impl RegistryWriter for RegExeWriter {
    fn write_value(&mut self, key: &str, name: &str, value: &str) -> Result<(), String> {
        if !cfg!(windows) {
            return Err("Registry install is only supported on Windows".to_string());
        }
        if !is_documented_registry_key(key) || !matches!(name, "path" | "version") {
            return Err(format!("Refusing to write an undocumented registry key: {key}"));
        }
        let output = std::process::Command::new("reg.exe")
            .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])
            .output()
            .map_err(|error| format!("Could not run reg.exe: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("reg.exe add failed: {}", stderr.trim()));
        }
        Ok(())
    }

    fn read_value(&mut self, key: &str, name: &str) -> Result<Option<String>, String> {
        if !cfg!(windows) {
            return Ok(None);
        }
        let output = std::process::Command::new("reg.exe")
            .args(["query", key, "/v", name])
            .output()
            .map_err(|error| format!("Could not run reg.exe: {error}"))?;
        if !output.status.success() {
            // Missing key or unreadable hive: the browser simply has no entry.
            return Ok(None);
        }
        Ok(parse_reg_sz(&String::from_utf8_lossy(&output.stdout)))
    }
}

/// Parses the data out of `reg.exe query ... /v <name>` output. Pure.
pub fn parse_reg_sz(output: &str) -> Option<String> {
    for line in output.lines() {
        let Some((_, value)) = line.split_once("REG_SZ") else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Pure command builder: the exact registry writes for every known browser.
/// Validates its inputs and never touches the machine.
pub fn build_reg_commands(
    id: &str,
    crx_path: &Path,
    version: &str,
) -> Result<Vec<RegCommand>, ExtensionInstallError> {
    validate_extension_id(id)?;
    validate_crx_path(crx_path)?;
    validate_extension_version(version)?;
    let crx = crx_path.to_string_lossy().into_owned();
    Ok(BROWSER_DEFS
        .iter()
        .map(|def| RegCommand {
            browser: def.id,
            key: format!(r"HKCU\{}\{}", def.registry_root, id),
            values: vec![
                RegValue {
                    name: "path",
                    data: crx.clone(),
                },
                RegValue {
                    name: "version",
                    data: version.to_string(),
                },
            ],
        })
        .collect())
}

pub fn validate_extension_id(id: &str) -> Result<(), ExtensionInstallError> {
    if id.len() == 32 && id.bytes().all(|byte| matches!(byte, b'a'..=b'p')) {
        Ok(())
    } else {
        Err(ExtensionInstallError::InvalidInput(
            "Extension ID must be 32 lowercase a-p characters".to_string(),
        ))
    }
}

pub fn validate_extension_version(version: &str) -> Result<(), ExtensionInstallError> {
    let groups: Vec<&str> = version.split('.').collect();
    let valid = (groups.len() == 3 || groups.len() == 4)
        && groups
            .iter()
            .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(ExtensionInstallError::InvalidInput(
            "Extension version must look like 1.0.0".to_string(),
        ))
    }
}

pub fn validate_crx_path(path: &Path) -> Result<(), ExtensionInstallError> {
    let has_crx_extension = path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("crx"));
    if path.is_absolute() && has_crx_extension {
        Ok(())
    } else {
        Err(ExtensionInstallError::InvalidInput(
            "CRX path must be an absolute path ending in .crx".to_string(),
        ))
    }
}

// --- app data & resources -------------------------------------------------------

/// The packed artefacts live under `<resources>/browser-extension` in a
/// packaged build; development trees keep `browser-extension` (or the Tauri
/// shell's `extension-resources`) beside it.
pub fn candidate_asset_dirs(resources_dir: &Path) -> Vec<PathBuf> {
    vec![
        resources_dir.join("browser-extension"),
        resources_dir.join("..").join("browser-extension"),
        resources_dir.join("extension-resources"),
    ]
}

fn find_asset(resources_dir: &Path, relative: &Path) -> Option<PathBuf> {
    candidate_asset_dirs(resources_dir)
        .into_iter()
        // Segments are constants, never renderer input, so the join cannot
        // escape one of the known asset roots.
        .map(|dir| dir.join(relative))
        .find(|candidate| candidate.is_file())
}

/// The unpacked extension folder a user can load manually, when present.
pub fn extension_source_dir(resources_dir: &Path) -> Option<PathBuf> {
    find_asset(resources_dir, &Path::new("chrome").join("manifest.json"))
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionIdentity {
    pub id: String,
    pub version: String,
    pub crx_source: PathBuf,
}

/// The packed identity: ID from `packExtension.mjs`, version from the
/// manifest, CRX beside the unpacked `chrome/` folder.
pub fn read_extension_identity(
    resources_dir: &Path,
) -> Result<Option<ExtensionIdentity>, ExtensionInstallError> {
    let Some(id_path) = find_asset(resources_dir, Path::new(EXTENSION_ID_FILE)) else {
        return Ok(None);
    };
    let Some(manifest_path) =
        find_asset(resources_dir, &Path::new("chrome").join("manifest.json"))
    else {
        return Ok(None);
    };
    let id = std::fs::read_to_string(&id_path)?.trim().to_string();
    validate_extension_id(&id)?;
    let manifest_text = std::fs::read_to_string(&manifest_path)?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text).map_err(|error| {
        ExtensionInstallError::InvalidManifest(format!(
            "Extension manifest is not valid JSON ({}): {error}",
            manifest_path.display()
        ))
    })?;
    let version = manifest
        .get("version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ExtensionInstallError::InvalidManifest(
                "Extension manifest has no version".to_string(),
            )
        })?;
    validate_extension_version(version)?;
    let Some(root) = manifest_path.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let crx_source = root.join(CRX_FILE_NAME);
    if !crx_source.is_file() {
        return Ok(None);
    }
    Ok(Some(ExtensionIdentity {
        id,
        version: version.to_string(),
        crx_source,
    }))
}

/// Joins constant segments below `base` while refusing anything that could
/// escape it (`..`, absolute paths, drive prefixes).
pub fn resolve_within(base: &Path, segments: &[&str]) -> Result<PathBuf, ExtensionInstallError> {
    let mut path = base.to_path_buf();
    for segment in segments {
        let candidate = Path::new(segment);
        if segment.is_empty()
            || candidate.is_absolute()
            || candidate
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(ExtensionInstallError::InvalidInput(format!(
                "Unsafe path segment: {segment}"
            )));
        }
        path.push(candidate);
    }
    if !path.starts_with(base) {
        return Err(ExtensionInstallError::InvalidInput(
            "Path escapes its base directory".to_string(),
        ));
    }
    Ok(path)
}

/// Versioned stable path for the `.crx`: `<app-data>/extension/tiri.crx`.
/// Registry `path` values must never point into a build tree or temp dir,
/// which move between updates.
pub fn stable_crx_path(app_data_dir: &Path) -> Result<PathBuf, ExtensionInstallError> {
    resolve_within(app_data_dir, &[EXTENSION_DIR_NAME, CRX_FILE_NAME])
}

// --- status & install ------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionBrowserState {
    pub browser: BrowserId,
    pub label: String,
    /// The browser's user-data directory exists in a known location.
    pub detected: bool,
    /// A registry entry points at the staged CRX with the current version;
    /// this does not prove the browser loaded it.
    pub registered: bool,
    /// Version recorded in the registry, when any entry exists.
    pub registered_version: Option<String>,
    /// Version of the packed extension shipped with the app, when packed.
    pub current_version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionStatusResult {
    /// False off Windows: automatic install is a Windows-only code path.
    pub supported: bool,
    /// Whether `tiri.crx` + `extension-id.txt` shipped with the app.
    pub packaged: bool,
    pub extension_id: Option<String>,
    pub browsers: Vec<ExtensionBrowserState>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallPerBrowserResult {
    pub browser: BrowserId,
    pub label: String,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallExtensionResult {
    pub supported: bool,
    /// Stable staged location the registry entries point at.
    pub crx_path: Option<String>,
    pub results: Vec<InstallPerBrowserResult>,
    /// True when at least one browser was registered: restart it to finish.
    pub restart_required: bool,
}

/// Everything the extension helpers need from the host app.
#[derive(Debug, Clone)]
pub struct ExtensionEnv {
    /// `%APPDATA%\...` app data directory; the stable install location hangs
    /// off this, not off the build output.
    pub app_data_dir: PathBuf,
    /// Packaged `<resources>/assets`, or the repo resource folder in
    /// development.
    pub resources_dir: PathBuf,
    /// `%LOCALAPPDATA%`, used only to detect browsers.
    pub local_app_data: PathBuf,
}

pub fn extension_status(
    env: &ExtensionEnv,
    writer: &mut dyn RegistryWriter,
    exists: &dyn Fn(&Path) -> bool,
) -> ExtensionStatusResult {
    if !cfg!(windows) {
        return ExtensionStatusResult {
            supported: false,
            packaged: false,
            extension_id: None,
            browsers: Vec::new(),
        };
    }
    let identity = read_extension_identity(&env.resources_dir).ok().flatten();
    let stable_crx = stable_crx_path(&env.app_data_dir).ok();
    let detected = detect_browsers(&env.local_app_data, exists);
    let extension_id = identity.as_ref().map(|identity| identity.id.clone());
    let current_version = identity.as_ref().map(|identity| identity.version.clone());
    let mut browsers = Vec::with_capacity(BROWSER_DEFS.len());
    for def in BROWSER_DEFS {
        let mut registered = false;
        let mut registered_version = None;
        if let (Some(identity), Some(stable_crx)) = (&identity, &stable_crx) {
            let key = format!(r"HKCU\{}\{}", def.registry_root, identity.id);
            let registered_path = writer.read_value(&key, "path").ok().flatten();
            registered_version = writer.read_value(&key, "version").ok().flatten();
            let stable = stable_crx.to_string_lossy();
            registered = registered_version.as_deref() == Some(identity.version.as_str())
                && registered_path
                    .as_deref()
                    .is_some_and(|path| path.eq_ignore_ascii_case(&stable));
        }
        browsers.push(ExtensionBrowserState {
            browser: def.id,
            label: def.label.to_string(),
            detected: detected.contains(&def.id),
            registered,
            registered_version,
            current_version: current_version.clone(),
        });
    }
    ExtensionStatusResult {
        supported: true,
        packaged: identity.is_some(),
        extension_id,
        browsers,
    }
}

/// Stages the packed CRX into the stable app-data location and registers it
/// with the requested browsers (all detected browsers when `browsers` is
/// empty). Only documented `Extensions\<id>` keys are written.
pub fn install_extension(
    env: &ExtensionEnv,
    browsers: &[BrowserId],
    writer: &mut dyn RegistryWriter,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<InstallExtensionResult, ExtensionInstallError> {
    if !cfg!(windows) {
        return Ok(InstallExtensionResult {
            supported: false,
            crx_path: None,
            results: Vec::new(),
            restart_required: false,
        });
    }
    let identity = read_extension_identity(&env.resources_dir)?
        .ok_or(ExtensionInstallError::MissingExtensionPackage)?;

    // Stage to the stable location first: the registry must reference a path
    // that survives updates, not the build tree or a temp dir.
    let stable_crx = stable_crx_path(&env.app_data_dir)?;
    if let Some(parent) = stable_crx.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&identity.crx_source, &stable_crx)?;

    let wanted: Vec<BrowserId> = if browsers.is_empty() {
        detect_browsers(&env.local_app_data, exists)
    } else {
        browsers.to_vec()
    };
    let mut results = Vec::new();
    for command in build_reg_commands(&identity.id, &stable_crx, &identity.version)? {
        if !wanted.contains(&command.browser) {
            continue;
        }
        let label = browser_def(command.browser).label.to_string();
        let outcome = command.values.iter().try_for_each(|value| {
            writer.write_value(&command.key, value.name, &value.data)
        });
        results.push(match outcome {
            Ok(()) => InstallPerBrowserResult {
                browser: command.browser,
                label,
                ok: true,
                error: None,
            },
            Err(error) => InstallPerBrowserResult {
                browser: command.browser,
                label,
                ok: false,
                error: Some(error),
            },
        });
    }
    let restart_required = results.iter().any(|result| result.ok);
    Ok(InstallExtensionResult {
        supported: true,
        crx_path: Some(stable_crx.to_string_lossy().into_owned()),
        results,
        restart_required,
    })
}

// --- setup guide ------------------------------------------------------------------

fn find_extension_root(resources_dir: &Path) -> Option<PathBuf> {
    candidate_asset_dirs(resources_dir)
        .into_iter()
        .find(|dir| dir.join("chrome").join("manifest.json").is_file())
}

fn copy_dir(source: &Path, target: &Path) -> Result<(), ExtensionInstallError> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            // Never follow a link out of the asset root.
            continue;
        }
        let target_path = target.join(entry.file_name());
        if !target_path.starts_with(target) {
            return Err(ExtensionInstallError::InvalidInput(
                "Path escapes its base directory".to_string(),
            ));
        }
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target_path)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target_path)?;
        }
    }
    Ok(())
}

/// Copies the unpacked extension and the manual-install guide into
/// `<desktop>/Moth Chrome Extension Setup` and returns that folder.
pub fn prepare_extension_setup(
    desktop_dir: &Path,
    resources_dir: &Path,
) -> Result<PathBuf, ExtensionInstallError> {
    let source_root =
        find_extension_root(resources_dir).ok_or(ExtensionInstallError::MissingSetupSource)?;
    let target_root = resolve_within(desktop_dir, &[SETUP_FOLDER_NAME])?;
    let extension_target = resolve_within(&target_root, &[EXTENSION_DIR_NAME])?;
    std::fs::create_dir_all(&target_root)?;
    copy_dir(&source_root.join("chrome"), &extension_target)?;
    for filename in SETUP_GUIDE_FILES {
        let guide = resolve_within(&source_root.join("setup-guide"), &[filename])?;
        let content =
            std::fs::read(&guide).map_err(|_| ExtensionInstallError::MissingSetupGuide(filename))?;
        let target = resolve_within(&target_root, &[filename])?;
        std::fs::write(target, content)?;
    }
    Ok(target_root)
}

// --- errors -------------------------------------------------------------------------

#[derive(Debug)]
pub enum ExtensionInstallError {
    InvalidInput(String),
    InvalidManifest(String),
    Io(std::io::Error),
    MissingExtensionPackage,
    MissingSetupSource,
    MissingSetupGuide(&'static str),
}

impl fmt::Display for ExtensionInstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::InvalidManifest(message) => formatter.write_str(message),
            Self::Io(error) => write!(formatter, "{error}"),
            Self::MissingExtensionPackage => formatter.write_str(
                "The packed extension is missing (no tiri.crx / extension-id.txt alongside the app). Pack the extension, then rebuild.",
            ),
            Self::MissingSetupSource => formatter
                .write_str("The Chrome extension files are missing from this app build."),
            Self::MissingSetupGuide(filename) => {
                write!(formatter, "The Chrome extension setup guide is missing: {filename}")
            }
        }
    }
}

impl std::error::Error for ExtensionInstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ExtensionInstallError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// In-memory registry: tests never touch the machine's real hive.
    #[derive(Default)]
    struct FakeRegistry {
        values: HashMap<(String, String), String>,
        writes: Vec<(String, String, String)>,
    }

    impl RegistryWriter for FakeRegistry {
        fn write_value(&mut self, key: &str, name: &str, value: &str) -> Result<(), String> {
            self.writes
                .push((key.to_string(), name.to_string(), value.to_string()));
            self.values
                .insert((key.to_string(), name.to_string()), value.to_string());
            Ok(())
        }

        fn read_value(&mut self, key: &str, name: &str) -> Result<Option<String>, String> {
            Ok(self
                .values
                .get(&(key.to_string(), name.to_string()))
                .cloned())
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "moth-extension-{tag}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_package(resources: &Path, id: &str, version: &str) {
        let root = resources.join("browser-extension");
        std::fs::create_dir_all(root.join("chrome")).expect("create chrome dir");
        std::fs::write(root.join(EXTENSION_ID_FILE), id).expect("write id");
        std::fs::write(
            root.join("chrome").join("manifest.json"),
            format!(r#"{{"manifest_version":3,"version":"{version}"}}"#),
        )
        .expect("write manifest");
        std::fs::write(root.join(CRX_FILE_NAME), b"crx-bytes").expect("write crx");
    }

    fn env(root: &Path) -> ExtensionEnv {
        ExtensionEnv {
            app_data_dir: root.join("appdata"),
            resources_dir: root.join("resources"),
            local_app_data: root.join("localappdata"),
        }
    }

    #[test]
    fn browser_detection_uses_user_data_directories() {
        let local = PathBuf::from(r"C:\Users\tester\AppData\Local");
        let chrome = local.join("Google").join("Chrome").join("User Data");
        let brave = local
            .join("BraveSoftware")
            .join("Brave-Browser")
            .join("User Data");
        let exists = move |path: &Path| path == chrome || path == brave;
        assert_eq!(
            detect_browsers(&local, &exists),
            vec![BrowserId::Chrome, BrowserId::Brave]
        );
        assert_eq!(detect_browsers(&local, &|_: &Path| false), Vec::new());
    }

    #[test]
    fn registry_commands_target_documented_keys_and_values() {
        let id = "a".repeat(32);
        let crx = std::env::temp_dir().join("tiri.crx");
        let commands = build_reg_commands(&id, &crx, "1.2.3").expect("valid commands");
        assert_eq!(commands.len(), BROWSER_DEFS.len());
        let chrome = commands
            .iter()
            .find(|command| command.browser == BrowserId::Chrome)
            .expect("chrome command");
        assert_eq!(
            chrome.key,
            format!(r"HKCU\Software\Google\Chrome\Extensions\{id}")
        );
        assert_eq!(chrome.values[0].name, "path");
        assert_eq!(chrome.values[0].data, crx.to_string_lossy());
        assert_eq!(chrome.values[1].name, "version");
        assert_eq!(chrome.values[1].data, "1.2.3");
        let edge = commands
            .iter()
            .find(|command| command.browser == BrowserId::Edge)
            .expect("edge command");
        assert_eq!(
            edge.key,
            format!(r"HKCU\Software\Microsoft\Edge\Extensions\{id}")
        );
        let brave = commands
            .iter()
            .find(|command| command.browser == BrowserId::Brave)
            .expect("brave command");
        assert_eq!(
            brave.key,
            format!(r"HKCU\Software\BraveSoftware\Brave\Extensions\{id}")
        );

        assert!(build_reg_commands("z".repeat(32).as_str(), &crx, "1.2.3").is_err());
        assert!(build_reg_commands("short", &crx, "1.2.3").is_err());
        assert!(build_reg_commands(&id, Path::new("relative.txt"), "1.2.3").is_err());
        assert!(build_reg_commands(&id, &crx, "1.2").is_err());
        assert!(build_reg_commands(&id, &crx, "1.a.3").is_err());
    }

    #[test]
    fn only_documented_extension_keys_are_writable() {
        let id = "a".repeat(32);
        for root in [
            r"HKCU\Software\Google\Chrome\Extensions",
            r"HKCU\Software\Microsoft\Edge\Extensions",
            r"HKCU\Software\BraveSoftware\Brave\Extensions",
        ] {
            assert!(is_documented_registry_key(&format!("{root}\\{id}")));
        }
        assert!(!is_documented_registry_key(&format!(
            r"HKCU\Software\Evil\Extensions\{id}"
        )));
        assert!(!is_documented_registry_key(&format!(
            r"HKLM\Software\Google\Chrome\Extensions\{id}"
        )));
        assert!(!is_documented_registry_key(&format!(
            r"HKCU\Software\Google\Chrome\Extensions\{}",
            "z".repeat(32)
        )));
        assert!(!is_documented_registry_key(
            r"HKCU\Software\Google\Chrome\Extensions"
        ));
    }

    #[test]
    fn reg_query_output_parsing_extracts_reg_sz_data() {
        let output = "\r\nHKEY_CURRENT_USER\\Software\\Google\\Chrome\\Extensions\\abc\r\n    path    REG_SZ    C:\\Users\\tester\\AppData\\Roaming\\moth\\extension\\tiri.crx\r\n\r\n";
        assert_eq!(
            parse_reg_sz(output),
            Some(r"C:\Users\tester\AppData\Roaming\moth\extension\tiri.crx".to_string())
        );
        assert_eq!(parse_reg_sz("no values here"), None);
        assert_eq!(parse_reg_sz("path REG_SZ "), None);
    }

    #[test]
    fn status_shape_reports_registration_per_browser() {
        let root = TempDir::new("status");
        let env = env(root.path());
        write_package(&env.resources_dir, &"a".repeat(32), "1.0.0");
        let stable = stable_crx_path(&env.app_data_dir).expect("stable path");
        let chrome_key = format!(
            r"HKCU\Software\Google\Chrome\Extensions\{}",
            "a".repeat(32)
        );
        let edge_key = format!(
            r"HKCU\Software\Microsoft\Edge\Extensions\{}",
            "a".repeat(32)
        );
        let mut registry = FakeRegistry::default();
        registry.values.insert(
            (chrome_key.clone(), "path".to_string()),
            stable.to_string_lossy().into_owned(),
        );
        registry
            .values
            .insert((chrome_key, "version".to_string()), "1.0.0".to_string());
        registry.values.insert(
            (edge_key.clone(), "path".to_string()),
            stable.to_string_lossy().into_owned(),
        );
        registry
            .values
            .insert((edge_key, "version".to_string()), "0.9.0".to_string());

        let chrome_dir = env
            .local_app_data
            .join("Google")
            .join("Chrome")
            .join("User Data");
        let exists = move |path: &Path| path == chrome_dir;
        let status = extension_status(&env, &mut registry, &exists);
        if cfg!(windows) {
            assert!(status.supported);
            assert!(status.packaged);
            assert_eq!(status.extension_id, Some("a".repeat(32)));
            let chrome = status
                .browsers
                .iter()
                .find(|browser| browser.browser == BrowserId::Chrome)
                .expect("chrome state");
            assert!(chrome.detected);
            assert!(chrome.registered);
            assert_eq!(chrome.registered_version.as_deref(), Some("1.0.0"));
            assert_eq!(chrome.current_version.as_deref(), Some("1.0.0"));
            let edge = status
                .browsers
                .iter()
                .find(|browser| browser.browser == BrowserId::Edge)
                .expect("edge state");
            assert!(!edge.detected);
            assert!(!edge.registered, "a stale version is not registered");
            assert_eq!(edge.registered_version.as_deref(), Some("0.9.0"));
            let brave = status
                .browsers
                .iter()
                .find(|browser| browser.browser == BrowserId::Brave)
                .expect("brave state");
            assert!(!brave.registered);
            assert_eq!(brave.registered_version, None);
        } else {
            assert!(!status.supported);
            assert!(status.browsers.is_empty());
        }
    }

    #[test]
    fn status_without_a_packed_extension_reports_not_packaged() {
        let root = TempDir::new("unpackaged");
        let env = env(root.path());
        let mut registry = FakeRegistry::default();
        let status = extension_status(&env, &mut registry, &|_: &Path| true);
        if cfg!(windows) {
            assert!(status.supported);
            assert!(!status.packaged);
            assert_eq!(status.extension_id, None);
            assert!(status
                .browsers
                .iter()
                .all(|browser| !browser.registered && browser.current_version.is_none()));
        }
    }

    #[test]
    fn install_stages_the_crx_and_only_writes_requested_browsers() {
        if !cfg!(windows) {
            return;
        }
        let root = TempDir::new("install");
        let env = env(root.path());
        write_package(&env.resources_dir, &"b".repeat(32), "2.0.0");
        let mut registry = FakeRegistry::default();
        let result = install_extension(
            &env,
            &[BrowserId::Chrome],
            &mut registry,
            &|_: &Path| true,
        )
        .expect("install");
        assert!(result.supported);
        assert!(result.restart_required);
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].browser, BrowserId::Chrome);
        assert!(result.results[0].ok);

        let stable = stable_crx_path(&env.app_data_dir).expect("stable path");
        assert_eq!(
            std::fs::read(&stable).expect("staged crx"),
            b"crx-bytes".to_vec()
        );
        assert_eq!(result.crx_path, Some(stable.to_string_lossy().into_owned()));
        assert_eq!(registry.writes.len(), 2);
        for (key, name, value) in &registry.writes {
            assert_eq!(
                key,
                &format!(r"HKCU\Software\Google\Chrome\Extensions\{}", "b".repeat(32))
            );
            match name.as_str() {
                "path" => assert_eq!(value, &stable.to_string_lossy()),
                "version" => assert_eq!(value, "2.0.0"),
                other => panic!("unexpected registry value {other}"),
            }
        }
    }

    #[test]
    fn install_without_a_package_is_an_error() {
        if !cfg!(windows) {
            return;
        }
        let root = TempDir::new("install-missing");
        let env = env(root.path());
        let mut registry = FakeRegistry::default();
        let result = install_extension(&env, &[], &mut registry, &|_: &Path| true);
        assert!(matches!(
            result,
            Err(ExtensionInstallError::MissingExtensionPackage)
        ));
        assert!(registry.writes.is_empty());
    }

    #[test]
    fn prepare_setup_copies_the_extension_and_guide() {
        let root = TempDir::new("setup");
        let resources = root.path().join("resources");
        let desktop = root.path().join("desktop");
        write_package(&resources, &"a".repeat(32), "1.0.0");
        let guide = resources.join("browser-extension").join("setup-guide");
        std::fs::create_dir_all(&guide).expect("create guide dir");
        for file in SETUP_GUIDE_FILES {
            std::fs::write(guide.join(file), file.as_bytes()).expect("write guide");
        }
        let folder = prepare_extension_setup(&desktop, &resources).expect("prepare setup");
        assert_eq!(folder, desktop.join(SETUP_FOLDER_NAME));
        // Node's `cp(source/chrome, target)` semantics: the target directory
        // receives the contents of `chrome/`.
        assert!(folder.join("extension").join("manifest.json").is_file());
        for file in SETUP_GUIDE_FILES {
            assert_eq!(
                std::fs::read(folder.join(file)).expect("read copied guide"),
                file.as_bytes()
            );
        }
    }

    #[test]
    fn resolve_within_rejects_escaping_segments() {
        let base = std::env::temp_dir();
        assert!(resolve_within(&base, &["extension", "tiri.crx"]).is_ok());
        assert!(resolve_within(&base, &["..", "escape"]).is_err());
        assert!(resolve_within(&base, &["extension", "..", "..", "escape"]).is_err());
        assert!(resolve_within(&base, &[""]).is_err());
    }
}
