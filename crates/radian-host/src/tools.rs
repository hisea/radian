//! The combined tool provider: the built-in coding tools and the MCP servers, behind one
//! `ToolProvider` so `Agent` still has a single provider type.
//!
//! Built-in names (coding) are checked first and may not collide with each other or with an MCP
//! tool name; a collision fails `open_session` rather than silently shadowing one of them.

use std::collections::HashSet;

use agent_extensions::{McpSession, McpToolProvider};
use radian_coding::{AskSession, AskTools, CodingSession, CodingTools, ToolPresence};
use radian_core::{
    ToolCall, ToolContext, ToolError, ToolFailure, ToolOutput, ToolProvider, ToolSession, ToolSpec,
};

use crate::goal::{GoalSession, GoalTools};
use crate::skills::tools::{SkillSession, SkillTools};
use crate::subagent::{SubagentSession, SubagentTools};

pub struct HostTools {
    coding: Option<CodingTools>,
    /// `goal` (ADR 0047). Host-level like `ask_user`: mounted always, so the model's
    /// write end of the persistent goal exists in every session; without an active goal
    /// it answers `no_active_goal`.
    goal: Option<GoalTools>,
    /// `ask_user` (ADR 0024 Q5). Separate from the coding tools: a host with no workspace
    /// still has a human to ask.
    ask: Option<AskTools>,
    /// `skill` (ADR 0025 S3). Read-only, so it is mounted whenever skills were discovered.
    skills: Option<SkillTools>,
    /// `subagent` (ADR 0043 decision 2). Mounted only in a parent session; `open_session`
    /// never passes it for a session whose `parent` relation is `"subagent"` (depth 1).
    subagent: Option<SubagentTools>,
    mcp: McpToolProvider,
    /// The session's built-in tool allow-list. `None` (the default) mounts every built-in the
    /// host has; `Some` mounts only these names — the others are not
    /// in the model's tool list at all and are not in the `<runtime>` layer (the permission
    /// `deny` the registry still installs is defence in depth beneath that). MCP tools are not
    /// in this universe; they stay governed by the session's configured MCP servers/provider.
    tool_allow: Option<Vec<String>>,
    /// Where the opened session's tool specs are reported. Set by `open_session` when
    /// present, so a host that needs the model-visible set (the inspector's tools page)
    /// can read it without a Core API change: the driver owns the `AgentSession`, but the
    /// provider runs inside it and can publish the specs it just opened.
    spec_sink: Option<std::sync::Arc<std::sync::Mutex<Option<Vec<ToolSpec>>>>>,
}

/// Every built-in tool name (ADR 0043 §4), in the order the manual lists them. The
/// `radian exec --tools` parser and the docs drift test both read this list.
pub const BUILT_IN_TOOLS: [&str; 11] = [
    "read", "write", "patch", "glob", "grep", "shell", "job", "ask_user", "skill", "subagent",
    "goal",
];

/// The core set (ADR 0043 §4): what `radian exec` mounts when `--tools` is absent. `skill`
/// joins it only for a skill the user placed ([`ToolSet::allow_list`]).
pub const CORE_TOOLS: [&str; 6] = ["read", "write", "patch", "shell", "job", "ask_user"];

/// Which built-in tools a session mounts (ADR 0043 §4). Each tool's own mount rule still
/// applies inside the set: `shell` needs a sandbox, `ask_user` a person who can answer,
/// `skill` a discovered skill, `subagent` a parent session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ToolSet {
    /// Every built-in tool.
    #[default]
    All,
    /// [`CORE_TOOLS`], and `skill` when a skill that is not built in was discovered.
    Core,
    /// Exactly these names.
    Only(Vec<String>),
}

impl ToolSet {
    /// The allow-list for a session that discovered `skills`. `None` mounts every built-in.
    pub fn allow_list(&self, skills: &[crate::skills::Skill]) -> Option<Vec<String>> {
        match self {
            Self::All => None,
            Self::Only(names) => Some(names.clone()),
            Self::Core => {
                let mut names: Vec<String> = CORE_TOOLS.iter().map(|&n| n.to_owned()).collect();
                if skills
                    .iter()
                    .any(|skill| skill.source != crate::skills::SkillSource::Builtin)
                {
                    names.push("skill".to_owned());
                }
                Some(names)
            }
        }
    }

    /// Parses a `--tools` value: `all`, `core`, or built-in tool names separated by commas.
    /// An unknown name is an error that lists the allowed names.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "all" => return Ok(Self::All),
            "core" => return Ok(Self::Core),
            _ => {}
        }
        let mut names = Vec::new();
        for name in raw
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !BUILT_IN_TOOLS.contains(&name) {
                return Err(format!(
                    "--tools: `{name}` is not a built-in tool; use `all`, `core`, or names from: {}",
                    BUILT_IN_TOOLS.join(", ")
                ));
            }
            if !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
        Ok(Self::Only(names))
    }
}

impl HostTools {
    pub fn new(coding: Option<CodingTools>, mcp: McpToolProvider) -> Self {
        Self {
            coding,
            goal: None,
            ask: None,
            skills: None,
            subagent: None,
            mcp,
            tool_allow: None,
            spec_sink: None,
        }
    }

    /// Publish the opened session's tool specs into `sink` (the inspector's tools page).
    /// The sink is filled by `open_session` with the same `specs` the `HostSession`
    /// carries, so the snapshot is the provider's own list, not a reconstruction.
    pub fn with_spec_sink(
        mut self,
        sink: std::sync::Arc<std::sync::Mutex<Option<Vec<ToolSpec>>>>,
    ) -> Self {
        self.spec_sink = Some(sink);
        self
    }

    /// Mount only the built-in tools this allow-list names. `None` mounts every built-in the
    /// host has. This is the "not in the list is not
    /// mounted" rule; the permission layer's `deny` (the registry's `with_denied_tools`) still
    /// stands beneath it, so a name that somehow reaches the layer is refused too.
    pub fn with_tool_allow(mut self, allow: Option<Vec<String>>) -> Self {
        self.tool_allow = allow;
        self
    }

    /// Whether a built-in tool name may be mounted under the allow-list.
    fn allows(&self, name: &str) -> bool {
        match &self.tool_allow {
            Some(allow) => allow.iter().any(|allowed| allowed == name),
            None => true,
        }
    }

    /// Mounts `goal` (ADR 0047). The host calls this with the session's shared goal
    /// state and journal, so the tool journals every write it applies.
    pub fn with_goal(mut self, goal: GoalTools) -> Self {
        self.goal = Some(goal);
        self
    }

    /// Mounts `ask_user`. The host calls this only when a human is there to answer; without it
    /// the model's tool list has no `ask_user` at all.
    pub fn with_ask(mut self, ask: AskTools) -> Self {
        self.ask = Some(ask);
        self
    }

    /// Mounts the `skill` tool (ADR 0025 S3). Without a discovered skill the model's tool list
    /// has no `skill` at all, so a host with no skills does not advertise it.
    pub fn with_skills(mut self, skills: SkillTools) -> Self {
        self.skills = Some(skills);
        self
    }

    /// Mounts `subagent` (ADR 0043 decision 2). A child session never receives this: the
    /// caller (`open_session`) drops the launch parts when the session's `parent` relation is
    /// `"subagent"`, which is the depth-1 rule.
    pub fn with_subagent(mut self, subagent: SubagentTools) -> Self {
        self.subagent = Some(subagent);
        self
    }
}

pub struct HostSession {
    coding: Option<CodingSession>,
    goal: Option<GoalSession>,
    ask: Option<AskSession>,
    skills: Option<SkillSession>,
    subagent: Option<SubagentSession>,
    mcp: McpSession,
    specs: Vec<ToolSpec>,
    coding_names: HashSet<String>,
    ask_names: HashSet<String>,
    skill_names: HashSet<String>,
    subagent_names: HashSet<String>,
    goal_names: HashSet<String>,
}

impl ToolProvider for HostTools {
    type Session = HostSession;

    async fn open_session(&self) -> Result<Self::Session, ToolError> {
        // Open MCP first: if it fails, no built-in state needs unwinding.
        let mcp = self.mcp.open_session().await?;
        let coding = match &self.coding {
            Some(coding) => Some(
                coding
                    .open_session_with(ToolPresence::from_allow(self.tool_allow.as_deref()))
                    .await?,
            ),
            None => None,
        };
        let goal = match &self.goal {
            Some(goal) => Some(goal.open_session().await?),
            None => None,
        };
        let ask = match &self.ask {
            Some(ask) => Some(ask.open_session().await?),
            None => None,
        };
        let skills = match &self.skills {
            Some(skills) => Some(skills.open_session().await?),
            None => None,
        };
        let subagent = match &self.subagent {
            Some(subagent) => Some(subagent.open_session().await?),
            None => None,
        };

        let mut coding_names = HashSet::new();
        let mut ask_names = HashSet::new();
        let mut skill_names = HashSet::new();
        let mut subagent_names = HashSet::new();
        let mut goal_names = HashSet::new();
        let mut built_in_specs: Vec<ToolSpec> = Vec::new();
        if let Some(coding) = &coding {
            for spec in coding.tool_specs() {
                coding_names.insert(spec.name.clone());
                built_in_specs.push(spec.clone());
            }
        }
        if let Some(goal) = &goal {
            for spec in goal.tool_specs() {
                goal_names.insert(spec.name.clone());
                built_in_specs.push(spec.clone());
            }
        }
        if let Some(ask) = &ask {
            for spec in ask.tool_specs() {
                ask_names.insert(spec.name.clone());
                built_in_specs.push(spec.clone());
            }
        }
        if let Some(skills) = &skills {
            for spec in skills.tool_specs() {
                skill_names.insert(spec.name.clone());
                built_in_specs.push(spec.clone());
            }
        }
        if let Some(subagent) = &subagent {
            for spec in subagent.tool_specs() {
                subagent_names.insert(spec.name.clone());
                built_in_specs.push(spec.clone());
            }
        }
        // The session allow-list is a physical unmount. Drop every unlisted built-in spec
        // **and** its dispatch name, so a call to it is an unknown tool, not merely denied. MCP
        // specs are dynamic and are never filtered here (the session's configured MCP servers
        // govern them). The permission-layer `deny` for the same names is kept (defence depth).
        if self.tool_allow.is_some() {
            coding_names.retain(|name| self.allows(name));
            ask_names.retain(|name| self.allows(name));
            skill_names.retain(|name| self.allows(name));
            subagent_names.retain(|name| self.allows(name));
            goal_names.retain(|name| self.allows(name));
            built_in_specs.retain(|spec| self.allows(&spec.name));
        }
        let specs = merge_tool_specs(built_in_specs, mcp.tool_specs().to_vec())?;
        if let Some(sink) = &self.spec_sink {
            *sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(specs.clone());
        }

        Ok(HostSession {
            coding,
            goal,
            ask,
            skills,
            subagent,
            mcp,
            specs,
            coding_names,
            ask_names,
            skill_names,
            subagent_names,
            goal_names,
        })
    }
}

impl ToolSession for HostSession {
    fn tool_specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    async fn execute(
        &self,
        call: &ToolCall,
        cx: ToolContext<'_>,
    ) -> Result<ToolOutput, ToolFailure> {
        if self.skill_names.contains(&call.name) {
            match &self.skills {
                Some(skills) => skills.execute(call, cx).await,
                None => Err(ToolFailure::new(
                    "unknown_tool",
                    format!("`{}` has no skill session", call.name),
                )),
            }
        } else if self.subagent_names.contains(&call.name) {
            match &self.subagent {
                Some(subagent) => subagent.execute(call, cx).await,
                None => Err(ToolFailure::new(
                    "unknown_tool",
                    format!("`{}` has no subagent session", call.name),
                )),
            }
        } else if self.ask_names.contains(&call.name) {
            match &self.ask {
                Some(ask) => ask.execute(call, cx).await,
                None => Err(ToolFailure::new(
                    "unknown_tool",
                    format!("`{}` has no question session", call.name),
                )),
            }
        } else if self.goal_names.contains(&call.name) {
            match &self.goal {
                Some(goal) => goal.execute(call, cx).await,
                None => Err(ToolFailure::new(
                    "unknown_tool",
                    format!("`{}` has no goal session", call.name),
                )),
            }
        } else if self.coding_names.contains(&call.name) {
            match &self.coding {
                Some(coding) => coding.execute(call, cx).await,
                None => Err(ToolFailure::new(
                    "unknown_tool",
                    format!("`{}` has no built-in session", call.name),
                )),
            }
        } else {
            self.mcp.execute(call, cx).await
        }
    }

    async fn close(&mut self) -> Result<(), ToolError> {
        // Session end (ADR 0037 decision 6): kill every running background job's process
        // group. The registry also kills on drop (the panic path), but a normal shutdown
        // names it here.
        if let Some(coding) = &self.coding {
            coding.shutdown_jobs();
            coding.shutdown_outputs();
        }
        self.mcp.close().await
    }
}

/// Merges the built-in specs (coding) with the MCP specs, refusing a name that is
/// defined twice — including two built-ins.
///
/// Split out and public so the rule is testable on its own: with the current alias scheme
/// (`server__tool`) a real MCP server cannot produce a built-in name, so a silent override
/// would be the only way this could ever go wrong — and an error is the safe end of that.
pub fn merge_tool_specs(
    built_in: Vec<ToolSpec>,
    mcp: Vec<ToolSpec>,
) -> Result<Vec<ToolSpec>, ToolError> {
    let mut specs: Vec<ToolSpec> = Vec::with_capacity(built_in.len() + mcp.len());
    for spec in built_in {
        if specs.iter().any(|existing| existing.name == spec.name) {
            return Err(ToolError(format!(
                "duplicate built-in tool name `{}`: two built-in providers define it",
                spec.name
            )));
        }
        specs.push(spec);
    }
    for spec in mcp {
        if specs.iter().any(|existing| existing.name == spec.name) {
            return Err(ToolError(format!(
                "duplicate tool name `{}`: the built-in tools and an MCP server both define it",
                spec.name
            )));
        }
        specs.push(spec);
    }
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use radian_core::ToolConcurrency;
    use serde_json::json;

    fn skill_from(source: crate::skills::SkillSource) -> crate::skills::Skill {
        crate::skills::Skill {
            name: "s".to_owned(),
            description: "d".to_owned(),
            path: "/x/SKILL.md".into(),
            dir: "/x".into(),
            disable_model_invocation: false,
            source,
            body: None,
        }
    }

    /// ADR 0043 §4: `all`, `core`, or names from the catalog; a duplicate is kept once and
    /// an unknown name is an error that lists the catalog.
    #[test]
    fn a_tools_value_parses_to_a_set() {
        assert_eq!(ToolSet::parse("all"), Ok(ToolSet::All));
        assert_eq!(ToolSet::parse(" core "), Ok(ToolSet::Core));
        assert_eq!(
            ToolSet::parse("read, grep,read,"),
            Ok(ToolSet::Only(vec!["read".to_owned(), "grep".to_owned()]))
        );
        let error = ToolSet::parse("read,list").unwrap_err();
        assert!(error.contains("`list` is not a built-in tool"), "{error}");
        assert!(error.contains(&BUILT_IN_TOOLS.join(", ")), "{error}");
        // The two words are values, not tool names inside a list.
        assert!(ToolSet::parse("read,all").is_err());
        for name in CORE_TOOLS {
            assert!(BUILT_IN_TOOLS.contains(&name), "{name}");
        }
    }

    /// ADR 0043 §4: the core set gains `skill` only for a skill that is not built in.
    #[test]
    fn the_core_set_mounts_skill_only_for_a_skill_the_user_placed() {
        use crate::skills::SkillSource;
        let core: Vec<String> = CORE_TOOLS.iter().map(|&name| name.to_owned()).collect();
        assert_eq!(ToolSet::Core.allow_list(&[]), Some(core.clone()));
        assert_eq!(
            ToolSet::Core.allow_list(&[skill_from(SkillSource::Builtin)]),
            Some(core.clone())
        );
        for source in [SkillSource::User, SkillSource::Extra, SkillSource::Project] {
            let allow = ToolSet::Core
                .allow_list(&[skill_from(SkillSource::Builtin), skill_from(source)])
                .unwrap();
            assert_eq!(
                allow.last().map(String::as_str),
                Some("skill"),
                "{source:?}"
            );
            assert_eq!(allow[..allow.len() - 1], core[..]);
        }
        assert_eq!(ToolSet::All.allow_list(&[]), None);
        assert_eq!(
            ToolSet::Only(vec!["read".to_owned()]).allow_list(&[skill_from(SkillSource::User)]),
            Some(vec!["read".to_owned()])
        );
    }

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            concurrency: ToolConcurrency::Exclusive,
        }
    }

    #[test]
    fn a_duplicate_tool_name_is_refused_not_shadowed() {
        let error = merge_tool_specs(vec![spec("read")], vec![spec("read")]).unwrap_err();
        assert!(
            error.0.contains("duplicate tool name `read`"),
            "{}",
            error.0
        );
    }

    #[test]
    fn two_built_in_providers_cannot_define_the_same_name() {
        let error = merge_tool_specs(vec![spec("read"), spec("read")], vec![]).unwrap_err();
        assert!(error.0.contains("two built-in providers"), "{}", error.0);
    }

    #[test]
    fn distinct_names_merge_in_order() {
        let merged = merge_tool_specs(vec![spec("read")], vec![spec("fx__echo")]).unwrap();
        let names: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["read", "fx__echo"]);
    }
}
