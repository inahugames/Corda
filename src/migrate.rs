//! One-time move from the OpenDS name to Corda.
//!
//! Runs before anything reads settings. Only acts when the Corda data folder
//! does not exist yet and an OpenDS one does, so it never overwrites anything.
use std::path::{Path, PathBuf};

fn local(name: &str) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join(name))
}

pub fn run() {
    let (Some(old), Some(new)) = (local("OpenDS"), local("Corda")) else {
        return;
    };
    if new.exists() || !old.is_dir() {
        return;
    }
    if migrate_folder(&old, &new).is_ok() {
        MOVED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

static MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Second half, run once languages are loaded (its errors are translated).
pub fn finish() {
    if MOVED.load(std::sync::atomic::Ordering::Relaxed) {
        migrate_startup();
    }
}

/// Copies what the app needs: settings (renamed), the HidHide recovery
/// journal and any extra language files. Logs, downloads and measurements stay.
fn migrate_folder(old: &Path, new: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(new)?;
    let ini = old.join("opends.ini");
    if ini.is_file() {
        std::fs::copy(&ini, new.join("corda.ini"))?;
    }
    let journal = old.join("hidhide-state.txt");
    if journal.is_file() {
        std::fs::copy(&journal, new.join("hidhide-state.txt"))?;
    }
    copy_dir(&old.join("locales"), &new.join("locales"))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Replaces an OpenDS "start with Windows" entry with Corda's.
fn migrate_startup() {
    if crate::startup::enabled_named(crate::startup::LEGACY_NAME) == Ok(true)
        && crate::startup::set_enabled(true).is_ok()
    {
        let _ = crate::startup::set_named(crate::startup::LEGACY_NAME, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copies_settings_journal_and_languages() {
        let root = std::env::temp_dir().join(format!("corda-migrate-{}", std::process::id()));
        let (old, new) = (root.join("OpenDS"), root.join("Corda"));
        std::fs::create_dir_all(old.join("locales")).unwrap();
        std::fs::write(old.join("opends.ini"), "[opends]\nport=1\n").unwrap();
        std::fs::write(old.join("hidhide-state.txt"), "j").unwrap();
        std::fs::write(old.join("locales/de.ftl"), "x").unwrap();
        migrate_folder(&old, &new).unwrap();
        assert_eq!(
            std::fs::read_to_string(new.join("corda.ini")).unwrap(),
            "[opends]\nport=1\n"
        );
        assert!(new.join("hidhide-state.txt").is_file());
        assert!(new.join("locales/de.ftl").is_file());
        let _ = std::fs::remove_dir_all(root);
    }
}
