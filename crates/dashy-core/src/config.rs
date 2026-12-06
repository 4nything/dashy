// Persistence for the user's apps + services.
//
// Stored as JSON (same file and format the Tauri build uses, so both read one config). Writes go to a sibling
// `.tmp` file first and are then atomically renamed, so a crash mid-write
// can't corrupt the live file.
//
// Runtime-only fields (status, pty id) live in the frontend store and are
// NOT serialized — when the file is reloaded everything starts as `stopped`
// with no PTY attached.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistedConfig {
    #[serde(default)]
    pub apps: Vec<PersistedApp>,
    /// Hand-picked sets of services the user wants to run and watch side by
    /// side. Independent of the app tree — a group can pull services from
    /// anywhere.
    #[serde(default)]
    pub groups: Vec<PersistedGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedGroup {
    pub id: String,
    pub name: String,
    #[serde(default, rename = "serviceIds")]
    pub service_ids: Vec<String>,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedApp {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub services: Vec<PersistedService>,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedService {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Extra command lines the user keeps on this service (migrations, a
    /// build with a particular flag, ...). Defaulted so configs written by
    /// older builds still load.
    #[serde(default, rename = "savedCommands")]
    pub saved_commands: Vec<SavedCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedCommand {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub command: String,
}

/// Load the config at `path`. A missing file is an empty config, not an error.
pub fn load(path: &Path) -> Result<PersistedConfig, String> {
    if !path.exists() {
        return Ok(PersistedConfig::default());
    }
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("config parse error: {e}"))
}

/// Atomic save: write a sibling `.tmp`, then rename over the live file.
pub fn save(path: &Path, config: &PersistedConfig) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let serialized = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serialized).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config written before saved commands existed has to keep loading —
    /// this is the user's whole service list, so a parse error here is data
    /// loss, not an inconvenience.
    #[test]
    fn loads_config_without_saved_commands() {
        let old = r#"{
          "apps": [{
            "id": "a1", "name": "Talcum", "collapsed": false,
            "services": [{
              "id": "s1", "name": "api", "command": "npm",
              "args": ["run", "dev"], "cwd": "C:\\proj", "env": {}
            }]
          }],
          "groups": []
        }"#;
        let cfg: PersistedConfig = serde_json::from_str(old).expect("old config must parse");
        let svc = &cfg.apps[0].services[0];
        assert_eq!(svc.name, "api");
        assert!(svc.saved_commands.is_empty());
    }

    /// And the new field has to survive a save/load cycle under the camelCase
    /// name the frontend sends.
    #[test]
    fn round_trips_saved_commands() {
        let json = r#"{
          "apps": [{
            "id": "a1", "name": "Talcum", "collapsed": false,
            "services": [{
              "id": "s1", "name": "api", "command": "npm", "args": [],
              "cwd": "C:\\proj", "env": {},
              "savedCommands": [
                { "id": "c1", "label": "migrate", "command": "npm run migrate" },
                { "id": "c2", "label": "", "command": "npm run build -- --fn=foo" }
              ]
            }]
          }],
          "groups": []
        }"#;
        let cfg: PersistedConfig = serde_json::from_str(json).unwrap();
        let reparsed: PersistedConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        let cmds = &reparsed.apps[0].services[0].saved_commands;
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].label, "migrate");
        assert_eq!(cmds[1].command, "npm run build -- --fn=foo");
        // Serialized under the name the frontend reads back.
        assert!(serde_json::to_string(&cfg).unwrap().contains("savedCommands"));
    }
}

#[cfg(test)]
mod io_tests {
    use super::*;

    #[test]
    fn save_then_load_round_trips_and_missing_is_empty() {
        let dir = std::env::temp_dir().join(format!("dashy-core-{}", std::process::id()));
        let path = dir.join("config.json");
        assert!(load(&path).unwrap().apps.is_empty());
        let mut cfg = PersistedConfig::default();
        cfg.groups.push(PersistedGroup {
            id: "g".into(),
            name: "Full stack".into(),
            service_ids: vec!["s1".into()],
            collapsed: false,
        });
        save(&path, &cfg).unwrap();
        assert_eq!(load(&path).unwrap().groups[0].name, "Full stack");
        let _ = fs::remove_dir_all(dir);
    }
}
