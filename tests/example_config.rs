//! The shipped example config must load (and stay in step with the defaults).
use soulsteads_harness::config::{ClientMcpMode, Config, Limits};

fn example_loaded() -> soulsteads_harness::config::Loaded {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/agent.example.toml"
    ))
    .unwrap()
    .replace("/path/to/workspace", ws.to_str().unwrap());
    let p = d.path().join("agent.toml");
    std::fs::write(&p, text).unwrap();
    let l = Config::load(&p).unwrap_or_else(|e| panic!("example config does not load: {e}"));
    // keep the tempdir alive only as long as needed: the config is already validated
    l
}

#[test]
fn the_example_config_loads_and_matches_documented_defaults() {
    let l = example_loaded();
    let c = &l.config;
    assert_eq!(c.agent.id, "scribe");
    let def = Limits::default();
    assert_eq!(c.limits.max_turns, def.max_turns);
    assert_eq!(c.limits.max_tool_calls, def.max_tool_calls);
    assert_eq!(c.limits.deadline_secs, def.deadline_secs);
    assert_eq!(c.limits.max_acp_sessions, def.max_acp_sessions);
    assert_eq!(c.limits.skills_max_skills, def.skills_max_skills);
    assert_eq!(c.limits.mcp_call_timeout_secs, def.mcp_call_timeout_secs);
    // every optional section is present and spelled out, in its safe state
    assert_eq!(c.acp.client_mcp_servers, ClientMcpMode::Deny);
    assert_eq!(c.skills.roots, vec![std::path::PathBuf::from("skills")]);
    assert!(!c.a2a.enabled, "the example must not enable the listener");
    assert_eq!(c.a2a.bind, "127.0.0.1:8470");
    assert_eq!(c.a2a.max_contexts, 1000);
    assert!(c.mcp_servers.is_empty(), "MCP servers stay commented out");
}

/// The commented MCP examples are valid as soon as they are uncommented.
#[test]
fn the_commented_mcp_examples_are_valid_when_uncommented() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/agent.example.toml"
    ))
    .unwrap();
    let mut block = String::new();
    let mut on = false;
    for line in text.lines() {
        if line.starts_with("# @mcp-example-begin") {
            on = true;
        } else if line.starts_with("# @mcp-example-end") {
            on = false;
        } else if on {
            block.push_str(
                line.strip_prefix("# ")
                    .unwrap_or(line.strip_prefix('#').unwrap_or(line)),
            );
            block.push('\n');
        }
    }
    assert!(block.contains("[[mcp_servers]]"), "markers missing");
    #[derive(serde::Deserialize)]
    struct Wrap {
        mcp_servers: Vec<soulsteads_harness::config::McpServerConfig>,
    }
    let w: Wrap = toml::from_str(&block).unwrap_or_else(|e| panic!("{e}\n{block}"));
    assert!(w.mcp_servers.len() >= 3, "stdio, http and https examples");
    for m in &w.mcp_servers {
        m.validate().unwrap_or_else(|e| panic!("{}: {e}", m.name));
    }
    assert!(w.mcp_servers.iter().any(|m| m.ca_file.is_some()));
}

/// The commented `[commands]` example is valid as soon as it is uncommented.
#[test]
fn the_commented_commands_example_is_valid_when_uncommented() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/agent.example.toml"
    ))
    .unwrap();
    let block: String = text
        .lines()
        .skip_while(|l| !l.starts_with("# @commands-example-begin"))
        .skip(1)
        .take_while(|l| !l.starts_with("# @commands-example-end"))
        .map(|l| format!("{}\n", l.strip_prefix("# ").unwrap_or(l)))
        .collect();
    assert!(block.contains("[commands]"), "markers missing");
    #[derive(serde::Deserialize)]
    struct Wrap {
        commands: soulsteads_harness::config::CommandsConfig,
    }
    let w: Wrap = toml::from_str(&block).unwrap_or_else(|e| panic!("{e}\n{block}"));
    assert_eq!(
        w.commands.mode(),
        soulsteads_harness::config::SandboxMode::Landlock
    );
    assert!(w.commands.identity().starts_with("run_command:landlock@"));
}

#[test]
fn the_commented_before_stop_example_is_valid_when_uncommented() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/agent.example.toml"
    ))
    .unwrap();
    let block: String = text
        .lines()
        .skip_while(|l| !l.starts_with("# @before-stop-example-begin"))
        .skip(1)
        .take_while(|l| !l.starts_with("# @before-stop-example-end"))
        .map(|l| format!("{}\n", l.strip_prefix("# ").unwrap_or(l)))
        .collect();
    assert!(block.contains("[hooks.before_stop]"), "markers missing");
    let h: soulsteads_harness::config::HooksConfig = toml::from_str::<toml::Table>(&block)
        .unwrap()
        .get("hooks")
        .unwrap()
        .clone()
        .try_into()
        .unwrap_or_else(|e| panic!("{e}\n{block}"));
    let b = h.before_stop.unwrap();
    assert!(b.enabled);
    b.validate().unwrap();
    // and the shipped example itself keeps the hook off
    let c = example_loaded().config;
    assert!(c.hooks.before_stop.is_none());
}
