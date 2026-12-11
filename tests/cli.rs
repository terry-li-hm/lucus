use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let mut root = std::env::temp_dir();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        root.push(format!(
            "lucus-cli-{label}-{}-{stamp}-{n}",
            std::process::id()
        ));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("fixture dirs");
        write_gitconfig(&root);
        git_init(&repo, &root);
        Self { root, repo }
    }

    fn lucus(&self, args: &[&str]) -> Output {
        self.lucus_in(&self.repo, args)
    }

    fn lucus_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.lucus_command(cwd, args)
            .output()
            .expect("lucus should run")
    }

    fn lucus_command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lucus"));
        cmd.current_dir(cwd).args(args);
        apply_isolation(&mut cmd, &self.root);
        cmd
    }

    fn write_config(&self, body: &str) {
        let xdg = self.root.join(".config").join("lucus");
        let macos = self
            .root
            .join("Library")
            .join("Application Support")
            .join("lucus");
        fs::create_dir_all(&xdg).expect("linux config dir");
        fs::create_dir_all(&macos).expect("macos config dir");
        fs::write(xdg.join("config.toml"), body).expect("write linux config");
        fs::write(macos.join("config.toml"), body).expect("write macos config");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn apply_isolation(cmd: &mut Command, home: &Path) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("GIT_AUTHOR_NAME", "Lucus Test")
        .env("GIT_AUTHOR_EMAIL", "lucus-test@example.com")
        .env("GIT_COMMITTER_NAME", "Lucus Test")
        .env("GIT_COMMITTER_EMAIL", "lucus-test@example.com");
}

fn write_gitconfig(home: &Path) {
    fs::write(
        home.join(".gitconfig"),
        "[user]\n    name = Lucus Test\n    email = lucus-test@example.com\n[commit]\n    gpgsign = false\n[init]\n    defaultBranch = main\n",
    )
    .expect("write gitconfig");
}

fn git(dir: &Path, home: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(["-C"]).arg(dir).args(args);
    apply_isolation(&mut cmd, home);
    let output = cmd.output().expect("git should run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_init(repo: &Path, home: &Path) {
    let mut cmd = Command::new("git");
    cmd.args(["init", "-b", "main"]).arg(repo);
    apply_isolation(&mut cmd, home);
    let output = cmd.output().expect("git init should run");
    assert!(
        output.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(repo, home, &["config", "user.name", "Lucus Test"]);
    git(
        repo,
        home,
        &["config", "user.email", "lucus-test@example.com"],
    );
    git(repo, home, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    git(repo, home, &["add", "README.md"]);
    git(repo, home, &["commit", "-m", "init"]);
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn assert_failure(output: &Output) -> i32 {
    assert!(
        !output.status.success(),
        "expected failure, got success\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    output.status.code().expect("exit code")
}

fn branch_exists(fx: &Fixture, branch: &str) -> bool {
    Command::new("git")
        .args(["-C"])
        .arg(&fx.repo)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .status()
        .expect("git show-ref")
        .success()
}

// Capture refs, the actual index bytes, registrations and worktree contents
// (including untracked files) without letting the observer refresh the index.
fn snapshot(fx: &Fixture) -> Vec<Vec<u8>> {
    let tracked = fx.repo.join("README.md");
    vec![
        git(&fx.repo, &fx.root, &["show-ref", "--head"]).stdout,
        fs::read(fx.repo.join(".git/index")).unwrap(),
        git(&fx.repo, &fx.root, &["worktree", "list", "--porcelain"]).stdout,
        git(
            &fx.repo,
            &fx.root,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=all",
            ],
        )
        .stdout,
        fs::read(tracked).unwrap(),
    ]
}

fn assert_overrides_refused(
    local: &Fixture,
    foreign: &Fixture,
    args: &[&str],
    vars: &[(&str, &Path)],
) {
    let before = [snapshot(local), snapshot(foreign)];
    for &(key, value) in vars {
        let out = local
            .lucus_command(&local.repo, args)
            .env(key, value)
            .output()
            .unwrap();
        assert_failure(&out);
        assert!(stderr(&out).contains(key), "{}", stderr(&out));
        assert!(out.stdout.is_empty(), "{}", stdout(&out));
        assert_eq!(
            [snapshot(local), snapshot(foreign)],
            before,
            "state changed under {key}"
        );
    }
}

#[test]
fn git_context_override_refuses_branch_only_force_without_ref_changes() {
    let local = Fixture::new("force-local");
    let foreign = Fixture::new("force-foreign");
    for fx in [&local, &foreign] {
        git(&fx.repo, &fx.root, &["branch", "fixture-topic"]);
    }
    let admin = foreign.repo.join(".git");
    assert_overrides_refused(
        &local,
        &foreign,
        &["remove", "--force", "fixture-topic"],
        &[
            ("GIT_DIR", &admin),
            ("GIT_COMMON_DIR", &admin),
            ("GIT_WORK_TREE", &foreign.repo),
            ("GIT_CONFIG_PARAMETERS", Path::new("'core.bare=true'")),
        ],
    );
}

#[test]
fn git_context_override_refuses_new_without_creating_worktree() {
    let local = Fixture::new("new-local");
    let foreign = Fixture::new("new-foreign");
    let objects = foreign.repo.join(".git/objects");
    assert_overrides_refused(
        &local,
        &foreign,
        &["new", "fixture-new"],
        &[
            ("GIT_OBJECT_DIRECTORY", &objects),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects),
            ("GIT_INDEX_FILE", &foreign.repo.join(".git/index")),
            ("GIT_CONFIG_COUNT", Path::new("0")),
        ],
    );
    for fx in [&local, &foreign] {
        assert!(!fx.root.join("repo.fixture-new").exists());
    }
}

#[test]
fn git_context_override_does_not_report_foreign_status() {
    let local = Fixture::new("list-local");
    let foreign = Fixture::new("list-foreign");
    fs::write(foreign.repo.join("README.md"), "foreign change").unwrap();
    assert_overrides_refused(
        &local,
        &foreign,
        &["list"],
        &[
            ("GIT_WORK_TREE", &foreign.repo),
            ("GIT_CONFIG_GLOBAL", &foreign.root.join(".gitconfig")),
            ("GIT_CONFIG_SYSTEM", &foreign.root.join(".gitconfig")),
        ],
    );
}

#[test]
fn remove_rechecks_discovered_origin_after_pre_remove_hook() {
    let local = Fixture::new("origin-local");
    let foreign = Fixture::new("origin-foreign");
    let created = local.lucus(&["new", "fixture-target"]);
    assert_success(&created);
    let target = PathBuf::from(stdout(&created).trim());
    // Point the invoking checkout at another valid repository after lookup.
    // Agreement between the two Git implementations *now* is not enough.
    fs::write(
        local.root.join("redirect"),
        format!("gitdir: {}\n", foreign.repo.join(".git").display()),
    )
    .unwrap();
    local.write_config(r#"[hooks]
pre_remove = ['mv "$LUCUS_REPO/.git" "$LUCUS_REPO/../saved" && cp "$LUCUS_REPO/../redirect" "$LUCUS_REPO/.git"']
"#);
    let foreign_before = snapshot(&foreign);
    let out = local.lucus(&["remove", "--force", "fixture-target"]);
    assert_failure(&out);
    assert!(stderr(&out).contains("context"), "{}", stderr(&out));
    assert_eq!(snapshot(&foreign), foreign_before);
    fs::remove_file(local.repo.join(".git")).unwrap();
    fs::rename(local.root.join("saved"), local.repo.join(".git")).unwrap();
    assert!(target.join("README.md").is_file());
    assert!(branch_exists(&local, "fixture-target"));
}

#[test]
fn remove_preserves_same_branch_replacement_registration() {
    let fx = Fixture::new("remove-replacement");
    let created = fx.lucus(&["new", "fixture-target"]);
    assert_success(&created);
    let path = PathBuf::from(stdout(&created).trim());
    let original = fs::read(path.join(".git")).unwrap();
    fx.write_config(
        r#"[hooks]
pre_remove = [
    'git -C "$LUCUS_WORKTREE_PATH" checkout --detach',
    'git -C "$LUCUS_REPO" worktree move "$LUCUS_WORKTREE_PATH" "$HOME/original"',
    'git -C "$LUCUS_REPO" worktree add "$LUCUS_WORKTREE_PATH" "$LUCUS_BRANCH"',
    'echo replacement > "$LUCUS_WORKTREE_PATH/unique"',
]
"#,
    );
    let out = fx.lucus(&["remove", "--force", "fixture-target"]);
    assert_failure(&out);
    assert!(stderr(&out).contains("registration"), "{}", stderr(&out));
    assert_ne!(fs::read(path.join(".git")).unwrap(), original);
    assert_eq!(
        fs::read_to_string(path.join("unique")).unwrap(),
        "replacement\n"
    );
    assert_eq!(
        stdout(&git(&path, &fx.root, &["symbolic-ref", "--short", "HEAD"])).trim(),
        "fixture-target"
    );
    assert!(branch_exists(&fx, "fixture-target"));
}

// Install only after creating fixture siblings, so the post-checkout action
// runs during the `worktree add` under test. The test HOME is the fixture root.
fn configure_creation_probe(fx: &Fixture, hook: &str) {
    use std::os::unix::fs::PermissionsExt;
    fx.write_config(
        r#"[files]
copy = ["fixture.txt"]
[hooks]
post_create = ['touch "$HOME/lucus-hook-ran"']
"#,
    );
    let path = fx.repo.join(".git/hooks/post-checkout");
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{hook}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn assert_creation_stopped(fx: &Fixture, out: &Output, destinations: &[&Path]) {
    assert_failure(out);
    assert!(out.stdout.is_empty());
    for dir in destinations {
        assert!(
            dir.join("README.md").is_file(),
            "missing checkout at {}",
            dir.display()
        );
        assert!(
            !dir.join("fixture.txt").exists(),
            "unexpected copy into {}",
            dir.display()
        );
    }
    assert!(!fx.root.join("lucus-hook-ran").exists());
}

#[test]
fn new_refuses_destination_redirected_to_sibling_by_post_checkout() {
    let fx = Fixture::new("new-redirect");
    let sibling = fx.root.join("sibling");
    git(
        &fx.repo,
        &fx.root,
        &["worktree", "add", "-b", "fixture-sibling", "../sibling"],
    );
    fs::write(fx.repo.join("fixture.txt"), "source").unwrap();
    configure_creation_probe(
        &fx,
        r#"mv "$HOME/repo.fixture-new" "$HOME/moved"
ln -s "$HOME/sibling" "$HOME/repo.fixture-new""#,
    );
    let out = fx.lucus(&["new", "fixture-new"]);
    assert_eq!(
        fx.root.join("repo.fixture-new").canonicalize().unwrap(),
        sibling.canonicalize().unwrap()
    );
    assert_creation_stopped(&fx, &out, &[&sibling, &fx.root.join("moved")]);
    assert!(
        stderr(&out).contains("destination changed"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn new_refuses_same_root_same_branch_replacement_during_post_checkout() {
    let fx = Fixture::new("new-registration-swap");
    fs::write(fx.repo.join("fixture.txt"), "source").unwrap();
    configure_creation_probe(
        &fx,
        r#"test ! -e "$HOME/started" || exit 0
 touch "$HOME/started"
 unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
 target="$HOME/repo.fixture-new"
 git -C "$target" checkout --detach
 git -C "$HOME/repo" worktree move "$target" "$HOME/moved"
 git -C "$HOME/repo" worktree add "$target" fixture-new"#,
    );
    let out = fx.lucus(&["new", "fixture-new"]);
    let target = fx.root.join("repo.fixture-new");
    let moved = fx.root.join("moved");
    assert_ne!(
        fs::read(target.join(".git")).unwrap(),
        fs::read(moved.join(".git")).unwrap()
    );
    assert_eq!(
        stdout(&git(
            &target,
            &fx.root,
            &["symbolic-ref", "--short", "HEAD"]
        ))
        .trim(),
        "fixture-new"
    );
    assert_creation_stopped(&fx, &out, &[&moved, &target]);
    assert!(stderr(&out).contains("registration"), "{}", stderr(&out));
}

#[test]
fn new_accepts_numbered_registration_for_shared_basename() {
    let fx = Fixture::new("new-admin-collision");
    fx.write_config("[worktree]\npath_template = '../{branch}/shared name'\n");
    for branch in ["fixture-first", "fixture-second"] {
        let out = fx.lucus(&["new", branch]);
        assert_success(&out);
        assert_eq!(
            Path::new(stdout(&out).trim()),
            fx.root
                .join(branch)
                .join("shared name")
                .canonicalize()
                .unwrap()
        );
    }
}

#[test]
fn new_refuses_linked_origin_replaced_during_post_checkout() {
    let fx = Fixture::new("new-source-swap");
    for dir in ["origin", "replacement"] {
        git(
            &fx.repo,
            &fx.root,
            &["worktree", "add", "-b", dir, &format!("../{dir}")],
        );
        fs::write(fx.root.join(dir).join("fixture.txt"), dir).unwrap();
    }
    configure_creation_probe(
        &fx,
        r#"unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
 git -C "$HOME/repo" worktree move "$HOME/origin" "$HOME/moved-origin"
 git -C "$HOME/repo" worktree move "$HOME/replacement" "$HOME/origin""#,
    );
    let origin = fx.root.join("origin");
    let out = fx.lucus_in(&origin, &["new", "fixture-new"]);
    assert_eq!(
        fs::read_to_string(origin.join("fixture.txt")).unwrap(),
        "replacement"
    );
    assert_creation_stopped(&fx, &out, &[&fx.root.join("origin.fixture-new")]);
    assert!(stderr(&out).contains("context changed"), "{}", stderr(&out));
}

#[test]
fn new_refuses_branch_changed_during_post_checkout() {
    let fx = Fixture::new("new-branch-change");
    git(&fx.repo, &fx.root, &["branch", "fixture-other"]);
    fs::write(fx.repo.join("fixture.txt"), "source").unwrap();
    configure_creation_probe(&fx, "git symbolic-ref HEAD refs/heads/fixture-other");
    let out = fx.lucus(&["new", "fixture-new"]);
    let target = fx.root.join("repo.fixture-new");
    assert_creation_stopped(&fx, &out, &[&target]);
    assert!(
        stderr(&out).contains("requested branch"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        stdout(&git(
            &target,
            &fx.root,
            &["symbolic-ref", "--short", "HEAD"]
        ))
        .trim(),
        "fixture-other"
    );
}

#[test]
fn clean_linked_invocation_uses_its_own_checkout() {
    let fx = Fixture::new("linked");
    let created = fx.lucus(&["new", "fixture-linked"]);
    assert_success(&created);
    let linked = PathBuf::from(stdout(&created).trim());
    let nested = linked.join("subdir");
    fs::create_dir(&nested).unwrap();
    let out = fx.lucus_in(&nested, &["query", "@"]);
    assert_success(&out);
    assert_eq!(
        Path::new(stdout(&out).trim()),
        linked.canonicalize().unwrap()
    );
    git(&fx.repo, &fx.root, &["branch", "fixture-unattached"]);
    assert_success(&fx.lucus_in(&nested, &["remove", "--force", "fixture-unattached"]));
    assert!(!branch_exists(&fx, "fixture-unattached"));
}

#[test]
fn help_and_version_succeed() {
    let fx = Fixture::new("help");
    let help = fx.lucus(&["--help"]);
    assert_success(&help);
    assert!(stdout(&help).contains("Git worktree manager"));
    assert!(stdout(&help).contains("GIT_DIR"));
    let version = fx.lucus(&["--version"]);
    assert_success(&version);
    assert!(stdout(&version).contains("lucus"));
}

#[test]
fn missing_subcommand_fails() {
    let fx = Fixture::new("no-cmd");
    let code = assert_failure(&fx.lucus(&[]));
    assert_ne!(code, 0);
}

#[test]
fn list_emits_ndjson_for_main_when_stdout_is_piped() {
    let fx = Fixture::new("list");
    let output = fx.lucus(&["list"]);
    assert_success(&output);
    let listed = stdout(&output);
    let line = listed.lines().next().expect("one line");
    assert!(line.contains("\"branch\":\"main\""));
    assert!(line.contains("\"ahead\":0"));
    assert!(line.contains("\"uncommitted\":0"));
}

#[test]
fn list_json_flag_is_ndjson() {
    let fx = Fixture::new("list-json");
    let output = fx.lucus(&["--json", "list"]);
    assert_success(&output);
    assert!(stdout(&output).contains("\"branch\":\"main\""));
}

fn add_navigation_checkout(fx: &Fixture, repo: &Path) -> PathBuf {
    git(
        repo,
        &fx.root,
        &[
            "worktree",
            "add",
            "-b",
            "fixture-linked",
            "../linked checkout",
        ],
    );
    fx.root.join("linked checkout").canonicalize().unwrap()
}

fn clean_navigation_row(branch: &str, path: &Path) -> String {
    let path = path
        .to_str()
        .unwrap()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "{{\"branch\":\"{branch}\",\"path\":\"{path}\",\"ahead\":0,\"behind\":0,\"uncommitted\":0}}\n"
    )
}

#[test]
fn primary_from_linked_list_has_both_checkouts_once_from_either_side() {
    let fx = Fixture::new("primary-list");
    let linked = add_navigation_checkout(&fx, &fx.repo);
    let primary = fx.repo.canonicalize().unwrap();
    let expected =
        clean_navigation_row("fixture-linked", &linked) + &clean_navigation_row("main", &primary);

    for caller in [&primary, &linked] {
        let output = fx.lucus_in(caller, &["--json", "list"]);
        assert_success(&output);
        assert_eq!(
            stdout(&output),
            expected,
            "listing from {}",
            caller.display()
        );
    }
}

#[test]
fn primary_from_linked_query_finds_main_and_default_but_current_stays_local() {
    let fx = Fixture::new("primary-query");
    let linked = add_navigation_checkout(&fx, &fx.repo);
    let primary = fx.repo.canonicalize().unwrap();

    for caller in [&primary, &linked] {
        for (reference, expected) in [("@", caller), ("main", &primary), ("^", &primary)] {
            let output = fx.lucus_in(caller, &["query", reference]);
            assert_success(&output);
            assert_eq!(stdout(&output), format!("{}\n", expected.display()));
        }
    }
}

#[test]
fn primary_from_linked_query_and_switch_find_the_configured_non_main_primary() {
    let fx = Fixture::new("primary-configured");
    git(&fx.repo, &fx.root, &["checkout", "-b", "release/stable"]);
    fx.write_config("[worktree]\ndefault_branch = 'release/stable'\n");
    let linked = add_navigation_checkout(&fx, &fx.repo);
    let primary = fx.repo.canonicalize().unwrap();

    for args in [["query", "release/stable"], ["query", "^"], ["switch", "^"]] {
        let output = fx.lucus_in(&linked, &args);
        assert_success(&output);
        assert_eq!(stdout(&output), format!("{}\n", primary.display()));
    }
    let unattached = fx.lucus_in(&linked, &["query", "main"]);
    assert_eq!(assert_failure(&unattached), 1);
    assert!(stderr(&unattached).contains("no worktree found for branch main"));
}

#[test]
fn primary_from_linked_bare_repository_has_no_primary_working_checkout() {
    let fx = Fixture::new("primary-bare");
    // Use the fixture's existing history, but leave only the bare repository
    // and its linked registration in Git's inventory.
    git(&fx.repo, &fx.root, &["config", "core.bare", "true"]);
    let bare = fx.root.join("bare.git");
    fs::rename(fx.repo.join(".git"), &bare).unwrap();
    let linked = add_navigation_checkout(&fx, &bare);

    let output = fx.lucus_in(&linked, &["--json", "list"]);
    assert_success(&output);
    assert_eq!(
        stdout(&output),
        clean_navigation_row("fixture-linked", &linked)
    );

    let current = fx.lucus_in(&linked, &["query", "@"]);
    assert_success(&current);
    assert_eq!(stdout(&current), format!("{}\n", linked.display()));
    for reference in ["main", "^"] {
        let output = fx.lucus_in(&linked, &["query", reference]);
        assert_eq!(assert_failure(&output), 1);
        assert!(stderr(&output).contains("no worktree found for branch main"));
    }
}

#[test]
fn list_fails_outside_a_git_repository() {
    let fx = Fixture::new("list-nogit");
    let empty = fx.root.join("empty");
    fs::create_dir_all(&empty).expect("empty dir");
    let output = fx.lucus_in(&empty, &["list"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("not inside a git repository"));
}

#[test]
fn new_creates_worktree_and_query_prints_path() {
    let fx = Fixture::new("new");
    fs::write(fx.repo.join(".env"), "FAKECREDENTIAL=1").expect("write env");
    let created = fx.lucus(&["new", "feat-auth"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    assert!(Path::new(&path).is_dir());
    assert!(Path::new(&path).join("README.md").exists());
    // No [files] copy allowlist: credentials must stay in the source checkout.
    assert!(
        !Path::new(&path).join(".env").exists(),
        "root .env must not be copied without an explicit files.copy entry"
    );
    assert!(
        !fx.repo.join(".gitignore").exists(),
        "outside worktrees should not touch gitignore"
    );

    let queried = fx.lucus(&["query", "feat-auth"]);
    assert_success(&queried);
    assert_eq!(
        Path::new(stdout(&queried).trim())
            .canonicalize()
            .expect("canonicalize query path"),
        Path::new(&path)
            .canonicalize()
            .expect("canonicalize new path")
    );

    let switched = fx.lucus(&["switch", "feat-auth"]);
    assert_success(&switched);
    assert_eq!(
        Path::new(stdout(&switched).trim())
            .canonicalize()
            .expect("canonicalize switch path"),
        Path::new(&path)
            .canonicalize()
            .expect("canonicalize new path")
    );
}

/// Regression: plain `lucus new` with no `[files]` configuration copies no
/// environment files into the new worktree — not even a root `.env`.
#[test]
fn new_without_copy_config_does_not_copy_env_files() {
    let fx = Fixture::new("new-no-copy");
    fs::write(fx.repo.join(".env"), "FAKECREDENTIAL=1").expect("write .env");
    fs::write(fx.repo.join(".env.local"), "FAKECREDENTIAL=2").expect("write .env.local");
    fs::write(fx.repo.join(".envrc"), "FAKECREDENTIAL=3").expect("write .envrc");

    let created = fx.lucus(&["new", "feat-no-copy"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();

    assert!(
        !Path::new(&path).join(".env").exists(),
        ".env must not be copied"
    );
    assert!(
        !Path::new(&path).join(".env.local").exists(),
        ".env.local must not be copied"
    );
    assert!(
        !Path::new(&path).join(".envrc").exists(),
        ".envrc must not be copied"
    );
}

/// The explicit allowlist copies exactly the configured files and nothing else.
#[test]
fn new_copies_only_explicitly_configured_env_files() {
    let fx = Fixture::new("new-copy-allowlist");
    fs::write(fx.repo.join(".env"), "FAKECREDENTIAL=1").expect("write .env");
    fs::write(fx.repo.join(".envrc"), "FAKECREDENTIAL=2").expect("write .envrc");
    fx.write_config("[files]\ncopy = [\".env\"]\n");

    let created = fx.lucus(&["new", "feat-copy-allowlist"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();

    assert_eq!(
        fs::read_to_string(Path::new(&path).join(".env")).expect("listed .env should be copied"),
        "FAKECREDENTIAL=1"
    );
    assert!(
        !Path::new(&path).join(".envrc").exists(),
        "unlisted files must not be copied"
    );
}

#[test]
fn new_duplicate_branch_fails() {
    let fx = Fixture::new("new-dup");
    assert_success(&fx.lucus(&["new", "feat-dup"]));
    let output = fx.lucus(&["new", "feat-dup"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("worktree already exists"));
}

/// Regression: names made only of invalid characters are rejected up front
/// with an explicit error instead of silently "sanitizing to empty".
#[test]
fn new_rejects_branch_name_with_invalid_characters() {
    let fx = Fixture::new("new-invalid");
    let output = fx.lucus(&["new", "!!!"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("characters not allowed"),
        "unexpected stderr: {}",
        stderr(&output)
    );
}

#[test]
fn new_rejects_unicode_branch_name() {
    let fx = Fixture::new("new-unicode");
    let output = fx.lucus(&["new", "feat/你好"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("characters not allowed"),
        "unexpected stderr: {}",
        stderr(&output)
    );
}

/// Regression: `release/1.2.3` used to collapse to `release/123`; valid
/// dotted names are now created unchanged.
#[test]
fn new_preserves_dotted_branch_names() {
    let fx = Fixture::new("new-dotted");
    let created = fx.lucus(&["new", "release/1.2.3"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    assert!(Path::new(&path).is_dir());
    assert!(branch_exists(&fx, "release/1.2.3"));
    // The collapsed variant must not exist as a side effect.
    assert!(!branch_exists(&fx, "release/123"));

    let queried = fx.lucus(&["query", "release/1.2.3"]);
    assert_success(&queried);

    let removed = fx.lucus(&["remove", "release/1.2.3"]);
    assert_success(&removed);
    assert!(!branch_exists(&fx, "release/1.2.3"));
}

/// Regression: option-like branch names starting with `-` are rejected by
/// lucus itself (passed via `--` so clap does not intercept them first).
#[test]
fn new_rejects_leading_dash_branch_name() {
    let fx = Fixture::new("new-dash");
    let output = fx.lucus(&["new", "--", "--force"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("could be parsed as a git option"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(
        stdout(&output).trim().is_empty(),
        "nothing should be created for a rejected branch"
    );
}

#[test]
fn query_at_prints_current_worktree() {
    let fx = Fixture::new("query-at");
    let output = fx.lucus(&["query", "@"]);
    assert_success(&output);
    let printed = stdout(&output);
    let canonical = fx.repo.canonicalize().expect("canonicalize repo");
    assert_eq!(Path::new(printed.trim()), canonical.as_path());
}

#[test]
fn query_caret_uses_configured_default_branch() {
    let fx = Fixture::new("query-caret");
    let output = fx.lucus(&["query", "^"]);
    assert_success(&output);
    let canonical = fx.repo.canonicalize().expect("canonicalize repo");
    assert_eq!(stdout(&output).trim(), canonical.to_string_lossy());
}

#[test]
fn query_missing_branch_fails() {
    let fx = Fixture::new("query-missing");
    let output = fx.lucus(&["query", "no-such-branch"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("no worktree found"));
}

#[test]
fn query_previous_fails_without_checkout_history() {
    let fx = Fixture::new("query-prev");
    let output = fx.lucus(&["query", "-"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("unable to resolve previous branch"));
}

#[test]
fn remove_missing_branch_fails() {
    let fx = Fixture::new("remove-missing");
    let output = fx.lucus(&["remove", "ghost"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("no worktree found"));
}

#[test]
fn remove_clean_worktree() {
    let fx = Fixture::new("remove-clean");
    let created = fx.lucus(&["new", "feat-clean"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    let removed = fx.lucus(&["remove", "feat-clean"]);
    assert_success(&removed);
    assert!(stderr(&removed).contains("removed worktree"));
    assert!(!Path::new(&path).exists());
    assert!(!branch_exists(&fx, "feat-clean"));
}

#[test]
fn remove_dirty_without_force_fails_and_keeps_branch() {
    let fx = Fixture::new("remove-dirty");
    let created = fx.lucus(&["new", "feat-dirty"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("dirty.txt"), "x").expect("dirty file");
    let output = fx.lucus(&["remove", "feat-dirty"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("uncommitted, untracked or ignored data"));
    assert!(Path::new(&path).exists());
    assert!(branch_exists(&fx, "feat-dirty"));
}

#[test]
fn remove_dirty_with_force_succeeds() {
    let fx = Fixture::new("remove-force");
    let created = fx.lucus(&["new", "feat-force"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("dirty.txt"), "x").expect("dirty file");
    let removed = fx.lucus(&["remove", "--force", "feat-force"]);
    assert_success(&removed);
    assert!(!Path::new(&path).exists());
    assert!(!branch_exists(&fx, "feat-force"));
}

fn new_topic(fx: &Fixture) -> PathBuf {
    let output = fx.lucus(&["new", "topic"]);
    assert_success(&output);
    PathBuf::from(stdout(&output).trim())
}

#[test]
fn remove_preserves_ignored_data_without_force() {
    let fx = Fixture::new("remove-ignored");
    fs::write(fx.repo.join(".git/info/exclude"), ".local\ncache/\n").unwrap();
    fx.write_config("[files]\ncopy = ['.local']\n");
    fs::write(fx.repo.join(".local"), b"\xffcopy\0").unwrap();
    let path = new_topic(&fx);
    fs::create_dir_all(path.join("nested/cache")).unwrap();
    fs::write(path.join("nested/cache/local"), b"\0only here\n").unwrap();
    let before = snapshot(&fx);
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(stderr(&output).contains("ignored data"));
    assert_eq!(snapshot(&fx), before);
    assert!(path.is_dir());
    assert_eq!(fs::read(path.join(".local")).unwrap(), b"\xffcopy\0");
    assert_eq!(
        fs::read(path.join("nested/cache/local")).unwrap(),
        b"\0only here\n"
    );
}

#[test]
fn remove_preserves_ignored_case_variant() {
    let fx = Fixture::new("remove-ignore-case");
    let path = new_topic(&fx);
    let variant = path.join("readme.md");
    if variant.try_exists().unwrap() {
        // The filesystem aliases this spelling to the tracked README.md.
        return;
    }
    git(&path, &fx.root, &["config", "core.ignoreCase", "true"]);
    fs::write(fx.repo.join(".git/info/exclude"), "/readme.md\n").unwrap();
    fs::write(&variant, b"ignored sibling\0\xff").unwrap();
    let before = snapshot(&fx);
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(
        stderr(&output).contains("ignored data"),
        "{}",
        stderr(&output)
    );
    assert_eq!(snapshot(&fx), before);
    assert_eq!(fs::read(variant).unwrap(), b"ignored sibling\0\xff");
    assert_eq!(fs::read(path.join("README.md")).unwrap(), b"hello\n");
}

#[test]
fn remove_explicit_force_can_remove_ignored_fixture() {
    let fx = Fixture::new("force-ignored");
    let path = new_topic(&fx);
    fs::write(fx.repo.join(".git/info/exclude"), "local\n").unwrap();
    fs::write(path.join("local"), "ignored").unwrap();
    assert_success(&fx.lucus(&["remove", "--force", "topic"]));
    assert!(!path.exists());
    assert!(!branch_exists(&fx, "topic"));
}

#[test]
fn remove_preserves_ignored_data_from_pre_remove() {
    let fx = Fixture::new("hook-ignored");
    let path = new_topic(&fx);
    fs::write(fx.repo.join(".git/info/exclude"), "local\n").unwrap();
    fx.write_config(
        r#"[hooks]
pre_remove = ['printf hook > "$LUCUS_WORKTREE_PATH/local"']
"#,
    );
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(stderr(&output).contains("ignored data"));
    assert_eq!(fs::read(path.join("local")).unwrap(), b"hook");
    assert!(branch_exists(&fx, "topic"));
}

#[test]
fn remove_uses_branch_upstream_merge_policy() {
    let fx = Fixture::new("remove-upstream");
    let tracking = "refs/remotes/origin/server-topic";
    git(&fx.repo, &fx.root, &["update-ref", tracking, "HEAD"]);
    git(
        &fx.repo,
        &fx.root,
        &["commit", "--allow-empty", "-m", "main advanced"],
    );
    let path = new_topic(&fx);
    git(&fx.repo, &fx.root, &["remote", "add", "origin", "."]);
    git(
        &path,
        &fx.root,
        &["branch", "--set-upstream-to=origin/server-topic"],
    );

    // Merged into main, but not the actual tracking ref.
    let before = snapshot(&fx);
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(stderr(&output).contains(tracking));
    assert_eq!(snapshot(&fx), before);
    assert_eq!(fs::read(path.join("README.md")).unwrap(), b"hello\n");

    // Now merged into the tracking ref, but not main.
    git(
        &path,
        &fx.root,
        &["commit", "--allow-empty", "-m", "topic advanced"],
    );
    git(&path, &fx.root, &["update-ref", tracking, "HEAD"]);
    assert_success(&fx.lucus(&["remove", "topic"]));
    assert!(!path.exists());
    assert!(!branch_exists(&fx, "topic"));
}

#[test]
fn remove_with_missing_upstream_uses_origin_head() {
    let fx = Fixture::new("remove-upstream-gone");
    let path = new_topic(&fx);
    git(&path, &fx.root, &["branch", "upstream"]);
    git(&path, &fx.root, &["branch", "--set-upstream-to=upstream"]);
    git(&path, &fx.root, &["branch", "-d", "upstream"]);
    git(
        &path,
        &fx.root,
        &["commit", "--allow-empty", "-m", "topic advanced"],
    );
    assert_failure(&fx.lucus(&["remove", "topic"]));
    assert!(path.is_dir());
    git(&fx.repo, &fx.root, &["merge", "--ff-only", "topic"]);
    assert_success(&fx.lucus(&["remove", "topic"]));
}

#[test]
fn remove_refuses_indeterminate_checkout_status() {
    let fx = Fixture::new("remove-status-failure");
    let path = new_topic(&fx);
    let index = git(
        &path,
        &fx.root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    fs::write(stdout(&index).trim(), b"invalid index").unwrap();
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(
        stderr(&output).contains("cannot verify clean status"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read(path.join("README.md")).unwrap(), b"hello\n");
    assert!(branch_exists(&fx, "topic"));
}

#[test]
fn remove_reports_branch_delete_failure_after_worktree_removal() {
    let fx = Fixture::new("remove-locked-ref");
    let path = new_topic(&fx);
    fs::write(fx.repo.join(".git/refs/heads/topic.lock"), "locked").unwrap();
    fx.write_config(
        r#"[hooks]
post_remove = ['touch "$HOME/ran-post-remove"']
"#,
    );
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(stderr(&output).contains(&format!(
        "removed worktree {} but branch deletion failed for topic; post_remove not run",
        path.display()
    )));
    assert!(!path.exists());
    assert!(branch_exists(&fx, "topic"));
    assert!(!fx.root.join("ran-post-remove").exists());
}

#[test]
fn remove_reports_exact_partial_outcome() {
    let fx = Fixture::new("remove-partial");
    let path = new_topic(&fx);
    fx.write_config("[hooks]\npost_remove = ['exit 17']\n");
    let output = fx.lucus(&["remove", "topic"]);
    assert_failure(&output);
    assert!(stderr(&output).contains(&format!(
        "removed worktree {} and deleted branch topic, but post_remove failed",
        path.display()
    )));
    assert!(!path.exists());
    assert!(!branch_exists(&fx, "topic"));
}

/// `lucus remove` without `--force` preflights `git branch -d` and refuses to
/// delete a branch that still has unique commits.
#[test]
fn remove_without_force_refuses_unmerged_branch() {
    let fx = Fixture::new("remove-unmerged");
    let created = fx.lucus(&["new", "feat-unique"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("unique.txt"), "only-here").expect("unique file");
    git(Path::new(&path), &fx.root, &["add", "unique.txt"]);
    git(Path::new(&path), &fx.root, &["commit", "-m", "unique"]);
    let head = git(Path::new(&path), &fx.root, &["rev-parse", "HEAD"]);
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_owned();

    let output = fx.lucus(&["remove", "feat-unique"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("not fully merged into HEAD"),
        "unexpected stderr:\n{}",
        stderr(&output)
    );
    assert!(branch_exists(&fx, "feat-unique"));
    assert!(Path::new(&path).is_dir());
    assert_eq!(
        fs::read(Path::new(&path).join("unique.txt")).unwrap(),
        b"only-here"
    );

    let mut cat_cmd = Command::new("git");
    cat_cmd
        .args(["-C"])
        .arg(&fx.repo)
        .args(["cat-file", "-t", &sha]);
    let cat = cat_cmd.output().expect("cat-file");
    assert!(
        cat.status.success(),
        "unique commit object should still exist until gc"
    );
}

#[test]
fn remove_with_force_deletes_unmerged_branch() {
    let fx = Fixture::new("remove-unmerged-force");
    let created = fx.lucus(&["new", "feat-unique-force"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("unique.txt"), "only-here").expect("unique file");
    git(Path::new(&path), &fx.root, &["add", "unique.txt"]);
    git(Path::new(&path), &fx.root, &["commit", "-m", "unique"]);

    let removed = fx.lucus(&["remove", "--force", "feat-unique-force"]);
    assert_success(&removed);
    assert!(!Path::new(&path).exists());
    assert!(!branch_exists(&fx, "feat-unique-force"));
}

/// Regression: a `pre_remove` hook that switches the worktree to another
/// branch must abort the removal; the worktree, branch, and unique commits
/// are preserved untouched.
#[test]
fn remove_refuses_when_pre_remove_hook_switches_branch() {
    let fx = Fixture::new("remove-hook-race");
    let created = fx.lucus(&["new", "feat-race"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("race.txt"), "unique").expect("unique file");
    git(Path::new(&path), &fx.root, &["add", "race.txt"]);
    git(Path::new(&path), &fx.root, &["commit", "-m", "race"]);
    let head = git(Path::new(&path), &fx.root, &["rev-parse", "HEAD"]);
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_owned();

    git(&fx.repo, &fx.root, &["branch", "hook-target"]);
    let quote = char::from_u32(0x22).expect("quote");
    let backslash = char::from_u32(0x5c).expect("backslash");
    let hook = format!(
        "git -C {backslash}{quote}$LUCUS_WORKTREE_PATH{backslash}{quote} checkout hook-target"
    );
    fx.write_config(&format!("[hooks]\npre_remove = [\"{hook}\"]\n"));

    let output = fx.lucus(&["remove", "feat-race"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("no longer attached"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(Path::new(&path).is_dir(), "worktree must be preserved");
    assert!(branch_exists(&fx, "feat-race"), "branch must be preserved");

    let mut cat_cmd = Command::new("git");
    cat_cmd
        .args(["-C"])
        .arg(&fx.repo)
        .args(["cat-file", "-t", &sha]);
    let cat = cat_cmd.output().expect("cat-file");
    assert!(
        cat.status.success(),
        "unique commit object must survive the refused removal"
    );
}

/// Regression: a `pre_remove` hook that detaches the worktree HEAD must
/// abort the removal with all state preserved.
#[test]
fn remove_refuses_when_pre_remove_hook_detaches_head() {
    let fx = Fixture::new("remove-hook-detach");
    let created = fx.lucus(&["new", "feat-detach"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    let quote = char::from_u32(0x22).expect("quote");
    let backslash = char::from_u32(0x5c).expect("backslash");
    let hook = format!(
        "git -C {backslash}{quote}$LUCUS_WORKTREE_PATH{backslash}{quote} checkout --detach"
    );
    fx.write_config(&format!("[hooks]\npre_remove = [\"{hook}\"]\n"));

    let output = fx.lucus(&["remove", "feat-detach"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("no longer attached"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(Path::new(&path).is_dir(), "worktree must be preserved");
    assert!(
        branch_exists(&fx, "feat-detach"),
        "branch must be preserved"
    );
}

/// Regression: a worktree detached out of band (no hook) is refused too.
#[test]
fn remove_refuses_when_worktree_detached_out_of_band() {
    let fx = Fixture::new("remove-oob-detach");
    let created = fx.lucus(&["new", "feat-oob"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    git(Path::new(&path), &fx.root, &["checkout", "--detach"]);

    let output = fx.lucus(&["remove", "feat-oob"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    // Detached before lucus even resolves: the initial lookup already
    // refuses because the branch is no longer checked out anywhere.
    assert!(
        stderr(&output).contains("no worktree found for branch feat-oob"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(Path::new(&path).is_dir(), "worktree must be preserved");
    assert!(branch_exists(&fx, "feat-oob"), "branch must be preserved");
}

/// Regression: out-of-band loss of a registered worktree directory must not
/// brick `list` or `query`, and `remove` recovers by pruning the stale
/// registration and deleting the branch with ordinary merged-state
/// protection.
#[test]
fn list_query_and_remove_survive_out_of_band_directory_loss() {
    let fx = Fixture::new("stale-recovery");
    let created = fx.lucus(&["new", "feat-stale"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::remove_dir_all(&path).expect("out-of-band directory loss");

    let listed = fx.lucus(&["list"]);
    assert_success(&listed);
    assert!(
        stdout(&listed).contains("\"branch\":\"main\""),
        "live entries must still be listed: {}",
        stdout(&listed)
    );
    assert!(
        !stdout(&listed).contains("feat-stale"),
        "stale registration must not be listed"
    );

    let queried = fx.lucus(&["query", "feat-stale"]);
    let code = assert_failure(&queried);
    assert_eq!(code, 1);
    assert!(stderr(&queried).contains("no worktree found"));

    let removed = fx.lucus(&["remove", "feat-stale"]);
    assert_success(&removed);
    assert!(
        stderr(&removed).contains("pruned stale worktree registration"),
        "unexpected stderr: {}",
        stderr(&removed)
    );
    assert!(!branch_exists(&fx, "feat-stale"));

    // The repo is fully usable afterwards.
    let again = fx.lucus(&["new", "feat-stale"]);
    assert_success(&again);
}

#[test]
fn named_recovery_never_invokes_global_prune() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new("named-recovery");
    let mut parked = Vec::new();
    for (branch, path) in [("fixture-named", "named"), ("fixture-other", "other")] {
        git(
            &fx.repo,
            &fx.root,
            &["worktree", "add", "-b", branch, &format!("../{path}")],
        );
        let checkout = fx.root.join(path);
        fs::write(checkout.join("local.txt"), branch).unwrap();
        let parked_path = fx.root.join(format!("parked-{path}"));
        fs::rename(checkout, &parked_path).unwrap();
        for file in [".git", "README.md", "local.txt"] {
            let file = parked_path.join(file);
            let contents = fs::read(&file).unwrap();
            parked.push((file, contents));
        }
    }

    let registrations = || {
        stdout(&git(
            &fx.repo,
            &fx.root,
            &["worktree", "list", "--porcelain"],
        ))
    };
    let before = registrations();
    let other_ref = || {
        git(
            &fx.repo,
            &fx.root,
            &["rev-parse", "refs/heads/fixture-other"],
        )
        .stdout
    };
    let other_before = other_ref();

    // Block the broad command before it can touch either registration. All
    // other commands use the same Git and fixture context as the setup.
    let bin = fx.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let git_double = bin.join("git");
    fs::write(
        &git_double,
        r#"#!/bin/sh
set -eu
previous=
for argument do
    if [ "$previous" = worktree ] && [ "$argument" = prune ]; then
        : > "$HOME/global-prune-attempted"
        echo 'fixture guard refused repository-wide worktree prune' >&2
        exit 97
    fi
    previous=$argument
done
export PATH="$LUCUS_TEST_REAL_GIT_PATH"
exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(git_double, fs::Permissions::from_mode(0o755)).unwrap();
    let original_path = std::env::var_os("PATH").expect("PATH with fixture Git");
    let guarded_path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&original_path)))
            .unwrap();
    let output = fx
        .lucus_command(&fx.repo, &["remove", "fixture-named"])
        .env("PATH", guarded_path)
        .env("LUCUS_TEST_REAL_GIT_PATH", original_path)
        .output()
        .expect("lucus should run with the Git guard");

    assert_success(&output);
    assert!(!fx.root.join("global-prune-attempted").exists());
    let named_ref = git(
        &fx.repo,
        &fx.root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/fixture-named",
        ],
    );
    assert!(named_ref.stdout.is_empty(), "named branch must be deleted");
    assert_eq!(other_ref(), other_before);
    let expected = before
        .split("\n\n")
        .filter(|record| {
            !record
                .lines()
                .any(|line| line == "branch refs/heads/fixture-named")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_ne!(
        expected, before,
        "fixture must start with the named registration"
    );
    assert_eq!(registrations(), expected);
    for (file, contents) in parked {
        assert_eq!(
            fs::read(&file).unwrap(),
            contents,
            "{} changed",
            file.display()
        );
    }
}

#[test]
fn stale_worktree_recovery_reports_locked_registration_retained() {
    let fx = Fixture::new("stale-locked");
    let path = new_topic(&fx);
    git(
        &fx.repo,
        &fx.root,
        &["worktree", "lock", path.to_str().unwrap()],
    );
    fs::remove_dir_all(path).unwrap();
    let before = snapshot(&fx);
    for args in [&["remove", "topic"][..], &["remove", "--force", "topic"]] {
        let output = fx.lucus(args);
        assert_failure(&output);
        let message = stderr(&output);
        assert!(
            message.contains("was retained; no branch deletion was attempted"),
            "{message}"
        );
        assert!(
            !message.contains("pruned stale worktree registration"),
            "{message}"
        );
        assert_eq!(snapshot(&fx), before);
        assert!(branch_exists(&fx, "topic"));
    }
}

/// Regression: recovery of a stale worktree for a branch with unique commits
/// still refuses to discard them without `--force`.
#[test]
fn stale_worktree_recovery_refuses_to_delete_unmerged_branch() {
    let fx = Fixture::new("stale-unmerged");
    let created = fx.lucus(&["new", "feat-stale-unique"]);
    assert_success(&created);
    let path = stdout(&created).trim().to_owned();
    fs::write(Path::new(&path).join("unique.txt"), "only-here").expect("unique file");
    git(Path::new(&path), &fx.root, &["add", "unique.txt"]);
    git(Path::new(&path), &fx.root, &["commit", "-m", "unique"]);
    let head = git(Path::new(&path), &fx.root, &["rev-parse", "HEAD"]);
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    fs::remove_dir_all(&path).expect("out-of-band directory loss");

    let before = snapshot(&fx);
    let output = fx.lucus(&["remove", "feat-stale-unique"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert_eq!(snapshot(&fx), before, "preflight precedes prune");
    assert!(
        stderr(&output).contains("not fully merged into HEAD"),
        "merged-state protection must apply in recovery: {}",
        stderr(&output)
    );
    assert!(
        branch_exists(&fx, "feat-stale-unique"),
        "branch must be preserved"
    );

    let mut cat_cmd = Command::new("git");
    cat_cmd
        .args(["-C"])
        .arg(&fx.repo)
        .args(["cat-file", "-t", &sha]);
    let cat = cat_cmd.output().expect("cat-file");
    assert!(
        cat.status.success(),
        "unique commit object must survive the refused recovery"
    );

    // Explicit force completes the removal, as in the normal path.
    let forced = fx.lucus(&["remove", "--force", "feat-stale-unique"]);
    assert_success(&forced);
    assert!(!branch_exists(&fx, "feat-stale-unique"));
}

/// Regression: a copy failure midway through copying (first file copied,
/// second unreadable) rolls back the freshly created clean worktree and
/// branch without force; the already-copied file is removed as part of it.
#[test]
fn new_rolls_back_when_copy_fails_midway() {
    let fx = Fixture::new("rollback-copy-midway");
    fs::write(fx.repo.join(".env"), "FAKECREDENTIAL=1").expect("write .env");
    fs::write(fx.repo.join("locked.env"), "FAKECREDENTIAL=2").expect("write locked.env");
    fs::set_permissions(
        fx.repo.join("locked.env"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .expect("lock file");
    fx.write_config("[files]\ncopy = [\".env\", \"locked.env\"]\n");

    let output = fx.lucus(&["new", "feat-copy-fail"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("failed to copy env file"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("rolled back"),
        "rollback must be reported: {}",
        stderr(&output)
    );
    let path = fx.root.join("repo.feat-copy-fail");
    assert!(!path.exists(), "worktree must be rolled back");
    assert!(
        !branch_exists(&fx, "feat-copy-fail"),
        "branch must be rolled back"
    );

    fs::set_permissions(
        fx.repo.join("locked.env"),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .expect("unlock for fixture cleanup");
}

/// Regression: an invalid copy entry (a directory) fails creation and rolls
/// everything back.
#[test]
fn new_rolls_back_when_copy_entry_is_invalid() {
    let fx = Fixture::new("rollback-copy-invalid");
    fs::create_dir_all(fx.repo.join("notes")).expect("directory entry");
    fx.write_config("[files]\ncopy = [\"notes\"]\n");

    let output = fx.lucus(&["new", "feat-copy-invalid"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("not a regular file"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("rolled back"));
    assert!(!fx.root.join("repo.feat-copy-invalid").exists());
    assert!(!branch_exists(&fx, "feat-copy-invalid"));
}

/// Regression: a failing post_create hook rolls back the clean worktree and
/// branch (never with force).
#[test]
fn new_rolls_back_when_post_create_hook_fails_cleanly() {
    let fx = Fixture::new("rollback-hook");
    fx.write_config("[hooks]\npost_create = [\"false\"]\n");

    let output = fx.lucus(&["new", "feat-hook-clean"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("hook command failed"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("rolled back"));
    assert!(!fx.root.join("repo.feat-hook-clean").exists());
    assert!(!branch_exists(&fx, "feat-hook-clean"));
}

/// Regression: a hook that commits before failing creates unique state —
/// the worktree and branch are preserved with recovery instructions.
#[test]
fn new_preserves_worktree_when_hook_makes_commit() {
    let fx = Fixture::new("preserve-hook-commit");
    fx.write_config(
        "[hooks]\npost_create = ['git -C \"$LUCUS_WORKTREE_PATH\" commit --allow-empty -m hook', 'false']\n",
    );

    let output = fx.lucus(&["new", "feat-hook-commit"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("may contain unique state"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("lucus remove feat-hook-commit"),
        "recovery steps must name the exact command: {}",
        stderr(&output)
    );
    let path = fx.root.join("repo.feat-hook-commit");
    assert!(path.is_dir(), "worktree must be preserved");
    assert!(
        branch_exists(&fx, "feat-hook-commit"),
        "branch must be preserved"
    );

    // The hook's commit is intact and the removal path still works.
    git(&path, &fx.root, &["log", "-1", "--oneline"]);
    let removed = fx.lucus(&["remove", "--force", "feat-hook-commit"]);
    assert_success(&removed);
}

/// Regression: a hook that leaves untracked files before failing creates
/// unique state — everything is preserved with recovery instructions.
#[test]
fn new_preserves_worktree_when_hook_leaves_untracked_file() {
    let fx = Fixture::new("preserve-hook-untracked");
    fx.write_config(
        "[hooks]\npost_create = ['touch \"$LUCUS_WORKTREE_PATH/leftover.txt\"', 'false']\n",
    );

    let output = fx.lucus(&["new", "feat-hook-leftover"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("may contain unique state"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    let path = fx.root.join("repo.feat-hook-leftover");
    assert!(path.is_dir(), "worktree must be preserved");
    assert!(path.join("leftover.txt").exists(), "hook file must survive");
    assert!(branch_exists(&fx, "feat-hook-leftover"));

    let removed = fx.lucus(&["remove", "--force", "feat-hook-leftover"]);
    assert_success(&removed);
}

/// Regression: a configured copy entry that names a tracked file must not
/// overwrite the checked-out copy in the new worktree. Creation fails with
/// an overwrite refusal, the tracked content stays intact, and because the
/// worktree is otherwise clean the rollback may remove it and the branch.
#[test]
fn new_refuses_to_overwrite_tracked_copy_destination_and_rolls_back_clean() {
    let fx = Fixture::new("tracked-copy-destination");
    fs::write(fx.repo.join("tracked.txt"), "tracked content").expect("write tracked file");
    git(&fx.repo, &fx.root, &["add", "tracked.txt"]);
    git(&fx.repo, &fx.root, &["commit", "-m", "add tracked"]);
    fx.write_config("[files]\ncopy = [\"tracked.txt\"]\n");

    let output = fx.lucus(&["new", "feat-tracked-copy"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("refusing to overwrite existing file"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("rolled back"),
        "clean creation may be rolled back: {}",
        stderr(&output)
    );
    // The tracked content was never overwritten.
    assert_eq!(
        fs::read_to_string(fx.repo.join("tracked.txt")).expect("tracked file intact"),
        "tracked content"
    );
    assert!(
        !fx.root.join("repo.feat-tracked-copy").exists(),
        "clean worktree must be rolled back"
    );
    assert!(
        !branch_exists(&fx, "feat-tracked-copy"),
        "branch must be rolled back"
    );
}

/// Regression: `git worktree add` runs repository post-checkout hooks before
/// `files.copy`, so a hook can create a unique ignored destination first.
/// lucus must refuse to overwrite its distinct contents and preserve it.
#[test]
fn new_refuses_to_overwrite_ignored_file_created_by_post_checkout_hook() {
    let fx = Fixture::new("post-checkout-hook-env");
    fs::write(fx.repo.join(".env"), "LUCUS=source").expect("write source env");
    fs::write(fx.repo.join(".gitignore"), ".env\n").expect("write gitignore");
    git(&fx.repo, &fx.root, &["add", ".gitignore"]);
    git(&fx.repo, &fx.root, &["commit", "-m", "ignore env"]);
    fx.write_config("[files]\ncopy = [\".env\"]\n");

    // A synthetic repository hook runs during the checkout that `git
    // worktree add` performs, before lucus copies anything.
    let hooks_dir = fx.repo.join(".git").join("hooks");
    fs::create_dir_all(&hooks_dir).expect("hooks dir exists");
    fs::write(
        hooks_dir.join("post-checkout"),
        "#!/bin/sh\nprintf 'HOOK-OWNED' > ./.env\n",
    )
    .expect("write post-checkout hook");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(
        hooks_dir.join("post-checkout"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("make hook executable");

    let output = fx.lucus(&["new", "feat-hook-env"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("refusing to overwrite existing file"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    let path = fx.root.join("repo.feat-hook-env");
    assert!(path.is_dir(), "worktree must be preserved");
    assert_eq!(
        fs::read_to_string(path.join(".env")).expect("hook file survives"),
        "HOOK-OWNED",
        "the hook's distinct contents must never be overwritten"
    );
    assert!(
        branch_exists(&fx, "feat-hook-env"),
        "branch must be preserved"
    );

    let removed = fx.lucus(&["remove", "--force", "feat-hook-env"]);
    assert_success(&removed);
}

/// Regression: a configured copy entry that is missing from the repo copies
/// nothing; a hook-created ignored file with the same basename is unique
/// state and must survive a failed creation instead of being rolled back
/// as if lucus had copied it.
#[test]
fn new_preserves_ignored_hook_file_matching_missing_copy_entry() {
    let fx = Fixture::new("preserve-ignored-hook-file");
    fs::write(fx.repo.join(".gitignore"), ".env\n").expect("write gitignore");
    git(&fx.repo, &fx.root, &["add", ".gitignore"]);
    git(&fx.repo, &fx.root, &["commit", "-m", "ignore env"]);
    fx.write_config(
        "[files]\ncopy = [\".env\"]\n[hooks]\npost_create = ['touch \"$LUCUS_WORKTREE_PATH/.env\"', 'false']\n",
    );

    let output = fx.lucus(&["new", "feat-ignored-env"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(
        stderr(&output).contains("may contain unique state"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    let path = fx.root.join("repo.feat-ignored-env");
    assert!(path.is_dir(), "worktree must be preserved");
    assert!(
        path.join(".env").is_file(),
        "hook-created ignored file must be preserved"
    );
    assert!(
        branch_exists(&fx, "feat-ignored-env"),
        "branch must be preserved"
    );

    let removed = fx.lucus(&["remove", "--force", "feat-ignored-env"]);
    assert_success(&removed);
}

#[test]
fn init_zsh_writes_wrapper_under_isolated_home() {
    let fx = Fixture::new("init");
    let output = fx.lucus(&["init", "zsh"]);
    assert_success(&output);
    assert!(stderr(&output).contains("installed lucus shell wrapper"));
    let rc = fs::read_to_string(fx.root.join(".zshrc")).expect("zshrc");
    assert!(rc.contains("lucus() {"));
    assert!(rc.contains(r#"command lucus query "${@:2}""#));

    let again = fx.lucus(&["init", "zsh"]);
    assert_success(&again);
    assert!(stderr(&again).contains("already exists"));
}

#[test]
fn init_marker_shape_rejects_malformed_blocks_without_changing_bytes() {
    let cases = [
        ("start-only", "# >>> lucus init >>>\nexport LOCAL=1\n"),
        (
            "end-only-with-manual-function",
            "function lucus { echo manual; }\r\n# <<< lucus init <<<\r\n",
        ),
        ("reversed", "# <<< lucus init <<<\n# >>> lucus init >>>\n"),
        (
            "duplicate",
            "# >>> lucus init >>>\n# <<< lucus init <<<\n# >>> lucus init >>>\n# <<< lucus init <<<\n",
        ),
        (
            "nested",
            "# >>> lucus init >>>\n# >>> lucus init >>>\n# <<< lucus init <<<\n# <<< lucus init <<<\n",
        ),
    ];
    for (label, original) in cases {
        let fx = Fixture::new(label);
        let rc_file = fx.root.join(".bashrc");
        fs::write(&rc_file, original).expect("write bashrc");

        let output = fx.lucus(&["init", "bash"]);

        let diagnostic = stderr(&output);
        assert!(!output.status.success(), "{label}: {diagnostic}");
        assert!(
            diagnostic.contains("malformed lucus init markers") && diagnostic.contains(".bashrc"),
            "{label}: unexpected stderr: {diagnostic}"
        );
        assert_eq!(
            fs::read(&rc_file).expect("read bashrc"),
            original.as_bytes(),
            "{label}: bashrc bytes changed"
        );
    }
}

#[test]
fn init_marker_shape_preserves_custom_managed_block_with_crlf() {
    let fx = Fixture::new("init-custom-crlf");
    let rc_file = fx.root.join(".zshrc");
    let original = b"# >>> lucus init >>>\r\nlucus () { echo custom; }\r\n# <<< lucus init <<<\r\n";
    fs::write(&rc_file, original).expect("write zshrc");

    let output = fx.lucus(&["init", "zsh"]);

    assert_success(&output);
    assert!(stderr(&output).contains("already exists"));
    assert_eq!(fs::read(&rc_file).expect("read zshrc").as_slice(), original);
}

#[test]
fn init_marker_shape_installs_wrapper_after_quoted_marker() {
    let fx = Fixture::new("init-quoted-marker");
    let rc_file = fx.root.join(".bashrc");
    let original = "printf '%s\\n' '# >>> lucus init >>>'\n";
    fs::write(&rc_file, original).expect("write bashrc");

    let output = fx.lucus(&["init", "bash"]);

    assert_success(&output);
    assert!(stderr(&output).contains("installed lucus shell wrapper"));
    let rc = fs::read_to_string(&rc_file).expect("read bashrc");
    let wrapper = rc.strip_prefix(original).expect("preserve original text");
    assert!(wrapper.starts_with("# >>> lucus init >>>\nlucus() {\n"));
    let markers: Vec<_> = rc
        .lines()
        .filter(|line| matches!(*line, "# >>> lucus init >>>" | "# <<< lucus init <<<"))
        .collect();
    assert_eq!(markers, ["# >>> lucus init >>>", "# <<< lucus init <<<"]);
}

#[test]
fn init_unsupported_shell_fails() {
    let fx = Fixture::new("init-fish");
    let output = fx.lucus(&["init", "fish"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("unsupported shell"));
}

#[test]
fn init_print_only_matches_installed_wrapper_without_changing_settings() {
    let fixture = Fixture::new("init-print");
    for (shell, rc_name, original) in [
        (
            "bash",
            ".bashrc",
            &b"# >>> lucus init >>>\nexport LOCAL=1\n"[..],
        ),
        ("zsh", ".zshrc", &b"# non-UTF-8: \xff\n"[..]),
    ] {
        let install = fixture.lucus_in(&fixture.root, &["init", shell]);
        assert_success(&install);
        let installed = fs::read(fixture.root.join(rc_name)).expect("read installed wrapper");
        assert!(installed.starts_with(b"# >>> lucus init >>>\n"));
        assert!(installed.ends_with(b"# <<< lucus init <<<\n"));

        let print_home = fixture.root.join(format!("print-{shell}"));
        fs::create_dir(&print_home).expect("create separate print home");
        let mut print = fixture.lucus_command(&fixture.root, &["init", shell, "--print"]);
        apply_isolation(&mut print, &print_home);

        let missing = print.output().expect("print with missing settings");
        assert_success(&missing);
        assert_eq!(missing.stdout, installed, "{shell}");
        assert!(missing.stderr.is_empty(), "{}", stderr(&missing));
        assert!(fs::read_dir(&print_home).unwrap().next().is_none());

        let print_rc = print_home.join(rc_name);
        fs::write(&print_rc, original).expect("write invalid shell settings");
        let existing = print.output().expect("print with existing settings");
        assert_success(&existing);
        assert_eq!(existing.stdout, installed, "{shell}");
        assert!(existing.stderr.is_empty(), "{}", stderr(&existing));
        assert_eq!(
            fs::read(&print_rc).expect("read unchanged settings"),
            original
        );
    }
}

#[test]
fn init_print_only_works_outside_git_without_home_and_with_obstructed_config() {
    let fixture = Fixture::new("init-print-no-home");
    let xdg = fixture.root.join(".config/lucus");
    let macos = fixture.root.join("Library/Application Support/lucus");
    let obstruction = b"not a config directory\n";
    for path in [&xdg, &macos] {
        fs::create_dir_all(path.parent().unwrap()).expect("create config parent");
        fs::write(path, obstruction).expect("obstruct config lookup");
    }

    // The fixture repository is a child of this cwd, not an ancestor.
    let mut print = fixture.lucus_command(&fixture.root, &["init", "bash", "--print"]);
    let obstructed = print.output().expect("print with obstructed config");
    assert_success(&obstructed);
    assert!(obstructed.stdout.starts_with(b"# >>> lucus init >>>\n"));
    let no_home = print
        .env_remove("HOME")
        .output()
        .expect("print without HOME");
    assert_success(&no_home);
    assert_eq!(no_home.stdout, obstructed.stdout);
    assert!(!fixture.root.join(".bashrc").try_exists().unwrap());
    for path in [&xdg, &macos] {
        assert_eq!(fs::read(path).unwrap(), obstruction);
    }
}

#[test]
fn init_print_only_rejects_unsupported_shell_without_output() {
    let fixture = Fixture::new("init-print-unsupported");
    let output = fixture.lucus_in(&fixture.root, &["init", "fish", "--print"]);
    assert_eq!(assert_failure(&output), 1);
    assert!(stderr(&output).contains("unsupported shell 'fish'"));
    assert!(output.stdout.is_empty());
}

#[test]
fn init_print_only_reports_stdout_write_failure() {
    let fixture = Fixture::new("init-print-stdout-error");
    let destination = fixture.root.join("read-only-stdout");
    fs::write(&destination, b"unchanged\n").expect("create stdout destination");
    // A read-only descriptor fails writes even when the test user owns the file.
    let read_only = fs::File::open(&destination).expect("open stdout destination read-only");
    let output = fixture
        .lucus_command(&fixture.root, &["init", "bash", "--print"])
        .stdout(Stdio::from(read_only))
        .output()
        .expect("lucus should report the stdout error");
    assert_eq!(assert_failure(&output), 1);
    assert!(stderr(&output).contains("failed to write shell wrapper to stdout"));
    assert_eq!(fs::read(destination).unwrap(), b"unchanged\n");
}

#[test]
fn config_lookup_obstruction_prevents_init() {
    let fixture = Fixture::new("config-obstruction");
    // A regular file in either platform's config layout makes lookup fail,
    // rather than just leaving config.toml absent.
    let config_directories = [
        fixture.root.join(".config/lucus"),
        fixture.root.join("Library/Application Support/lucus"),
    ];
    let blocker_contents: &[u8] = b"not a config directory\n";
    for config_directory in &config_directories {
        fs::create_dir_all(config_directory.parent().expect("config directory parent"))
            .expect("create config directory parent");
        fs::write(config_directory, blocker_contents).expect("write config directory blocker");
    }

    let output = fixture.lucus(&["init", "zsh"]);
    assert_eq!(assert_failure(&output), 1);
    let diagnostic = stderr(&output);
    let reports_config_path = config_directories.iter().any(|config_directory| {
        diagnostic.contains(&format!(
            "failed to read config file at {}",
            config_directory.join("config.toml").display()
        ))
    });
    assert!(reports_config_path, "unexpected stderr: {diagnostic}");
    for config_directory in &config_directories {
        assert_eq!(
            fs::read(config_directory).expect("read config directory blocker"),
            blocker_contents
        );
    }
    assert!(
        !fixture.root.join(".zshrc").exists(),
        "init must not write shell settings when config lookup fails"
    );
}

#[test]
fn malformed_config_fails_non_list_commands() {
    let fx = Fixture::new("bad-config");
    fx.write_config("[worktree\n");
    let output = fx.lucus(&["query", "@"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("failed to parse config file"));

    let list = fx.lucus(&["list"]);
    assert_success(&list);
}

#[test]
fn new_with_in_repo_template_fails() {
    let fx = Fixture::new("in-repo-template");
    fx.write_config("[worktree]\npath_template = \".worktrees/{branch}\"\n");
    let output = fx.lucus(&["new", "feat-inside"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("inside source repository"));
}

#[test]
fn new_runs_post_create_hook_with_env() {
    let fx = Fixture::new("hooks");
    let marker = fx.root.join("hook.txt");
    fx.write_config(&format!(
        "[hooks]\npost_create = [\"printf '%s' \\\"$LUCUS_BRANCH\\\" > '{}'\"]\n",
        marker.display()
    ));
    let created = fx.lucus(&["new", "feat-hook"]);
    assert_success(&created);
    assert_eq!(
        fs::read_to_string(&marker).expect("hook marker"),
        "feat-hook"
    );
}

#[test]
fn failing_post_create_hook_exits_one() {
    let fx = Fixture::new("hook-fail");
    fx.write_config("[hooks]\npost_create = [\"false\"]\n");
    let output = fx.lucus(&["new", "feat-hook-fail"]);
    let code = assert_failure(&output);
    assert_eq!(code, 1);
    assert!(stderr(&output).contains("hook command failed"));
}

const HOOK_TEST_TIMEOUT: Duration = Duration::from_secs(5);

struct HookBarrier<'a> {
    root: &'a Path,
}

impl<'a> HookBarrier<'a> {
    fn new(root: &'a Path) -> Self {
        // POSIX sh with fractional sleep (Linux/macOS). Keep all markers outside
        // the checkout; the watchdog waits at most 600 intervals of 50 ms.
        fs::write(
            root.join("background-hook.sh"),
            r#"trap ': > "$HOME/hook-finished"' EXIT
if IFS= read -r input; then
    printf '%s\n' "$input"
else
    printf 'eof\n'
fi > "$HOME/hook-stdin"
printf 'HOOK-OUT\n'
printf 'HOOK-ERR\n' >&2
printf 'started\n' >> "$HOME/hook-ready"
checks=0
while [ ! -f "$HOME/hook-release" ]; do
    [ -d "$HOME" ] && [ "$checks" -lt 600 ] || exit 1
    sleep 0.05
    checks=$((checks + 1))
done
"#,
        )
        .expect("write background hook probe");
        Self { root }
    }

    fn wait_for(&self, marker: &str) -> bool {
        let deadline = Instant::now() + HOOK_TEST_TIMEOUT;
        while !self.root.join(marker).is_file() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn release(&self) {
        fs::write(self.root.join("hook-release"), "").expect("release background hook");
        assert!(
            self.wait_for("hook-finished"),
            "hook must exit after release"
        );
    }
}

impl Drop for HookBarrier<'_> {
    fn drop(&mut self) {
        // Also release the helper on assertion failure, before fixture cleanup.
        let _ = fs::write(self.root.join("hook-release"), "");
    }
}

#[test]
fn new_detaches_background_hook_stdio_before_hook_exits() {
    let fx = Fixture::new("background-stdio");
    let barrier = HookBarrier::new(&fx.root);
    fx.write_config(
        r#"[hooks]
post_create_bg = ['exec sh "$HOME/background-hook.sh"']
"#,
    );
    let input = fx.root.join("caller-input");
    fs::write(&input, b"caller input\n").expect("write caller input");
    let mut command = fx.lucus_command(&fx.repo, &["new", "feat-background"]);
    command.stdin(Stdio::from(
        fs::File::open(input).expect("open caller input"),
    ));

    // Command::output waits for both capture pipes to reach EOF. Keep the release
    // marker absent until we know whether capture can finish with the hook alive.
    let (send, capture) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(command.output());
    });
    assert!(barrier.wait_for("hook-ready"), "background hook must start");
    let output_while_waiting = capture.recv_timeout(HOOK_TEST_TIMEOUT);
    let hook_finished = fx.root.join("hook-finished").exists();
    barrier.release();
    let output = match output_while_waiting {
        Ok(result) => result.expect("lucus should run"),
        Err(err) => {
            let after_release = capture.recv_timeout(HOOK_TEST_TIMEOUT);
            panic!(
                "capture did not reach EOF before hook release: {err}; after release: {after_release:?}"
            );
        }
    };

    assert!(
        !hook_finished,
        "capture must finish while the hook is waiting"
    );
    assert_success(&output);
    let path = fx.root.canonicalize().unwrap().join("repo.feat-background");
    assert_eq!(stdout(&output), format!("{}\n", path.display()));
    assert!(!stderr(&output).contains("HOOK-ERR"), "{}", stderr(&output));
    assert_eq!(fs::read(fx.root.join("hook-stdin")).unwrap(), b"eof\n");
}

#[test]
fn new_retains_checkout_after_partial_background_hook_launch() {
    let fx = Fixture::new("background-partial");
    let barrier = HookBarrier::new(&fx.root);
    // The first hook closes its own streams so this test isolates rollback.
    // TOML decodes the second command's escaped NUL, which Command cannot spawn.
    fx.write_config(
        r#"[hooks]
post_create_bg = ['exec sh "$HOME/background-hook.sh" </dev/null >/dev/null 2>&1', "invalid\u0000argument"]
"#,
    );
    let branch = "feat-partial";
    let output = fx.lucus(&["new", branch]);
    assert!(barrier.wait_for("hook-ready"), "first hook must start");
    assert!(
        !fx.root.join("hook-finished").exists(),
        "hook must still be waiting"
    );
    assert_eq!(assert_failure(&output), 1);
    assert!(output.stdout.is_empty(), "failure must not print a path");

    let path = fx.root.canonicalize().unwrap().join("repo.feat-partial");
    let diagnostic = stderr(&output);
    assert!(
        path.join("README.md").is_file(),
        "checkout lost: {diagnostic}"
    );
    assert_eq!(
        stdout(&git(&path, &fx.root, &["symbolic-ref", "--short", "HEAD"])).trim(),
        branch
    );
    git(
        &fx.repo,
        &fx.root,
        &["show-ref", "--verify", "refs/heads/feat-partial"],
    );
    assert!(
        diagnostic.contains("launched 1 of 2 background hooks"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("failed to spawn background hook command"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(&format!("worktree {} and branch {branch}", path.display())),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("completed"), "{diagnostic}");
    barrier.release();
    assert_eq!(fs::read(fx.root.join("hook-ready")).unwrap(), b"started\n");
}
