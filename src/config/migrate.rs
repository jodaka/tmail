//! One-time migration of a legacy shared configuration (Himalaya 2.x).
//!
//! Himalaya 3 refuses unknown configuration keys, so the `[tmail]` table
//! can no longer live beside `[accounts.*]` in the Himalaya file. This
//! module moves that table into tmail's own file, format-preserving where
//! `toml_edit` allows it, and leaves the Himalaya file account-only.
//!
//! The operation is deliberately conservative: both files are backed up
//! before any write, an existing `[tmail]` table in the destination is
//! refused unless `--force` is passed, and a failure leaves the legacy
//! file untouched whenever the destination could not be written first.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item};

use crate::config::write::{resolve_write_target, write_document, write_existing_atomically};

/// What `migrate` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    /// Tmail's own config file (the destination).
    pub tmail_path: PathBuf,
    /// The Himalaya config file the settings came from.
    pub himalaya_path: PathBuf,
    /// Whether the destination file was created by this run.
    pub created: bool,
    /// Whether anything moved. `false` means the source held no `[tmail]`
    /// table (already migrated, or never shared).
    pub changed: bool,
    /// The `[tmail].himalaya_config` value written, when the source was
    /// not one of the well-known Himalaya paths.
    pub himalaya_config_key: Option<String>,
    /// The backup files written before the changes.
    pub backups: Vec<PathBuf>,
}

/// Move the `[tmail]` table of `legacy` into `tmail_target`.
///
/// `force` replaces a `[tmail]` table the destination already holds;
/// without it the migration refuses rather than silently dropping the
/// user's current settings. The source file is rewritten in place with
/// the table removed and a pointer comment appended.
pub fn migrate(legacy: &Path, tmail_target: &Path, force: bool) -> Result<MigrateReport, String> {
    let legacy_text = std::fs::read_to_string(legacy).map_err(|err| {
        format!(
            "legacy config {} could not be read: {err}",
            legacy.display()
        )
    })?;
    let mut legacy_doc: DocumentMut = legacy_text.parse::<DocumentMut>().map_err(|err| {
        format!(
            "legacy config {} is not valid TOML: {}",
            legacy.display(),
            crate::domain::sanitize::sanitize(&err.to_string())
        )
    })?;

    if same_path(legacy, tmail_target) {
        return Err(format!(
            "the legacy config and tmail's config resolve to the same file ({}); \
             pass a different destination with TMAIL_CONFIG",
            legacy.display()
        ));
    }

    let Some(mut tmail_item) = legacy_doc.remove("tmail") else {
        return Ok(MigrateReport {
            tmail_path: tmail_target.to_path_buf(),
            himalaya_path: legacy.to_path_buf(),
            created: false,
            changed: false,
            himalaya_config_key: None,
            backups: Vec::new(),
        });
    };

    let created = !tmail_target.exists();
    let mut target_doc = if created {
        DocumentMut::new()
    } else {
        let text = std::fs::read_to_string(tmail_target).map_err(|err| {
            format!(
                "tmail config {} could not be read: {err}",
                tmail_target.display()
            )
        })?;
        text.parse::<DocumentMut>().map_err(|err| {
            format!(
                "tmail config {} is not valid TOML: {}",
                tmail_target.display(),
                crate::domain::sanitize::sanitize(&err.to_string())
            )
        })?
    };

    if target_doc.get("tmail").is_some() && !force {
        return Err(format!(
            "tmail config {} already holds a [tmail] table; rerun with --force to replace it",
            tmail_target.display()
        ));
    }

    // Keep using a non-default Himalaya location: the account file stays
    // where the user keeps it, and tmail learns the path from its own
    // config. A `himalaya_config` the legacy table already carried wins.
    let himalaya_config_key = configured_override(&tmail_item)
        .or_else(|| (!is_default_himalaya_path(legacy)).then(|| absolute_display(legacy)));
    if let Some(key) = himalaya_config_key.as_deref() {
        let table = tmail_item
            .as_table_mut()
            .ok_or_else(|| String::from("the legacy [tmail] table is not a table"))?;
        // The incoming table wins over anything the destination held (it
        // is about to replace it, `--force` included); a pin the legacy
        // table already carried is kept.
        if table.get("himalaya_config").is_none() {
            table.insert("himalaya_config", toml_edit::value(key));
        }
    }

    // Backups before any write: losing settings is worse than a failed
    // migration.
    let mut backups = Vec::new();
    backups.push(backup(legacy)?);
    let target_backup = if created {
        None
    } else {
        Some(backup(tmail_target)?)
    };
    if let Some(path) = &target_backup {
        backups.push(path.clone());
    }

    target_doc.insert("tmail", tmail_item);
    let target = resolve_write_target(tmail_target)?;
    write_document(&target, &target_doc, created, false)?;

    // The source keeps its accounts and gains a pointer to the new file.
    // Appending the comment after rendering avoids wrestling with table
    // decor and keeps the file valid TOML.
    let mut legacy_out = legacy_doc.to_string();
    if !legacy_out.ends_with('\n') {
        legacy_out.push('\n');
    }
    legacy_out.push_str(&format!(
        "\n# [tmail] settings moved to {} by `tmail --migrate`\n",
        tmail_target.display()
    ));
    let source = resolve_write_target(legacy)?;
    if let Err(err) = write_existing_atomically(&source, legacy_out.as_bytes(), false) {
        // Two files cannot be renamed together: put the destination back
        // so a failed migration normally leaves neither file changed.
        let rollback = if created {
            // Remove the file we actually created, not the (possibly
            // symlinked) path the user named.
            std::fs::remove_file(&target)
        } else if let Some(backup) = &target_backup {
            std::fs::copy(backup, &target).map(|_| ())
        } else {
            Ok(())
        };
        return Err(match rollback {
            Ok(()) => format!("{err}; the migration was rolled back, both configs are unchanged"),
            Err(rollback) => format!(
                "{err}; ROLLBACK FAILED ({rollback}); inspect {} and {} and restore from the backups",
                legacy.display(),
                tmail_target.display()
            ),
        });
    }

    // Verify both sides before reporting success.
    let written: DocumentMut = std::fs::read_to_string(&target)
        .map_err(|err| format!("migrated tmail config could not be re-read: {err}"))?
        .parse()
        .map_err(|_| String::from("migrated tmail config does not parse"))?;
    if written.get("tmail").is_none() {
        return Err(String::from(
            "internal error: the migrated tmail config holds no [tmail] table",
        ));
    }
    let source_after: DocumentMut = std::fs::read_to_string(&source)
        .map_err(|err| format!("migrated Himalaya config could not be re-read: {err}"))?
        .parse()
        .map_err(|_| String::from("migrated Himalaya config does not parse"))?;
    if source_after.get("tmail").is_some() {
        return Err(String::from(
            "internal error: the migrated Himalaya config still holds a [tmail] table",
        ));
    }

    Ok(MigrateReport {
        tmail_path: tmail_target.to_path_buf(),
        himalaya_path: legacy.to_path_buf(),
        created,
        changed: true,
        himalaya_config_key,
        backups,
    })
}

/// The `himalaya_config` a legacy `[tmail]` table already sets, if any.
fn configured_override(item: &Item) -> Option<String> {
    item.as_table()?
        .get("himalaya_config")?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Write a sibling backup of `path`, returning its location. An existing
/// backup is never overwritten: a second migration (with `--force`) gets
/// the next suffix, so the original pre-migration content survives.
fn backup(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("cannot back up {}: no file name", path.display()))?;
    let base = format!("{name}.before-tmail-migrate");
    let mut backup = path.with_file_name(&base);
    let mut suffix = 2;
    while backup.exists() {
        backup = path.with_file_name(format!("{base}-{suffix}"));
        suffix += 1;
    }
    std::fs::copy(path, &backup)
        .map_err(|err| format!("could not back up {}: {err}", path.display()))?;
    Ok(backup)
}

/// Whether two paths name the same file, resolving symlinks when the
/// files exist and falling back to an absolute lexical comparison.
fn same_path(a: &Path, b: &Path) -> bool {
    normalize(a) == normalize(b)
}

fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `path` is one of the locations the Himalaya CLI finds on its
/// own (so no `himalaya_config` override is needed).
fn is_default_himalaya_path(path: &Path) -> bool {
    is_known_path(crate::config::himalaya_layer_paths(), path)
}

/// Whether `path` matches one of `candidates`, resolving symlinks when the
/// files exist.
fn is_known_path(candidates: impl IntoIterator<Item = PathBuf>, path: &Path) -> bool {
    candidates
        .into_iter()
        .any(|candidate| same_path(&candidate, path))
}

/// The absolute path as written into `[tmail].himalaya_config`.
fn absolute_display(path: &Path) -> String {
    normalize(path).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> &'static str {
        r#"# Shared config
[accounts.probe]
email = "probe@tmail.local"

[accounts.probe.mailbox.alias]
inbox = "INBOX"

[tmail]
account = "probe"
mouse = true

[tmail.theme]
name = "nord"
"#
    }

    #[test]
    fn moves_the_tmail_table_and_keeps_the_accounts() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(&legacy, shared()).unwrap();

        let report = migrate(&legacy, &target, false).unwrap();
        assert!(report.changed);
        assert!(report.created);
        assert!(report.himalaya_config_key.is_some());
        assert_eq!(report.backups.len(), 1);

        let tmail: DocumentMut = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        let table = tmail.get("tmail").unwrap().as_table().unwrap();
        assert_eq!(table.get("account").unwrap().as_str(), Some("probe"));
        assert_eq!(table.get("mouse").unwrap().as_bool(), Some(true));
        assert_eq!(
            table
                .get("theme")
                .and_then(Item::as_table)
                .and_then(|theme| theme.get("name"))
                .and_then(Item::as_str),
            Some("nord")
        );
        assert!(
            table
                .get("himalaya_config")
                .and_then(Item::as_str)
                .is_some_and(|value| value.ends_with("himalaya.toml"))
        );

        let himalaya: DocumentMut = std::fs::read_to_string(&legacy).unwrap().parse().unwrap();
        assert!(himalaya.get("tmail").is_none());
        assert!(himalaya.get("accounts").is_some());
        assert!(
            std::fs::read_to_string(&legacy)
                .unwrap()
                .contains("moved to")
        );
    }

    #[test]
    fn a_second_run_is_a_no_op() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(&legacy, shared()).unwrap();

        assert!(migrate(&legacy, &target, false).unwrap().changed);
        let report = migrate(&legacy, &target, false).unwrap();
        assert!(!report.changed);
        assert!(report.backups.is_empty());
    }

    #[test]
    fn an_existing_target_is_refused_without_force() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(&legacy, shared()).unwrap();
        std::fs::write(&target, "[tmail]\nmouse = false\n").unwrap();

        let err = migrate(&legacy, &target, false).unwrap_err();
        assert!(err.contains("--force"), "{err}");
        // Nothing changed.
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("mouse = false")
        );
        assert!(
            std::fs::read_to_string(&legacy)
                .unwrap()
                .contains("[tmail]")
        );

        let report = migrate(&legacy, &target, true).unwrap();
        assert!(report.changed);
        assert!(!report.created);
        let tmail: DocumentMut = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert_eq!(
            tmail
                .get("tmail")
                .and_then(Item::as_table)
                .and_then(|table| table.get("mouse"))
                .and_then(Item::as_bool),
            Some(true)
        );
    }

    #[test]
    fn default_himalaya_paths_are_recognized() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        assert!(is_known_path([legacy.clone()], &legacy));
        assert!(!is_known_path([dir.path().join("other.toml")], &legacy));
        // The real well-known list never contains a temp path.
        assert!(!is_default_himalaya_path(&legacy));
    }

    #[test]
    fn a_legacy_table_already_setting_himalaya_config_keeps_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(
            &legacy,
            "[accounts.probe]\nemail = \"p@x\"\n\n[tmail]\nhimalaya_config = \"/custom/mail.toml\"\n",
        )
        .unwrap();

        let report = migrate(&legacy, &target, false).unwrap();
        assert_eq!(
            report.himalaya_config_key.as_deref(),
            Some("/custom/mail.toml")
        );
        let tmail: DocumentMut = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert_eq!(
            tmail
                .get("tmail")
                .and_then(Item::as_table)
                .and_then(|table| table.get("himalaya_config"))
                .and_then(Item::as_str),
            Some("/custom/mail.toml")
        );
    }

    #[test]
    fn force_writes_the_pin_even_when_the_target_had_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(&legacy, shared()).unwrap();
        std::fs::write(
            &target,
            "[tmail]\nhimalaya_config = \"/old/himalaya.toml\"\naccount = \"old\"\n",
        )
        .unwrap();

        let report = migrate(&legacy, &target, true).unwrap();
        let expected = report.himalaya_config_key.clone().expect("pin written");
        assert!(expected.ends_with("himalaya.toml"), "{expected}");
        assert_ne!(expected, "/old/himalaya.toml");
        let tmail: DocumentMut = std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert_eq!(
            tmail
                .get("tmail")
                .and_then(Item::as_table)
                .and_then(|table| table.get("himalaya_config"))
                .and_then(Item::as_str),
            Some(expected.as_str())
        );
        assert_eq!(
            tmail
                .get("tmail")
                .and_then(Item::as_table)
                .and_then(|table| table.get("account"))
                .and_then(Item::as_str),
            Some("probe")
        );
    }

    #[test]
    fn a_second_migration_never_overwrites_the_first_backup() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let target = dir.path().join("tmail.toml");
        std::fs::write(&legacy, shared()).unwrap();

        let first = migrate(&legacy, &target, false).unwrap();
        let first_backup = first.backups[0].clone();
        assert!(first_backup.exists());

        // Re-add a [tmail] table and migrate again (force is not needed:
        // the target already holds settings, so force is required).
        let mut migrated = std::fs::read_to_string(&legacy).unwrap();
        migrated.push_str("\n[tmail]\nmouse = false\n");
        std::fs::write(&legacy, migrated).unwrap();
        let second = migrate(&legacy, &target, true).unwrap();
        assert!(second.backups[0].exists());
        assert_ne!(second.backups[0], first_backup);
        assert!(first_backup.exists(), "the original backup survives");
    }

    #[test]
    fn the_same_file_on_both_sides_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("config.toml");
        std::fs::write(&legacy, shared()).unwrap();
        let err = migrate(&legacy, &legacy, false).unwrap_err();
        assert!(err.contains("same file"), "{err}");
    }

    /// A destination that cannot be written leaves the legacy file
    /// untouched: the settings still live there, nothing is lost.
    #[cfg(unix)]
    #[test]
    fn an_unwritable_destination_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses permission bits, so the scenario is meaningless.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempfile::TempDir::new().unwrap();
        let legacy = dir.path().join("himalaya.toml");
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(&legacy, shared()).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let target = locked.join("tmail.toml");

        let err = migrate(&legacy, &target, false).unwrap_err();
        assert!(err.contains("could not"), "{err}");
        assert!(
            std::fs::read_to_string(&legacy)
                .unwrap()
                .contains("[tmail]")
        );
        assert!(!target.exists());
    }
}
