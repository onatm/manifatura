//! `kit::context` against an in-memory env: which files are found, in what order.

use std::path::Path;

use manifatura_core::testing::MemoryEnv;
use manifatura_kit::context::ContextFiles;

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
