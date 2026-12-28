//! `quorum.config` Lua API — get/set/keys with metatable proxy.
//!
//! Bridges the Lua scripting layer to `ConfigAccessorPort` for runtime
//! config access. Supports both function-style and metatable-style access:
//!
//! ```lua
//! quorum.config.get("agent.strategy")        -- function style
//! quorum.config["agent.strategy"]             -- metatable shortcut
//! quorum.config.set("agent.strategy", "debate")
//! quorum.config["agent.strategy"] = "debate"  -- metatable shortcut
//! quorum.config.keys()                        -- list all keys
//! ```

use mlua::prelude::*;
use quorum_application::{ConfigAccessorPort, ConfigValue};
use std::sync::{Arc, Mutex};

use super::event_bus::EventBus;

/// Register the `quorum.config` table on the given `quorum` global.
///
/// The config table uses a metatable with `__index` and `__newindex`
/// to support both `quorum.config.get(k)` and `quorum.config[k]` syntax.
pub fn register_config_api(
    lua: &Lua,
    quorum: &LuaTable,
    config: Arc<Mutex<dyn ConfigAccessorPort>>,
    event_bus: Arc<Mutex<EventBus>>,
) -> LuaResult<()> {
    let config_table = lua.create_table()?;

    // quorum.config.get(key) -> value
    {
        let config = Arc::clone(&config);
        let get_fn = lua.create_function(move |lua, key: String| {
            let guard = config
                .lock()
                .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
            match guard.config_get(&key) {
                Ok(value) => push_config_value(lua, value),
                Err(e) => Err(LuaError::external(e.to_string())),
            }
        })?;
        config_table.set("get", get_fn)?;
    }

    // quorum.config.set(key, value) -> nil (fires ConfigChanged event)
    {
        let config = Arc::clone(&config);
        let event_bus = Arc::clone(&event_bus);
        let set_fn = lua.create_function(move |lua, (key, value): (String, LuaValue)| {
            let lua_value = lua_to_config_value(value)?;

            // Get old value for event data
            let old_value = {
                let guard = config
                    .lock()
                    .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
                guard.config_get(&key).ok()
            };

            // Set new value, then read back what was stored
            let new_value = set_and_read_back(&config, &key, lua_value)?;

            // Fire ConfigChanged event
            let data = lua.create_table()?;
            data.set("key", key.clone())?;
            if let Some(old) = old_value {
                data.set("old_value", push_config_value(lua, old)?)?;
            }
            data.set("new_value", push_config_value(lua, new_value)?)?;

            let bus = event_bus
                .lock()
                .map_err(|e| LuaError::external(format!("event_bus lock poisoned: {}", e)))?;
            // ConfigChanged is not cancellable, ignore result
            let _ = bus.fire(lua, "ConfigChanged", &data, false);

            Ok(())
        })?;
        config_table.set("set", set_fn)?;
    }

    // quorum.config.keys() -> table of key strings
    {
        let config = Arc::clone(&config);
        let keys_fn = lua.create_function(move |lua, ()| {
            let guard = config
                .lock()
                .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
            let keys = guard.config_keys();
            let table = lua.create_table()?;
            for (i, key) in keys.iter().enumerate() {
                table.set(i + 1, key.as_str())?;
            }
            Ok(table)
        })?;
        config_table.set("keys", keys_fn)?;
    }

    // Metatable for config[key] / config[key] = value shortcut
    let meta = lua.create_table()?;

    // __index: config["agent.strategy"] → config.get("agent.strategy")
    {
        let config = Arc::clone(&config);
        let index_fn = lua.create_function(move |lua, (_table, key): (LuaTable, String)| {
            // Skip method names so config.get/set/keys still work
            if key == "get" || key == "set" || key == "keys" {
                return Ok(LuaValue::Nil);
            }
            let guard = config
                .lock()
                .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
            match guard.config_get(&key) {
                Ok(value) => push_config_value(lua, value),
                Err(_) => Ok(LuaValue::Nil),
            }
        })?;
        meta.set("__index", index_fn)?;
    }

    // __newindex: config["agent.strategy"] = "debate" → config.set(...)
    {
        let config_for_newindex = Arc::clone(&config);
        let event_bus_for_newindex = Arc::clone(&event_bus);
        let newindex_fn = lua.create_function(
            move |lua, (_table, key, value): (LuaTable, String, LuaValue)| {
                let lua_value = lua_to_config_value(value)?;

                let old_value = {
                    let guard = config_for_newindex
                        .lock()
                        .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
                    guard.config_get(&key).ok()
                };

                let new_value = set_and_read_back(&config_for_newindex, &key, lua_value)?;

                // Fire ConfigChanged event
                let data = lua.create_table()?;
                data.set("key", key.clone())?;
                if let Some(old) = old_value {
                    data.set("old_value", push_config_value(lua, old)?)?;
                }
                data.set("new_value", push_config_value(lua, new_value)?)?;

                let bus = event_bus_for_newindex
                    .lock()
                    .map_err(|e| LuaError::external(format!("event_bus lock poisoned: {}", e)))?;
                let _ = bus.fire(lua, "ConfigChanged", &data, false);

                Ok(())
            },
        )?;
        meta.set("__newindex", newindex_fn)?;
    }

    config_table.set_metatable(Some(meta));
    quorum.set("config", config_table)?;

    Ok(())
}

/// Set `key` to `value`, then read back the stored value, under one lock.
///
/// `ConfigChanged` reports the stored value as `new_value` rather than the
/// value Lua passed, because `config_set` may normalize it: `response.style`
/// trims surrounding whitespace, so a blank style is stored as `""` (#353).
/// Falls back to `value` if the key cannot be read back.
fn set_and_read_back(
    config: &Mutex<dyn ConfigAccessorPort>,
    key: &str,
    value: ConfigValue,
) -> LuaResult<ConfigValue> {
    let mut guard = config
        .lock()
        .map_err(|e| LuaError::external(format!("config lock poisoned: {}", e)))?;
    guard
        .config_set(key, value.clone())
        .map_err(|e| LuaError::external(e.to_string()))?;
    Ok(guard.config_get(key).unwrap_or(value))
}

/// Convert a `ConfigValue` into a Lua value within a Lua context.
pub(crate) fn push_config_value(lua: &Lua, value: ConfigValue) -> LuaResult<LuaValue> {
    match value {
        ConfigValue::String(s) => Ok(LuaValue::String(lua.create_string(&s)?)),
        ConfigValue::Integer(n) => Ok(LuaValue::Integer(n)),
        ConfigValue::Boolean(b) => Ok(LuaValue::Boolean(b)),
        ConfigValue::StringList(list) => {
            let table = lua.create_table()?;
            for (i, s) in list.iter().enumerate() {
                table.set(i + 1, s.as_str())?;
            }
            Ok(LuaValue::Table(table))
        }
    }
}

/// Convert a Lua value to `ConfigValue`.
fn lua_to_config_value(value: LuaValue) -> LuaResult<ConfigValue> {
    match value {
        LuaValue::String(s) => Ok(ConfigValue::String(s.to_str()?.to_string())),
        LuaValue::Integer(n) => Ok(ConfigValue::Integer(n)),
        LuaValue::Boolean(b) => Ok(ConfigValue::Boolean(b)),
        LuaValue::Number(n) => Ok(ConfigValue::Integer(n as i64)),
        LuaValue::Table(table) => {
            let mut list = Vec::new();
            for pair in table.sequence_values::<LuaString>() {
                let s = pair.map_err(|_| {
                    LuaError::external("table elements must be strings for string list config")
                })?;
                list.push(s.to_str()?.to_string());
            }
            if list.is_empty() {
                return Err(LuaError::external(
                    "empty table is not a valid config value",
                ));
            }
            Ok(ConfigValue::StringList(list))
        }
        other => Err(LuaError::external(format!(
            "unsupported config value type: {:?}",
            other
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quorum_application::ConfigAccessError;
    use quorum_domain::ConfigIssue;

    /// Test-only ConfigAccessor that stores values in a HashMap.
    struct MockConfig {
        data: std::collections::HashMap<String, ConfigValue>,
    }

    impl MockConfig {
        fn new() -> Self {
            let mut data = std::collections::HashMap::new();
            data.insert(
                "agent.strategy".to_string(),
                ConfigValue::String("quorum".to_string()),
            );
            data.insert(
                "agent.consensus_level".to_string(),
                ConfigValue::String("solo".to_string()),
            );
            data.insert(
                "models.review".to_string(),
                ConfigValue::StringList(vec!["model-a".to_string(), "model-b".to_string()]),
            );
            Self { data }
        }
    }

    impl ConfigAccessorPort for MockConfig {
        fn config_get(&self, key: &str) -> Result<ConfigValue, ConfigAccessError> {
            self.data
                .get(key)
                .cloned()
                .ok_or(ConfigAccessError::UnknownKey {
                    key: key.to_string(),
                })
        }

        fn config_set(
            &mut self,
            key: &str,
            value: ConfigValue,
        ) -> Result<Vec<ConfigIssue>, ConfigAccessError> {
            if !self.data.contains_key(key) {
                return Err(ConfigAccessError::UnknownKey {
                    key: key.to_string(),
                });
            }
            self.data.insert(key.to_string(), value);
            Ok(vec![])
        }

        fn config_keys(&self) -> Vec<String> {
            let mut keys: Vec<_> = self.data.keys().cloned().collect();
            keys.sort();
            keys
        }
    }

    #[test]
    fn test_config_get_function() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        let result: String = lua
            .load(r#"quorum.config.get("agent.strategy")"#)
            .eval()
            .unwrap();
        assert_eq!(result, "quorum");
    }

    #[test]
    fn test_config_set_function() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        lua.load(r#"quorum.config.set("agent.strategy", "debate")"#)
            .exec()
            .unwrap();

        let result: String = lua
            .load(r#"quorum.config.get("agent.strategy")"#)
            .eval()
            .unwrap();
        assert_eq!(result, "debate");
    }

    #[test]
    fn test_config_keys_function() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        let keys: Vec<String> = lua
            .load(
                r#"
            local k = quorum.config.keys()
            local result = {}
            for i = 1, #k do
                result[i] = k[i]
            end
            return result
        "#,
            )
            .eval::<LuaTable>()
            .unwrap()
            .sequence_values::<String>()
            .collect::<LuaResult<Vec<_>>>()
            .unwrap();

        assert!(keys.contains(&"agent.strategy".to_string()));
        assert!(keys.contains(&"agent.consensus_level".to_string()));
    }

    /// `response.style` (#353) through the real `QuorumConfig`: Lua can read,
    /// write and list it, and an over-long value is a Lua error.
    #[test]
    fn test_response_style_with_quorum_config() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> =
            Arc::new(Mutex::new(quorum_application::QuorumConfig::default()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        let initial: String = lua
            .load(r#"quorum.config.get("response.style")"#)
            .eval()
            .unwrap();
        assert_eq!(initial, "");

        lua.load(r#"quorum.config.set("response.style", "日本語で、くだけた口調で答える")"#)
            .exec()
            .unwrap();
        let style: String = lua
            .load(r#"quorum.config.get("response.style")"#)
            .eval()
            .unwrap();
        assert_eq!(style, "日本語で、くだけた口調で答える");

        let listed: bool = lua
            .load(
                r#"
            for _, k in ipairs(quorum.config.keys()) do
                if k == "response.style" then return true end
            end
            return false
        "#,
            )
            .eval()
            .unwrap();
        assert!(listed);

        // 501 characters (Lua's string.rep repeats the 3-byte "あ")
        let too_long = lua
            .load(r#"quorum.config.set("response.style", string.rep("あ", 501))"#)
            .exec();
        assert!(too_long.is_err());
        let kept: String = lua
            .load(r#"quorum.config.get("response.style")"#)
            .eval()
            .unwrap();
        assert_eq!(kept, "日本語で、くだけた口調で答える");
    }

    /// `context.home_claude_md` (#367) through the real `QuorumConfig`: Lua
    /// can read, write (with `set` and the proxy) and list it, and a
    /// non-boolean value is a Lua error that keeps the old value.
    #[test]
    fn test_context_home_claude_md_with_quorum_config() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let shared = Arc::new(Mutex::new(quorum_application::QuorumConfig::default()));
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = shared.clone();
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        let get = |lua: &Lua| -> bool {
            lua.load(r#"quorum.config.get("context.home_claude_md")"#)
                .eval()
                .unwrap()
        };
        assert!(!get(&lua), "defaults to false");

        lua.load(r#"quorum.config.set("context.home_claude_md", true)"#)
            .exec()
            .unwrap();
        assert!(get(&lua));
        assert!(shared.lock().unwrap().execution().include_home_claude_md);

        lua.load(r#"quorum.config["context.home_claude_md"] = false"#)
            .exec()
            .unwrap();
        let via_proxy: bool = lua
            .load(r#"quorum.config["context.home_claude_md"]"#)
            .eval()
            .unwrap();
        assert!(!via_proxy);
        assert!(!shared.lock().unwrap().execution().include_home_claude_md);

        let listed: bool = lua
            .load(
                r#"
            for _, k in ipairs(quorum.config.keys()) do
                if k == "context.home_claude_md" then return true end
            end
            return false
        "#,
            )
            .eval()
            .unwrap();
        assert!(listed);

        let not_boolean = lua
            .load(r#"quorum.config.set("context.home_claude_md", "true")"#)
            .exec();
        assert!(not_boolean.is_err());
        assert!(!get(&lua));
    }

    #[test]
    fn test_config_set_fires_event() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        // Register a listener for ConfigChanged
        let callback = lua
            .load(
                r#"
            function(data)
                _G.changed_key = data.key
                _G.changed_new = data.new_value
            end
        "#,
            )
            .eval::<LuaFunction>()
            .unwrap();
        let key = lua.create_registry_value(callback).unwrap();
        event_bus.lock().unwrap().register("ConfigChanged", key);

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        lua.load(r#"quorum.config.set("agent.strategy", "debate")"#)
            .exec()
            .unwrap();

        let changed_key: String = lua.globals().get("changed_key").unwrap();
        assert_eq!(changed_key, "agent.strategy");
        let changed_new: String = lua.globals().get("changed_new").unwrap();
        assert_eq!(changed_new, "debate");
    }

    /// Lua with the real `QuorumConfig` and a `ConfigChanged` listener that
    /// stores `data.new_value` in `_G.changed_new`.
    fn lua_with_quorum_config_listener() -> Lua {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> =
            Arc::new(Mutex::new(quorum_application::QuorumConfig::default()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        let callback = lua
            .load(r#"function(data) _G.changed_new = data.new_value end"#)
            .eval::<LuaFunction>()
            .unwrap();
        let key = lua.create_registry_value(callback).unwrap();
        event_bus.lock().unwrap().register("ConfigChanged", key);

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();
        lua
    }

    /// Run `script`, then return the `new_value` the listener received.
    fn changed_new_after(lua: &Lua, script: &str) -> String {
        lua.globals().set("changed_new", LuaValue::Nil).unwrap();
        lua.load(script).exec().unwrap();
        lua.globals().get("changed_new").unwrap()
    }

    /// A blank `response.style` is stored as `""`, and `ConfigChanged`
    /// reports that stored value, not the blank string Lua passed (#353).
    #[test]
    fn test_config_changed_reports_stored_value_for_blank_response_style() {
        let lua = lua_with_quorum_config_listener();
        assert_eq!(
            changed_new_after(&lua, r#"quorum.config.set("response.style", "   ")"#),
            ""
        );
        assert_eq!(
            changed_new_after(&lua, r#"quorum.config["response.style"] = " \n\t ""#),
            ""
        );
    }

    /// A `response.style` with surrounding whitespace is stored trimmed, and
    /// `ConfigChanged` reports the trimmed value (#353).
    #[test]
    fn test_config_changed_reports_trimmed_response_style() {
        let lua = lua_with_quorum_config_listener();
        assert_eq!(
            changed_new_after(
                &lua,
                r#"quorum.config.set("response.style", "  日本語で答える \n")"#
            ),
            "日本語で答える"
        );
        assert_eq!(
            changed_new_after(
                &lua,
                r#"quorum.config["response.style"] = "\tくだけた口調で答える  ""#
            ),
            "くだけた口調で答える"
        );
    }

    /// Other keys report the value that was set, as before.
    #[test]
    fn test_config_changed_new_value_unchanged_for_other_keys() {
        let lua = lua_with_quorum_config_listener();
        assert_eq!(
            changed_new_after(&lua, r#"quorum.config.set("review.quorum", "all")"#),
            "all"
        );
        assert_eq!(
            changed_new_after(&lua, r#"quorum.config["review.quorum"] = "majority""#),
            "majority"
        );
    }

    #[test]
    fn test_config_set_string_list_from_table() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config.clone(), event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        lua.load(r#"quorum.config.set("models.review", { "claude-opus-4.6", "gpt-5.3" })"#)
            .exec()
            .unwrap();

        let value = config.lock().unwrap().config_get("models.review").unwrap();
        assert_eq!(
            value,
            ConfigValue::StringList(vec!["claude-opus-4.6".to_string(), "gpt-5.3".to_string()])
        );
    }

    #[test]
    fn test_config_get_string_list_returns_table() {
        let lua = Lua::new();
        let quorum = lua.create_table().unwrap();
        let config: Arc<Mutex<dyn ConfigAccessorPort>> = Arc::new(Mutex::new(MockConfig::new()));
        let event_bus = Arc::new(Mutex::new(EventBus::new()));

        register_config_api(&lua, &quorum, config, event_bus).unwrap();
        lua.globals().set("quorum", &quorum).unwrap();

        let result: Vec<String> = lua
            .load(r#"quorum.config.get("models.review")"#)
            .eval::<LuaTable>()
            .unwrap()
            .sequence_values::<String>()
            .collect::<LuaResult<Vec<_>>>()
            .unwrap();
        assert_eq!(result, vec!["model-a", "model-b"]);
    }
}
