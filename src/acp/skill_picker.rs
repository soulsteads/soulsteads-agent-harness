//! One local selection per ACP attachment. Only an explicit configuration
//! request can arm it. An ordinary message, including slash text, never does.

use super::{invalid_params, notify, s, Conn, Session, Shared};
use crate::engine::GrantsIdentity;
use crate::Engine;
use agent_client_protocol as acp;
use std::sync::Mutex;

pub(super) const ID: &str = "local-skill-once";
// Keep session responses and reset notifications bounded even when the
// operator raises the discovery limits. Names are at most 64 ASCII bytes.
const MAX_CHOICES: usize = 512;

pub(super) struct Picker {
    grants: GrantsIdentity,
    choices: Vec<s::SessionConfigSelectOption>,
    // Index zero always means no skill. Changes are serialized with prompt
    // admission and cancellation under Session::active.
    selected: Mutex<usize>,
}

impl Picker {
    pub(super) fn option(&self) -> s::SessionConfigOption {
        // Omit category so category-based editor defaults can't auto-select.
        s::SessionConfigOption::select(
            ID,
            "Skill for next prompt",
            self.choices[*self.selected.lock().unwrap()].value.clone(),
            self.choices.clone(),
        )
    }

    pub(super) fn select(&self, value: &s::SessionConfigOptionValue) -> Result<(), acp::Error> {
        let index = value.as_value_id().and_then(|id| {
            if id.0.is_empty() {
                Some(0)
            } else {
                self.choices.iter().position(|c| c.value == *id)
            }
        });
        *self.selected.lock().unwrap() =
            index.ok_or_else(|| invalid_params("Unknown local skill selection"))?;
        Ok(())
    }

    pub(super) fn matches(&self, engine: &Engine) -> bool {
        self.grants == engine.grants
    }

    pub(super) fn clear(&self) {
        *self.selected.lock().unwrap() = 0;
    }
}

impl Shared {
    /// Snapshot the admitted catalog once. Values are opaque and valid only
    /// for this attachment, never names, aliases or paths supplied by a client.
    pub(super) fn attach_picker(&self, session: &Session, engine: &Engine) {
        if self.remote.is_some()
            || !self.loaded.config.acp.local_skill_picker
            || self.stdio_config_options.get() != Some(&true)
            || self.loaded.config.goal.is_some()
            || engine.manual_skill_tool().is_err()
        {
            return;
        }
        let Some(set) = &engine.skills else { return };
        let mut choices = vec![s::SessionConfigSelectOption::new("none", "No skill")];
        for skill in set
            .skills
            .iter()
            .filter(|s| s.user_invocable)
            .take(MAX_CHOICES)
        {
            choices.push(s::SessionConfigSelectOption::new(
                uuid::Uuid::new_v4().to_string(),
                skill.name.clone(),
            ));
        }
        if choices.len() > 1 {
            session.picker.get_or_init(|| Picker {
                grants: engine.grants.clone(),
                choices,
                selected: Mutex::new(0),
            });
        }
    }

    /// Take before validating or running the prompt, including on cancellation.
    /// Never leave an old choice armed for an unrelated subsequent prompt.
    pub(super) fn take_skill(
        &self,
        session: &Session,
        sid: &str,
        cx: &Conn,
    ) -> Result<Option<String>, acp::Error> {
        let Some(picker) = session.picker.get() else {
            return Ok(None);
        };
        let index = std::mem::take(&mut *picker.selected.lock().unwrap());
        if index == 0 {
            return Ok(None);
        }
        let update = s::ConfigOptionUpdate::new(self.session_options(session).unwrap_or_default());
        notify(
            cx,
            None,
            s::SessionNotification::new(
                sid.to_owned(),
                s::SessionUpdate::ConfigOptionUpdate(update),
            ),
        )?;
        Ok(Some(picker.choices[index].name.clone()))
    }
}
