//! Editor selections are turn-local limits on an operator-configured engine.
use super::{
    invalid_params, map_harness, notify, planning, s, skill_picker, Conn, Session, Shared,
};
use crate::reasoning::{ReasoningEffort, ReasoningMode, ReasoningPolicy};
use crate::{tools, Engine};
use agent_client_protocol as acp;
use std::sync::atomic::Ordering;

const PLAN_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "search_files",
    tools::READ_BATCH,
    crate::operator_question::TOOL,
];
const PLAN_INSTRUCTIONS: &str = "\n\n[Harness Plan mode]\nUse the available read-only workspace tools to investigate and propose a plan. Explain what would change and how to verify it. Do not claim to have made changes.";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Build,
    Plan,
}

impl Mode {
    const ALL: [Self; 2] = [Self::Build, Self::Plan];

    fn id(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Plan => "plan",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Build => "Build",
            Self::Plan => "Plan",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Build => "Use the tools and approvals in the operator's profile",
            Self::Plan => "Investigate with granted workspace reads and propose changes",
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Selection {
    model: Option<String>,
    mode: Mode,
    effort: Option<ReasoningEffort>,
    // The protected opt-in profile starts read-only on every attachment.
    // A saved editor preference from a prior attachment must never select Build.
    protected_build: Option<String>,
}

impl Selection {
    pub(super) fn attachment(protected: bool) -> Self {
        if protected {
            Self {
                mode: Mode::Plan,
                protected_build: Some(uuid::Uuid::new_v4().to_string()),
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }

    pub(super) fn protected_plan(&self) -> bool {
        self.protected_build.is_some() && self.mode == Mode::Plan
    }

    fn mode_id(&self, mode: Mode) -> &str {
        if mode == Mode::Build {
            self.protected_build.as_deref().unwrap_or(mode.id())
        } else {
            mode.id()
        }
    }

    fn mode_name(&self, mode: Mode) -> &'static str {
        if self.protected_build.is_some() {
            match mode {
                Mode::Plan => "Plan (workspace reads only)",
                Mode::Build => "Build (configured permissions)",
            }
        } else {
            mode.name()
        }
    }
}

fn effort_label(effort: ReasoningEffort) -> (&'static str, &'static str) {
    match effort {
        ReasoningEffort::Low => ("low", "Low"),
        ReasoningEffort::Medium => ("medium", "Medium"),
        ReasoningEffort::High => ("high", "High"),
    }
}

impl Shared {
    fn model_choices(&self) -> Vec<&str> {
        let Ok(default) = self.loaded.config.provider.resolve_model_id() else {
            return Vec::new();
        };
        let mut choices = vec![default];
        for model in &self.loaded.config.acp.model_choices {
            let model = model.as_str();
            if !model.is_empty() && model.trim() == model && !choices.contains(&model) {
                choices.push(model);
            }
        }
        choices
    }

    fn model_option(&self, selection: &Selection) -> Option<s::SessionConfigOption> {
        let choices = self.model_choices();
        let default = *choices.first()?;
        let mut option = s::SessionConfigOption::select(
            "model",
            "Model",
            selection.model.as_deref().unwrap_or(default).to_owned(),
            choices
                .into_iter()
                .map(|model| s::SessionConfigSelectOption::new(model.to_owned(), model))
                .collect::<Vec<_>>(),
        );
        option.category = Some(s::SessionConfigOptionCategory::Model);
        Some(option)
    }

    fn reasoning_policy(&self, selection: &Selection) -> Option<&ReasoningPolicy> {
        let policy = self.loaded.config.provider.reasoning.as_ref()?;
        selection.model.is_none().then_some(policy)
    }

    fn effort_option(&self, selection: &Selection) -> Option<s::SessionConfigOption> {
        let policy = self.reasoning_policy(selection)?;
        let default = s::SessionConfigSelectOption::new("default", "Profile default");
        let options = std::iter::once(default)
            .chain(policy.supported_levels.iter().map(|level| {
                let (id, name) = effort_label(*level);
                s::SessionConfigSelectOption::new(id, name)
            }))
            .collect::<Vec<_>>();
        let current = selection
            .effort
            .map_or("default", |level| effort_label(level).0);
        let mut option =
            s::SessionConfigOption::select("effort", "Reasoning effort", current, options);
        option.category = Some(s::SessionConfigOptionCategory::ThoughtLevel);
        Some(option)
    }

    fn supports_plan(&self, session: &Session) -> bool {
        let config = &self.loaded.config;
        // These features can initiate external work without a working-model tool
        // call. Keep their profile behavior intact and omit the selector.
        config.goal.is_none()
            && config.delegation.as_ref().is_none_or(|d| !d.enabled)
            && config.hooks.before_stop.as_ref().is_none_or(|h| !h.enabled)
            && config.mcp_servers.is_empty()
            && session.client_mcp.is_empty()
    }

    pub(super) fn session_modes(&self, session: &Session) -> Option<s::SessionModeState> {
        // Protected opt-in clients negotiated uncategorized config options.
        // Do not advertise a generic modes state that may trigger auto defaults.
        (self.supports_plan(session) && !self.loaded.config.acp.planning_mode).then(|| {
            s::SessionModeState::new(
                session.selection.lock().unwrap().mode.id(),
                Mode::ALL
                    .into_iter()
                    .map(|mode| {
                        s::SessionMode::new(mode.id(), mode.name()).description(mode.description())
                    })
                    .collect(),
            )
        })
    }

    pub(super) fn session_options(&self, session: &Session) -> Option<Vec<s::SessionConfigOption>> {
        let selection = session.selection.lock().unwrap();
        let mut options: Vec<_> = self.model_option(&selection).into_iter().collect();
        let protected = selection.protected_build.is_some();
        if !protected && selection.mode == Mode::Build {
            options.extend(session.picker.get().map(|picker| picker.option()));
        }
        if self.supports_plan(session) {
            let order = if protected {
                [Mode::Plan, Mode::Build]
            } else {
                Mode::ALL
            };
            let mut option = s::SessionConfigOption::select(
                "mode",
                if protected { "Mode" } else { "Session mode" },
                selection.mode_id(selection.mode).to_owned(),
                order
                    .into_iter()
                    .map(|mode| {
                        s::SessionConfigSelectOption::new(
                            selection.mode_id(mode).to_owned(),
                            selection.mode_name(mode),
                        )
                        .description(mode.description())
                    })
                    .collect::<Vec<_>>(),
            );
            // A category-based editor preference may select a stored display name.
            // In the protected profile only an explicit fresh Build ID is valid.
            if !protected {
                option.category = Some(s::SessionConfigOptionCategory::Mode);
            }
            options.push(option);
        }
        if protected && selection.mode == Mode::Build {
            options.extend(session.picker.get().map(|picker| picker.option()));
        }
        options.extend(self.effort_option(&selection));
        (!options.is_empty()).then_some(options)
    }

    /// Serialize a selection change against prompt admission and close.
    fn change_selection<T>(
        &self,
        id: &s::SessionId,
        change: impl FnOnce(&Session) -> Result<T, acp::Error>,
    ) -> Result<T, acp::Error> {
        self.require_init()?;
        if self.pending_load.lock().unwrap().as_deref() == Some(id.0.as_ref()) {
            return Err(invalid_params("session history is still loading"));
        }
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(id.0.as_ref())
            .cloned()
            .ok_or_else(|| invalid_params("Unknown ACP session"))?;
        let active = session.active.lock().unwrap();
        if session.closing.load(Ordering::Acquire) {
            return Err(invalid_params("session is closing"));
        }
        if active.is_some() {
            return Err(invalid_params(
                "Cannot change options during an active turn",
            ));
        }
        change(&session)
    }

    fn change_mode(&self, session: &Session, value: &str) -> Result<(), acp::Error> {
        if !self.supports_plan(session) {
            return Err(invalid_params(
                "Session mode is unavailable for this profile",
            ));
        }
        let mut selection = session.selection.lock().unwrap();
        let mode = Mode::ALL
            .into_iter()
            .find(|mode| selection.mode_id(*mode) == value)
            .ok_or_else(|| {
                invalid_params(if selection.protected_build.is_some() {
                    "Select a mode from this attachment's current options"
                } else {
                    "Unknown ACP session mode"
                })
            })?;
        selection.mode = mode;
        drop(selection);
        if mode == Mode::Plan {
            if let Some(picker) = session.picker.get() {
                picker.clear();
            }
        }
        Ok(())
    }

    pub(super) fn set_session_mode(
        &self,
        req: &s::SetSessionModeRequest,
        cx: &Conn,
    ) -> Result<s::SetSessionModeResponse, acp::Error> {
        self.change_selection(&req.session_id, |session| {
            self.change_mode(session, &req.mode_id.0)?;
            if self.loaded.config.acp.planning_mode {
                notify(
                    cx,
                    None,
                    s::SessionNotification::new(
                        req.session_id.clone(),
                        self.command_update_for(session),
                    ),
                )?;
                notify(
                    cx,
                    None,
                    s::SessionNotification::new(
                        req.session_id.clone(),
                        s::SessionUpdate::CurrentModeUpdate(s::CurrentModeUpdate::new(
                            req.mode_id.clone(),
                        )),
                    ),
                )?;
            }
            notify(
                cx,
                self.remote.as_ref().map(|remote| remote.wire.as_ref()),
                s::SessionNotification::new(
                    req.session_id.clone(),
                    s::SessionUpdate::ConfigOptionUpdate(s::ConfigOptionUpdate::new(
                        self.session_options(session).unwrap_or_default(),
                    )),
                ),
            )?;
            Ok(s::SetSessionModeResponse::new())
        })
    }

    pub(super) fn set_config_option(
        &self,
        req: &s::SetSessionConfigOptionRequest,
        cx: &Conn,
    ) -> Result<s::SetSessionConfigOptionResponse, acp::Error> {
        self.change_selection(&req.session_id, |session| {
            let value = req.value.as_value_id().map(|id| id.0.as_ref());
            match (req.config_id.0.as_ref(), value) {
                ("model", Some(model)) => {
                    let choices = self.model_choices();
                    if !choices.contains(&model) {
                        return Err(invalid_params("Model is not enabled for this ACP agent"));
                    }
                    let mut selection = session.selection.lock().unwrap();
                    let model = (choices.first() != Some(&model)).then(|| model.to_owned());
                    if selection.model != model {
                        selection.effort = None;
                        selection.model = model;
                    }
                }
                ("effort", Some(value)) => {
                    let mut selection = session.selection.lock().unwrap();
                    let policy = self.reasoning_policy(&selection).ok_or_else(|| {
                        invalid_params("Reasoning effort is unavailable for this model")
                    })?;
                    selection.effort = if value == "default" {
                        None
                    } else {
                        Some(
                            policy
                                .supported_levels
                                .iter()
                                .copied()
                                .find(|level| effort_label(*level).0 == value)
                                .ok_or_else(|| {
                                    invalid_params("Reasoning effort is not enabled for this model")
                                })?,
                        )
                    };
                }
                ("mode", Some(value)) => {
                    self.change_mode(session, value)?;
                    if self.loaded.config.acp.planning_mode {
                        notify(
                            cx,
                            None,
                            s::SessionNotification::new(
                                req.session_id.clone(),
                                self.command_update_for(session),
                            ),
                        )?;
                    }
                }
                (skill_picker::ID, _) if session.selection.lock().unwrap().mode == Mode::Build => {
                    let picker = session
                        .picker
                        .get()
                        .ok_or_else(|| invalid_params("Unknown ACP configuration option"))?;
                    if let Err(error) = picker.select(&req.value) {
                        self.take_skill(session, &req.session_id.0, cx)?;
                        return Err(error);
                    }
                }
                _ => {
                    return Err(invalid_params(
                        "Unknown ACP configuration option or invalid value",
                    ))
                }
            }
            Ok(s::SetSessionConfigOptionResponse::new(
                self.session_options(session).unwrap_or_default(),
            ))
        })
    }

    pub(super) fn apply_selection(
        &self,
        selection: &Selection,
        engine: &mut Engine,
    ) -> Result<(), acp::Error> {
        if selection.model.is_some() || selection.effort.is_some() {
            let mut provider = self.loaded.config.provider.clone();
            if let Some(model) = &selection.model {
                provider.model = Some(model.clone());
                provider.reasoning = None;
                engine.session_identity_model = Some(engine.provider.model().to_owned());
            }
            if let (Some(policy), Some(level)) = (&mut provider.reasoning, selection.effort) {
                policy.mode = ReasoningMode::Fixed;
                policy.baseline = level;
                policy.elevated = None;
                policy.max_escalations = None;
            }
            engine.provider =
                crate::provider::from_config(&provider, self.loaded.config.memory.is_some())
                    .map_err(|e| map_harness(&e))?;
        }
        if selection.protected_plan() {
            planning::restrict(engine)?;
        } else if selection.mode == Mode::Plan {
            // Preserve the durable identity and approval floors. The working
            // tool schema and execution checks both use this filtered authority.
            engine.policy.granted_tools.retain(|name| {
                PLAN_TOOLS.contains(&name.as_str())
                    && engine
                        .registry
                        .get(name)
                        .is_some_and(|tool| tool.effect() == tools::Effect::ReadOnly)
            });
            engine.jobs = None;
            engine.system_prompt.push_str(PLAN_INSTRUCTIONS);
        }
        Ok(())
    }
}
