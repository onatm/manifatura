# Approvals

An approval is a question to a person before an action happens: a tool call, or anything else the app asks about, such as a connection to a host ([`Authorize`](hooks.md#asking-hooks-from-a-tool)). `kit::approve` asks through a callback, for an app where the question and the answer happen in one place ([hooks](hooks.md#ask-before-a-tool-runs)). This guide covers the two pieces for the rest: `kit::Approvals`, pending requests any client can answer, and `manifatura-policy`, rules deciding which calls ask at all.

## Pending requests

`Approvals` keeps each question as a request with an id. A hook asks and waits; clients see requests as they come and answer them by id. The first answer wins, so several clients (a terminal, a web page, a second person) can show the same question.

```rust
use manifatura::kit::{self, Answer, ApprovalEvent, Approvals};

let approvals = Approvals::new();
let exec = tools::exec::Exec::new();
let agent = Agent::new("…")
    .tools(exec.tools())
    .hooks(exec.hooks())
    .hooks(approvals.approve_by(|_| true, kit::call_scope));

// In a client:
let mut events = approvals.subscribe();
for r in approvals.pending() { show(&r); }   // what was asked before it connected
while let Ok(e) = events.recv().await {
    match e {
        ApprovalEvent::Requested(r) => show(&r),
        ApprovalEvent::Answered { id, .. } | ApprovalEvent::Cancelled { id, .. } => hide(&id),
        _ => {}
    }
}
approvals.answer(&id, Answer::Allow); // when the person chooses
```

A `Request` carries the session, the `Action` asked about, its `scope` (what "always" allows for the rest of the session), an optional `reason` (why it asks), the `grants` it offers (what "allow and remember" keeps beyond the session) and its `places` (where it may be kept, to choose from; empty when there is one). An `Action` is a tool call (`Action::from(&call)`, with its `call_id`) or one the app names (`Action::new("connect", input)`), with an optional `summary` to show and the `grants` the code asking proposes, such as the host. The answers:

| Answer | Means |
| --- | --- |
| `Allow` | This call. |
| `AllowAlways` | This call, and later ones in the same scope, for the rest of the session. |
| `AllowAndRemember` | This call, and what the request offers to remember (a rule), from now on, kept in the first of its places; where it offers nothing, as `AllowAlways`. |
| `AllowAndRememberIn(place)` | As `AllowAndRemember`, kept in the named one of the request's places. |
| `Deny(reason)` | Refuse it; the reason goes back to the model. |

When the turn is aborted, the request is cancelled and the call denied. Requests live in memory: a process that stops leaves none, and the turns that waited are interrupted. Each answer is recorded in the session as a custom `approval` record, which the model never sees. "Always" answers live in session state under `approval.`, which [subagents](child-agents.md#approvals-and-state) share with their parent.

## Policy

The `policy` feature (the `manifatura-policy` crate) decides which calls run, which ask and which are refused, from rules:

```toml
allow = ["exec_command(git commit)", "mcp__exa__*"]
ask = ["mcp__github__*"]
deny = ["exec_command(git push --force)", "exec_command(rm -rf)"]

[agents.reviewer]
deny = ["mcp__github__*"]
```

A rule names a tool (`*` matches any run of characters) and, for a tool that runs shell commands, a command prefix in parentheses. A tool from an MCP server also goes by `mcp__<server>__<tool>` (`kit::tool_alias`; `Policy::tool_alias` gives another). `exec_command` is the built-in command tool (`Policy::command_tool` adds others). A command line is split with tree-sitter-bash into the simple commands it runs, through `&&`, pipes, subshells, conditionals and loops, without wrappers such as `timeout` or `VAR=value`, and each is checked:

1. A `deny` rule matching the tool or any of the commands, even one inside `$(…)`, denies.
2. Otherwise a guard (`Policy::guard`) that picks the call asks.
3. Otherwise an `ask` rule asks.
4. An `allow` rule for the tool allows. For a command line, every command must be allowed by a rule, and the line must hold nothing that is only known when it runs: a command substitution, a function, a program named by a variable.
5. Otherwise the defaults decide, in the order given, then the overall default (ask, unless set).

The policy knows nothing of what a tool or command does: what an agent may do is the tools it has, the environment they run in, and these rules.

Rules can come from several sources, such as a user's config file and a project's: `Policy::rules(source, &rules)` keeps where each came from, and every source's rules are checked together in that order, so a `deny` in one beats an `allow` in another and an `allow` never carves an exception out of a `deny`. `Rules::restrictions` keeps only `ask` and `deny`, for a source that may not grant, and `Rules::grants` lists the `allow` rules it left out.

Rules under `[agents.<name>]` apply only in sessions of the agent with that name (`Agent::name`); the rest apply to every agent. `Policy::decide` takes a `Context`: the session, the agent and, optionally, another name rules may use for the tool. The functions given to `when`, `when_named` and `limit` take the call and that `Context`.

`Policy::guard(name, when)` is for calls too dangerous to allow by rule, such as deleting a tree of files. `when` takes the call and the `Context`, as `when` does. Only a `deny` rule decides before a guard, so no `allow` rule or default lets a guarded call run unasked. Its question gives `name` as the reason and offers no rule to remember, since none could allow the call; "always" still holds for the same call in the session, as for any question. `Verdict::guard` names the guard that asked, and `Policy::guards` lists them.

```rust
let policy = Policy::new()
    .guard("it deletes files recursively", |call, _| deletes_tree(call))
    .tool_default("exec_command", Decision::Allow)
    .default(Decision::Ask);
```

`Policy::limit(source, when)` keeps one source's `allow` rules from applying to the calls `when` picks, while its `ask` and `deny` rules still do: a project's rules may allow commands in a sandbox but not let them out of it. `Policy::remove_source` drops a source's rules from a policy in use, and `Policy::replace_source` swaps them for others at once, as when a source is trusted or no longer is.

`Policy::session_tree` names the tree of sessions an "always" answer holds in, such as a session and its children (`|cx| cx.root().to_string()`, [`HookCx::root`](child-agents.md#child-sessions)). `Policy::denies_tool` says whether a `deny` rule refuses every call of a tool, and `Policy::hide_denied` is a `Step` hook that leaves such tools out of every model call, worked out again at each step so a rule added or removed mid-session counts at the next call; a rule with a command prefix hides nothing. Register it after the hooks that add tools and before `kit::catalog`, so a hidden deferred tool cannot be found or run either. The call is still checked when made: hiding is not the guarantee. A request names the agent making the call (`Request::agent`).

```rust
use manifatura::policy::{Decision, Policy, Rules};

let rules: Rules = toml::from_str(&std::fs::read_to_string(".myapp/rules.toml")?)?;
let policy = Policy::new()
    .rules(".myapp/rules.toml", &rules)?
    .when(|call, _| manifatura::tools::exec::is_escalation(&call.name, &call.input), Decision::Ask)
    .tool_default("exec_command", Decision::Allow)   // sandboxed: no need to ask
    .tool_default("read", Decision::Allow)
    .default(Decision::Ask)
    .remember_in("in this project", ".myapp/rules.toml")
    .remember_in("everywhere", "~/.myapp/rules.toml")
    .on_remember(|rule, place| save_rule(rule, place)); // keep what "allow and remember" adds
let agent = Agent::new("…")
    .hooks(policy.hide_denied())
    .hooks(policy.hooks(&approvals));
```

`Policy::hooks` runs the policy as a `ToolCall` hook and asks through `Approvals`, deciding each tool by its alias too. A request about a command offers the rules that would allow the whole line next time, one per command (`exec_command(git add), exec_command(git commit)`, with the subcommand for programs that have them), and none when the line holds a program that would allow anything (`rm`, `sudo`, `bash`, `python`, `curl`, …) or cannot be read. The reason shown is the call's `justification` field when it has one (as an `exec_command` asking to leave the sandbox does), or the rule that asks. A denial or a question names the rule, with its agent and source. A rule remembered in one session holds in every session sharing the policy. With `Policy::remember_in(place, source)`, a question offers each place to keep the rules in, the first by default, and `on_remember` hears the rule and the place chosen. A rule remembered in a place joins as its source at once, limits included, and a place whose source a `limit` keeps from allowing the call is not offered for it. A call of another tool offers nothing to remember, unless `Policy::remember_tools` picks it: then a call that asks with no rule deciding it offers a rule for the whole tool, by its alias. `Policy::defaults` lists the defaults named with `Policy::when_named` or `Policy::tool_default`, with the overall default last.

Rules are not a security boundary: a program can be renamed or reached through a script. Keep commands in a [sandbox](tools.md#a-sandbox) and let rules decide what may leave it.
