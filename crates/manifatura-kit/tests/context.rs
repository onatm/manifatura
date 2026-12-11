//! `kit::context` against an in-memory env: which files are found, in what order.

use std::path::Path;

use manifatura_kit::context::ContextFiles;
use manifatura_testing::MemoryEnv;

/// An env with `entries` by absolute path; a path ending in `/` is an empty directory.
fn mem_env(cwd: &str, entries: &[(&str, &str)]) -> MemoryEnv {
    entries.iter().fold(MemoryEnv::new(cwd), |env, (p, text)| {
        match p.strip_suffix('/') {
            Some(dir) => env.dir(dir),
            None => env.file(p, *text),
        }
    })
}

fn texts(files: &[manifatura_kit::context::ContextFile]) -> Vec<&str> {
    files.iter().map(|f| f.text.as_str()).collect()
}

#[tokio::test]
async fn files_come_from_the_repository_root_down_after_the_users_own() {
    let env = mem_env(
        "/r/a/b",
        &[
            ("/r/.git/", ""),
            ("/r/AGENTS.md", "root"),
            ("/r/CLAUDE.md", "root, claude"),
            ("/r/a/CLAUDE.md", "a"),
            ("/r/a/b/AGENTS.md", "b"),
            ("/AGENTS.md", "above the repository"),
            ("/u/AGENTS.md", "user"),
        ],
    );
    let files = ContextFiles::new()
        .user_file("/u/AGENTS.md")
        .load(&env)
        .await;
    assert_eq!(texts(&files), ["user", "root", "a", "b"]);
    assert_eq!(files[1].path, Path::new("/r/AGENTS.md"));
}

#[tokio::test]
async fn a_git_file_marks_the_root_too() {
    // A worktree's `.git` is a file.
    let env = mem_env(
        "/r/a",
        &[("/r/.git", "gitdir: …"), ("/r/AGENTS.md", "root")],
    );
    assert_eq!(texts(&ContextFiles::new().load(&env).await), ["root"]);
}

#[tokio::test]
async fn without_a_repository_or_home_only_the_cwd_is_searched() {
    let env = mem_env("/x/y", &[("/x/AGENTS.md", "x"), ("/x/y/AGENTS.md", "y")]);
    assert_eq!(texts(&ContextFiles::new().load(&env).await), ["y"]);
    let found = ContextFiles::new().home("/x").load(&env).await;
    assert_eq!(texts(&found), ["x", "y"]);
}

#[tokio::test]
async fn names_are_configurable_and_directories_are_not_files() {
    let env = mem_env(
        "/r",
        &[
            ("/r/.git/", ""),
            ("/r/AGENTS.md/", ""),
            ("/r/CLAUDE.md", "claude"),
            ("/r/RULES.md", "rules"),
        ],
    );
    assert_eq!(texts(&ContextFiles::new().load(&env).await), ["claude"]);
    let custom = ContextFiles::new().names(["RULES.md"]).load(&env).await;
    assert_eq!(texts(&custom), ["rules"]);
}

#[tokio::test]
async fn repeats_and_empty_files_are_skipped_and_long_ones_cut() {
    let env = mem_env(
        "/r/a/b",
        &[
            ("/r/.git/", ""),
            ("/r/AGENTS.md", "same"),
            ("/r/a/AGENTS.md", "same"),
            ("/r/a/b/AGENTS.md", "  \n"),
            ("/u/AGENTS.md", "0123456789"),
        ],
    );
    let files = ContextFiles::new()
        .user_file("/u/AGENTS.md")
        .max_bytes(4)
        .load(&env)
        .await;
    assert_eq!(texts(&files), ["0123\n[truncated]", "same"]);
}

mod nested {
    use super::*;
    use manifatura_core::{Agent, Role, Runtime, SessionId, Tool, ToolError};
    use manifatura_kit::context::Touch;
    use manifatura_testing::ScriptedProvider;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    /// A folder of repositories: `/w` is searched at start, `shop` and `lib` are repositories below it.
    fn workspace(cwd: &str) -> MemoryEnv {
        mem_env(
            cwd,
            &[
                ("/w/AGENTS.md", "Folder rules."),
                ("/w/shop/", ""),
                ("/w/shop/.git/", ""),
                ("/w/shop/AGENTS.md", "Shop rules."),
                ("/w/shop/src/", ""),
                ("/w/shop/src/main.rs", "fn main() {}"),
                ("/w/shop/web/", ""),
                ("/w/shop/web/AGENTS.md", "Web rules."),
                ("/w/shop/web/app.ts", ""),
                ("/w/shop/copy/", ""),
                ("/w/shop/copy/AGENTS.md", "Folder rules."),
                ("/w/shop/copy/a.txt", ""),
                ("/w/lib/", ""),
                ("/w/lib/.git/", ""),
                ("/w/lib/AGENTS.md", "Lib rules."),
                ("/w/lib/src/", ""),
                ("/w/lib/src/a.rs", ""),
                ("/w/lib/src/b.rs", ""),
            ],
        )
        // Calls made together interleave at each file operation, as on a real filesystem.
        .yielding()
    }

    /// The notes each request carries, oldest first.
    fn notes(provider: &ScriptedProvider) -> Vec<Vec<String>> {
        provider
            .requests()
            .iter()
            .map(|r| {
                r.messages
                    .iter()
                    .filter(|m| m.role == Role::System)
                    .map(|m| m.text())
                    .collect()
            })
            .collect()
    }

    /// Runs `calls` from `cwd`, one per step: `read` reads a path, `edit` changes one;
    /// `missing.rs` fails.
    async fn run(cwd: &str, calls: &[(&str, Value)]) -> ScriptedProvider {
        let steps: Vec<Vec<(&str, Value)>> = calls.iter().map(|c| vec![c.clone()]).collect();
        run_steps(cwd, &steps).await
    }

    /// Like [`run`], with the calls of each step made together.
    async fn run_steps(cwd: &str, steps: &[Vec<(&str, Value)>]) -> ScriptedProvider {
        let tool = |name: &str| {
            Tool::new(name, "A file tool").run_json(
                json!({"type": "object"}),
                |input: Value, _| async move {
                    if input["path"] == "missing.rs" {
                        Err(ToolError::msg("no such file"))
                    } else {
                        Ok("done".to_string())
                    }
                },
            )
        };
        let hooks = ContextFiles::new().home("/w").nested(|call| {
            let path = call.input["path"].as_str().map(PathBuf::from);
            match call.name.as_str() {
                "read" => path.map(Touch::Read).into_iter().collect(),
                "edit" => path.map(Touch::Change).into_iter().collect(),
                _ => Vec::new(),
            }
        });
        let agent = Agent::new("Base.")
            .model("test")
            .tool(tool("read"))
            .tool(tool("edit"))
            .env(workspace(cwd))
            .hooks(hooks);
        let mut provider = ScriptedProvider::new();
        for calls in steps {
            provider = provider.calls(calls);
        }
        let provider = provider.text("done");
        let runtime = Runtime::builder().provider(provider.clone()).build();
        let session = runtime.session(&agent, SessionId::from("s"));
        session.prompt("Work").await.unwrap().wait().await.unwrap();
        provider
    }

    #[tokio::test]
    async fn a_file_reached_below_the_start_is_sent_once() {
        let provider = run(
            "/w",
            &[
                ("read", json!({"path": "shop/src/main.rs"})),
                ("read", json!({"path": "shop/src/main.rs"})),
                ("read", json!({"path": "/w/shop/web/app.ts"})),
            ],
        )
        .await;
        let notes = notes(&provider);
        assert!(notes[0].is_empty());
        assert_eq!(notes[1].len(), 1);
        assert!(notes[1][0].contains("## /w/shop/AGENTS.md\n\nShop rules."));
        assert!(
            !notes[1][0].contains("Folder rules."),
            "already in the prompt"
        );
        assert_eq!(notes[2].len(), 1, "the same file is not sent again");
        assert_eq!(notes[3].len(), 2);
        assert!(notes[3][1].contains("## /w/shop/web/AGENTS.md\n\nWeb rules."));
        assert!(!notes[3][1].contains("Shop rules."));
    }

    #[tokio::test]
    async fn failed_calls_and_repeated_text_send_nothing() {
        let provider = run(
            "/w",
            &[
                ("read", json!({"path": "missing.rs"})),
                ("read", json!({"path": "shop/copy/a.txt"})),
            ],
        )
        .await;
        let notes = notes(&provider);
        assert!(notes[1].is_empty(), "a failed call reaches nothing");
        assert_eq!(notes[2].len(), 1);
        assert!(notes[2][0].contains("Shop rules."));
        assert!(
            !notes[2][0].contains("/w/shop/copy/AGENTS.md"),
            "same text as the folder's file"
        );
    }

    #[tokio::test]
    async fn inside_a_repository_a_read_elsewhere_points_and_a_change_sends() {
        let provider = run(
            "/w/shop",
            &[
                ("read", json!({"path": "../lib/src/a.rs"})),
                ("read", json!({"path": "/w/lib/src/b.rs"})),
                ("read", json!({"path": "web/app.ts"})),
                ("edit", json!({"path": "./../lib/src/a.rs"})),
                ("edit", json!({"path": "/w/lib/src/b.rs"})),
            ],
        )
        .await;
        let notes = notes(&provider);
        assert_eq!(
            notes[1].len(),
            1,
            "a read in another repository points at its file"
        );
        assert!(
            notes[1][0].contains("- /w/lib/AGENTS.md (1 line)"),
            "{}",
            notes[1][0]
        );
        assert!(
            !notes[1][0].contains("Lib rules."),
            "a pointer, not the text"
        );
        assert_eq!(notes[2].len(), 1, "the same repository is pointed at once");
        assert_eq!(
            notes[3].len(),
            2,
            "reading below the working directory sends the file"
        );
        assert!(notes[3][1].contains("## /w/shop/web/AGENTS.md"));
        assert_eq!(
            notes[4].len(),
            3,
            "a change there sends the file it pointed at"
        );
        assert!(
            notes[4][2].contains("## /w/lib/AGENTS.md\n\nLib rules."),
            "the path is normalized: {}",
            notes[4][2]
        );
        assert_eq!(notes[5].len(), 3, "and only once");
    }

    #[tokio::test]
    async fn calls_made_together_send_each_file_once() {
        let provider = run_steps(
            "/w",
            &[
                vec![
                    ("read", json!({"path": "shop/src/main.rs"})),
                    ("read", json!({"path": "shop/web/app.ts"})),
                    ("read", json!({"path": "lib/src/a.rs"})),
                ],
                vec![
                    ("read", json!({"path": "lib/src/b.rs"})),
                    ("read", json!({"path": "shop/src/main.rs"})),
                ],
            ],
        )
        .await;
        let notes = notes(&provider);
        let sent = |path: &str| {
            notes[1]
                .iter()
                .filter(|n| n.contains(&format!("## {path}\n")))
                .count()
        };
        assert_eq!(sent("/w/shop/AGENTS.md"), 1, "{:#?}", notes[1]);
        assert_eq!(sent("/w/shop/web/AGENTS.md"), 1);
        assert_eq!(sent("/w/lib/AGENTS.md"), 1);
        assert_eq!(notes[2], notes[1], "nothing is forgotten and sent again");
    }

    #[tokio::test]
    async fn reading_another_repositorys_instructions_needs_no_pointer() {
        let provider = run(
            "/w/shop",
            &[
                ("read", json!({"path": "../lib/AGENTS.md"})),
                ("read", json!({"path": "../lib/src/a.rs"})),
            ],
        )
        .await;
        let notes = notes(&provider);
        assert!(notes[1].is_empty(), "the agent is reading the file itself");
        assert!(notes[2].is_empty(), "nor later, in the same repository");
    }
}
