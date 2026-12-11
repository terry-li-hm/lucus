use anyhow::Result;
use std::path::Path;

use crate::config::Config;
use crate::files::{self, CopiedFile};
use crate::git;
use crate::hooks::{self, HookContext};

pub fn run(config: &Config, branch: &str) -> Result<()> {
    let branch = git::validate_branch_name(branch)?;

    let repo_root = git::repo_root_from_cwd()?;

    if git::find_worktree_by_branch(&repo_root, branch)?.is_some() {
        anyhow::bail!("worktree already exists for branch {branch}");
    }

    let target_path =
        git::resolve_worktree_path(&config.worktree.path_template, &repo_root, branch)?;
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let base_sha = git::rev_parse(&repo_root, "HEAD")?;

    git::worktree_add(&repo_root, branch, &target_path)?;

    let hook_context = HookContext {
        branch: branch.to_owned(),
        worktree_path: target_path.clone(),
        repo_root: repo_root.clone(),
        agent: None,
        task: None,
    };
    let rollback_if_safe = |err, copied: &[CopiedFile]| {
        handle_creation_failure(&repo_root, &target_path, branch, &base_sha, copied, err)
    };

    // Exact records of the copies lucus completed, appended only after each
    // successful copy so they survive a mid-copy failure intact.
    let mut copied: Vec<CopiedFile> = Vec::new();
    prepare_creation(config, &hook_context, &mut copied)
        .map_err(|err| rollback_if_safe(err, &copied))?;

    let background_hooks = &config.hooks.post_create_bg;
    if let Err(failure) = hooks::run_background(background_hooks, &hook_context) {
        let launched = failure.launched;
        let err = failure.error.context(format!(
            "launched {launched} of {} background hooks",
            background_hooks.len()
        ));
        if launched == 0 {
            return Err(rollback_if_safe(err, &copied));
        }

        // A clean checkout now says nothing about what a launched hook may do
        // next. Leave both the checkout and the branch alone.
        return Err(err.context(format!(
            "background hook launch stopped; worktree {} and branch {branch} are retained \
             because launched hooks may still be running",
            target_path.display()
        )));
    }

    println!("{}", target_path.display());
    Ok(())
}

fn prepare_creation(
    config: &Config,
    hook_context: &HookContext,
    copied: &mut Vec<CopiedFile>,
) -> Result<()> {
    let repo_root = &hook_context.repo_root;
    let target_path = &hook_context.worktree_path;
    files::copy_env_files(repo_root, target_path, &config.files.copy, copied)?;
    files::ensure_gitignore(repo_root, target_path)?;
    hooks::run_blocking(&config.hooks.post_create, hook_context)
}

/// On a creation failure, roll back only when deterministic checks prove the
/// just-created worktree and branch hold no unique state; otherwise preserve
/// everything and report exact recovery steps.
fn handle_creation_failure(
    repo_root: &Path,
    target_path: &Path,
    branch: &str,
    base_sha: &str,
    copied: &[CopiedFile],
    err: anyhow::Error,
) -> anyhow::Error {
    let eligible =
        git::creation_is_rollback_eligible(repo_root, target_path, branch, base_sha, copied)
            .unwrap_or(false);

    if eligible {
        match git::rollback_clean_creation(repo_root, target_path, branch, base_sha, copied) {
            Ok(()) => err.context(
                "creation failed; rolled back the freshly created clean worktree and branch",
            ),
            Err(rollback_err) => err.context(format!(
                "creation failed and rollback could not complete: {rollback_err:#}; \
                 worktree {} and branch {branch} are preserved — inspect the worktree, \
                 then recover with: lucus remove {branch}",
                target_path.display()
            )),
        }
    } else {
        err.context(format!(
            "creation failed; worktree {} and branch {branch} are preserved because they \
             may contain unique state — inspect the worktree, then recover with: \
             lucus remove {branch}",
            target_path.display()
        ))
    }
}
