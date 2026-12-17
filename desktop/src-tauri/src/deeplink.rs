//! Per-user Windows registration of the `moth://` URL protocol.
//!
//! Browsers resolve a custom scheme through `HKCU\Software\Classes\<scheme>`,
//! so the shell owns that tree: a display name on the key's default value, the
//! `URL Protocol` marker, and the launch command below `shell\open\command`.
//!
//! Structure mirrors `moth-ingest`'s extension install: the layout and the
//! command string are pure, every real registry side effect goes through the
//! [`Registry`] trait, and tests inject an in-memory map so no test ever
//! touches the machine's registry.

use std::path::Path;

use moth_ingest::extension_install::parse_reg_sz;

/// URL scheme registered for the shell.
pub const PROTOCOL: &str = "moth";

/// Root of the per-user protocol registration.
pub const CLASSES_KEY: &str = r"HKCU\Software\Classes\moth";

/// Where browsers look up the launch command for `moth://` links.
const COMMAND_KEY: &str = r"HKCU\Software\Classes\moth\shell\open\command";

/// Display name Explorer shows for the protocol.
const CLASSES_DESCRIPTION: &str = "URL:Moth Download Manager";

/// Marker value that turns a `Classes` key into a URL protocol handler.
const URL_PROTOCOL_VALUE: &str = "URL Protocol";

/// The only platform this module can write to.
const WINDOWS_ONLY: &str = "Deep link registration is only supported on Windows";

/// Minimal registry surface. The real implementation shells out to
/// `reg.exe`; tests supply an in-memory map so no test ever writes the
/// machine's registry.
pub trait Registry {
    /// `name` None means the key's default value.
    fn write_value(&mut self, key: &str, name: Option<&str>, value: &str) -> Result<(), String>;
    /// `name` None reads the key's default value. A missing key or value is
    /// `Ok(None)`, not an error.
    fn read_value(&mut self, key: &str, name: Option<&str>) -> Result<Option<String>, String>;
    /// Removes `key` and everything below it.
    fn delete_tree(&mut self, key: &str) -> Result<(), String>;
}

fn ensure_windows() -> Result<(), String> {
    if cfg!(windows) {
        Ok(())
    } else {
        Err(WINDOWS_ONLY.to_string())
    }
}

fn reg(args: &[&str]) -> Result<std::process::Output, String> {
    std::process::Command::new("reg.exe")
        .args(args)
        .output()
        .map_err(|error| format!("Could not run reg.exe: {error}"))
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

/// The real registry, through `reg.exe` (the same mechanism as the
/// TypeScript app). Windows-only at runtime; other platforms get an error.
#[derive(Debug, Default)]
pub struct RegExeRegistry;

impl RegExeRegistry {
    pub fn new() -> Self {
        Self
    }
}

impl Registry for RegExeRegistry {
    fn write_value(&mut self, key: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        ensure_windows()?;
        let mut args = vec!["add", key];
        match name {
            Some(name) => args.extend(["/v", name]),
            None => args.push("/ve"),
        }
        args.extend(["/t", "REG_SZ", "/d", value, "/f"]);
        let output = reg(&args)?;
        if !output.status.success() {
            return Err(format!("reg.exe add failed: {}", stderr(&output)));
        }
        Ok(())
    }

    fn read_value(&mut self, key: &str, name: Option<&str>) -> Result<Option<String>, String> {
        ensure_windows()?;
        let mut args = vec!["query", key];
        match name {
            Some(name) => args.extend(["/v", name]),
            None => args.push("/ve"),
        }
        let output = reg(&args)?;
        if !output.status.success() {
            // reg.exe exits non-zero for a missing key or value; both mean
            // "not set", which is a valid answer here.
            return Ok(None);
        }
        Ok(parse_reg_sz(&String::from_utf8_lossy(&output.stdout)))
    }

    fn delete_tree(&mut self, key: &str) -> Result<(), String> {
        ensure_windows()?;
        let output = reg(&["delete", key, "/f"])?;
        if output.status.success() {
            return Ok(());
        }
        // Deleting a key that is already gone keeps unregister idempotent.
        let probe = reg(&["query", key])?;
        if !probe.status.success() {
            return Ok(());
        }
        Err(format!("reg.exe delete failed: {}", stderr(&output)))
    }
}

/// `"<exe>" "%1"` with Windows quoting. Pure.
pub fn command_for(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// Splits a registry launch command into its executable and argument tail.
/// Both `"C:\path with spaces\app.exe" "%1"` and the bare `app.exe %1` form
/// are understood. Pure.
fn split_command(command: &str) -> Option<(String, &str)> {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('"') {
        let end = rest.find('"')?;
        Some((rest[..end].to_string(), &rest[end + 1..]))
    } else {
        let mut parts = command.splitn(2, char::is_whitespace);
        let exe = parts.next().filter(|part| !part.is_empty())?;
        Some((exe.to_string(), parts.next().unwrap_or("")))
    }
}

/// True when `command` launches `exe` and forwards the URL argument.
fn command_points_at(command: &str, exe: &Path) -> bool {
    let Some((registered, arguments)) = split_command(command) else {
        return false;
    };
    registered.to_lowercase() == exe.to_string_lossy().to_lowercase() && arguments.contains("%1")
}

/// True when the command value points at this exe (case-insensitive path
/// compare) and passes "%1".
pub fn is_registered(registry: &mut impl Registry, exe: &Path) -> Result<bool, String> {
    let Some(command) = registry.read_value(COMMAND_KEY, None)? else {
        return Ok(false);
    };
    Ok(command_points_at(&command, exe))
}

/// Idempotent; writes default value "URL:Moth Download Manager",
/// "URL Protocol" = "", and shell\open\command default = command_for(exe).
pub fn register(registry: &mut impl Registry, exe: &Path) -> Result<(), String> {
    // Clear a stale tree first so values from an older registration cannot
    // survive next to the new ones.
    unregister(registry)?;
    registry.write_value(CLASSES_KEY, None, CLASSES_DESCRIPTION)?;
    registry.write_value(CLASSES_KEY, Some(URL_PROTOCOL_VALUE), "")?;
    registry.write_value(COMMAND_KEY, None, &command_for(exe))?;
    Ok(())
}

/// Removes the whole HKCU\Software\Classes\moth tree.
pub fn unregister(registry: &mut impl Registry) -> Result<(), String> {
    registry.delete_tree(CLASSES_KEY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    /// In-memory stand-in for the machine registry: no test ever writes the
    /// real one.
    #[derive(Default)]
    struct MemoryRegistry {
        values: HashMap<(String, Option<String>), String>,
    }

    impl Registry for MemoryRegistry {
        fn write_value(
            &mut self,
            key: &str,
            name: Option<&str>,
            value: &str,
        ) -> Result<(), String> {
            self.values.insert(
                (key.to_string(), name.map(str::to_string)),
                value.to_string(),
            );
            Ok(())
        }

        fn read_value(&mut self, key: &str, name: Option<&str>) -> Result<Option<String>, String> {
            Ok(self
                .values
                .get(&(key.to_string(), name.map(str::to_string)))
                .cloned())
        }

        fn delete_tree(&mut self, key: &str) -> Result<(), String> {
            let subtree = format!("{key}\\");
            self.values
                .retain(|(stored, _), _| stored != key && !stored.starts_with(&subtree));
            Ok(())
        }
    }

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Program Files\Moth\Moth.exe")
    }

    #[test]
    fn command_for_quotes_a_path_with_spaces() {
        assert_eq!(
            command_for(Path::new(r"C:\Program Files\Moth\Moth.exe")),
            r#""C:\Program Files\Moth\Moth.exe" "%1""#
        );
    }

    #[test]
    fn is_registered_is_false_before_registration() {
        let mut registry = MemoryRegistry::default();
        assert!(!is_registered(&mut registry, &exe()).unwrap());
    }

    #[test]
    fn register_then_is_registered() {
        let mut registry = MemoryRegistry::default();
        register(&mut registry, &exe()).unwrap();
        assert!(is_registered(&mut registry, &exe()).unwrap());
    }

    #[test]
    fn is_registered_is_false_for_a_different_exe() {
        let mut registry = MemoryRegistry::default();
        register(&mut registry, &exe()).unwrap();
        assert!(!is_registered(&mut registry, Path::new(r"C:\Other\Moth.exe")).unwrap());
    }

    #[test]
    fn is_registered_compares_the_path_case_insensitively() {
        let mut registry = MemoryRegistry::default();
        register(&mut registry, &exe()).unwrap();
        assert!(
            is_registered(&mut registry, Path::new(r"c:\program files\moth\MOTH.EXE")).unwrap()
        );
    }

    #[test]
    fn is_registered_requires_the_percent_one_argument() {
        let mut registry = MemoryRegistry::default();
        registry
            .write_value(COMMAND_KEY, None, &format!("\"{}\"", exe().display()))
            .unwrap();
        assert!(!is_registered(&mut registry, &exe()).unwrap());
    }

    #[test]
    fn re_register_overwrites_the_old_command() {
        let mut registry = MemoryRegistry::default();
        let old = Path::new(r"C:\Old\Moth.exe");
        let new = Path::new(r"C:\New\Moth.exe");
        register(&mut registry, old).unwrap();
        register(&mut registry, new).unwrap();
        assert!(is_registered(&mut registry, new).unwrap());
        assert!(!is_registered(&mut registry, old).unwrap());
        let expected = command_for(new);
        assert_eq!(
            registry.read_value(COMMAND_KEY, None).unwrap().as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn unregister_clears_the_tree() {
        let mut registry = MemoryRegistry::default();
        register(&mut registry, &exe()).unwrap();
        unregister(&mut registry).unwrap();
        assert!(!is_registered(&mut registry, &exe()).unwrap());
        assert!(registry.values.is_empty());
    }

    #[test]
    fn unregister_removes_only_the_moth_tree() {
        let mut registry = MemoryRegistry::default();
        registry
            .write_value(r"HKCU\Software\Classes\other", None, "keep")
            .unwrap();
        register(&mut registry, &exe()).unwrap();
        unregister(&mut registry).unwrap();
        assert_eq!(
            registry
                .read_value(r"HKCU\Software\Classes\other", None)
                .unwrap()
                .as_deref(),
            Some("keep")
        );
    }

    #[test]
    fn default_and_named_values_are_stored_separately() {
        let mut registry = MemoryRegistry::default();
        registry.write_value(CLASSES_KEY, None, "default").unwrap();
        registry
            .write_value(CLASSES_KEY, Some("URL Protocol"), "named")
            .unwrap();
        assert_eq!(
            registry.read_value(CLASSES_KEY, None).unwrap().as_deref(),
            Some("default")
        );
        assert_eq!(
            registry
                .read_value(CLASSES_KEY, Some("URL Protocol"))
                .unwrap()
                .as_deref(),
            Some("named")
        );
    }

    #[test]
    fn register_writes_the_documented_layout() {
        let mut registry = MemoryRegistry::default();
        register(&mut registry, &exe()).unwrap();
        assert!(CLASSES_KEY.ends_with(PROTOCOL));
        assert_eq!(
            registry.read_value(CLASSES_KEY, None).unwrap().as_deref(),
            Some("URL:Moth Download Manager")
        );
        assert_eq!(
            registry
                .read_value(CLASSES_KEY, Some("URL Protocol"))
                .unwrap()
                .as_deref(),
            Some("")
        );
        let expected = command_for(&exe());
        assert_eq!(
            registry.read_value(COMMAND_KEY, None).unwrap().as_deref(),
            Some(expected.as_str())
        );
    }
}
