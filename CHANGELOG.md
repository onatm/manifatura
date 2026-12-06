# Changelog

All notable changes are recorded here. The project follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API.

Each release lists its changes by crate, with breaking changes first under **Breaking**. New entries start from [`.github/release-notes.md`](.github/release-notes.md).


## Unreleased

### rho

- Choosing a model or effort in a session where nothing has been sent no longer saves the session. The choice is recorded with the first message.
- rho's prompt no longer says the user approves every command run outside the sandbox. It says your rules and auto mode decide whether a call runs, asks or is refused, and that a call being allowed is not a go-ahead to make a change.
- A session open in another rho is no longer written by two at once. Sending to it, or resuming it, says it is open in another rho and suggests `/new` or `/sessions`.
- A screen that falls behind the session no longer drops what it missed. It reads the conversation again and picks up a turn still running. It shows background commands that exited in the meantime. A message caught partway through, there or when opening a running subagent, shows whole once it is stored, not just the end that streamed. Events for messages and calls it already read again are not shown a second time.
- `/rewind` no longer holds up the screen while it works. It snapshots the files and notes where the conversation is before changing either, then reports each step it finished. It waits while subagents run, and while background commands run when the files go back. The first row of `/rewind` undoes the last rewind, putting back what it changed, even when it stopped partway, until you send a message. The session records each rewind before it changes anything, so its undo is still there after a restart, and opening a session whose last rewind stopped partway (rho closed in the middle of it) says so.
- `/auto` runs the session without asking: commands leaving the sandbox, typing into them, MCP tools and anything else that would ask. Auto mode is the session's: it is never saved, and `/new`, `/sessions` and resuming turn it off. The footer shows `auto` while it is on.
- Guards ask whatever your rules allow, in the sandbox or out, auto mode or not; only a `deny` comes first: deleting files recursively (`rm -r`, `find -delete`, …), throwing away git changes or history (`git reset --hard`, force pushes, `git clean -f`, …), running as another user, writing to a disk, changing permissions recursively, running downloaded code (`curl … | sh`), and MCP tools that delete or send. They look inside `$(…)`, `bash -c` and past `xargs` and `env`. Their prompt offers no rule to remember, and `/rules` lists them.
- Opening a subagent no longer drops subagents that finished while others still run from the session's transcript, beside it or after going back. The session's view and transcript are set aside as they are instead of being rebuilt from records that hold a batch's results only once all its calls are done.
- rho's prompt now says to show affected items (services, files, tenants) as a table with a row for each, including every item a subagent reports, and that a timeline, a total or a few examples does not replace it.
- A subagent runs with a prompt of its own: its file's body, the guidelines of the tools it has, your `AGENTS.md` (unless `agents_md: false`), and the skills when it can load them. The task is its first message. `fork: true` runs the session's own prompt and tools instead, with the body before the task, as every subagent did before.
- `tools:` in an agent file lists the only tools the subagent has, as names or patterns such as `mcp__datadog__*`; the others are never offered to it. A name that is no tool rho has is reported at start.
- A tool a `deny` rule refuses as a whole is never offered, to the main agent or a subagent, and `find_tools` does not list it.
- Agent files take `rules:` (`ask` and `deny` for that subagent only). Grants for a subagent go under `[rules.agents.<name>]` in your config.
- `access: read_only` in agent files is gone, with rho's read-only subagents: give a subagent only the tools it needs and `deny` what it must not run. A file that still has `access` is reported at start and left out.
- A command leaving the sandbox asks unless a rule in your `config.toml` allows it, even one that only reads.
- A prompt from a subagent names it, and "allow for the session" from any of a session's subagents holds for the whole session and its other subagents.
- A workspace's `.rho/config.toml` can now `allow` tools, once you trust the workspace: rho lists those rules at start and `/trust` applies them. Trust covers exactly the rules trusted; changed rules wait for `/trust` again, and `/trust off` stops. Its `ask` and `deny` rules apply as before.
- `.rho/config.local.toml` holds your own rules for a workspace, without trust unless git tracks it. "Always allow" offers **in this workspace**, which writes there, or **everywhere**, which writes your `config.toml`.
- Neither workspace file can let a command out of the sandbox; only your `config.toml` can allow that, so a prompt to leave the sandbox offers to remember only **everywhere**.
- `[rules]` takes `[rules.agents.<name>]`, and `/rules` lists each file with its trust.
- MCP approvals are rules: "always allow" at an MCP prompt adds `mcp__<server>__<tool>` to `.rho/config.local.toml` or `config.toml`, and `approve = true` asks over any rule. `/mcp grants`, `/mcp revoke` and `/mcp trust-read` are gone, with the grant files under `workspace-grants/`, which rho no longer reads.
- `/rules` lists each rule's source and rho's defaults, in the order they are checked.

- Normal transcript mode groups successful lookups from Slack, KnowledgeBase, and Atlassian into expandable rows. Failures, writes, and unrecognized calls stay visible individually.
- In tmux, mouse and keyboard copy send text through tmux's clipboard integration. A streamed reply selects as one block (Alt-↑↓), and copying or attaching that block includes the full reply.
- Rho includes usage guidance from connected MCP servers before selecting tools, including tools discovered through `find_tools`. Open conversations pick up updated guidance on reconnect and stop using it when the server is disabled.
- A message submitted during startup waits for all MCP servers to finish connecting, then sends in its original conversation with the connected tools available. You can browse sessions while it waits.
- The command bar is centered and capped at 120 columns on wide terminals.
- Picker columns stay aligned as you search or move the selection. `/mcp` separates status, tool count, discovery, runtime, target, and enabled state; on narrow terminals the selected server's details appear below the list.
- Selecting with the mouse takes a block's text, not its edge: a drag over an answer copies the answer as written, its wrapped lines joined again. The wheel, or dragging past the top or bottom, scrolls while you select, letting go elsewhere no longer moves the selection's end, and a third click copies the block it is on.
- Only a block that leaves something out (a call's output, grouped exploration, a long thought, a subagent's report cut short) lights up under the pointer and opens on a click; answers, your messages, plans and patches no longer do.
- `/rewind` and `/sessions` show each subagent's calls under its task, as resuming does, and say so when a session's edits cannot be read.
- A failed `update_plan` no longer changes the sidebar's plan, live or resumed; a running subagent with one call says "1 call"; `/theme` recolours plans already on the screen.
- The task panel's highlight stays on its task when a command finishes and the list reorders.
- Quitting while a subagent is shown leaves the session's own transcript in the shell; a block above the screen changing height no longer moves what a scrolled-up reader sees; `/models` and `/effort` say rho is still connecting instead of doing nothing.

## 0.7.1

### manifatura-core

- A new session is stored with its first record. Opening one and reading it (`history`, `path`, `lineage`) no longer writes its header, and its store is claimed only when the session is first written. A session the store already has is still claimed when it is first read.

### manifatura-snapshots

- Snapshots taken at once in one checkout no longer fail on git's `index.lock`: `take` waits for the other, up to a few seconds, and `restore` uses an index of its own.

### manifatura-store

- `JsonlStore` removes a session's `.lock` file when it lets the session go, instead of leaving one behind for every session ever opened.

## 0.7.0

### manifatura

#### Breaking

- The `subagents` feature and `manifatura::subagents` are gone: the `task` tool is `manifatura::kit::task`, behind `kit` (on by default), and agent definitions are `manifatura::kit::agents`.

### manifatura-core

#### Breaking

- `manifatura-agent` is now `manifatura-core`: depend on `manifatura-core` and write `manifatura_core::` in place of `manifatura_agent::`. Nothing else changes, and code that uses the `manifatura` facade is unaffected. `manifatura-agent` is no longer published.
- `Record::Header` has a `lineage` field: add `lineage: None` where you build one, or `..` in patterns. `SessionMeta` has a `lineage` field too.

#### Changes

- Sessions can start sessions: `Session::child(&agent)` from the app, `ToolCx::child(&agent)` from a tool, `HookCx::child(&agent)` from a hook. A child is an ordinary session in the same runtime and store, whose header records its `Lineage` (`parent`, `root`, `depth`, `origin`, `turn`); a child started from a tool or a hook is aborted with the turn that started it. `Session::lineage`, `HookCx::lineage` and `ToolCx::lineage` read it, `HookCx::root` and `ToolCx::root` give the top-level session, `SessionMeta::lineage` lists it, and `lineage(entries)` reads it from a session's entries.
- `Store::claim` and `Store::release`: a session claims its store when first used and releases it when its last handle is dropped, so a store that several processes share can let one write a session at a time. Both have defaults that do nothing. `StoreError::conflict` and `StoreError::is_conflict` say that a session is another's to write.
- `HookCx::agent` returns the session's agent, e.g. to start a child like it.
- `Session::branch` records the choice as a `Record::Branch`, so a session reopens on the branch it was left on, even when nothing was sent after the switch. Sessions written before open as they did. `RECORD_VERSION` is 2: earlier versions of manifatura cannot read a session that holds a `Branch` record, and opening a session written by a newer version fails with an error saying so.
- A session adds entries to its context only once the store has them. When an append fails, the session reads the store again before its next job, so the next entry never follows one the store does not have, and reopening the session shows what the live one did.

### manifatura-kit

#### Breaking

- `manifatura-subagents` is now part of this crate, and is no longer published:
  - `manifatura_subagents::{Subagent, Progress, TASK_TOOL, CUSTOM_KIND, parent, DEFAULT_MAX_STEPS, DEFAULT_MAX_RESULT_BYTES}` are in `kit::task`, and `Subagents` is `kit::task::Task`, with the same methods, `run` included.
  - `Definition` and `keep_tools` are in `kit::agents`.
  - `DEPTH_KEY`, `AGENT_KEY` and `root` are gone. A child's depth, parent and root are in its lineage: `cx.lineage()`, `cx.root()`, `Session::lineage`. A hook reads its subagent's name with `cx.agent_name()`.

#### Changes

- `task` children are core child sessions (`ToolCx::child`, or `Session::child` for `Task::run`), so their lineage names the parent, the root, the depth and the task call. `task::parent` reads the lineage, or the `subagent` record of a session written before.
- `agents::split_frontmatter` splits a Markdown file into its YAML frontmatter and body.

### manifatura-policy

- `Policy::session_tree(|cx| cx.root().to_string())` shares "always" answers across a session and its children, using the core's lineage.

### manifatura-snapshots

- `Snapshots::diff(env, from, to)` lists how one snapshot differs from another. With a snapshot taken just before a restore as `from`, it previews the restore without another snapshot, and that snapshot is the recovery point that undoes it.
- A child session's turns take no snapshots, whatever started it: they work in the parent's files. Before, only subagents' turns were skipped, by their `subagents.depth` state.

### manifatura-store

- One process writes a session at a time: `JsonlStore` holds a lock on `<session-id>.lock` (`JsonlStore::lock_path`) while it writes a session, and another process that opens it, appends to it or deletes it gets a `StoreError::conflict` naming the process that holds it. Loading and listing need no lock.
- `JsonlStore` mends a file after a write fails partway, before its next append, instead of writing onto the torn line.

## 0.6.1

### manifatura-policy

- `Policy::guard(name, when)` asks about the calls `when` picks whatever the rules allow: only a `deny` rule decides before it, and its question gives `name` as the reason and offers no rule to remember. `Verdict::guard` names the guard that asked, and `Policy::guards` lists them.

### manifatura-skills

- `SkillSet::hooks` answers a call for a skill already loaded in the session with a one-line note instead of its instructions again, and forgets what was loaded after a compaction.
- The `skill` tool's guideline asks for a skill only when the task clearly is what it does, and says a loaded skill stays in force.

## 0.6.0

### manifatura-agent

- `HookCx::agent_name` returns the name of the agent the session runs, so a hook can treat one agent's sessions differently.

### manifatura-kit

- `Request::agent` names the agent making a call.
- `Request::places` lists where a remembered answer may be kept, and `Answer::AllowAndRememberIn(place)` keeps it in the named one. `Answer::AllowAndRemember` keeps it in the first.
- `tool_alias` gives the name rules and lists use for a tool from an MCP server, `mcp__<server>__<tool>`; `tool_matches` and `name_matches` match patterns (`*` for any run of characters) against a tool's name or alias.

### manifatura-policy

#### Breaking

- `Policy::rules` takes the source the rules come from first: `Policy::rules("config.toml", &rules)`.
- `Policy::decide` takes a `Context` in place of the session: `policy.decide(&call, Context::new(&session))`. `Policy::decide_with_alias` is gone; use `Context::new(&session).alias(name)`.
- The functions given to `when`, `when_named` and `limit` take the call and a `Context` (`.when(|call, cx| …, decision)`) in place of the session.
- `Policy::hooks_when` is gone: `Policy::hooks(&approvals)` applies the policy to every tool, deciding each by its alias too (`kit::tool_alias` unless `Policy::tool_alias` gives another).
- `Policy::on_remember` takes a closure of the rule and the place chosen: `.on_remember(|rule, place| …)`.
- `Policy::list` returns `Entry` values (`rule`, `decision`, `agent`, `source`) in place of `(Rule, Decision)` pairs, and `Verdict::rule` is an `Option<Entry>`. `Verdict` is `#[non_exhaustive]`.
- `Rules` has an `agents` field and rejects unknown keys: add `..Rules::default()` to struct literals.
- `Policy::allow_read_only` and `shell::read_only` are gone: a command line is allowed only when a rule allows every command in it, never for only reading. What may run is the tools, the environment (such as a read-only sandbox) and the rules.

#### Changes

- Rules under `[agents.<name>]` apply only in sessions of the agent with that name. The policy hook reads the agent from `HookCx::agent_name`.
- Rules from several sources are checked together, deny first, so a `deny` in any source beats an `allow` in another. Each `Entry` keeps its source, and denials and questions name the rule with its agent and source.
- `Rules::restrictions` keeps only the `ask` and `deny` rules, for a source that may not grant; `Rules::grants` lists the `allow` rules it leaves out.
- `Policy::limit(source, when)` keeps a source's `allow` rules from applying to the calls `when` picks; its `ask` and `deny` rules still apply. `Policy::remove_source` drops a source's rules from a policy in use, and `Policy::replace_source` swaps them for others under one lock.
- `Policy::remember_in(place, source)` offers a place to keep remembered rules in each question, the first added by default, and `on_remember` hears which was chosen. A rule remembered there joins as that source at once, and a question leaves out a place whose source a `limit` keeps from allowing the call.
- `Policy::remember_tools` lets a tool call that asks, with no rule deciding it, offer a rule for the whole tool by its alias.
- `Policy::session_tree` makes an "always" answer hold across a tree of sessions, such as a session and its subagents (`subagents::root`). The questions name the agent asking.
- `Policy::denies_tool` says whether a `deny` rule refuses every call of a tool, and `Policy::hide_denied()` is a `Step` hook leaving such tools out of every model call, deferred ones included, worked out again at each step.
- `Policy::when_named` names a default, and `Policy::defaults` lists the named defaults and the overall default, for showing what decides calls no rule does. `Decision` displays as `allow`, `ask` or `deny`.

### manifatura-subagents

#### Breaking

- `Subagent::tools`, `Subagent::allowed_tools` and the refusal of other tools at call time are gone; `Subagent::with` takes only the model and effort. Frontmatter with an unknown key is an error.
- `Subagent::from_definition` makes an agent of its own by default: the body is its instructions, not a brief. Add `fork: true` to a definition to keep running the calling session's agent with the body as its brief.
- `Access`, `Definition::access` (`access: read_only`), and `Subagents::with_read_only` are gone: what a child may do is the tools and environment its agent has and the host's rules. A definition with `access` is an error, as any unknown key.

#### Changes

- `Subagent::shaped(name, description, shape)` builds the child's agent from the calling session's agent when each task starts, with its hooks and current tools; `Subagent::shape` replaces a subagent's agent the same way, for a host that builds a definition's prompt itself.
- A definition's `tools` lists the only tools the child has, as patterns (`mcp__<server>__*` for an MCP server's tools, matched by `kit::tool_matches`); the others are left out of its agent, never offered. `keep_tools` applies such patterns.
- A definition's `fork` runs the calling session's own agent with the body as its brief, and `agents_md` (default `true`) tells a host whether to include its project instructions; `tools` and `agents_md` are errors with `fork`. `rules` is passed through for the host, such as `manifatura-policy`'s agent rules.
- `root(cx)` names the top-level session a hook's session descends from, so hooks can treat a session tree alike.
- The `task` tool's guideline tells the calling agent to keep what a report found that decides its answer, such as a table of what was affected, counts, first-occurrence times and identifiers, instead of reducing it to a phrase.

## 0.5.1

### manifatura-agent

- `ToolCx::custom` records custom data from a tool, saved as `Record::Custom` after the batch's tool results. It never enters the context, so a tool can keep what the model does not need, such as a diff for a transcript.
- `Event::Custom` reports each custom record a hook or tool writes, so a live UI sees it without reading the store. A tool's comes as its call ends, before `Event::ActionResult`.
- `Entry::history` returns the saved conversation on a session's latest branch from its entries, without opening a live session.

### manifatura-kit

- `Titler::suggest` asks for a session title without saving it as the session's label; `Titler::label` still saves it.

## 0.5.0

### manifatura

#### Breaking

- `manifatura::exec` and the standalone `manifatura-exec` crate move to `manifatura::tools::exec` (`manifatura_tools::exec` for direct imports). Use the `tools` feature instead of `exec`, and enable `pty` when `Local` needs interactive terminals.

#### Changes

- New feature `mcp-oauth`, for `manifatura::mcp::oauth`.

### manifatura-agent

#### Breaking

- `SessionMeta` gains `label`, the session's last label, and is `#[non_exhaustive]`, so later fields break nothing: build one with `SessionMeta::new(id)` and set its fields, or with `session_meta`.

#### Changes

- `Env::spawn` starts a program that keeps running, with its standard input, output and error as pipes (`SpawnSpec`, `Spawned`), for servers spoken to over stdio. The default refuses, so envs that don't need it need no change; `Arc<E>` passes it through.
- `session_meta` reads the last `Record::Label` from the entries it is given, and `MemoryStore::list` lists it.
- `Store::delete` removes a session; its default refuses, so stores that keep sessions for good need no change. `MemoryStore` deletes.
- `Tool::with_remote_origin` and `Tool::remote_origin`: a remote tool keeps its server and original name, whatever name the model sees it under.

### manifatura-auth

- `Login::paste` and `Paste::submit`: a sign-in can finish with the address the browser ended on, pasted by the user, for when the browser runs on another machine and cannot reach the loopback callback. An address from another sign-in is refused, so the user can paste again.

### manifatura-kit

- `Titler` and the `title` module: a model names a session from its first request (at most 36 characters unless `max_chars` says otherwise, low effort, Codex's instructions, `title::title_prompt`), kept as its label; when the model fails, the request's first line (`title::first_line`) is. `Titler::label` returns a `Title`, `Generated` or `FirstLine` with why the model's was not used.

### manifatura-mcp

#### Breaking

- `ServerConfig` gains `oauth`, so code building it without `..Default::default()` must add it.
- `McpServer::start` fails with a `StartError` instead of a `String`; its `needs_sign_in` tells a server that asks for a sign-in (HTTP 401 or 403) apart from one that failed. It converts into a `String`, so `?` in a function returning `Result<_, String>` still works.

#### Changes

- `oauth`, behind the new `oauth` feature: signing in to servers that ask for OAuth, as the MCP specification describes. `oauth::login` discovers the authorization server, registers the app (or uses `OAuthConfig::client_id`) and waits for the browser at a loopback port, or for the address the browser ended on through `Login::paste`. The tokens go to a `TokenStore`, refreshed as they expire: `Tokens` keeps each server's with its URL in one owner-only file, and apps can implement the trait for their own storage. `McpServer::start_signed_in` starts a server with them, and `TokenStore::remove` signs out. Its functions fail with `oauth::Error`.
- `OAuthConfig::client_metadata_url` signs in with a published Client ID Metadata Document, and `OAuthConfig::redirect_path` sets the loopback callback's path (`oauth::validate_redirect_path` checks one).
- HTTP servers negotiate the protocol version they answer with.
- `McpServer::start_in` starts a local server through an `Env`, in its sandbox if it has one, with the env's environment and the server's `env`; the process stops when the last handle is dropped.

### manifatura-policy

- `Policy::decide_with_alias` matches rules against a second name for the call, such as an MCP tool's `mcp__<server>__<tool>`.
- `Policy::hooks_when` applies the policy only to the tools it selects, for hosts that ask about some calls another way.

### manifatura-sandbox

- `Sandbox::read_only` confines commands to inspection: no writes, no network, no terminals and no asking to leave the sandbox. On macOS Seatbelt enforces it.
- `Sandbox::spawn` runs the program in the sandbox, as `exec` runs a command: writes, network and read-only as the sandbox is set up.

### manifatura-store

- `JsonlStore::delete` removes a session's file and its label.
- `JsonlStore` keeps a session's latest label in `<id>.label` beside its file, and `list` reports it as `SessionMeta::label` without reading the session; `JsonlStore::label_path` names the file.

### manifatura-subagents

- `Access` and `Definition::access` (`access: read_only` in Markdown): a ceiling on a subagent's tools that its descendants inherit. `Subagents::with_read_only` installs the host's read-only env and tool policy; without it, a read-only subagent cannot start.
- A subagent's `tools` grant matches an MCP tool by its server and original name, `mcp__<server>__<tool>`, whatever name the model sees it under.
- `Progress::status`: the child session's own status, with its resolved model and effort.

### manifatura-tools

#### Breaking

- `file_tools()` replaces `all()` and offers `read`, `grep`, `glob` and `apply_patch`. `apply_patch` replaces the `edit` tool; updates match the current file by context rather than checking the time of the last read. `read()` and `apply_patch()` no longer take a `FileTracker`.
- The `bash` tool and its default policy entry are removed. Register `exec::Exec::tools()` on a shared `Exec` handle for `exec_command` and `write_stdin`.

#### Changes

- `Local::spawn` runs the program with `Local`'s allowlisted environment, in its own process group, stopped when its handle is dropped or killed.

## 0.4.0

### manifatura

#### Breaking

- `manifatura::models` is now `manifatura::providers`, and the feature `models-openai` is now `providers-openai` (still on by default).

#### Changes

- New features: `providers-responses`, `auth`, `exec`, `sandbox`, `policy` and `snapshots`, one per new crate.

### manifatura-agent

#### Breaking

- `SessionStatus` is `#[non_exhaustive]` and gains `session_model` and `session_reasoning`, what the session itself recorded, apart from what it inherits from the agent.
- `Content::Text` gains `phase: Option<Phase>`, what the text is for (`Commentary` while the model works, `FinalAnswer`), so patterns need `..` and new blocks `Content::text("…")`. `StreamEvent::MessageStarted` and `Event::MessageStarted` carry it as each message begins, so a client can show updates and the answer apart while they stream.
- `ToolSpec` is `#[non_exhaustive]`: build one with `ToolSpec::new(name, description, input_schema)` or `ToolSpec::text(name, description, grammar)`.
- `ExecSpec` gains fields (`tty`, `unsandboxed`), so code building it without `..Default::default()` must add them.

#### Changes

- `Agent::with_instructions`, `with_tool` and `without_tool`, to rebuild an agent for the sessions opened after a change.
- Text tools. `ToolBuilder::run_text` makes a tool whose input the model writes as free text, optionally constrained by `ToolBuilder::grammar` (`Grammar::lark`, `Grammar::regex`). `ToolSpec::format` says how input is written (`ToolFormat::Json` or `ToolFormat::Text`); a text tool's schema is an object with one string field, `input` (`TEXT_INPUT`, `text_input_schema`), and its calls reach hooks as `{"input": text}`, so providers without free-form tools run it too.
- More for commands in `Env`. `ExecSpec::tty` (a `TtySize`) runs a command in a terminal; `Process::take_input` hands out its input (`ProcessInput`) and `Process::interrupt` sends Ctrl-C (`SIGINT`; by default it kills). `Env::read_range` reads part of a file, so output is read a piece at a time where it is written. `ExecSpec::stderr` may name the same file as `stdout`.
- `ExecSpec::unsandboxed` asks an env with a sandbox to run the command outside it; an env without one ignores it.
- `Effort` gains `XHigh`, `Max` and `Ultra` (the levels some OpenAI models have), `Effort::ALL` and `Effort::parse`.
- `Session::path`, the entries of the current branch, and `Session::history_so_far`, the current branch's messages as recorded, read without waiting for a turn in progress.

### manifatura-auth

- New, as `manifatura::auth` behind the `auth` feature (off by default): signing in to model vendors. `openai::SignIn` is OpenAI's Sign in with ChatGPT: dynamic client registration, a loopback callback on `127.0.0.1`, tokens in an owner-only file refreshed across processes under a lock, the plan's models, and a `Responses` provider on the user's plan. Each `Model` carries the plan's catalog: its `context_window`, `default_effort` and the `efforts` it accepts, with their descriptions. `examples/sign-in.rs` shows it.
- `openai::Model::new`, a model known only by its id.

### manifatura-exec

- New, as `manifatura::exec` behind the `exec` feature (off by default; it turns on terminals for `Local`): `exec_command` and `write_stdin`, in the shapes of OpenAI's Codex. A command still running after its yield time keeps running under a session ID; `write_stdin` polls it, types into its terminal or interrupts it, and returns only new output, its beginning and end when long. `Exec::hooks` notes background exits for the model, and `Exec::subscribe`, `processes` and `kill` serve an app. Each session keeps 64 commands at most, and dropping the `Exec` kills them.
- `Exec::escalation` adds Codex's `sandbox_permissions` and `justification` to `exec_command`, so the model can ask to run a command outside the sandbox; `is_escalation` picks those calls out for an approval hook, `ProcessInfo::escalated` marks them, and a sandboxed command that fails as a sandbox would make it fail gets a hint.
- `Exec::types_into_escalated`, for a policy to ask before the model types into a command running outside the sandbox.

### manifatura-kit

- `Approvals`, pending approval requests answerable from any client. A hook asks (`Approvals::ask`, or the `gate` bundle) and waits; clients follow `subscribe` (`ApprovalEvent::Requested`, `Answered`, `Cancelled`) or `pending` and answer by id, the first answer winning. A `Request` carries the session, the call, its scope, a reason and what "allow and remember" keeps; answers are recorded as custom `approval` records. `Answer` gains `AllowAndRemember` and `allows`, and is serialisable.
- `compaction::drop_old_results` and `DropResults`, a `Context` hook that leaves the results of older turns out of what is sent and drops a long turn's oldest results in batches, so the prompt cache keeps working.

### manifatura-policy

- New, as `manifatura::policy` behind the `policy` feature (off by default): allow, ask and deny rules for tools (`mcp__github__*`) and shell command prefixes (`exec_command(git commit)`), from code or a config file (`Rules`). Command lines are split with tree-sitter-bash into the simple commands they run (`policy::shell`); deny rules see inside substitutions, a line is allowed only when every command is allowed or read-only, and opaque lines never are. Defaults decide the rest (`when`, `tool_default`, `default`). `Policy::hooks` asks through `Approvals`, offering the rules that would allow the line next time, and `on_remember` hands remembered rules to the app.

### manifatura-providers

#### Breaking

- Renamed from `manifatura-models`. Types and functions keep their names (`Models`, `OpenAi`, `from_env`, `ProviderConfig`); see `manifatura` for the facade's module and feature.

#### Changes

- `responses::Responses` (`responses` feature; `providers-responses` in the facade), a provider for OpenAI's Responses API: stateless, with encrypted reasoning sent back, tools optionally grouped in a namespace, and its bearer token from a key or from `Credentials`, a trait for tokens that refresh. It sends the request's `tool_choice`.
- The Responses provider offers text tools as free-form `custom` tools with their grammar, at the top level beside a namespace, and reads and replays `custom_tool_call`s and their outputs.
- `Responses` reads the phase of each message item and sends it back, as OpenAI asks of the models that give one.

### manifatura-sandbox

- New, as `manifatura::sandbox` behind the `sandbox` feature (off by default): `Sandbox`, an env wrapping another whose commands run under macOS Seatbelt. They read anything, write only to the workspace, the scratch directory and `/private/tmp` (never to `.git`, `.agents` or names given to `protect` at the top of the workspace), and have no network beyond ports and `localhost` (`network`, `writable` widen it). The env's own writes follow the same rules. Unsandboxed commands run only with `allow_unsandboxed`. On Linux, commands run under bubblewrap, in their own process and network namespaces (so `localhost` is the sandbox's own); `Sandbox::new` checks that `bwrap` can make a sandbox (user namespaces) and says why when it cannot.

### manifatura-skills

- `Visibility` (on, name-only, user-only, off) and `SkillSet::with_visibility`, `visibility`, `for_user` and `catalog_tokens`: the catalog lists a name-only skill by name alone and leaves out those the model may not load, and the skill tool offers only the ones it may.

### manifatura-snapshots

- New, as `manifatura::snapshots` behind the `snapshots` feature (off by default): a `TurnStart` hook that snapshots the working directory as each turn starts, as a git tree in a repository of its own, and records it in the session; `before` finds a message's snapshot, `Snapshots::changes` lists what differs and `Snapshots::restore` puts the files back. Git runs through the env.

### manifatura-subagents

- A subagent stops after `DEFAULT_MAX_STEPS` (50) model calls unless it sets its own limit (`Subagents::default_max_steps`), keeping the last for its report. A child like its parent runs on the model and effort its parent session uses now; `Subagent::model` and `effort`, and `model` and `effort` in a definition, choose others, and `Subagent::with` applies settings kept elsewhere. Tool names may use `*` (`mcp__github__*`), a deferred tool run through `run_tool` counts as itself, and `find_tools` comes with MCP patterns. `Subagents::list` and `Subagent::allowed_tools` read them back.

### manifatura-tools

- `apply_patch`, an alternative to `edit` in the patch format of OpenAI's Codex (`PATCH_GRAMMAR`): it adds, updates, moves and deletes files in one patch, finds each change by its context lines (exactly, then ignoring whitespace and typographic punctuation), and writes nothing unless the whole patch applies. It is a text tool, available through `by_name` and not in `all()`.
- `Local` merges stdout and stderr given one file, interrupts a command's whole process group, reads ranges by seeking, and runs commands in terminals with the new `pty` feature (on `portable-pty`).

## 0.3.0

### manifatura-agent

#### Breaking

- `ModelRequest` is `#[non_exhaustive]`: build one with `ModelRequest::new(model, messages)` and the setters `system`, `tools`, `max_tokens`, `reasoning` and `tool_choice`, so a call without tools never mentions them and later fields break no caller. Its fields stay public for providers and hooks.

#### Changes

- `ToolCx::agent`, the agent of the session a tool runs in, and `ToolCx::state_map`, every state key as the tool sees it; `Session::agent` and `Session::runtime`; `Agent::hooks_first`, for hooks that must decide before the others; `ModelRequest::tool_choice` (`ToolChoice::Auto` by default, or `ToolChoice::Off` for no tool calls), which `manifatura-models` sends as `tool_choice: "none"`.

### manifatura-subagents

- New, as `manifatura::subagents` behind the `subagents` feature (off by default): a `task` tool that runs a subagent in a child session and returns its report. A subagent is an agent of its own or the calling session's agent with a brief (`Subagent::like_parent`), so it reuses the parent's prompt cache; it can also be written as Markdown (`Definition`). Approvals are shared both ways, nesting is limited (`max_depth`, 1 by default), aborting the parent aborts the child, and child events reach `action.log` and `Subagents::on_event`. `Subagents::run` starts a subagent from the app, as a task call would. `Subagent::tools` (or `tools:` in Markdown) limits the tools a child may call, keeping its prompt; `Subagent::max_steps` caps its model calls and keeps the last for its report.

## 0.2.1

### manifatura

- The README describes skills, the `skills` feature, `manifatura-skills` and the prelude, so the crates.io page matches 0.2.0.

## 0.2.0

### manifatura

- `prelude`, the names most programs use, following the features.

### manifatura-agent

- `ToolBuilder::keep_results` marks a tool whose results stay relevant for the rest of the task (`Tool::keeps_results`, `Tool::with_keep_results`).

### manifatura-kit

- `compaction::trim_results` leaves the results of such tools whole. `SystemPrompt::section` ignores empty text.

### manifatura-skills

- New, as `manifatura::skills` behind the `skills` feature (on by default): Agent Skills. Skills are found in `.agents/skills` (project and home), other directories and built into the app, with project skills taking precedence; `SystemPrompt::skills` (from `SystemPromptExt`) lists them in the prompt, the `skill` tool loads one, and `SkillSet::activation` serves `/name` commands.

## 0.1.0

The first release.

### manifatura

- The facade, with each block behind a feature.

### manifatura-agent

- The loop, fifteen typed hook points, sessions as an append-only tree with branching and compaction, steering and follow-ups, and the `Provider`, `Env` and `Store` traits.

### manifatura-kit

- Approvals with scoped "always" answers, compaction hooks and a summariser, a deferred tool catalog, input repair, `AGENTS.md` discovery, a system prompt built from tool guidelines, and the system delta for warm prompt caches.

### manifatura-mcp

- MCP servers' tools, over stdio or streamable HTTP.

### manifatura-models

- Llama.cpp and any other OpenAI-compatible server behind a `provider/model-id` registry.

### manifatura-store

- Sessions as JSON lines, repaired after a crash mid-write.

### manifatura-tools

- `read`, `edit` (which also creates files), `grep` and `glob` (respecting `.gitignore`), and `bash` with background jobs; `Local`; script tools.
