//! Approval policy for manifatura: rules that allow, ask about or deny tool calls, by tool and,
//! for shell commands, by command prefix, and rules that mark tools as only reading. A command
//! line is split into the simple commands it runs ([`shell::parse`], on tree-sitter-bash), and
//! each is checked.
//!
//! ```no_run
//! use manifatura_kit::Approvals;
//! use manifatura_policy::{Decision, Policy, Rules};
//!
//! let rules: Rules = serde_json::from_str(r#"{
//!     "allow": ["exec_command(git commit)", "mcp__exa__*"],
//!     "deny": ["exec_command(git push --force)"],
//!     "agents": { "reviewer": { "deny": ["mcp__exa__*"] } }
//! }"#).unwrap();
//! let approvals = Approvals::new();
//! let policy = Policy::new()
//!     .rules("config.toml", &rules).unwrap()
//!     .tool_default("read", Decision::Allow)
//!     .default(Decision::Ask);
//! let agent = manifatura_core::Agent::new("…").hooks(policy.hooks(&approvals));
//! ```
//!
//! Rules come from any number of sources (config files, say), each [`Entry`] keeping where it
//! came from. A rule applies to every agent, or only to the agent it names: the hook reads the
//! agent from the session ([`HookCx::agent_name`](manifatura_core::HookCx::agent_name)). A rule
//! names a tool by the name the model calls it or by its alias, `mcp__<server>__<tool>` for a
//! tool from an MCP server ([`Policy::tool_alias`]).
//!
//! How a call is decided, over the rules from every source that apply to the call's agent:
//!
//! 1. Rules and guards: a `deny` rule that matches the call (or, for a command, any simple
//!    command in it) denies it; otherwise a [`Policy::guard`] that picks it asks, offering
//!    nothing to remember; otherwise an `ask` rule asks. An `allow` rule allows a call of a tool it
//!    names; for a command, every simple command must be allowed by a rule, and the line must
//!    not be opaque. So a `deny` in one source beats an `allow` in another, and no rule carves
//!    an exception out of a `deny`.
//! 2. Otherwise the defaults, in the order given: [`Policy::when`] and
//!    [`Policy::tool_default`]; then [`Policy::default`] (ask, unless set).
//!
//! A `read_only` rule decides nothing by itself: it says that a tool only reads, which
//! [`Policy::is_read_only`] reports. Commands are classified by [`shell::read_only`] instead.
//!
//! Asking goes through [`Approvals`]: the request offers, for a command, the rules that would
//! allow it next time (`exec_command(git commit)`, never `rm` or `bash`), which
//! [`Answer::AllowAndRemember`] adds to the policy and hands to [`Policy::on_remember`] for the
//! app to save. [`Answer::AllowAlways`] allows the same call (a command) or the tool (anything
//! else) for the rest of the session. Rules are not a security boundary: a sandbox is.

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod shell;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use manifatura_core::{HookCx, Hooks, SessionId, Tool, ToolCall, hook};
use manifatura_kit::{
    Answer, Approvals, Request, approval_key, call_scope, denial, name_matches, record,
};
use serde::{Deserialize, Serialize};

/// What to do with a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Run it.
    Allow,
    /// Ask someone first.
    Ask,
    /// Refuse it.
    Deny,
}

impl std::fmt::Display for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Decision::Allow => "allow",
            Decision::Ask => "ask",
            Decision::Deny => "deny",
        })
    }
}

/// One rule: a tool name (`*` matches any run of characters, as in `mcp__github__*`) and,
/// optionally, a command prefix for tools that run shell commands. Written
/// `exec_command(git commit)`; a trailing `*` or `:*` in the prefix is ignored.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rule {
    /// The tool, or a pattern of tool names.
    pub tool: String,
    /// For a command tool: the words a simple command starts with.
    pub command: Option<Vec<String>>,
}

impl Rule {
    /// A rule for every call of the tools `tool` names.
    pub fn tool(tool: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            command: None,
        }
    }

    /// A rule for commands of the tool `tool` that start with `prefix`.
    pub fn command<S: Into<String>>(
        tool: impl Into<String>,
        prefix: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            tool: tool.into(),
            command: Some(prefix.into_iter().map(Into::into).collect()),
        }
    }

    /// Reads `tool` or `tool(prefix words)`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let Some(open) = text.find('(') else {
            if text.is_empty() || text.contains(char::is_whitespace) {
                return Err(format!(
                    "`{text}` is not a rule: write `tool` or `tool(command prefix)`"
                ));
            }
            return Ok(Rule::tool(text));
        };
        let (tool, rest) = text.split_at(open);
        let Some(inner) = rest[1..].strip_suffix(')') else {
            return Err(format!("`{text}`: the command prefix must end with `)`"));
        };
        let mut words: Vec<String> = inner.split_whitespace().map(str::to_string).collect();
        if let Some(last) = words.last_mut() {
            if last == "*" {
                words.pop();
            } else if let Some(s) = last.strip_suffix(":*") {
                *last = s.to_string();
            }
        }
        if tool.trim().is_empty() || words.is_empty() {
            return Err(format!("`{text}` names no tool or no command"));
        }
        Ok(Rule::command(tool.trim(), words))
    }

    fn matches_tool(&self, name: &str, alias: Option<&str>) -> bool {
        name_matches(&self.tool, name, alias)
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.command {
            Some(words) => write!(f, "{}({})", self.tool, words.join(" ")),
            None => f.write_str(&self.tool),
        }
    }
}

impl std::str::FromStr for Rule {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Rule::parse(s)
    }
}

/// A rule as the policy holds it: what it matches, what it does, for which agent and from where.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Entry {
    /// What it matches.
    pub rule: Rule,
    /// What it decides.
    pub decision: Decision,
    /// The agent it applies to; `None` for every agent.
    pub agent: Option<String>,
    /// Where it came from, such as a config file; `None` for rules added in code.
    pub source: Option<String>,
}

impl Entry {
    /// A rule for every agent, added in code.
    pub fn new(rule: Rule, decision: Decision) -> Self {
        Self {
            rule,
            decision,
            agent: None,
            source: None,
        }
    }

    /// Only for the agent named `agent`.
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// From `source`.
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    fn applies_to(&self, agent: Option<&str>) -> bool {
        match &self.agent {
            None => true,
            Some(a) => agent == Some(a.as_str()),
        }
    }

    fn matches_tool(&self, name: &str, alias: Option<&str>) -> bool {
        self.rule.matches_tool(name, alias)
    }
}

/// `rule`, then ` for agent` and ` in source` where they are set.
impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}`", self.rule)?;
        if let Some(agent) = &self.agent {
            write!(f, " for {agent}")?;
        }
        if let Some(source) = &self.source {
            write!(f, " in {source}")?;
        }
        Ok(())
    }
}

/// One agent's rules in a config file: the same three lists as [`Rules`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentRules {
    /// Rules that allow.
    pub allow: Vec<String>,
    /// Rules that ask.
    pub ask: Vec<String>,
    /// Rules that deny.
    pub deny: Vec<String>,
}

impl AgentRules {
    fn lists(&self) -> [(&Vec<String>, Decision); 3] {
        [
            (&self.allow, Decision::Allow),
            (&self.ask, Decision::Ask),
            (&self.deny, Decision::Deny),
        ]
    }

    fn is_empty(&self) -> bool {
        self.lists().iter().all(|(l, _)| l.is_empty())
    }
}

/// Rules as a config file holds them: lists of rule texts by what they decide, and the same
/// lists for single agents.
///
/// ```toml
/// allow = ["exec_command(git commit)", "mcp__exa__*"]
/// ask = ["mcp__github__*"]
/// deny = ["exec_command(git push --force)"]
///
/// [agents.reviewer]
/// deny = ["mcp__github__*"]
/// ```
///
/// A `read_only` rule names tools, not commands: commands are classified by
/// [`shell::read_only`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    /// Rules that allow.
    pub allow: Vec<String>,
    /// Rules that ask.
    pub ask: Vec<String>,
    /// Rules that deny.
    pub deny: Vec<String>,
    /// Rules for single agents, by agent name.
    pub agents: BTreeMap<String, AgentRules>,
}

impl Rules {
    fn base(&self) -> AgentRules {
        AgentRules {
            allow: self.allow.clone(),
            ask: self.ask.clone(),
            deny: self.deny.clone(),
        }
    }

    /// Whether there are no rules at all.
    pub fn is_empty(&self) -> bool {
        self.base().is_empty() && self.agents.values().all(AgentRules::is_empty)
    }

    /// Only the rules that restrict (`ask`, `deny`), for a source that may not grant.
    pub fn restrictions(&self) -> Rules {
        Rules {
            ask: self.ask.clone(),
            deny: self.deny.clone(),
            agents: self
                .agents
                .iter()
                .map(|(name, a)| {
                    let kept = AgentRules {
                        ask: a.ask.clone(),
                        deny: a.deny.clone(),
                        ..AgentRules::default()
                    };
                    (name.clone(), kept)
                })
                .filter(|(_, a)| !a.is_empty())
                .collect(),
            ..Rules::default()
        }
    }

    /// The `allow` rules, with `agent: ` before one agent's: what
    /// [`restrictions`](Self::restrictions) leaves out.
    pub fn grants(&self) -> Vec<String> {
        let mut out: Vec<String> = self.allow.clone();
        for (name, rules) in &self.agents {
            out.extend(rules.allow.iter().map(|text| format!("{name}: {text}")));
        }
        out
    }

    /// The rules as entries from `source`.
    pub fn entries(&self, source: &str) -> Result<Vec<Entry>, String> {
        let mut out = Vec::new();
        let mut add = |agent: Option<&str>, rules: &AgentRules| -> Result<(), String> {
            for (list, decision) in rules.lists() {
                for text in list {
                    let mut entry = Entry::new(Rule::parse(text)?, decision).source(source);
                    if let Some(a) = agent {
                        entry = entry.agent(a);
                    }
                    out.push(entry);
                }
            }
            Ok(())
        };
        add(None, &self.base())?;
        for (name, rules) in &self.agents {
            add(Some(name), rules)?;
        }
        Ok(out)
    }
}

/// What [`Policy::decide`] concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Verdict {
    /// The decision.
    pub decision: Decision,
    /// The rule that decided, if one did.
    pub rule: Option<Entry>,
    /// For a call that asks: the rules that would allow it next time, if it is safe to offer
    /// them.
    pub remember: Vec<Rule>,
    /// The guard that asks, if one does ([`Policy::guard`]).
    pub guard: Option<String>,
}

/// Who makes a call: the session, the agent running it, and another name the tool goes by
/// (such as `mcp__server__tool` for a tool the model calls `server__tool`).
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The session.
    pub session: &'a SessionId,
    /// The agent's name, for rules that name one.
    pub agent: Option<&'a str>,
    /// Another name rules may use for the tool.
    pub alias: Option<&'a str>,
    /// Whether the call is made with read-only access: a tool not known to only read asks,
    /// offering to say it does.
    pub read_only: bool,
}

impl<'a> Context<'a> {
    /// A call in `session`, by no particular agent.
    pub fn new(session: &'a SessionId) -> Self {
        Self {
            session,
            agent: None,
            alias: None,
            read_only: false,
        }
    }

    /// Made by the agent named `agent`.
    pub fn agent(mut self, agent: &'a str) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Of a tool rules may also name `alias`.
    pub fn alias(mut self, alias: &'a str) -> Self {
        self.alias = Some(alias);
        self
    }

    /// With read-only access, or not.
    pub fn read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }
}

/// Picks calls, as [`Policy::when`] and [`Policy::limit`] do.
type When = Arc<dyn Fn(&ToolCall, Context<'_>) -> bool + Send + Sync>;
type Remember = Arc<dyn Fn(&Rule, Option<&str>) + Send + Sync>;
type Alias = Arc<dyn Fn(&Tool) -> Option<String> + Send + Sync>;
type Tree = Arc<dyn Fn(&HookCx) -> String + Send + Sync>;

/// Rules and defaults deciding which calls run, which ask and which are refused. Cheap to
/// clone; clones share their rules, so a rule remembered in one session holds in all.
#[derive(Clone)]
pub struct Policy(Arc<RwLock<Inner>>);

struct Inner {
    entries: Vec<Entry>,
    /// Each with its name, if it was given one, for listing.
    defaults: Vec<(Option<String>, When, Decision)>,
    /// Calls that ask whatever the rules allow, by name.
    guards: Vec<(String, When)>,
    default: Decision,
    /// Tools that run shell commands, by the input field holding the command.
    command_fields: HashMap<String, String>,
    /// Sources whose rules do not allow calls `when` picks.
    limits: Vec<(String, When)>,
    /// Where remembered rules may be kept, and the source each place's rules load as.
    places: Vec<(String, String)>,
    /// Which tool calls that ask may offer a rule for the tool to remember.
    remember_tools: Option<When>,
    on_remember: Option<Remember>,
    /// Another name rules may use for a tool.
    alias: Alias,
    /// The tree of sessions a session's "always" answers hold in.
    session_tree: Option<Tree>,
    /// "Always" answers, by session tree and scope.
    always: Arc<Mutex<HashSet<(String, String)>>>,
}

impl Inner {
    /// Whether `entry` applies to `call` in `cx`: its agent, its tool, and no limit on its
    /// source that keeps it from allowing this call.
    fn applies(&self, entry: &Entry, call: &ToolCall, cx: Context<'_>) -> bool {
        entry.applies_to(cx.agent)
            && entry.matches_tool(&call.name, cx.alias)
            && !(entry.decision == Decision::Allow
                && self.limited(entry.source.as_deref(), call, cx))
    }

    /// Whether a limit keeps `source`'s rules from allowing `call`.
    fn limited(&self, source: Option<&str>, call: &ToolCall, cx: Context<'_>) -> bool {
        self.limits
            .iter()
            .any(|(limited, when)| source == Some(limited.as_str()) && when(call, cx))
    }
}

impl Inner {
    /// Whether `entry` applies to `call` in `cx`: its agent, its tool, and no limit on its
    /// source that keeps it from granting this call.
    fn applies(&self, entry: &Entry, call: &ToolCall, cx: Context<'_>) -> bool {
        entry.applies_to(cx.agent)
            && entry.matches_tool(&call.name, cx.alias)
            && !(entry.effect.grants()
                && self.limits.iter().any(|(source, when)| {
                    entry.source.as_deref() == Some(source.as_str()) && when(call, cx.session)
                }))
    }
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.0.read().unwrap();
        f.debug_struct("Policy")
            .field("entries", &inner.entries)
            .field("defaults", &inner.defaults.len())
            .field("default", &inner.default)
            .field("command_fields", &inner.command_fields)
            .finish_non_exhaustive()
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    /// No rules; every call asks. `exec_command` (`cmd`) is known as a command tool, and a tool
    /// from an MCP server goes by `mcp__<server>__<tool>` too ([`manifatura_kit::tool_alias`]).
    pub fn new() -> Self {
        Self(Arc::new(RwLock::new(Inner {
            entries: Vec::new(),
            defaults: Vec::new(),
            guards: Vec::new(),
            default: Decision::Ask,
            command_fields: [("exec_command", "cmd")]
                .into_iter()
                .map(|(t, f)| (t.to_string(), f.to_string()))
                .collect(),
            limits: Vec::new(),
            places: Vec::new(),
            place_sources: HashMap::new(),
            remember_tools: None,
            on_remember: None,
            alias: Arc::new(manifatura_kit::tool_alias),
            session_tree: None,
            always: Arc::default(),
        })))
    }

    fn edit(self, f: impl FnOnce(&mut Inner)) -> Self {
        f(&mut self.0.write().unwrap());
        self
    }

    /// Adds a rule for every agent.
    pub fn rule(self, rule: Rule, decision: Decision) -> Self {
        self.entry(Entry::new(rule, decision))
    }

    /// Adds an entry.
    pub fn entry(self, entry: Entry) -> Self {
        self.edit(|i| i.entries.push(entry))
    }

    /// Adds the rules of a config file, keeping `source` as where they came from.
    pub fn rules(self, source: impl Into<String>, rules: &Rules) -> Result<Self, String> {
        let entries = rules.entries(&source.into())?;
        Ok(self.edit(|i| i.entries.extend(entries)))
    }

    /// Decides calls no rule decides for which `when` is true; checked in the order added,
    /// with [`tool_default`](Self::tool_default), before the [`default`](Self::default).
    pub fn when(
        self,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
        decision: Decision,
    ) -> Self {
        self.edit(|i| i.defaults.push((None, Arc::new(when), decision)))
    }

    /// As [`when`](Self::when), named `name` in [`defaults`](Self::defaults).
    pub fn when_named(
        self,
        name: impl Into<String>,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
        decision: Decision,
    ) -> Self {
        let name = name.into();
        self.edit(|i| i.defaults.push((Some(name), Arc::new(when), decision)))
    }

    /// Decides calls of `tool` (a name or pattern, matched as rules are) that no rule decides;
    /// named by `tool` in [`defaults`](Self::defaults).
    pub fn tool_default(self, tool: impl Into<String>, decision: Decision) -> Self {
        let tool = tool.into();
        let name = tool.clone();
        self.when_named(
            name,
            move |call, cx| name_matches(&tool, &call.name, cx.alias),
            decision,
        )
    }

    /// The named defaults, in the order they are checked, then the overall default as
    /// `None`.
    pub fn defaults(&self) -> Vec<(Option<String>, Decision)> {
        let inner = self.0.read().unwrap();
        let mut out: Vec<_> = inner
            .defaults
            .iter()
            .filter_map(|(name, _, d)| name.clone().map(|n| (Some(n), *d)))
            .collect();
        out.push((None, inner.default));
        out
    }

    /// Asks about every call for which `when` is true, whatever the rules allow: only a `deny`
    /// rule decides before it, so no `allow` rule or default lets such a call run unasked, and
    /// the question offers no rule to remember. For calls too dangerous to allow by rule, such
    /// as deleting a tree of files; `name` is the question's reason. An "always" answer still
    /// holds for the same call in the session, as for any question.
    pub fn guard(
        self,
        name: impl Into<String>,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        let name = name.into();
        self.edit(|i| i.guards.push((name, Arc::new(when))))
    }

    /// The guards' names, in the order added.
    pub fn guards(&self) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner.guards.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Decides what nothing else decides (default: ask).
    pub fn default(self, decision: Decision) -> Self {
        self.edit(|i| i.default = decision)
    }

    /// Makes `tool` a command tool whose input field `field` holds a shell command line.
    pub fn command_tool(self, tool: impl Into<String>, field: impl Into<String>) -> Self {
        self.edit(|i| {
            i.command_fields.insert(tool.into(), field.into());
        })
    }

    /// Gives the other name rules may use for a tool, in place of
    /// [`manifatura_kit::tool_alias`]. The hooks ([`hooks`](Self::hooks),
    /// [`hide_denied`](Self::hide_denied)) both use it.
    pub fn tool_alias(
        self,
        alias: impl Fn(&Tool) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.edit(|i| i.alias = Arc::new(alias))
    }

    /// Keeps the `allow` rules from `source` from applying to calls for which `when` is true;
    /// its `ask` and `deny` rules still do. For a source that may allow some things but not
    /// others, such as a project's rules and commands leaving the sandbox.
    pub fn limit(
        self,
        source: impl Into<String>,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        let source = source.into();
        self.edit(|i| i.limits.push((source, Arc::new(when))))
    }

    /// Offers `place` for keeping remembered rules in each question that offers rules
    /// ([`Request::places`]), in the order places are added; the first is where
    /// [`Answer::AllowAndRemember`] keeps them. A rule kept there joins the policy as `source`
    /// at once, and a question leaves the place out when a [`limit`](Self::limit) keeps
    /// `source` from allowing the call, since a rule kept there could never allow it.
    pub fn remember_in(self, place: impl Into<String>, source: impl Into<String>) -> Self {
        let (place, source) = (place.into(), source.into());
        self.edit(|i| i.places.push((place, source)))
    }

    /// The places a question about `call` offers: those whose rules could allow it.
    fn offered_places(&self, call: &ToolCall, cx: Context<'_>) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner
            .places
            .iter()
            .filter(|(_, source)| !inner.limited(Some(source), call, cx))
            .map(|(place, _)| place.clone())
            .collect()
    }

    /// Lets a call of a tool that is not a command tool, which asks with no rule deciding it,
    /// offer a rule for the whole tool to remember, by its alias where it has one
    /// (`mcp__server__tool`), when `when` is true. Commands offer rules by prefix whatever this
    /// says.
    pub fn remember_tools(
        self,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.edit(|i| i.remember_tools = Some(Arc::new(when)))
    }

    /// Says that rules remembered in `place` load as `source` from then on. A question does not
    /// offer a place whose source a [`limit`](Self::limit) keeps from granting the call, since a
    /// rule kept there could never allow it: a project's file, say, for a command leaving the
    /// sandbox.
    pub fn place_source(self, place: impl Into<String>, source: impl Into<String>) -> Self {
        let (place, source) = (place.into(), source.into());
        self.edit(|i| {
            i.place_sources.insert(place, source);
        })
    }

    /// The places a question about `call` offers: those whose rules could allow it.
    fn offered_places(&self, call: &ToolCall, session: &SessionId) -> Vec<String> {
        let inner = self.0.read().unwrap();
        inner
            .places
            .iter()
            .filter(|place| match inner.place_sources.get(*place) {
                Some(source) => !inner
                    .limits
                    .iter()
                    .any(|(limited, when)| limited == source && when(call, session)),
                None => true,
            })
            .cloned()
            .collect()
    }

    /// Lets a call of a tool that is not a command tool, which asks with no rule deciding it,
    /// offer a rule for the whole tool to remember, by its alias where it has one
    /// (`mcp__server__tool`), when `when` is true. Commands offer rules by prefix whatever this
    /// says.
    pub fn remember_tools(
        self,
        when: impl Fn(&ToolCall, Context<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.edit(|i| i.remember_tools = Some(Arc::new(when)))
    }

    /// Called with each rule an [`Answer::AllowAndRemember`] or
    /// [`Answer::AllowAndRememberIn`] adds, and the place chosen, if places were offered, for
    /// the app to save.
    pub fn on_remember(self, f: impl Fn(&Rule, Option<&str>) + Send + Sync + 'static) -> Self {
        self.edit(|i| i.on_remember = Some(Arc::new(f)))
    }

    /// The tree of sessions a session belongs to, named by `f`: an "always" answer in one holds
    /// in every session of its tree while the policy lives, such as a session and its
    /// children: `.session_tree(|cx| cx.root().to_string())` ([`HookCx::root`]). Default: each
    /// session on its own. Answers are
    /// also kept in the session that gave them.
    pub fn session_tree(self, f: impl Fn(&HookCx) -> String + Send + Sync + 'static) -> Self {
        self.edit(|i| i.session_tree = Some(Arc::new(f)))
    }

    /// Removes the rules that came from `source`, as when it is no longer trusted.
    pub fn remove_source(&self, source: &str) {
        self.0
            .write()
            .unwrap()
            .entries
            .retain(|e| e.source.as_deref() != Some(source));
    }

    /// Replaces the rules that came from `source` with `rules`, at once: no call is decided
    /// with neither set in place. On an error in `rules`, the old ones stay.
    pub fn replace_source(&self, source: &str, rules: &Rules) -> Result<(), String> {
        let entries = rules.entries(source)?;
        let mut inner = self.0.write().unwrap();
        inner
            .entries
            .retain(|e| e.source.as_deref() != Some(source));
        inner.entries.extend(entries);
        Ok(())
    }

    /// Adds a rule for every agent to a policy in use.
    pub fn add_rule(&self, rule: Rule, decision: Decision) {
        self.add_entry(Entry::new(rule, decision));
    }

    /// Adds an entry to a policy in use.
    pub fn add_entry(&self, entry: Entry) {
        self.0.write().unwrap().entries.push(entry);
    }

    /// The rules, in the order added.
    pub fn list(&self) -> Vec<Entry> {
        self.0.read().unwrap().entries.clone()
    }

    /// The command line of `call`, for a command tool.
    fn command_line(&self, call: &ToolCall) -> Option<String> {
        let inner = self.0.read().unwrap();
        let field = inner.command_fields.get(&call.name)?;
        call.input[field.as_str()].as_str().map(str::to_string)
    }

    /// Whether a `deny` rule for `cx`'s agent refuses every call of `call`'s tool, whatever its
    /// input: a tool rule, not a command prefix. For hiding tools that could never run.
    pub fn denies_tool(&self, call: &ToolCall, cx: Context<'_>) -> bool {
        let inner = self.0.read().unwrap();
        inner.entries.iter().any(|e| {
            e.decision == Decision::Deny && e.rule.command.is_none() && inner.applies(e, call, cx)
        })
    }

    /// Decides `call`, made in `cx`.
    pub fn decide(&self, call: &ToolCall, cx: Context<'_>) -> Verdict {
        let line = self.command_line(call);
        let inner = self.0.read().unwrap();
        let rules: Vec<&Entry> = inner
            .entries
            .iter()
            .filter(|e| inner.applies(e, call, cx))
            .collect();
        let tool_rule = |d: Decision| {
            rules
                .iter()
                .find(|e| e.decision == d && e.rule.command.is_none())
                .map(|e| (*e).clone())
        };
        let verdict = |decision, rule| Verdict {
            decision,
            rule,
            remember: Vec::new(),
            guard: None,
        };

        let parsed = line.as_deref().map(shell::parse);
        // The rule of `decision` matching any of the simple commands.
        let command_rule = |d: Decision| -> Option<Entry> {
            let parsed = parsed.as_ref()?;
            rules.iter().find_map(|e| {
                let prefix = e.rule.command.as_ref()?;
                (e.decision == d && parsed.commands.iter().any(|c| c.words.starts_with(prefix)))
                    .then(|| (*e).clone())
            })
        };
        if let Some(r) = tool_rule(Decision::Deny).or_else(|| command_rule(Decision::Deny)) {
            return verdict(Decision::Deny, Some(r));
        }
        if let Some((name, _)) = inner.guards.iter().find(|(_, when)| when(call, cx)) {
            return Verdict {
                guard: Some(name.clone()),
                ..verdict(Decision::Ask, None)
            };
        }
        if let Some(r) = tool_rule(Decision::Ask).or_else(|| command_rule(Decision::Ask)) {
            return verdict(Decision::Ask, Some(r));
        }
        if let Some(r) = tool_rule(Decision::Allow) {
            return verdict(Decision::Allow, Some(r));
        }
        if inner.read_only_tools_allowed
            && let Some(r) = read_only_tool
        {
            return verdict(Decision::Allow, Some(r));
        }
        let mut remember = Vec::new();
        if let Some(parsed) = &parsed {
            let mut unallowed = Vec::new();
            let mut deciding = None;
            for c in &parsed.commands {
                let by_rule = rules.iter().find(|e| {
                    e.decision == Decision::Allow
                        && e.rule
                            .command
                            .as_ref()
                            .is_some_and(|p| c.words.starts_with(p))
                });
                match by_rule {
                    Some(e) => deciding = Some((*e).clone()),
                    None => unallowed.push(c),
                }
            }
            if !parsed.opaque && unallowed.is_empty() && !parsed.commands.is_empty() {
                return verdict(Decision::Allow, deciding);
            }
            if !parsed.opaque {
                for c in unallowed {
                    match shell::suggest(c) {
                        Some(prefix) => {
                            let r = Rule::command(call.name.clone(), prefix);
                            if !remember.contains(&r) {
                                remember.push(r);
                            }
                        }
                        // Offer rules only when they would allow the whole line next time.
                        None => {
                            remember.clear();
                            break;
                        }
                    }
                }
            }
        }
        let decision = inner
            .defaults
            .iter()
            .find(|(_, when, _)| when(call, cx))
            .map_or(inner.default, |(_, _, d)| *d);
        if decision == Decision::Ask
            && parsed.is_none()
            && inner
                .remember_tools
                .as_ref()
                .is_some_and(|when| when(call, cx))
        {
            remember.push(Rule::tool(cx.alias.unwrap_or(&call.name)));
        }
        Verdict {
            decision,
            rule: None,
            remember: if decision == Decision::Ask {
                remember
            } else {
                Vec::new()
            },
            guard: None,
        }
    }

    /// The other name rules may use for `tool`, as [`tool_alias`](Self::tool_alias) gives it.
    fn alias_of(&self, tool: &Tool) -> Option<String> {
        let alias = self.0.read().unwrap().alias.clone();
        alias(tool)
    }

    /// A `Step` hook that leaves out of each model call the tools a `deny` rule refuses as a
    /// whole for the session's agent ([`denies_tool`](Self::denies_tool)), deferred ones
    /// included, so the model is never offered a tool that cannot run. A rule with a command
    /// prefix hides nothing. It is worked out again at every step, so a rule added or removed
    /// mid-session takes effect at the next call. Register it after the hooks that add tools
    /// and before one that indexes deferred tools (such as `manifatura_kit::catalog`), so
    /// hidden tools cannot be found either. Calls are still checked by [`hooks`](Self::hooks):
    /// hiding is not the guarantee.
    pub fn hide_denied(&self) -> Hooks {
        let policy = self.clone();
        Hooks::new().on(move |mut step: hook::Step, cx| {
            step.tools.retain(|tool| {
                let alias = policy.alias_of(tool);
                let call = ToolCall {
                    id: String::new(),
                    name: tool.name().to_owned(),
                    input: serde_json::Value::Null,
                };
                let mut context = Context::new(cx.session_id()).agent(cx.agent_name());
                if let Some(alias) = &alias {
                    context = context.alias(alias);
                }
                !policy.denies_tool(&call, context)
            });
            async move { step }
        })
    }

    /// A `ToolCall` hook applying the policy: allowed calls run, denied ones are refused with
    /// the rule that refused them, and the rest ask through `approvals`. Rules for one agent
    /// apply in sessions of an agent with that name. The request's reason is the rule that
    /// asks, or the call's `justification` field when it has one (as an `exec_command` asking
    /// to leave the sandbox does). Answers are recorded in the session (custom `approval`
    /// records).
    pub fn hooks(&self, approvals: &Approvals) -> Hooks {
        let (policy, approvals) = (self.clone(), approvals.clone());
        Hooks::new().on(move |e: hook::ToolCall, cx| {
            let alias = cx.tool(&e.call.name).and_then(|t| policy.alias_of(t));
            let (policy, approvals) = (policy.clone(), approvals.clone());
            async move {
                let tree = {
                    let inner = policy.0.read().unwrap();
                    match &inner.session_tree {
                        Some(f) => f(&cx),
                        None => cx.session_id().as_str().to_owned(),
                    }
                };
                let mut context = Context::new(cx.session_id()).agent(cx.agent_name());
                if let Some(alias) = &alias {
                    context = context.alias(alias);
                }
                let v = policy.decide(&e.call, context);
                match v.decision {
                    Decision::Allow => return hook::Decision::Run(e),
                    Decision::Deny => {
                        return hook::Decision::Deny(match &v.rule {
                            Some(r) => format!("the policy denies this call (rule {r})"),
                            None => "the policy denies this call".into(),
                        });
                    }
                    Decision::Ask => {}
                }
                // "Always" covers the same command line, or the whole tool.
                let scope = if policy.command_line(&e.call).is_some() {
                    call_scope(&e.call)
                } else {
                    e.call.name.clone()
                };
                let key = approval_key(&scope);
                let always = policy.0.read().unwrap().always.clone();
                let hold_always = |tree: String, key: String| {
                    always.lock().unwrap().insert((tree, key.clone()));
                    cx.set_state(key, true);
                };
                if cx.state::<bool>(&key) == Some(true)
                    || always
                        .lock()
                        .unwrap()
                        .contains(&(tree.clone(), key.clone()))
                {
                    return hook::Decision::Run(e);
                }
                let mut request = Request::new(cx.session_id().clone(), e.call.clone())
                    .scope(scope)
                    .agent(cx.agent_name());
                if let Some(guard) = &v.guard {
                    request = request.reason(guard.clone());
                } else if let Some(j) = e.call.input["justification"].as_str() {
                    request = request.reason(j);
                } else if let Some(r) = &v.rule {
                    request = request.reason(format!("rule {r} asks"));
                }
                // With places to choose from, offer only those whose rules could allow this
                // call, and nothing to remember when none could.
                let mut remember = v.remember;
                let has_places = !policy.0.read().unwrap().places.is_empty();
                let places = policy.offered_places(&e.call, context);
                if has_places && places.is_empty() {
                    remember.clear();
                }
                if !remember.is_empty() {
                    let texts: Vec<String> = remember.iter().map(Rule::to_string).collect();
                    request = request.remember(texts.join(", ")).places(places.clone());
                }
                let answer = approvals.ask(request, cx.abort()).await;
                record(&cx, &e.call, &answer);
                match answer {
                    Answer::Deny(reason) => hook::Decision::Deny(denial(reason.as_deref())),
                    Answer::AllowAndRemember | Answer::AllowAndRememberIn(_)
                        if !remember.is_empty() =>
                    {
                        let place = match &answer {
                            Answer::AllowAndRememberIn(place) => Some(place.clone()),
                            _ => places.first().cloned(),
                        };
                        // A place the question did not offer keeps nothing: the answer holds
                        // for the session, as "always" does.
                        if has_places && !place.as_ref().is_some_and(|p| places.contains(p)) {
                            hold_always(tree, key);
                            return hook::Decision::Run(e);
                        }
                        // The rule joins as its place's source, so that source's limits hold
                        // for it now too.
                        let (save, source) = {
                            let inner = policy.0.read().unwrap();
                            let source = place.as_ref().and_then(|p| {
                                inner
                                    .places
                                    .iter()
                                    .find(|(name, _)| name == p)
                                    .map(|(_, s)| s.clone())
                            });
                            (inner.on_remember.clone(), source)
                        };
                        for r in remember {
                            let mut entry = Entry::new(r.clone(), Decision::Allow);
                            if let Some(source) = &source {
                                entry = entry.source(source.clone());
                            }
                            policy.add_entry(entry);
                            if let Some(save) = &save {
                                save(&r, v.remember_as, place.as_deref());
                            }
                        }
                        hook::Decision::Run(e)
                    }
                    Answer::AllowAlways
                    | Answer::AllowAndRemember
                    | Answer::AllowAndRememberIn(_) => {
                        hold_always(tree, key);
                        hook::Decision::Run(e)
                    }
                    _ => hook::Decision::Run(e),
                }
            }
        })
    }
}
