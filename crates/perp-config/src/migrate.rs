//! Upgrades settings written by older builds.
//!
//! To change the format: edit [`VmConfig`], then append a function to [`MIGRATIONS`] that turns
//! the previous version's JSON into the new one. Never edit an existing entry.

use crate::VmConfig;
use serde_json::{Map, Value};

type Fields = Map<String, Value>;
type Migration = fn(&mut Fields) -> Result<(), String>;

/// Entry `i` upgrades version `i + 1` to version `i + 2`.
const MIGRATIONS: &[Migration] = &[
    // The Mac's files, and Windows.
    |fields| {
        fields.insert("mac_files".into(), "off".into());
        Ok(())
    },
    // Sharp pictures.
    |fields| {
        let display = fields.get_mut("display").and_then(Value::as_object_mut);
        display
            .ok_or("there is no display")?
            .insert("retina".into(), false.into());
        Ok(())
    },
    // The shared clipboard.
    |fields| {
        fields.insert("clipboard".into(), "both".into());
        Ok(())
    },
    // The guest's windows among the Mac's.
    |fields| {
        let display = fields.get_mut("display").and_then(Value::as_object_mut);
        display
            .ok_or("there is no display")?
            .insert("separate_windows".into(), false.into());
        Ok(())
    },
    // Quiet machines.
    |fields| {
        fields.insert("sound".into(), true.into());
        Ok(())
    },
    // The Mac's shortcuts.
    |fields| {
        fields.insert("mac_shortcuts".into(), true.into());
        Ok(())
    },
    // Apps for the guest's programs.
    |fields| {
        fields.insert("launchers".into(), false.into());
        Ok(())
    },
];

pub const CURRENT_VERSION: u32 = MIGRATIONS.len() as u32 + 1;

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("the settings are not valid JSON for a VM: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the settings have no usable version number")]
    NoVersion,
    #[error("the settings are version {found}, but this build understands up to {supported}")]
    TooNew { found: u64, supported: u32 },
    #[error("upgrading the settings from version {from} failed: {reason}")]
    Failed { from: u32, reason: String },
}

pub(crate) fn parse(json: &[u8]) -> Result<VmConfig, MigrationError> {
    let fields = upgrade(serde_json::from_slice(json)?, MIGRATIONS)?;
    Ok(serde_json::from_value(Value::Object(fields))?)
}

fn upgrade(mut fields: Fields, migrations: &[Migration]) -> Result<Fields, MigrationError> {
    let supported = migrations.len() as u32 + 1;
    let found = fields
        .get("version")
        .and_then(Value::as_u64)
        .filter(|v| *v >= 1)
        .ok_or(MigrationError::NoVersion)?;
    if found > u64::from(supported) {
        return Err(MigrationError::TooNew { found, supported });
    }

    for from in found as u32..supported {
        migrations[from as usize - 1](&mut fields)
            .map_err(|reason| MigrationError::Failed { from, reason })?;
        fields.insert("version".into(), (from + 1).into());
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields(value: Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    const TWO_STEPS: &[Migration] = &[
        |f| {
            let mb = f.remove("ram").ok_or("no ram")?;
            f.insert("memory".into(), mb);
            Ok(())
        },
        |f| {
            f.insert("audio".into(), true.into());
            Ok(())
        },
    ];

    #[test]
    fn applies_every_step_in_order() {
        let new = upgrade(fields(json!({"version": 1, "ram": 5})), TWO_STEPS).unwrap();
        assert_eq!(
            new,
            fields(json!({"version": 3, "memory": 5, "audio": true}))
        );
    }

    #[test]
    fn starts_from_the_saved_version() {
        let new = upgrade(fields(json!({"version": 2, "memory": 5})), TWO_STEPS).unwrap();
        assert_eq!(
            new,
            fields(json!({"version": 3, "memory": 5, "audio": true}))
        );
    }

    #[test]
    fn leaves_current_settings_alone() {
        let current = fields(json!({"version": 3, "memory": 5}));
        assert_eq!(upgrade(current.clone(), TWO_STEPS).unwrap(), current);
    }

    #[test]
    fn refuses_newer_and_unversioned_settings() {
        assert!(matches!(
            upgrade(fields(json!({"version": 4})), TWO_STEPS),
            Err(MigrationError::TooNew {
                found: 4,
                supported: 3
            })
        ));
        for bad in [json!({}), json!({"version": 0}), json!({"version": "1"})] {
            assert!(matches!(
                upgrade(fields(bad), TWO_STEPS),
                Err(MigrationError::NoVersion)
            ));
        }
    }

    #[test]
    fn reports_which_step_failed() {
        assert!(matches!(
            upgrade(fields(json!({"version": 1})), TWO_STEPS),
            Err(MigrationError::Failed { from: 1, .. })
        ));
    }

    /// Settings exactly as version 1 wrote them. This must keep loading in every later build.
    #[test]
    fn version_1_settings_still_load() {
        let json = include_bytes!("../testdata/config-v1.json");
        let config = parse(json).unwrap();
        config.validate().unwrap();
        assert_eq!(config.name, "Ubuntu");
        assert_eq!(config.memory_mib, 4096);
        assert!(!config.display.retina);
        assert!(!config.display.separate_windows);
        assert!(config.sound);
        assert!(config.mac_shortcuts);
        assert!(!config.launchers);
        assert_eq!(config.clipboard, crate::Clipboard::Both);
    }
}
