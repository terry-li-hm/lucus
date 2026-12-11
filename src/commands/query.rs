use anyhow::{Result, anyhow};
use std::str::FromStr;

use crate::config::Config;
use crate::git;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchRef {
    Previous,
    DefaultBranch,
    Current,
    Named(String),
}

impl FromStr for BranchRef {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "-" => Ok(Self::Previous),
            "^" => Ok(Self::DefaultBranch),
            "@" => Ok(Self::Current),
            "" => Err(anyhow!("branch reference cannot be empty")),
            _ => Ok(Self::Named(value.to_owned())),
        }
    }
}

pub fn run(config: &Config, branch_ref: &BranchRef) -> Result<()> {
    let path = resolve_path(config, branch_ref)?;
    println!("{}", path.display());
    Ok(())
}

pub fn resolve_path(config: &Config, branch_ref: &BranchRef) -> Result<std::path::PathBuf> {
    let repo_root = git::repo_root_from_cwd()?;

    let branch = match branch_ref {
        BranchRef::Previous => git::previous_branch(&repo_root)?,
        BranchRef::DefaultBranch => config.worktree.default_branch.clone(),
        BranchRef::Current => git::current_branch(&repo_root)?,
        BranchRef::Named(name) => name.clone(),
    };

    git::list_worktrees(&repo_root)?
        .into_iter()
        .find(|entry| entry.branch == branch)
        .map(|entry| entry.path)
        .ok_or_else(|| anyhow!("no worktree found for branch {branch}"))
}

#[cfg(test)]
mod tests {
    use super::BranchRef;
    use std::str::FromStr;

    #[test]
    fn parses_symbolic_shortcuts() {
        assert_eq!(BranchRef::from_str("-").unwrap(), BranchRef::Previous);
        assert_eq!(BranchRef::from_str("^").unwrap(), BranchRef::DefaultBranch);
        assert_eq!(BranchRef::from_str("@").unwrap(), BranchRef::Current);
    }

    #[test]
    fn parses_named_branches_including_unicode() {
        assert_eq!(
            BranchRef::from_str("feat/auth").unwrap(),
            BranchRef::Named("feat/auth".to_owned())
        );
        assert_eq!(
            BranchRef::from_str("feat/你好").unwrap(),
            BranchRef::Named("feat/你好".to_owned())
        );
        assert_eq!(
            BranchRef::from_str("--force").unwrap(),
            BranchRef::Named("--force".to_owned())
        );
    }

    #[test]
    fn empty_branch_ref_is_rejected() {
        let err = BranchRef::from_str("").expect_err("empty should fail");
        assert!(err.to_string().contains("cannot be empty"));
    }

    #[test]
    fn whitespace_is_a_named_ref_not_a_shortcut() {
        assert_eq!(
            BranchRef::from_str(" ").unwrap(),
            BranchRef::Named(" ".to_owned())
        );
    }
}
