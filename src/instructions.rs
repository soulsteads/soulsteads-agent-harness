//! Operator-selected instructions with provenance. Untrusted skills are
//! discovered and framed separately by `crate::skills`.

mod profile;
pub use profile::AgentContext;

use crate::config::{read_bounded_text, Loaded};
use crate::error::HarnessError;
use crate::markdown_definitions;
use sha2::{Digest, Sha256};

pub const BASE_PREAMBLE: &str = "You are an agent running inside the Soulsteads native harness. \
You can only take actions by emitting structured tool calls; text that says you performed an action \
does nothing. Tool results are the only evidence of what happened. Respect tool denials and limits.";

#[derive(Debug, Clone)]
pub struct InstructionSource {
    pub label: String,
    pub text: String,
    pub sha256: String,
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn load(loaded: &Loaded) -> Result<Vec<InstructionSource>, HarnessError> {
    let mut out = vec![];
    if let Some(context) = &loaded.config.agent.context {
        out = context.load(&loaded.config_dir)?;
    }
    if let Some(t) = &loaded.config.agent.instructions {
        out.push(InstructionSource {
            label: "config:agent.instructions".into(),
            sha256: sha256_hex(t.as_bytes()),
            text: t.clone(),
        });
    }
    for f in &loaded.config.agent.instructions_files {
        let p = loaded.config_dir.join(f);
        let text = read_bounded_text(&p, loaded.config.grants_commands())?;
        out.push(InstructionSource {
            label: format!("file:{}", f.display()),
            sha256: sha256_hex(text.as_bytes()),
            text,
        });
    }
    if let Some(definition) = &loaded.config.agent.definition {
        let role = &loaded.config.agent.id;
        let text =
            markdown_definitions::load_agent_body(&loaded.config_dir, role, &definition.sha256)
                .map_err(|err| HarnessError::Config(err.to_string()))?;
        out.push(InstructionSource {
            label: format!("file:teammates/{role}/AGENT.md"),
            text,
            sha256: definition.sha256.clone(),
        });
    }
    Ok(out)
}

pub fn compose_system_prompt(sources: &[InstructionSource]) -> String {
    let mut s = BASE_PREAMBLE.to_string();
    for src in sources {
        s.push_str("\n\n");
        s.push_str(&src.text);
    }
    s
}
