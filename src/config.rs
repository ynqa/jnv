use std::collections::HashSet;

use promkit_widgets::{core::crossterm::event::Event, jsonstream, listbox, text_editor};
use serde::{Deserialize, Serialize};
use termcfg::crossterm_config::event_set_serde;
use tokio::time::Duration;

mod duration;
use duration::duration_serde;

#[derive(Serialize, Deserialize)]
pub struct EditorConfig {
    pub on_focus: text_editor::Config,
    pub on_defocus: text_editor::Config,
}

#[derive(Serialize, Deserialize)]
pub struct JsonConfig {
    pub max_streams: Option<usize>,
    pub stream: jsonstream::Config,
}

#[derive(Serialize, Deserialize)]
pub struct CompletionConfig {
    pub listbox: listbox::Config,
    pub search_result_chunk_size: usize,
    pub search_load_chunk_size: usize,
}

// TODO: remove Clone derive
#[derive(Clone, Serialize, Deserialize)]
pub struct Keybinds {
    #[serde(with = "event_set_serde")]
    pub exit: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub copy_query: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub copy_result: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub switch_mode: HashSet<Event>,
    pub on_editor: EditorKeybinds,
    pub on_json_viewer: JsonViewerKeybinds,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EditorKeybinds {
    #[serde(with = "event_set_serde")]
    pub backward: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub forward: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_head: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_tail: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_previous_nearest: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_next_nearest: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub erase: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub erase_all: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub erase_to_previous_nearest: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub erase_to_next_nearest: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub completion: HashSet<Event>,
    pub on_completion: CompletionKeybinds,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CompletionKeybinds {
    #[serde(with = "event_set_serde")]
    pub up: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub down: HashSet<Event>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JsonViewerKeybinds {
    #[serde(with = "event_set_serde")]
    pub up: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub down: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_head: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub move_to_tail: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub toggle: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub expand: HashSet<Event>,
    #[serde(with = "event_set_serde")]
    pub collapse: HashSet<Event>,
}

#[derive(Serialize, Deserialize)]
pub struct ReactivityControl {
    #[serde(with = "duration_serde")]
    pub query_debounce_duration: Duration,

    #[serde(with = "duration_serde")]
    pub resize_debounce_duration: Duration,

    #[serde(with = "duration_serde")]
    pub spin_duration: Duration,
}

pub static DEFAULT_CONFIG: &str = include_str!("../default.toml");

/// Note that the config struct and the `.toml` configuration file are
/// managed separately because the current toml crate
/// does not readily support the following features:
///
/// - Preserve docstrings as comments in the `.toml` file
///   - https://github.com/toml-rs/toml/issues/376
/// - Output inline tables
///   - https://github.com/toml-rs/toml/issues/592
#[derive(Serialize, Deserialize)]
pub struct Config {
    pub no_hint: bool,
    pub reactivity_control: ReactivityControl,
    pub editor: EditorConfig,
    pub json: JsonConfig,
    pub completion: CompletionConfig,
    pub keybinds: Keybinds,
}

impl Config {
    pub fn load_from(content: &str) -> anyhow::Result<Self> {
        let mut config: toml::Table = toml::from_str(DEFAULT_CONFIG)?;
        merge_config(&mut config, toml::from_str(content)?);
        config.try_into().map_err(Into::into)
    }
}

// Merge tables recursively but replace scalar values and arrays, including empty arrays.
fn merge_config(defaults: &mut toml::Table, overrides: toml::Table) {
    for (key, value) in overrides {
        match (defaults.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(overlay)) => {
                merge_config(base, overlay);
            }
            (_, value) => {
                defaults.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use promkit_widgets::core::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn a_single_keybinding_keeps_unspecified_defaults() {
        let defaults: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let config =
            Config::load_from("[keybinds.on_editor.on_completion]\ndown = [\"Ctrl+N\"]\n").unwrap();
        assert_eq!(
            config.keybinds.on_editor.on_completion.down,
            HashSet::from([Event::Key(KeyEvent::new(
                KeyCode::Char('n'),
                KeyModifiers::CONTROL,
            ))]),
        );
        assert_eq!(
            config.keybinds.on_editor.on_completion.up,
            defaults.keybinds.on_editor.on_completion.up,
        );
        assert_eq!(
            config.keybinds.on_editor.backward,
            defaults.keybinds.on_editor.backward,
        );
        assert_eq!(config.keybinds.exit, defaults.keybinds.exit);
        assert_eq!(config.no_hint, defaults.no_hint);
    }

    #[test]
    fn explicitly_empty_keybinding_disables_the_default() {
        let config = Config::load_from("[keybinds]\nexit = []\n").unwrap();
        assert!(config.keybinds.exit.is_empty());
    }

    #[test]
    fn loading_the_full_bundled_config_does_not_change_it() {
        let defaults: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let loaded = Config::load_from(DEFAULT_CONFIG).unwrap();
        assert_eq!(loaded.keybinds.exit, defaults.keybinds.exit);
        assert_eq!(
            loaded.keybinds.on_editor.backward,
            defaults.keybinds.on_editor.backward
        );
        assert_eq!(
            loaded.keybinds.on_json_viewer.down,
            defaults.keybinds.on_json_viewer.down
        );
        assert_eq!(loaded.json.max_streams, defaults.json.max_streams);
    }

    #[test]
    fn invalid_override_is_not_replaced_by_the_default() {
        assert!(Config::load_from("[keybinds]\nexit = 42\n").is_err());
    }
}
