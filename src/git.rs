use anyhow::{Context, Result, anyhow, ensure};
use git2::Repository;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::files::CopiedFile;

#[derive(Clone, Debug)]
pub struct WorktreeEntry {
    pub branch: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct WorktreeStats {
    pub ahead: u32,
    pub behind: u32,
    pub uncommitted: u32,
}

/// Reject even empty selectors: presence can change Git's discovery or routing.
/// Other environment (including author identity and hook environment) is inherited.
pub fn check_environment() -> Result<()> {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        let selector = key.starts_with("GIT_CONFIG_")
            || matches!(
                key.as_ref(),
                "GIT_CONFIG"
                    | "GIT_DIR"
                    | "GIT_COMMON_DIR"
                    | "GIT_WORK_TREE"
                    | "GIT_IMPLICIT_WORK_TREE"
                    | "GIT_INDEX_FILE"
                    | "GIT_OBJECT_DIRECTORY"
                    | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                    | "GIT_QUARANTINE_PATH"
                    | "GIT_NAMESPACE"
                    | "GIT_GRAFT_FILE"
                    | "GIT_SHALLOW_FILE"
                    | "GIT_REPLACE_REF_BASE"
                    | "GIT_NO_REPLACE_OBJECTS"
                    | "GIT_PREFIX"
                    | "GIT_CEILING_DIRECTORIES"
                    | "GIT_DISCOVERY_ACROSS_FILESYSTEM"
                    | "GIT_EXEC_PATH"
            );
        ensure!(
            !selector,
            "unsupported Git context override: unset {key} before running lucus"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    common: PathBuf,
    admin: PathBuf,
    root: PathBuf,
}

// Each CLI invocation operates on one repository and at most one target.
// Retain their original identities across hook boundaries: neither a fresh
// branch lookup nor a matching path is proof of the same registration.
struct Invocation {
    origin: Identity,
    target: OnceLock<Identity>,
}
static INVOCATION: OnceLock<Invocation> = OnceLock::new();

fn git_at(path: &Path) -> Result<Command> {
    check_environment()?;
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(path);
    Ok(cmd)
}

impl Identity {
    fn verified(repo: &Repository, at: &Path) -> Result<Self> {
        let id = Self {
            common: repo.commondir().canonicalize()?,
            admin: repo.path().canonicalize()?,
            root: repo
                .workdir()
                .context("repository has no working directory")?
                .canonicalize()?,
        };
        if repo.is_worktree() {
            let registered = git2::Worktree::open_from_repository(repo)?;
            ensure!(
                registered.path().canonicalize()? == id.root,
                "linked worktree registration disagrees with checkout at {}",
                at.display()
            );
        }
        let output = git_at(at)?
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--absolute-git-dir",
                "--show-toplevel",
            ])
            .output()
            .context("failed to verify Git repository context")?;
        // Compare native path bytes, not trimmed/lossy strings. A different
        // admin dir can mean a different HEAD and index in the same repo.
        let mut expected = Vec::new();
        for path in [&id.common, &id.admin, &id.root] {
            let bytes = path.as_os_str().as_encoded_bytes();
            ensure!(
                !bytes.contains(&b'\n'),
                "cannot verify a Git context path containing a newline"
            );
            expected.extend_from_slice(bytes);
            expected.push(b'\n');
        }
        ensure!(
            output.status.success() && output.stdout == expected,
            "Git repository context mismatch at {}; refusing to proceed",
            at.display()
        );
        Ok(id)
    }

    fn at_root(path: &Path, repo: &Repository) -> Result<Self> {
        let id = Self::verified(repo, path)?;
        ensure!(
            id.root == path.canonicalize()?,
            "unexpected worktree at {}",
            path.display()
        );
        if let Some(ctx) = INVOCATION.get() {
            let origin = &ctx.origin;
            ensure!(
                id.common == origin.common && (path != origin.root || &id == origin),
                "Git repository context changed at {}; refusing to proceed",
                path.display()
            );
        }
        Ok(id)
    }

    fn open(path: &Path) -> Result<Self> {
        Self::at_root(path, &Repository::open(path)?)
    }

    fn linked_target(&self, path: &Path, repo: &Repository) -> Result<Self> {
        let target = Self::at_root(path, repo)?;
        ensure!(
            repo.is_worktree()
                && target.common == self.common
                && target.admin.parent() == Some(&self.common.join("worktrees")),
            "unexpected linked worktree context at {}",
            path.display()
        );
        Ok(target)
    }

    fn pin_target(&self) -> Result<()> {
        if let Some(ctx) = INVOCATION.get() {
            ensure!(
                ctx.target.get_or_init(|| self.clone()) == self,
                "worktree registration changed at {}; refusing to proceed",
                self.root.display()
            );
        }
        Ok(())
    }

    fn command(&self) -> Result<Command> {
        let mut command = git_at(&self.root)?;
        command
            .arg("--git-dir")
            .arg(&self.admin)
            .arg("--work-tree")
            .arg(&self.root);
        Ok(command)
    }
}

fn git_command(path: &Path) -> Result<Command> {
    Identity::open(path)?.command()
}

pub fn repo_root_from_cwd() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let repo = Repository::discover(&cwd).context("not inside a git repository")?;
    let origin = Identity::verified(&repo, &cwd)?;
    let root = origin.root.clone();
    INVOCATION
        .set(Invocation {
            origin,
            target: OnceLock::new(),
        })
        .map_err(|_| anyhow!("repository context already initialized"))?;
    Ok(root)
}

pub fn current_branch(repo_root: &Path) -> Result<String> {
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repository at {}", repo_root.display()))?;
    Identity::at_root(repo_root, &repo)?;
    branch_for_repo(&repo)
}

pub fn previous_branch(repo_root: &Path) -> Result<String> {
    let output = git_command(repo_root)?
        .args(["rev-parse", "--abbrev-ref", "@{-1}"])
        .output()
        .with_context(|| {
            format!(
                "failed to resolve previous branch for repository {}",
                repo_root.display()
            )
        })?;

    ensure!(output.status.success(), "unable to resolve previous branch");

    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    ensure!(!value.is_empty(), "unable to resolve previous branch");
    Ok(value)
}

enum WorktreeScope {
    Mutation,
    Navigation,
}

fn verified_worktrees(repo_root: &Path, scope: WorktreeScope) -> Result<Vec<(String, Identity)>> {
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repository at {}", repo_root.display()))?;

    let origin = Identity::at_root(repo_root, &repo)?;
    let mut entries = vec![(branch_for_repo(&repo)?, origin.clone())];

    let worktrees = repo.worktrees().context("failed to list worktrees")?;
    for name in worktrees.iter().flatten() {
        let wt = repo
            .find_worktree(name)
            .with_context(|| format!("failed to read worktree metadata for {name}"))?;
        let path = match wt.path().canonicalize() {
            Ok(path) => path,
            // The registered directory is gone (out-of-band loss). Skip the
            // stale registration so listings keep working; removal verifies
            // absence separately before recovering the named registration.
            Err(_) => continue,
        };
        let Ok(wt_repo) = Repository::open(&path) else {
            // The registered directory still exists but its linked-worktree
            // `.git` file is broken (out-of-band damage), so the worktree
            // cannot be opened as a repository. Skip the malformed
            // registration so listings keep working; it is not stale — its
            // directory is present — so never prune it, delete its branch,
            // or touch its files.
            continue;
        };
        let identity = Identity::at_root(&path, &wt_repo)?;
        ensure!(
            identity.common == origin.common
                && identity.admin == origin.common.join("worktrees").join(name),
            "registered worktree context mismatch at {}",
            path.display()
        );
        let branch = branch_for_repo(&wt_repo)?;
        entries.push((branch, identity));
    }

    if matches!(scope, WorktreeScope::Navigation) && repo.is_worktree() {
        // Keep the caller first among equal branch labels, including detached HEADs.
        entries.extend(verified_primary_worktree(&origin)?);
    }

    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    entries.dedup();

    Ok(entries)
}

fn verified_primary_worktree(origin: &Identity) -> Result<Option<(String, Identity)>> {
    let output = git_at(&origin.root)?
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .context("failed to enumerate Git worktrees for navigation")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "cannot enumerate Git worktrees for navigation: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );

    // Git reports the primary first, even for a linked caller. Use only its
    // path and bare marker here; the existing verified enumeration owns linked entries.
    let mut fields = worktree_inventory_fields(&output.stdout)?;
    let record = next_worktree_record(&mut fields)?.context("missing primary worktree record")?;
    if record.bare {
        return Ok(None);
    }

    let path = record.path()?;
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve primary worktree at {}", path.display()))?;
    let repo = Repository::open(&path)
        .with_context(|| format!("cannot open primary worktree at {}", path.display()))?;
    let identity = Identity::at_root(&path, &repo)?;
    ensure!(
        !repo.is_worktree() && identity.admin == origin.common && identity.common == origin.common,
        "primary worktree context mismatch at {}",
        path.display()
    );
    Ok(Some((branch_for_repo(&repo)?, identity)))
}

pub fn list_worktrees(repo_root: &Path) -> Result<Vec<WorktreeEntry>> {
    Ok(verified_worktrees(repo_root, WorktreeScope::Navigation)?
        .into_iter()
        .map(|(branch, id)| WorktreeEntry {
            branch,
            path: id.root,
        })
        .collect())
}

// Mutation selects and pins only the caller or an existing linked registration.
// The additional primary shown to a linked caller must never become a hook target.
pub fn find_worktree_by_branch(repo_root: &Path, branch: &str) -> Result<Option<PathBuf>> {
    for (name, identity) in verified_worktrees(repo_root, WorktreeScope::Mutation)? {
        if name == branch {
            identity.pin_target()?;
            return Ok(Some(identity.root));
        }
    }
    Ok(None)
}

/// The exact registration selected before the branch merge preflight.
#[derive(Debug, PartialEq, Eq)]
pub struct StaleWorktree {
    origin: Identity,
    name: String,
    branch: String,
    path: PathBuf,
    missing_root: PathBuf,
}

impl StaleWorktree {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn prune(&self, repo_root: &Path) -> Result<()> {
        let changed = || {
            format!(
                "worktree registration '{}' changed; refusing recovery",
                self.name
            )
        };
        let (current, worktree) =
            recovery_target(repo_root, &self.branch)?.with_context(changed)?;
        ensure!(current == *self, "{}", changed());

        let admins = self.origin.common.join("worktrees");
        let admin = admins.join(&self.name);
        let retained = || {
            format!(
                "worktree registration '{}' was retained; no branch deletion was attempted",
                self.name
            )
        };
        ensure!(
            registration_metadata(&admins)?.is_some_and(|meta| meta.is_dir())
                && registration_metadata(&admin)?.is_some_and(|meta| meta.is_dir()),
            "{}",
            changed()
        );
        // A lock entry of any kind protects the registration, even under force.
        ensure!(
            registration_metadata(&admin.join("locked"))?.is_none(),
            "{}",
            retained()
        );
        ensure!(
            missing_checkout_root(&self.path)?.as_ref() == Some(&self.missing_root),
            "{}",
            changed()
        );
        // Default libgit2 options protect live and locked worktrees and never
        // remove checkout files. This handle addresses only the verified name.
        worktree.prune(None).with_context(retained)?;

        // Check the actual admin entry, not a filtered list that could hide a
        // retained record. Also refuse branch deletion if the path reappeared.
        ensure!(Identity::open(repo_root)? == self.origin, "{}", changed());
        if let Some(metadata) = registration_metadata(&admins)? {
            ensure!(metadata.is_dir(), "{}", changed());
            ensure!(registration_metadata(&admin)?.is_none(), "{}", retained());
        }
        ensure!(
            missing_checkout_root(&self.path)?.as_ref() == Some(&self.missing_root),
            "{}; no branch deletion was attempted",
            changed()
        );
        Ok(())
    }
}

pub fn find_stale_worktree(repo_root: &Path, branch: &str) -> Result<Option<StaleWorktree>> {
    Ok(recovery_target(repo_root, branch)?.map(|(target, _)| target))
}

fn recovery_target(
    repo_root: &Path,
    branch: &str,
) -> Result<Option<(StaleWorktree, git2::Worktree)>> {
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repository at {}", repo_root.display()))?;
    let origin = Identity::at_root(repo_root, &repo)?;
    let admins = origin.common.join("worktrees");
    let Some(metadata) = registration_metadata(&admins)? else {
        return Ok(None);
    };
    ensure!(
        metadata.is_dir(),
        "invalid worktree registry at {}",
        admins.display()
    );

    // Inspect every admin entry: a filtered inventory can omit malformed
    // records and leave us unable to prove the target branch is unique.
    let expected_head = format!("ref: refs/heads/{branch}");
    let mut matched = None;
    let mut missing_roots = Vec::new();
    for entry in fs::read_dir(&admins).context("cannot read worktree registry")? {
        let entry = entry.context("cannot read worktree registration")?;
        let admin = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("invalid worktree registration name at {}", admin.display()))?;
        ensure!(
            entry.file_type()?.is_dir(),
            "invalid worktree registration '{name}'"
        );
        let head = read_registration_file(&admin.join("HEAD"))?;
        let valid_head = if let Some(reference) = head.strip_prefix(b"ref: ") {
            reference.starts_with(b"refs/heads/")
                && std::str::from_utf8(reference).is_ok_and(git2::Reference::is_valid_name)
        } else {
            head.len() == 40 && head.iter().all(u8::is_ascii_hexdigit)
        };
        ensure!(valid_head, "invalid HEAD in worktree registration '{name}'");

        let gitdir = read_registration_file(&admin.join("gitdir"))?;
        let common = read_registration_file(&admin.join("commondir"))?;
        let worktree = repo
            .find_worktree(&name)
            .with_context(|| format!("cannot read worktree registration '{name}'"))?;
        let path = worktree.path().to_path_buf();
        ensure!(
            worktree.name() == Some(name.as_str())
                && gitdir == path.join(".git").as_os_str().as_encoded_bytes()
                && (common == b"../.." || common == origin.common.as_os_str().as_encoded_bytes()),
            "cannot verify worktree registration '{name}'"
        );
        let missing_root = missing_checkout_root(&path)?;
        if let Some(root) = &missing_root {
            missing_roots.push(root.clone());
        }
        if head == expected_head.as_bytes() {
            ensure!(
                matched.is_none(),
                "multiple worktree registrations for branch {branch}"
            );
            let missing_root = missing_root.with_context(|| {
                format!(
                    "worktree registration '{name}' has a checkout entry at {}; refusing recovery",
                    path.display()
                )
            })?;
            matched = Some((
                StaleWorktree {
                    origin: origin.clone(),
                    name,
                    branch: branch.to_owned(),
                    path,
                    missing_root,
                },
                worktree,
            ));
        }
    }
    if let Some((target, _)) = &matched {
        ensure!(
            missing_roots
                .iter()
                .filter(|root| *root == &target.missing_root)
                .count()
                == 1,
            "multiple worktree registrations for {}",
            target.path.display()
        );
        // Force skips ancestry, not proof that the recorded branch exists.
        let reference = repo
            .find_reference(&format!("refs/heads/{branch}"))
            .with_context(|| format!("cannot find branch {branch}"))?;
        let tip = reference
            .target()
            .with_context(|| format!("cannot verify the direct ref for branch {branch}"))?;
        repo.find_commit(tip)
            .with_context(|| format!("cannot verify the commit for branch {branch}"))?;
    }
    Ok(matched)
}

fn registration_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn read_registration_file(path: &Path) -> Result<Vec<u8>> {
    ensure!(
        registration_metadata(path)?.is_some_and(|meta| meta.is_file()),
        "not a regular worktree metadata file: {}",
        path.display()
    );
    let mut bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(bytes)
}

/// Return the physical destination only when the checkout entry is missing.
fn missing_checkout_root(path: &Path) -> Result<Option<PathBuf>> {
    ensure!(
        path.is_absolute() && normalize_absolute_path(path)? == path,
        "invalid registered checkout path: {}",
        path.display()
    );
    // `canonicalize` or `metadata` on the whole path would report NotFound
    // for a dangling symlink too. Inspect each absent prefix until we find
    // an existing ancestor that actually resolves to a directory.
    for ancestor in path.ancestors() {
        if registration_metadata(ancestor)?.is_none() {
            continue;
        }
        if ancestor == path {
            return Ok(None);
        }
        let physical = ancestor
            .canonicalize()
            .with_context(|| format!("cannot resolve checkout ancestor {}", ancestor.display()))?;
        ensure!(
            fs::metadata(&physical)?.is_dir(),
            "not a checkout directory: {}",
            physical.display()
        );
        return Ok(Some(physical.join(path.strip_prefix(ancestor)?)));
    }
    anyhow::bail!("cannot verify absence of checkout at {}", path.display())
}

/// Read a commit id (or any revision) via `git rev-parse --verify`.
pub fn rev_parse(repo_root: &Path, revision: &str) -> Result<String> {
    let output = git_command(repo_root)?
        .args(["rev-parse", "--verify"])
        .arg(revision)
        .output()
        .with_context(|| format!("failed to execute git rev-parse for {revision}"))?;

    ensure!(
        output.status.success(),
        "git rev-parse failed for {revision}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    ensure!(
        !value.is_empty(),
        "git rev-parse returned nothing for {revision}"
    );
    Ok(value)
}

/// Paths reported dirty, untracked, or ignored by `git status --porcelain`.
///
/// Ignored paths are included: a hook-created ignored file is state that a
/// rollback must see before deciding the worktree holds nothing unique.
pub fn dirty_paths(worktree_path: &Path) -> Result<Vec<String>> {
    let output = git_command(worktree_path)?
        .args(["status", "--porcelain", "--ignored"])
        .output()
        .with_context(|| {
            format!(
                "failed to read git status for worktree {}",
                worktree_path.display()
            )
        })?;

    ensure!(
        output.status.success(),
        "git status failed for worktree {}",
        worktree_path.display()
    );

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let rest = line.get(3..)?;
            let path = rest.split(" -> ").next()?;
            Some(path.trim().to_owned())
        })
        .collect())
}

/// Deterministically decide whether a just-created worktree can be rolled
/// back after a creation step failed.
///
/// Eligible only when every check proves there is no unique state:
/// the worktree is still registered for and attached to `branch`, the branch
/// still points at `base_sha` (the commit the worktree was created from),
/// and every path differing from the checkout — dirty, untracked, or
/// ignored — exactly matches the worktree-relative destination of a copy
/// lucus actually completed (`copied`) and is still byte-identical to its
/// recorded source.
pub fn creation_is_rollback_eligible(
    repo_root: &Path,
    worktree_path: &Path,
    branch: &str,
    base_sha: &str,
    copied: &[CopiedFile],
) -> Result<bool> {
    if ensure_worktree_attached_to_branch(repo_root, worktree_path, branch).is_err() {
        return Ok(false);
    }
    let tip = match rev_parse(repo_root, &format!("refs/heads/{branch}")) {
        Ok(tip) => tip,
        Err(_) => return Ok(false),
    };
    if tip != base_sha {
        return Ok(false);
    }

    for path in dirty_paths(worktree_path)? {
        // Every differing path must be exactly one of the copies lucus made
        // (matched by worktree-relative destination) and still byte-identical
        // to its recorded source.
        let target = worktree_path.join(&path);
        let Some(record) = copied.iter().find(|record| record.destination == target) else {
            return Ok(false);
        };
        match (fs::read(&record.source), fs::read(&target)) {
            (Ok(source_bytes), Ok(target_bytes)) if source_bytes == target_bytes => {}
            _ => return Ok(false),
        }
    }

    Ok(true)
}

/// Roll back a rollback-eligible creation without force: remove only the
/// byte-identical copies lucus made, then remove the worktree and delete the
/// branch with ordinary merged-state protection.
///
/// Before acting, branch attachment and the base tip are revalidated, every
/// planned removal is planned up front (destination exists, is a plain
/// regular file, is untracked in git, and is still byte-identical to its
/// recorded source), and any uncertainty aborts with nothing removed.
pub fn rollback_clean_creation(
    repo_root: &Path,
    worktree_path: &Path,
    branch: &str,
    base_sha: &str,
    copied: &[CopiedFile],
) -> Result<()> {
    ensure_worktree_attached_to_branch(repo_root, worktree_path, branch)?;
    let tip = rev_parse(repo_root, &format!("refs/heads/{branch}"))?;
    ensure!(
        tip == base_sha,
        "branch {branch} moved from the base commit since creation; \
         refusing to roll back"
    );

    // Plan every removal before acting on any of them.
    let mut planned = Vec::new();
    for record in copied {
        let destination = &record.destination;
        let metadata = match fs::symlink_metadata(destination) {
            Ok(metadata) => metadata,
            // The copy is already gone; nothing to plan.
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "failed to inspect copied file {} during rollback",
                    destination.display()
                )));
            }
        };
        ensure!(
            metadata.is_file(),
            "copied destination {} is not a regular file; preserving the worktree",
            destination.display()
        );

        let relative = destination.strip_prefix(worktree_path).with_context(|| {
            format!(
                "copied destination {} is outside the worktree",
                destination.display()
            )
        })?;
        if is_tracked(worktree_path, relative)? {
            anyhow::bail!(
                "copied destination {} is tracked by git; preserving the worktree",
                destination.display()
            );
        }

        let (source_bytes, target_bytes) = match (fs::read(&record.source), fs::read(destination)) {
            (Ok(source), Ok(target)) => (source, target),
            _ => {
                anyhow::bail!(
                    "copied file {} could not be re-read for byte comparison; \
                         preserving the worktree",
                    destination.display()
                );
            }
        };
        ensure!(
            source_bytes == target_bytes,
            "copied file {} is no longer byte-identical to its source; \
             preserving the worktree",
            destination.display()
        );

        planned.push(destination.clone());
    }

    ensure_worktree_attached_to_branch(repo_root, worktree_path, branch)?;
    for destination in planned {
        fs::remove_file(&destination).with_context(|| {
            format!(
                "failed to remove copied file {} during rollback",
                destination.display()
            )
        })?;
    }
    worktree_remove(repo_root, worktree_path, false)?;
    branch_delete(repo_root, branch, false)?;
    Ok(())
}

/// Whether `relative` inside `worktree_path` is tracked by git.
fn is_tracked(worktree_path: &Path, relative: &Path) -> Result<bool> {
    let output = git_command(worktree_path)?
        .args(["ls-files", "--"])
        .arg(relative)
        .output()
        .with_context(|| {
            format!(
                "failed to run git ls-files in worktree {}",
                worktree_path.display()
            )
        })?;
    ensure!(
        output.status.success(),
        "git ls-files failed in {}: {}",
        worktree_path.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

/// Revalidate, immediately before removal, that the worktree at `path` is
/// still registered for `branch` and that its HEAD still points at `branch`.
///
/// `pre_remove` hooks and concurrent processes can switch the worktree to a
/// different branch, detach its HEAD, or remove it between resolution and
/// destruction. Every such change must abort the removal before any
/// destructive step so unique state is preserved.
pub fn ensure_worktree_attached_to_branch(
    repo_root: &Path,
    path: &Path,
    branch: &str,
) -> Result<()> {
    let current = find_worktree_by_branch(repo_root, branch)?;
    ensure!(
        current.as_deref() == Some(path),
        "worktree {} is no longer attached to branch {branch} (found {current:?}); \
         refusing to remove because a hook or concurrent action changed it",
        path.display()
    );

    let repo = Repository::open(path)
        .with_context(|| format!("failed to open worktree repository at {}", path.display()))?;
    let head = repo
        .head()
        .with_context(|| format!("failed to read HEAD of worktree at {}", path.display()))?;
    ensure!(
        head.is_branch() && head.shorthand() == Some(branch),
        "worktree {} HEAD no longer points at branch {branch}; \
         refusing to remove because a hook or concurrent action changed it",
        path.display()
    );

    Ok(())
}

pub fn worktree_stats(worktree_path: &Path) -> Result<WorktreeStats> {
    // Listing another checkout must not refresh its index on disk.
    let output = git_command(worktree_path)?
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .output()
        .with_context(|| {
            format!(
                "failed to read git status for worktree {}",
                worktree_path.display()
            )
        })?;

    ensure!(
        output.status.success(),
        "git status failed for worktree {}",
        worktree_path.display()
    );

    let text = String::from_utf8_lossy(&output.stdout);
    let mut ahead = 0;
    let mut behind = 0;
    let mut uncommitted = 0;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.ab +") {
            let mut parts = rest.split(" -");
            if let Some(ahead_part) = parts.next() {
                ahead = ahead_part.trim().parse::<u32>().unwrap_or(0);
            }
            if let Some(behind_part) = parts.next() {
                behind = behind_part.trim().parse::<u32>().unwrap_or(0);
            }
            continue;
        }

        if !line.starts_with('#') && !line.trim().is_empty() {
            uncommitted += 1;
        }
    }

    Ok(WorktreeStats {
        ahead,
        behind,
        uncommitted,
    })
}

/// Git forms the registration name by sanitizing the basename as a refname
/// component, then appending 1, 2, ... on collision. Compute it *before*
/// `worktree add`, without changing checkout or hook execution. If allocation
/// races or Git chooses a different name, refuse rather than guess again.
fn planned_worktree_admin(common: &Path, path: &Path) -> Result<PathBuf> {
    let basename = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid worktree basename")?;
    let mut stem = String::new();
    let mut previous = None;
    for c in basename.chars() {
        let next = match c {
            '.' if previous == Some('.') => continue,
            '.' if previous.is_none() => '-',
            '{' if previous == Some('@') => '-',
            '\0'..=' ' | '\x7f' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' => '-',
            _ => c,
        };
        stem.push(next);
        previous = Some(c);
    }
    let stem = stem.trim_end_matches(".lock");
    let stem = if basename == "@" { "-" } else { stem };
    let mut candidate = common.join("worktrees").join(stem);
    let mut suffix = 1u64;
    while candidate.try_exists()? {
        candidate.set_file_name(format!("{stem}{suffix}"));
        suffix += 1;
    }
    Ok(candidate)
}

pub fn worktree_add(repo_root: &Path, branch: &str, path: &Path) -> Result<()> {
    let repo = Repository::open(repo_root)?;
    let origin = Identity::at_root(repo_root, &repo)?;
    let planned_root = canonicalize_deepest_existing(path)?;
    let registrations = repo.worktrees()?;
    let before: std::collections::HashSet<_> = registrations.iter_bytes().collect();
    let planned_admin = planned_worktree_admin(&origin.common, path)?;
    let output = origin
        .command()?
        .args(["worktree", "add", "-b"])
        .arg(branch)
        .arg("--")
        .arg(path)
        .output()
        .with_context(|| {
            format!(
                "failed to execute git worktree add for branch {branch} at {}",
                path.display()
            )
        })?;

    ensure!(
        output.status.success(),
        "git worktree add failed for branch {branch}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    // post-checkout could have replaced the source, redirected the planned
    // path or moved an existing registration into its place. Do not let the
    // caller copy files or run Lucus hooks until both endpoints check out.
    ensure!(
        Identity::open(repo_root)? == origin,
        "source checkout changed during worktree add"
    );
    let target_repo = Repository::open(path).context("cannot reopen newly created worktree")?;
    let target = origin.linked_target(path, &target_repo)?;
    // Also require an unambiguous allocation. A second new registration
    // (from a hook or concurrent add) is not evidence of the planned one.
    let after = repo.worktrees()?;
    let mut new_names = after.iter_bytes().filter(|name| !before.contains(name));
    let planned_name = planned_admin
        .file_name()
        .context("missing registration name")?;
    ensure!(
        target.root == planned_root
            && target.admin == planned_admin
            && new_names.next() == Some(planned_name.as_encoded_bytes())
            && new_names.next().is_none(),
        "new worktree registration or destination changed at {}",
        path.display()
    );
    let head = target_repo.head()?;
    ensure!(
        head.is_branch() && head.name_bytes() == format!("refs/heads/{branch}").as_bytes(),
        "new worktree is not attached to requested branch {branch}"
    );
    target.pin_target()
}

pub fn worktree_remove(repo_root: &Path, path: &Path, force: bool) -> Result<()> {
    let origin = Identity::open(repo_root)?;
    let target = origin.linked_target(path, &Repository::open(path)?)?;
    if let Some(ctx) = INVOCATION.get() {
        ensure!(
            ctx.target.get() == Some(&target),
            "worktree registration at {} no longer matches the original target; refusing removal",
            path.display()
        );
    }
    let output = origin
        .command()?
        .args(["worktree", "remove"])
        .args(force.then_some("--force"))
        .arg("--")
        .arg(path)
        .output()
        .with_context(|| {
            format!(
                "failed to execute git worktree remove for {}",
                path.display()
            )
        })?;

    ensure!(
        output.status.success(),
        "git worktree remove failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Native `worktree remove` treats ignored files as disposable. Require a
/// completely clean status instead; don't parse or decode pathnames. Warnings
/// (e.g. an unreadable directory) can accompany a successful but partial scan.
pub fn ensure_clean_for_removal(path: &Path) -> Result<()> {
    let target = Identity::open(path)?;
    target.pin_target()?;
    let output = target
        .command()?
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            // Don't collapse distinct filenames on a case-sensitive volume.
            "-c",
            "core.ignoreCase=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .output()
        .context("failed to inspect worktree before removal")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "cannot verify clean status at {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(
        output.stdout.is_empty(),
        "worktree {} has uncommitted, untracked or ignored data; refusing removal",
        path.display()
    );
    Ok(())
}

/// Read an exact ref's object ID and its Git-mapped tracking ref (not the
/// remote-side merge name). Only a successful, empty lookup means absent.
fn ref_and_upstream(root: &Path, name: &str) -> Result<Option<(String, String)>> {
    // for-each-ref doesn't enumerate pseudo-refs such as ORIG_HEAD. An
    // unsupported upstream spelling is not evidence of a missing ref.
    ensure!(name.starts_with("refs/"), "cannot verify merge ref {name}");
    let output = git_command(root)?
        .args([
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(upstream)",
            "--",
            name,
        ])
        .output()
        .context("cannot inspect branch merge policy")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "cannot inspect ref {name}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    if output.stdout.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(&output.stdout)?;
    let mut fields = text
        .strip_suffix('\n')
        .context("incomplete ref record")?
        .split('\0');
    ensure!(fields.next() == Some(name), "expected exact ref {name}");
    let oid = fields.next().context("missing ref object ID")?;
    let upstream = fields.next().context("missing upstream field")?;
    ensure!(
        fields.next().is_none() && !oid.is_empty(),
        "unexpected ref record for {name}"
    );
    Ok(Some((oid.to_owned(), upstream.to_owned())))
}

/// Match `branch -d`: use the upstream if it exists, or the invoking
/// checkout's HEAD (never the target checkout's HEAD) otherwise.
pub fn ensure_branch_merged(repo_root: &Path, branch: &str) -> Result<()> {
    let (tip, upstream) = ref_and_upstream(repo_root, &format!("refs/heads/{branch}"))?
        .with_context(|| format!("cannot find branch {branch}"))?;
    let tracking = if upstream.is_empty() {
        None
    } else {
        ref_and_upstream(repo_root, &upstream)?
    };
    let reference = tracking.as_ref().map_or("HEAD", |(oid, _)| oid);
    let output = git_command(repo_root)?
        .args(["merge-base", "--is-ancestor", &tip, reference])
        .output()
        .context("cannot check branch ancestry")?;
    ensure!(
        output.status.code() != Some(1),
        "branch {branch} is not fully merged into {}; refusing removal",
        if tracking.is_some() {
            &upstream
        } else {
            "HEAD"
        }
    );
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "cannot verify merge state of {branch}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn branch_exists(repo_root: &Path, branch: &str) -> Result<bool> {
    let lookup_context = || {
        format!(
            "failed to verify branch {branch:?} in {}",
            repo_root.display()
        )
    };
    let repo = Repository::open(repo_root).with_context(lookup_context)?;
    Identity::at_root(repo_root, &repo).with_context(lookup_context)?;

    let name = format!("refs/heads/{branch}");
    ensure!(
        !name.contains('\0') && git2::Reference::is_valid_name(&name),
        "invalid ref name for branch {branch:?}"
    );
    // Only a missing ref proves absence. A missing symbolic target or object
    // means a ref was found but cannot be verified.
    let reference = match repo.find_reference(&name) {
        Ok(reference) => reference,
        Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(lookup_context),
    };
    let resolved = reference
        .resolve()
        .with_context(|| format!("cannot resolve ref for branch {branch:?}"))?;
    let target = resolved
        .target()
        .with_context(|| format!("cannot verify resolved ref for branch {branch:?}"))?;
    repo.find_object(target, None)
        .with_context(|| format!("cannot verify object {target} for branch {branch:?}"))?;
    Ok(true)
}

pub fn branch_delete(repo_root: &Path, branch: &str, force: bool) -> Result<()> {
    let flag = if force { "-D" } else { "-d" };
    let output = git_command(repo_root)?
        .args(["branch", flag])
        .arg("--")
        .arg(branch)
        .output()
        .with_context(|| format!("failed to execute git branch {flag} {branch}"))?;

    ensure!(
        output.status.success(),
        "git branch {flag} failed for {branch}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn resolve_worktree_path(template: &str, repo_root: &Path, branch: &str) -> Result<PathBuf> {
    let repo_name = repo_root
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            anyhow!(
                "failed to derive repository name from {}",
                repo_root.display()
            )
        })?;

    // Defense in depth: callers validate the branch name, but never render an
    // unvalidated name into a filesystem path.
    validate_branch_name(branch)?;

    let rendered = template
        .replace("{repo}", repo_name)
        .replace("{branch}", branch);

    let raw_path = PathBuf::from(rendered);
    let absolute = if raw_path.is_absolute() {
        raw_path
    } else {
        repo_root.join(raw_path)
    };
    let normalized = normalize_absolute_path(&absolute)?;
    let protected_roots = creation_protected_roots(repo_root)?;
    let physical = canonicalize_deepest_existing(&normalized)?;

    for root in protected_roots {
        ensure!(
            !physical.starts_with(&root),
            "resolved worktree path {} is inside source repository {}",
            physical.display(),
            root.display()
        );
    }

    Ok(normalized)
}

fn creation_protected_roots(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let output = git_at(repo_root)?
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .context("failed to enumerate Git worktrees for creation")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "cannot enumerate Git worktrees for creation: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );

    let mut fields = worktree_inventory_fields(&output.stdout)?;
    let mut roots = Vec::new();
    while let Some(record) = next_worktree_record(&mut fields)? {
        if record.bare {
            continue;
        }

        let path = record.path()?;
        match path.canonicalize() {
            Ok(root) => roots.push(root),
            // A registration whose directory is gone has no live root to protect.
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot resolve Git worktree at {}", path.display()));
            }
        }
    }
    let source = repo_root.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize repository root {}",
            repo_root.display()
        )
    })?;
    ensure!(
        roots.contains(&source),
        "Git worktree inventory did not include source repository {}",
        source.display()
    );
    Ok(roots)
}

struct WorktreeRecord<'a> {
    raw_path: &'a [u8],
    bare: bool,
}

impl WorktreeRecord<'_> {
    fn path(&self) -> Result<&Path> {
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            Path::new(std::ffi::OsStr::from_bytes(self.raw_path))
        };
        #[cfg(not(unix))]
        let path =
            Path::new(std::str::from_utf8(self.raw_path).context("invalid Git worktree path")?);
        ensure!(
            path.is_absolute(),
            "invalid Git worktree path: {}",
            path.display()
        );
        Ok(path)
    }
}

fn worktree_inventory_fields(stdout: &[u8]) -> Result<impl Iterator<Item = &[u8]>> {
    // NUL framing preserves native path bytes, including embedded newlines.
    Ok(stdout
        .strip_suffix(b"\0")
        .context("incomplete Git worktree inventory")?
        .split(|&byte| byte == 0))
}

fn next_worktree_record<'a>(
    fields: &mut impl Iterator<Item = &'a [u8]>,
) -> Result<Option<WorktreeRecord<'a>>> {
    let Some(field) = fields.next() else {
        return Ok(None);
    };
    let raw_path = field
        .strip_prefix(b"worktree ")
        .context("missing path in Git worktree inventory")?;
    let mut bare = false;
    loop {
        let field = fields.next().context("incomplete Git worktree record")?;
        if field.is_empty() {
            return Ok(Some(WorktreeRecord { raw_path, bare }));
        }
        bare |= field == b"bare";
    }
}

/// Validate a user-supplied branch name without rewriting it.
///
/// Valid names are returned unchanged — dots such as `release/1.2.3` are
/// preserved and distinct names never collapse into each other. Names that
/// are not clearly safe are rejected with an explicit error rather than
/// silently reinterpreted: the charset is `[A-Za-z0-9/._-]`, no leading `-`
/// (option injection into git subprocesses), no leading `.` or `/`, no `..`
/// (path traversal), no `//`, no component starting with `.`, no trailing
/// `/`, `.`, or `.lock`, and a 60-character cap.
pub fn validate_branch_name(branch: &str) -> Result<&str> {
    ensure!(!branch.is_empty(), "branch name is empty");

    let invalid: String = branch
        .chars()
        .filter(|c| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')))
        .collect();
    ensure!(
        invalid.is_empty(),
        "branch name '{branch}' contains characters not allowed in branch names: '{invalid}'"
    );

    ensure!(
        !branch.starts_with('-'),
        "branch name '{branch}' starts with '-' and could be parsed as a git option"
    );
    ensure!(
        !branch.starts_with('.') && !branch.starts_with('/'),
        "branch name '{branch}' must not start with '.' or '/'"
    );
    ensure!(
        !branch.contains(".."),
        "branch name '{branch}' must not contain '..'"
    );
    ensure!(
        !branch.contains("//"),
        "branch name '{branch}' must not contain '//'"
    );
    ensure!(
        !branch
            .split('/')
            .any(|component| component.starts_with('.')),
        "branch name '{branch}' must not contain a component starting with '.'"
    );
    ensure!(
        !branch.ends_with('/') && !branch.ends_with('.') && !branch.ends_with(".lock"),
        "branch name '{branch}' must not end with '/', '.', or '.lock'"
    );
    ensure!(
        branch.len() <= 60,
        "branch name '{branch}' is longer than 60 characters"
    );

    Ok(branch)
}

/// Resolve `path` to its physical form by canonicalizing the deepest
/// existing ancestor and re-appending the not-yet-existing tail.
///
/// Worktree target directories do not exist yet when the path is checked,
/// so a plain `canonicalize` fails; a purely lexical normalization misses
/// symlinked ancestors (for example `/var` -> `/private/var` on macOS or a
/// symlinked checkout). Comparing this physically resolved form against the
/// canonical checkout roots keeps the in-repo guard consistent across
/// platforms and symlink layouts.
fn canonicalize_deepest_existing(path: &Path) -> Result<PathBuf> {
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();

    loop {
        match current.canonicalize() {
            Ok(resolved) => {
                let mut physical = resolved;
                for component in pending.iter().rev() {
                    physical.push(component);
                }
                return Ok(physical);
            }
            Err(_) => match (current.parent(), current.file_name()) {
                (Some(parent), Some(name)) => {
                    pending.push(name.to_os_string());
                    current = parent.to_path_buf();
                }
                _ => {
                    return Err(anyhow!(
                        "failed to resolve physical path for {}",
                        path.display()
                    ));
                }
            },
        }
    }
}

fn branch_for_repo(repo: &Repository) -> Result<String> {
    let head = repo.head().context("failed to read repository HEAD")?;

    if head.is_branch() {
        let shorthand = head
            .shorthand()
            .ok_or_else(|| anyhow!("failed to derive branch shorthand"))?;
        Ok(shorthand.to_owned())
    } else {
        Ok("HEAD".to_owned())
    }
}

fn normalize_absolute_path(path: &Path) -> Result<PathBuf> {
    let mut base = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().context("failed to read current directory")?
    };

    for component in path.components() {
        match component {
            Component::RootDir => base.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !base.pop() {
                    return Err(anyhow!("invalid path traversal in {}", path.display()));
                }
            }
            Component::Normal(value) => base.push(value),
            Component::Prefix(prefix) => base.push(prefix.as_os_str()),
        }
    }

    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let mut path = std::env::temp_dir();
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock should be after unix epoch")
                .as_nanos();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            path.push(format!(
                "lucus-git-{label}-{}-{stamp}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("temp directory should be created");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn isolate_git(cmd: &mut Command) {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Lucus Test")
            .env("GIT_AUTHOR_EMAIL", "lucus-test@example.com")
            .env("GIT_COMMITTER_NAME", "Lucus Test")
            .env("GIT_COMMITTER_EMAIL", "lucus-test@example.com")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_TEMPLATE_DIR");
    }

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new("git");
        cmd.args(["-C"]).arg(dir).args(args);
        isolate_git(&mut cmd);
        let output = cmd.output().expect("git should run");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn init_repo(label: &str) -> TestDir {
        let dir = TestDir::new(label);
        init_repo_at(dir.path());
        dir
    }

    fn init_repo_at(dir: &Path) {
        let mut cmd = Command::new("git");
        cmd.args(["init", "-b", "main"]).arg(dir);
        isolate_git(&mut cmd);
        let output = cmd.output().expect("git init should run");
        assert!(
            output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(dir, &["config", "user.name", "Lucus Test"]);
        git(dir, &["config", "user.email", "lucus-test@example.com"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        fs::write(dir.join("README.md"), "hello").expect("write readme");
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-m", "init"]);
    }

    fn branch_exists(repo: &Path, branch: &str) -> bool {
        let mut cmd = Command::new("git");
        cmd.args(["-C"])
            .arg(repo)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"));
        isolate_git(&mut cmd);
        cmd.status().expect("git show-ref should run").success()
    }

    #[test]
    fn branch_probe_distinguishes_existing_and_missing_branches() {
        let repo = init_repo("branch-probe-existing");

        assert!(super::branch_exists(repo.path(), "main").expect("look up main"));
        assert!(!super::branch_exists(repo.path(), "absent").expect("look up absent branch"));
    }

    #[test]
    fn branch_probe_distinguishes_malformed_ref_from_missing_branch() {
        let repo = init_repo("branch-probe-malformed");
        let reference = repo.path().join(".git/refs/heads/malformed");
        let contents = b"not an object ID\n";
        fs::write(&reference, contents).expect("write malformed test ref");

        let result = super::branch_exists(repo.path(), "malformed");

        assert_eq!(fs::read(&reference).expect("read malformed ref"), contents);
        assert!(
            result.is_err(),
            "expected a malformed ref error: {result:?}"
        );
    }

    #[test]
    fn branch_probe_distinguishes_missing_object_from_missing_branch() {
        let repo = init_repo("branch-probe-missing-object");
        let reference = repo.path().join(".git/refs/heads/missing-object");
        let contents = b"1111111111111111111111111111111111111111\n";
        fs::write(&reference, contents).expect("write ref to a missing object");

        let result = super::branch_exists(repo.path(), "missing-object");

        assert_eq!(
            fs::read(&reference).expect("read missing-object ref"),
            contents
        );
        assert!(
            result.is_err(),
            "expected a missing object error: {result:?}"
        );
    }

    #[test]
    fn validate_branch_name_accepts_safe_names_unchanged() {
        assert_eq!(
            validate_branch_name("feat/auth").expect("safe"),
            "feat/auth"
        );
        assert_eq!(
            validate_branch_name("feat-auth_1").expect("safe"),
            "feat-auth_1"
        );
        assert_eq!(
            validate_branch_name("a/b-c_d.e").expect("safe"),
            "a/b-c_d.e"
        );
    }

    #[test]
    fn validate_branch_name_rejects_invalid_characters_and_overlength() {
        let space = validate_branch_name("feat/foo bar").expect_err("space");
        assert!(
            space.to_string().contains("characters not allowed"),
            "unexpected error: {space:#}"
        );
        let unicode = validate_branch_name("feat/你好").expect_err("unicode");
        assert!(
            unicode.to_string().contains("characters not allowed"),
            "unexpected error: {unicode:#}"
        );
        let empty = validate_branch_name("").expect_err("empty");
        assert!(
            empty.to_string().contains("branch name is empty"),
            "unexpected error: {empty:#}"
        );
        let long = validate_branch_name(&"a".repeat(61)).expect_err("too long");
        assert!(
            long.to_string().contains("longer than 60"),
            "unexpected error: {long:#}"
        );
        assert_eq!(
            validate_branch_name(&"a".repeat(60)).expect("exactly 60"),
            "a".repeat(60)
        );
    }

    /// Distinct valid names must not collapse into each other through
    /// rewriting: validation is identity-preserving.
    #[test]
    fn validate_branch_name_never_rewrites_distinct_names() {
        let left = validate_branch_name("release/1.2.3").expect("dotted");
        let right = validate_branch_name("release/1.23").expect("dotted");
        assert_ne!(left, right);
        assert_eq!(left, "release/1.2.3");
        assert_eq!(right, "release/1.23");
    }

    #[test]
    fn validate_branch_name_rejects_traversal_and_component_shapes() {
        for name in [
            "../../../etc/passwd",
            "..",
            "a..b",
            "a//b",
            "/abs",
            ".hidden",
            "feat/.env",
            "feat/",
            "v1.0.",
            "feat/branch.lock",
        ] {
            assert!(
                validate_branch_name(name).is_err(),
                "'{name}' must be rejected"
            );
        }
        // sanity: the surrounding legitimate shapes stay valid
        validate_branch_name("v1.0.0").expect("plain dotted version is valid");
        validate_branch_name("release/1.2.3").expect("dotted component is valid");
    }

    /// Regression: valid dots in user-supplied names such as `release/1.2.3`
    /// are preserved; sanitization no longer silently rewrites them to
    /// `release/123`.
    #[test]
    fn branch_validation_preserves_dots_in_user_branch() {
        assert_eq!(
            validate_branch_name("release/1.2.3").expect("dotted name"),
            "release/1.2.3"
        );
        assert_eq!(
            validate_branch_name("v1.0.0").expect("dotted name"),
            "v1.0.0"
        );
    }

    /// Regression: names beginning with `-` are rejected explicitly instead
    /// of surviving validation and being passed to git as an option.
    #[test]
    fn branch_validation_rejects_leading_dashes() {
        let err = validate_branch_name("--force").expect_err("option-like name");
        assert!(
            err.to_string().contains("could be parsed as a git option"),
            "unexpected error: {err:#}"
        );
        let single = validate_branch_name("-n").expect_err("single dash");
        assert!(
            single
                .to_string()
                .contains("could be parsed as a git option"),
            "unexpected error: {single:#}"
        );
    }

    #[test]
    fn branch_delete_removes_dotted_branch_after_dashdash_separator() {
        let repo = init_repo("branch-dotted");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-dotted-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "release/1.2.3", &wt).expect("worktree add dotted");
        assert!(branch_exists(repo.path(), "release/1.2.3"));
        worktree_remove(repo.path(), &wt, false).expect("worktree remove dotted");
        branch_delete(repo.path(), "release/1.2.3", false).expect("branch delete dotted");
        assert!(!branch_exists(repo.path(), "release/1.2.3"));
    }

    #[test]
    fn ensure_worktree_attached_accepts_matching_worktree() {
        let repo = init_repo("ensure-ok");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-ensure-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-auth", &wt).expect("worktree add");
        let path = find_worktree_by_branch(repo.path(), "feat-auth")
            .expect("find")
            .expect("path");
        ensure_worktree_attached_to_branch(repo.path(), &path, "feat-auth")
            .expect("attached worktree should pass revalidation");
        worktree_remove(repo.path(), &wt, false).expect("cleanup");
        branch_delete(repo.path(), "feat-auth", false).expect("cleanup branch");
    }

    #[test]
    fn ensure_worktree_attached_rejects_detached_head() {
        let repo = init_repo("ensure-detached");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-detached-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-detached", &wt).expect("worktree add");
        let path = find_worktree_by_branch(repo.path(), "feat-detached")
            .expect("find")
            .expect("path");
        git(&wt, &["checkout", "--detach"]);

        let err = ensure_worktree_attached_to_branch(repo.path(), &path, "feat-detached")
            .expect_err("detached worktree must be refused");
        assert!(
            err.to_string().contains("no longer attached"),
            "unexpected error: {err:#}"
        );
        // Nothing is destroyed on refusal.
        assert!(wt.exists());
        assert!(branch_exists(repo.path(), "feat-detached"));
        worktree_remove(repo.path(), &wt, true).expect("cleanup");
        branch_delete(repo.path(), "feat-detached", true).expect("cleanup branch");
    }

    #[test]
    fn ensure_worktree_attached_rejects_switched_branch() {
        let repo = init_repo("ensure-switched");
        git(repo.path(), &["branch", "other"]);
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-switched-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-switch", &wt).expect("worktree add");
        let path = find_worktree_by_branch(repo.path(), "feat-switch")
            .expect("find")
            .expect("path");
        git(&wt, &["checkout", "other"]);

        let err = ensure_worktree_attached_to_branch(repo.path(), &path, "feat-switch")
            .expect_err("switched worktree must be refused");
        assert!(
            err.to_string().contains("no longer attached"),
            "unexpected error: {err:#}"
        );
        assert!(wt.exists());
        assert!(branch_exists(repo.path(), "feat-switch"));
        worktree_remove(repo.path(), &wt, true).expect("cleanup");
        branch_delete(repo.path(), "feat-switch", true).expect("cleanup branch");
    }

    #[test]
    fn list_and_find_survive_missing_worktree_directory() {
        let repo = init_repo("stale-list");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-stale-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-gone", &wt).expect("worktree add");
        fs::rename(&wt, repo.path().join("parked-gone")).expect("park checkout");

        let entries = list_worktrees(repo.path()).expect("list must not brick");
        assert_eq!(entries.len(), 1, "only the live main worktree remains");
        assert_eq!(entries[0].branch, "main");
        assert_eq!(
            find_worktree_by_branch(repo.path(), "feat-gone").expect("find"),
            None,
            "stale registration must not resolve"
        );

        let target = find_stale_worktree(repo.path(), "feat-gone")
            .expect("find stale registration")
            .expect("matching branch");
        let admin = repo.path().join(".git/worktrees").join(target.name());
        assert!(admin.is_dir(), "registration must exist before recovery");
        target
            .prune(repo.path())
            .expect("prune only named registration");
        assert!(
            !admin.exists(),
            "stale administrative metadata must be pruned"
        );
        branch_delete(repo.path(), "feat-gone", false).expect("cleanup branch");
    }

    /// Regression: a registered worktree whose directory is present but
    /// whose linked-worktree `.git` file points at a broken target must not
    /// brick listing or lookup for healthy worktrees. The malformed
    /// directory is not stale (it exists), so it must not be pruned, and its
    /// files and branch must remain untouched.
    #[test]
    fn list_and_find_survive_broken_gitfile_worktree() {
        let repo = init_repo("broken-gitfile");
        let healthy = repo.path().parent().unwrap().join(format!(
            "lucus-wt-healthy-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-healthy", &healthy).expect("worktree add healthy");
        let malformed = repo.path().parent().unwrap().join(format!(
            "lucus-wt-broken-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-broken", &malformed).expect("worktree add broken");
        fs::write(malformed.join("precious.txt"), "keep me").expect("file in malformed worktree");

        // Break only the gitfile target: the `.git` file points at a
        // nonexistent administrative directory while the worktree directory
        // itself stays present with its files.
        let dot_git = malformed.join(".git");
        let gitfile = fs::read_to_string(&dot_git).expect("gitfile should be readable");
        let target = gitfile
            .trim()
            .strip_prefix("gitdir: ")
            .expect("gitfile should carry a gitdir pointer");
        let abs_target = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            malformed.join(target)
        };
        assert!(
            abs_target.exists(),
            "gitdir target should exist before breakage"
        );
        fs::rename(&abs_target, abs_target.with_extension("broken")).expect("rename gitdir target");
        assert!(dot_git.exists(), "directory and gitfile remain present");
        assert!(
            Repository::open(&malformed).is_err(),
            "worktree is no longer openable"
        );

        let entries = list_worktrees(repo.path()).expect("list must not brick");
        assert!(
            entries.iter().any(|entry| entry.branch == "feat-healthy"),
            "healthy linked worktree must still be listed"
        );
        assert_eq!(
            find_worktree_by_branch(repo.path(), "feat-healthy").expect("find healthy"),
            Some(healthy.canonicalize().expect("canonicalize healthy"))
        );
        assert_eq!(
            find_worktree_by_branch(repo.path(), "feat-broken").expect("find broken"),
            None,
            "malformed registration must not resolve"
        );

        // The malformed directory and its files are preserved, not pruned.
        assert!(malformed.exists(), "malformed directory must remain");
        assert_eq!(
            fs::read_to_string(malformed.join("precious.txt")).expect("precious file"),
            "keep me"
        );
        assert!(
            find_stale_worktree(repo.path(), "feat-broken").is_err(),
            "recovery must refuse a present but malformed worktree"
        );
        assert!(abs_target.with_extension("broken").is_dir());
        assert!(malformed.exists(), "recovery must not remove the worktree");
        assert!(
            branch_exists(repo.path(), "feat-broken"),
            "branch must survive"
        );

        // Restore the gitdir target and clean up so the TestDir drop works.
        fs::rename(abs_target.with_extension("broken"), &abs_target)
            .expect("restore gitdir target");
        worktree_remove(repo.path(), &malformed, true).expect("cleanup malformed");
        branch_delete(repo.path(), "feat-broken", false).expect("cleanup broken branch");
        worktree_remove(repo.path(), &healthy, false).expect("cleanup healthy");
        branch_delete(repo.path(), "feat-healthy", false).expect("cleanup healthy branch");
    }

    #[test]
    fn find_stale_worktree_matches_only_the_missing_branch_registration() {
        let workspace = TestDir::new("stale-report");
        let root = workspace.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let wt = root.join("checkout");
        init_repo_at(&repo);
        worktree_add(&repo, "feat-report", &wt).expect("worktree add");
        assert!(find_stale_worktree(&repo, "feat-report").is_err());
        fs::rename(&wt, workspace.path().join("parked")).expect("park checkout");

        assert!(find_stale_worktree(&repo, "other").unwrap().is_none());
        let stale = find_stale_worktree(&repo, "feat-report").unwrap().unwrap();
        assert_eq!(stale.name(), "checkout");
        assert_eq!(stale.branch, "feat-report");
        assert_eq!(stale.path, wt);

        stale.prune(&repo).expect("prune only named registration");
        assert!(find_stale_worktree(&repo, "feat-report").unwrap().is_none());
        branch_delete(&repo, "feat-report", false).expect("cleanup branch");
    }

    #[test]
    fn prune_never_removes_live_worktree_or_branch() {
        let repo = init_repo("stale-live");
        let live = repo.path().parent().unwrap().join(format!(
            "lucus-wt-live-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let dead = repo.path().parent().unwrap().join(format!(
            "lucus-wt-dead-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-live", &live).expect("worktree add live");
        worktree_add(repo.path(), "feat-dead", &dead).expect("worktree add dead");
        fs::rename(&dead, repo.path().join("parked-dead")).expect("park checkout");

        find_stale_worktree(repo.path(), "feat-dead")
            .expect("find stale registration")
            .expect("matching branch")
            .prune(repo.path())
            .expect("prune only named registration");

        assert!(
            live.exists(),
            "live worktree directory must survive pruning"
        );
        assert!(
            branch_exists(repo.path(), "feat-live"),
            "live branch must survive"
        );
        assert!(!dead.exists());
        // feat-live is still registered and resolvable.
        assert!(
            find_worktree_by_branch(repo.path(), "feat-live")
                .expect("find")
                .is_some()
        );
        worktree_remove(repo.path(), &live, false).expect("cleanup");
        branch_delete(repo.path(), "feat-live", false).expect("cleanup branch");
        branch_delete(repo.path(), "feat-dead", false).expect("cleanup dead branch");
    }

    #[test]
    fn stale_prune_refuses_a_checkout_restored_after_lookup() {
        let workspace = TestDir::new("recovery-restored");
        let repo = workspace.path().join("repo");
        let checkout = workspace.path().join("checkout");
        let parked = workspace.path().join("parked");
        init_repo_at(&repo);
        git(&repo, &["worktree", "add", "-b", "topic", "../checkout"]);
        let readme = checkout.join("README.md");
        let original_readme = fs::read(&readme).unwrap();
        fs::rename(&checkout, &parked).unwrap();
        let target = find_stale_worktree(&repo, "topic").unwrap().unwrap();
        fs::rename(&parked, &checkout).unwrap();

        target.prune(&repo).expect_err("checkout is present again");
        assert_eq!(fs::read(&readme).unwrap(), original_readme);
        assert!(repo.join(".git/worktrees/checkout").is_dir());
        assert!(branch_exists(&repo, "topic"));
    }

    #[test]
    fn stale_prune_refuses_switched_or_detached_registration_head() {
        let workspace = TestDir::new("recovery-head");
        let repo = workspace.path().join("repo");
        let checkout = workspace.path().join("checkout");
        let parked = workspace.path().join("parked");
        init_repo_at(&repo);
        git(&repo, &["worktree", "add", "-b", "topic", "../checkout"]);
        let original_readme = fs::read(checkout.join("README.md")).unwrap();
        git(&repo, &["branch", "other"]);
        fs::rename(checkout, &parked).unwrap();
        let target = find_stale_worktree(&repo, "topic").unwrap().unwrap();
        let head = repo.join(".git/worktrees/checkout/HEAD");
        let detached = git(&repo, &["rev-parse", "HEAD"]).stdout;

        for new_head in [b"ref: refs/heads/other\n".as_slice(), &detached] {
            fs::write(&head, new_head).unwrap();
            let error = target.prune(&repo).expect_err("branch no longer matches");
            assert!(error.to_string().contains("changed"), "{error:#}");
            assert_eq!(fs::read(&head).unwrap(), new_head);
            assert!(branch_exists(&repo, "topic"));
            assert!(branch_exists(&repo, "other"));
            assert_eq!(fs::read(parked.join("README.md")).unwrap(), original_readme);
        }
    }

    #[test]
    fn recovery_refuses_dangling_checkout_and_ancestor_entries() {
        use std::os::unix::fs::symlink;

        let workspace = TestDir::new("recovery-dangling");
        let repo = workspace.path().join("repo");
        let parent = workspace.path().join("parent");
        let checkout = parent.join("checkout");
        let parked = workspace.path().join("parked");
        init_repo_at(&repo);
        fs::create_dir(&parent).unwrap();
        git(
            &repo,
            &["worktree", "add", "-b", "topic", "../parent/checkout"],
        );
        let original_readme = fs::read(checkout.join("README.md")).unwrap();
        let parked_readme = parked.join("README.md");
        fs::rename(&checkout, &parked).unwrap();
        let target = find_stale_worktree(&repo, "topic").unwrap().unwrap();

        symlink(workspace.path().join("absent"), &checkout).unwrap();
        target
            .prune(&repo)
            .expect_err("dangling checkout entry exists");
        assert_eq!(fs::read(&parked_readme).unwrap(), original_readme);
        fs::rename(&parent, workspace.path().join("parked-parent")).unwrap();
        symlink(workspace.path().join("absent"), &parent).unwrap();
        target
            .prune(&repo)
            .expect_err("dangling checkout ancestor exists");
        assert!(repo.join(".git/worktrees/checkout").is_dir());
        assert!(branch_exists(&repo, "topic"));
        assert_eq!(fs::read(&parked_readme).unwrap(), original_readme);
    }

    #[test]
    fn recovery_refuses_multiple_registrations_for_the_same_branch() {
        let workspace = TestDir::new("recovery-ambiguous");
        let repo = workspace.path().join("repo");
        init_repo_at(&repo);
        for (branch, path, parked) in [
            ("topic", "../first", "parked-first"),
            ("other", "../second", "parked-second"),
        ] {
            git(&repo, &["worktree", "add", "-b", branch, path]);
            fs::rename(repo.join(path), workspace.path().join(parked)).unwrap();
        }
        let admins = repo.join(".git/worktrees");
        fs::write(admins.join("second/HEAD"), b"ref: refs/heads/topic\n").unwrap();

        let error = find_stale_worktree(&repo, "topic").expect_err("ambiguous branch");
        assert!(
            error
                .to_string()
                .contains("multiple worktree registrations"),
            "{error:#}"
        );
        assert!(admins.join("first").is_dir());
        assert!(admins.join("second").is_dir());
        assert!(branch_exists(&repo, "topic"));
        assert!(branch_exists(&repo, "other"));
    }

    #[test]
    fn creation_planning_covers_all_live_checkout_roots() {
        use std::collections::BTreeSet;

        let workspace = TestDir::new("creation-roots");
        let primary = workspace.path().join("primary");
        let first = workspace.path().join("first");
        let second = workspace.path().join("second");
        init_repo_at(&primary);
        git(&primary, &["worktree", "add", "-b", "first", "../first"]);
        git(&primary, &["worktree", "add", "--detach", "../second"]);

        let expected: BTreeSet<_> = [&primary, &first, &second]
            .into_iter()
            .map(|root| root.canonicalize().expect("checkout root should exist"))
            .collect();
        for caller in [&primary, &first, &second] {
            let actual: BTreeSet<_> = creation_protected_roots(caller)
                .expect("creation planning should enumerate checkout roots")
                .into_iter()
                .collect();
            assert_eq!(
                actual,
                expected,
                "wrong protected checkout roots when planning from {}",
                caller.display()
            );
        }
    }

    #[test]
    fn resolve_worktree_path_renders_default_template_outside_repo() {
        let repo = init_repo("resolve-default");
        let path = resolve_worktree_path("../{repo}.{branch}", repo.path(), "feat-auth")
            .expect("default template should resolve");
        let repo_name = repo.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            path,
            repo.path()
                .parent()
                .unwrap()
                .join(format!("{repo_name}.feat-auth"))
        );
        assert!(!path.starts_with(repo.path()));
    }

    #[test]
    fn resolve_worktree_path_rejects_invalid_branch_names() {
        let repo = init_repo("resolve-invalid");
        let err = resolve_worktree_path("../{repo}.{branch}", repo.path(), "!!!")
            .expect_err("invalid branch should fail");
        assert!(
            err.to_string().contains("characters not allowed"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn resolve_worktree_path_accepts_absolute_template_outside_repo() {
        let repo = init_repo("resolve-abs");
        let outside = TestDir::new("abs-target-root");
        let template = format!("{}/{{branch}}", outside.path().display());
        let path = resolve_worktree_path(&template, repo.path(), "feat-auth")
            .expect("absolute outside path should resolve");
        assert_eq!(path, outside.path().join("feat-auth"));
    }

    /// Regression: a resolved path that is physically inside the source
    /// repository is rejected, including when the compared forms differ only
    /// through symlinked prefixes (macOS `/var` -> `/private/var`) because
    /// fixtures and checkouts live under symlinked temporary directories.
    #[test]
    fn in_repo_worktree_path_is_rejected_through_symlinked_temp_prefix() {
        let repo = init_repo("resolve-inside");
        let err = resolve_worktree_path(".worktrees/{branch}", repo.path(), "feat-auth")
            .expect_err("in-repo template must be rejected");
        assert!(
            err.to_string().contains("inside source repository"),
            "unexpected error: {err:#}"
        );
    }

    /// Regression: the guard compares physically resolved paths, so an
    /// in-repo template is rejected even when the repository is reached
    /// through a symlinked directory. Synthetic symlink — runs on Linux.
    #[test]
    fn in_repo_worktree_path_through_symlinked_repo_dir_is_rejected() {
        let workspace = TestDir::new("resolve-symlink-repo");
        let real_repo = workspace.path().join("repo-real");
        fs::create_dir_all(&real_repo).expect("real repo dir");
        init_repo_at(&real_repo);
        let alias = workspace.path().join("alias");
        std::os::unix::fs::symlink(&real_repo, &alias).expect("alias symlink");

        let err = resolve_worktree_path(".worktrees/{branch}", &alias, "feat-auth")
            .expect_err("in-repo template through symlink must be rejected");
        assert!(
            err.to_string().contains("inside source repository"),
            "unexpected error: {err:#}"
        );
    }

    /// The outside-repository default is unchanged: resolving through a
    /// symlinked repo directory with the default sibling template still
    /// yields an outside path.
    #[test]
    fn symlinked_repo_dir_default_template_still_resolves_outside() {
        let workspace = TestDir::new("resolve-symlink-outside");
        let real_repo = workspace.path().join("repo-real");
        fs::create_dir_all(&real_repo).expect("real repo dir");
        init_repo_at(&real_repo);
        let alias = workspace.path().join("alias");
        std::os::unix::fs::symlink(&real_repo, &alias).expect("alias symlink");

        let path = resolve_worktree_path("../{repo}.{branch}", &alias, "feat-auth")
            .expect("default template through symlink should resolve outside");
        assert!(
            path.starts_with(workspace.path()),
            "expected sibling of the real repo, got {}",
            path.display()
        );
        assert!(!path.starts_with(&real_repo));
    }

    #[test]
    fn list_worktrees_includes_main_checkout() {
        let repo = init_repo("list-main");
        let entries = list_worktrees(repo.path()).expect("list should succeed");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].branch, "main");
        assert_eq!(
            entries[0].path,
            repo.path().canonicalize().expect("canonicalize repo")
        );
    }

    #[test]
    fn current_branch_reads_head() {
        let repo = init_repo("current");
        assert_eq!(current_branch(repo.path()).expect("branch"), "main");
    }

    #[test]
    fn find_worktree_by_branch_none_for_unknown() {
        let repo = init_repo("find-none");
        assert_eq!(
            find_worktree_by_branch(repo.path(), "no-such").expect("find"),
            None
        );
    }

    #[test]
    fn worktree_add_and_stats_and_remove() {
        let repo = init_repo("wt-lifecycle");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-auth", &wt).expect("worktree add");
        let found = find_worktree_by_branch(repo.path(), "feat-auth")
            .expect("find")
            .expect("path");
        assert_eq!(found, wt.canonicalize().expect("canonicalize worktree"));

        let clean = worktree_stats(&wt).expect("stats");
        assert_eq!(clean.uncommitted, 0);

        fs::write(wt.join("dirty.txt"), "x").expect("dirty file");
        let dirty = worktree_stats(&wt).expect("dirty stats");
        assert_eq!(dirty.uncommitted, 1);

        worktree_remove(repo.path(), &wt, true).expect("force remove dirty worktree");
        branch_delete(repo.path(), "feat-auth", false).expect("delete branch");
        assert!(!wt.exists());
        assert!(!branch_exists(repo.path(), "feat-auth"));
    }

    #[test]
    fn worktree_remove_without_force_fails_on_dirty_tree() {
        let repo = init_repo("wt-dirty");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-dirty-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-dirty", &wt).expect("worktree add");
        fs::write(wt.join("dirty.txt"), "x").expect("dirty file");
        let err = worktree_remove(repo.path(), &wt, false).expect_err("dirty remove should fail");
        assert!(
            err.to_string().contains("git worktree remove failed"),
            "unexpected error: {err:#}"
        );
        assert!(wt.exists());
        worktree_remove(repo.path(), &wt, true).expect("cleanup");
        branch_delete(repo.path(), "feat-dirty", false).expect("cleanup branch");
    }

    #[test]
    fn previous_branch_fails_without_checkout_history() {
        let repo = init_repo("prev-none");
        let err = previous_branch(repo.path()).expect_err("no previous branch");
        assert!(
            err.to_string()
                .contains("unable to resolve previous branch"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn worktree_add_fails_when_branch_already_exists() {
        let repo = init_repo("wt-dup");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-dup-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-dup", &wt).expect("first add");
        let wt2 = repo.path().parent().unwrap().join(format!(
            "lucus-wt-dup2-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let err = worktree_add(repo.path(), "feat-dup", &wt2).expect_err("duplicate branch");
        assert!(
            err.to_string().contains("git worktree add failed"),
            "unexpected error: {err:#}"
        );
        worktree_remove(repo.path(), &wt, false).expect("cleanup");
        branch_delete(repo.path(), "feat-dup", false).expect("cleanup branch");
    }

    /// Ordinary branch deletion uses `git branch -d` and refuses unique
    /// commits that are not merged; only `--force` uses `git branch -D`.
    #[test]
    fn branch_delete_without_force_refuses_unmerged_branch() {
        let repo = init_repo("force-delete");
        git(repo.path(), &["checkout", "-b", "unique"]);
        fs::write(repo.path().join("unique.txt"), "only-on-unique").expect("write unique");
        git(repo.path(), &["add", "unique.txt"]);
        git(repo.path(), &["commit", "-m", "unique commit"]);
        let sha = String::from_utf8_lossy(&git(repo.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_owned();
        git(repo.path(), &["checkout", "main"]);

        let err = branch_delete(repo.path(), "unique", false)
            .expect_err("unmerged branch delete should fail");
        assert!(
            err.to_string().contains("git branch -d failed"),
            "unexpected error: {err:#}"
        );
        assert!(branch_exists(repo.path(), "unique"));

        let mut cat_cmd = Command::new("git");
        cat_cmd
            .args(["-C"])
            .arg(repo.path())
            .args(["cat-file", "-t", &sha]);
        isolate_git(&mut cat_cmd);
        let cat = cat_cmd.output().expect("cat-file");
        assert!(
            cat.status.success(),
            "unique commit object should still exist until gc"
        );

        branch_delete(repo.path(), "unique", true).expect("force delete unmerged branch");
        assert!(!branch_exists(repo.path(), "unique"));
    }
    #[test]
    fn pristine_creation_is_rollback_eligible_and_rolls_back_without_force() {
        let repo = init_repo("rollback-clean");
        let base_sha = rev_parse(repo.path(), "HEAD").expect("base sha");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-rollback-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-rollback", &wt).expect("worktree add");
        let wt = wt.canonicalize().expect("canonical worktree path");

        assert!(
            creation_is_rollback_eligible(repo.path(), &wt, "feat-rollback", &base_sha, &[])
                .expect("eligibility")
        );

        rollback_clean_creation(repo.path(), &wt, "feat-rollback", &base_sha, &[])
            .expect("rollback");
        assert!(!wt.exists(), "worktree must be rolled back");
        assert!(
            !branch_exists(repo.path(), "feat-rollback"),
            "branch must be rolled back"
        );
    }

    #[test]
    fn rollback_eligibility_survives_identical_copies_but_not_divergence() {
        let repo = init_repo("rollback-copies");
        let base_sha = rev_parse(repo.path(), "HEAD").expect("base sha");
        fs::write(repo.path().join(".env"), "SECRET=1").expect("source .env");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-copies-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-copies", &wt).expect("worktree add");
        let wt = wt.canonicalize().expect("canonical worktree path");
        let copied = vec![CopiedFile {
            source: repo.path().join(".env"),
            destination: wt.join(".env"),
        }];

        // Identical copy in the worktree stays eligible.
        fs::write(wt.join(".env"), "SECRET=1").expect("identical copy");
        assert!(
            creation_is_rollback_eligible(repo.path(), &wt, "feat-copies", &base_sha, &copied)
                .expect("eligibility")
        );

        // A modified copy (a hook may have rewritten it) is unique state.
        fs::write(wt.join(".env"), "SECRET=2").expect("diverged copy");
        assert!(
            !creation_is_rollback_eligible(repo.path(), &wt, "feat-copies", &base_sha, &copied)
                .expect("eligibility")
        );

        // Rollback of the identical case removes the copy without force.
        fs::write(wt.join(".env"), "SECRET=1").expect("restore identical copy");
        rollback_clean_creation(repo.path(), &wt, "feat-copies", &base_sha, &copied)
            .expect("rollback");
        assert!(!wt.exists());
        assert!(!branch_exists(repo.path(), "feat-copies"));
    }

    #[test]
    fn rollback_eligibility_refuses_advanced_branch_and_extra_files() {
        let repo = init_repo("rollback-unique");
        let base_sha = rev_parse(repo.path(), "HEAD").expect("base sha");
        let wt = repo.path().parent().unwrap().join(format!(
            "lucus-wt-unique-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        worktree_add(repo.path(), "feat-unique-state", &wt).expect("worktree add");
        let wt = wt.canonicalize().expect("canonical worktree path");

        // A hook that committed advanced the branch: unique state.
        git(&wt, &["commit", "--allow-empty", "-m", "hook work"]);
        assert!(
            !creation_is_rollback_eligible(repo.path(), &wt, "feat-unique-state", &base_sha, &[])
                .expect("eligibility")
        );
        git(&wt, &["reset", "--hard", "HEAD~1"]);

        // A hook that left an untracked file: unique state.
        fs::write(wt.join("leftover.txt"), "x").expect("leftover file");
        assert!(
            !creation_is_rollback_eligible(repo.path(), &wt, "feat-unique-state", &base_sha, &[])
                .expect("eligibility")
        );
        fs::remove_file(wt.join("leftover.txt")).expect("remove leftover");

        worktree_remove(repo.path(), &wt, true).expect("cleanup");
        branch_delete(repo.path(), "feat-unique-state", true).expect("cleanup branch");
    }
}
