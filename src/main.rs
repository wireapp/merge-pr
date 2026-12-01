use std::{borrow::Cow, time::Duration};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use serde_json::Value;
use spinners::{Spinner, Spinners};
use xshell::{cmd, Shell};

/// Merge this pull request, ensuring a linear history.
///
/// Github's rebase-and-merge button doesn't fast-forward properly.
/// This tool does it better.
#[derive(Debug, Parser)]
struct Args {
    /// Branch name or PR number to merge
    ///
    /// Accepts 3 formats: a PR number, the name of a branch on the remote, or `<fork-owner>:<fork-branch-name>`.
    branch_or_pr_number: Option<String>,

    /// When set, ignore CI and just merge straightaway
    #[arg(long)]
    ignore_ci: bool,

    /// When set, wait for CI to complete, then proceed
    #[arg(long)]
    wait_for_ci: bool,

    /// Interval in seconds between CI polls. Only relevant with `--wait-for-ci`.
    #[arg(long, default_value_t = 5.0)]
    ci_poll_interval: f64,

    /// How long to wait (seconds) between push attempts.
    ///
    /// This program will retry the final push of to the base exactly once,
    /// after this interval, in order to ensure that github has the chance
    /// to synchronize itself.
    #[arg(short = 'i', long, default_value_t = 2.5)]
    push_retry_interval: f64,

    /// How long to wait (seconds) after pushing the rebased branch before pushing the
    /// base branch.
    ///
    /// This will give github some time to handle the push to the branch before it gets
    /// merged and (potentially) deleted.
    #[arg(short = 'w', long, default_value_t = 4.0)]
    wait_after_rebase: f64,

    /// When set, perform checks but do not actually change the repo state.
    #[arg(short, long)]
    dry_run: bool,

    /// When set, retain the merged branch instead of deleting it locally.
    #[arg(short, long)]
    retain_branch: bool,

    /// Name of the relevant git remote.
    #[arg(short = 'R', long, default_value = "origin")]
    remote: String,

    /// Do not automatically autosquash.
    ///
    /// By default, this tool will automatically autosquash fixup commits.
    /// If for some reason that behavior is undesirable, this flag will disable it.
    #[arg(long)]
    no_autosquash: bool,

    /// Keep the CI runs triggered by pushing the rebased branch.
    ///
    /// If the branch had to be rebased, pushing it triggers a `pull_request` CI run
    /// on the exact commit which is then pushed to the base branch, which triggers CI again.
    /// After a successful merge, this tool cancels the `pull_request` runs of workflows which also
    /// run for the push to the base branch, and deletes the ones it cancelled.
    ///
    /// Setting this flag changes that behavior and retains all CI runs.
    #[arg(long)]
    keep_pr_ci: bool,

    /// Interval in seconds between polls while removing redundant `pull_request` CI runs.
    ///
    /// Not relevant with `--keep-pr-ci`.
    #[arg(long, default_value_t = 2.0)]
    pr_ci_poll_interval: f64,

    /// Number of consecutive polls without changes after which to stop removing redundant
    /// `pull_request` CI runs.
    ///
    /// Github's run listing is eventually consistent: runs for a commit can show up in the list
    /// several seconds after one another. Cleanup therefore only stops once no new run has
    /// appeared, and no cancelled run is still waiting to be deleted, for this many consecutive
    /// polls. Not relevant with `--keep-pr-ci`.
    #[arg(long, default_value_t = 5)]
    pr_ci_quiet_polls: u32,

    /// Maximum time in seconds to spend removing redundant `pull_request` CI runs.
    ///
    /// When exceeded, a warning is printed; the merge itself has already succeeded at this point.
    /// Not relevant with `--keep-pr-ci`.
    #[arg(long, default_value_t = 180.0)]
    pr_ci_timeout: f64,
}

fn ensure_tool(sh: &Shell, tool_name: &str) -> Result<()> {
    if cfg!(windows) {
        cmd!(sh, "where {tool_name}")
    } else {
        cmd!(sh, "which {tool_name}")
    }
    .quiet()
    .ignore_stdout()
    .run()
    .map_err(|_| anyhow!("tool `{tool_name}` is required"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CiState {
    Success,    // all runs successful
    Incomplete, // at least 1 run not yet complete, but no failures
    Fail,       // at least 1 run failed
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckRun {
    name: String,
    workflow_name: String,
    status: Option<String>,
    conclusion: String,
}

impl CheckRun {
    fn is_successy(&self) -> bool {
        self.status.as_deref() == Some("COMPLETED")
            && (self.conclusion == "SUCCESS" || self.conclusion == "SKIPPED")
    }

    fn state(&self) -> CiState {
        match (
            self.status.as_deref().unwrap_or_default(),
            self.conclusion.as_str(),
        ) {
            ("COMPLETED", "SUCCESS" | "SKIPPED" | "NEUTRAL") => CiState::Success,
            ("QUEUED" | "IN_PROGRESS" | "WAITING" | "REQUESTED" | "PENDING", "") => {
                CiState::Incomplete
            }
            ("COMPLETED", "FAILURE" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED") => {
                CiState::Fail
            }
            (status, conclusion) => {
                eprintln!(
                    "unxpected (status, conclusion) for {} / {}: ({status}, {conclusion})",
                    self.workflow_name, self.name
                );
                CiState::Fail
            }
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(tag = "__typename")]
enum StatusCheck {
    CheckRun(CheckRun),
    // we don't care about the value here, but serde needs to know to deserialize _something_
    #[allow(dead_code)]
    StatusContext(Value),
}

impl StatusCheck {
    fn as_check_run(&self) -> Option<&CheckRun> {
        match self {
            Self::CheckRun(check_run) => Some(check_run),
            _ => None,
        }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    base_ref_name: String,
    review_decision: String,
    status_check_rollup: Vec<StatusCheck>,
}

impl Status {
    fn is_approved(&self) -> bool {
        self.review_decision == "APPROVED"
    }

    fn check_runs(&self) -> impl Iterator<Item = &CheckRun> {
        self.status_check_rollup
            .iter()
            .filter_map(StatusCheck::as_check_run)
    }

    fn ci_state(&self) -> CiState {
        let mut in_progress = false;
        for state in self.check_runs().map(CheckRun::state) {
            match state {
                CiState::Success => {
                    // no action possible yet
                }
                CiState::Incomplete => in_progress = true,
                CiState::Fail => return CiState::Fail,
            }
        }
        if in_progress {
            CiState::Incomplete
        } else {
            CiState::Success
        }
    }
}

fn local_branch_matches_remote(sh: &Shell, remote: &str, branch: &str) -> Result<bool> {
    let branch_sha = cmd!(sh, "git rev-parse {branch}")
        .read()
        .context("reading branch sha")?;
    let remote_branch_sha = cmd!(sh, "git rev-parse {remote}/{branch}")
        .read()
        .context("reading remote branch sha")?;
    Ok(branch_sha == remote_branch_sha)
}

struct RepoData {
    owner_login: String,
    default_branch: String,
}

fn get_repo_data(sh: &Shell) -> Result<RepoData> {
    let json = cmd!(sh, "gh repo view --json owner,name")
        .quiet()
        .read()
        .context("getting repo owner name")?;
    let value = serde_json::from_str::<Value>(&json).context("parsing gh repo data")?;
    let owner_login = value
        .pointer("/owner/login")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("malformed result when getting gh repo owner"))?
        .to_owned();
    let name = value
        .pointer("/name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("malformed result when getting gh repo name"))?
        .to_owned();

    let gql_query = format!("query {{ repository(owner:\"{owner_login}\", name:\"{name}\") {{ defaultBranchRef {{ name }} }} }}");
    let json = cmd!(sh, "gh api graphql -f query={gql_query}")
        .quiet()
        .read()
        .context("getting repo default branch")?;
    let value =
        serde_json::from_str::<Value>(&json).context("parsing gh repo default branch data")?;
    let default_branch = value
        .pointer("/data/repository/defaultBranchRef/name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("malformed result when getting gh repo default branch"))?
        .to_owned();

    Ok(RepoData {
        owner_login,
        default_branch,
    })
}

struct RemoteGuard<'a> {
    name: String,
    shell: &'a Shell,
}

impl<'a> RemoteGuard<'a> {
    fn new(shell: &'a Shell, name: String, url: &str) -> Result<Self> {
        cmd!(shell, "git remote add --no-fetch --no-tags {name} {url}")
            .run()
            .context("adding remote")?;
        Ok(Self { name, shell })
    }
}

impl Drop for RemoteGuard<'_> {
    fn drop(&mut self) {
        let name = &self.name;
        let _ = cmd!(&self.shell, "git remote remove {name}").run();
    }
}

struct PrData<'a> {
    fork_owner: Option<String>,
    remote: Option<RemoteGuard<'a>>,
    branch: String,
}

impl<'a> PrData<'a> {
    /// `fork`: `(head_owner, head_repo)`
    fn new(sh: &'a Shell, fork: Option<(&str, &str)>, branch: &str) -> Result<Self> {
        let mut remote = None;
        if let Some((owner, repo)) = fork {
            let name = owner.to_owned();
            let url_json = cmd!(sh, "gh repo view {owner}/{repo} --json sshUrl")
                .quiet()
                .read()
                .context("getting foreign ssh url")?;
            let url_value =
                serde_json::from_str::<Value>(&url_json).context("parsing foreign ssh url")?;
            let url = url_value
                .pointer("/sshUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("malformed foreign ssh url json"))?;
            remote = Some(RemoteGuard::new(sh, name, url)?);
        }

        let (fork_owner, _fork_repo) = fork.unzip();

        Ok(Self {
            fork_owner: fork_owner.map(ToOwned::to_owned),
            remote,
            branch: branch.to_owned(),
        })
    }

    fn from_branch(sh: &'a Shell, branch: &str) -> Result<Self> {
        Self::new(sh, None, branch)
    }

    /// Parse a branch or PR number into `Self`
    ///
    /// Accepts 3 formats:
    ///
    /// - `<integer>`: a PR number
    /// - `<string>`: a branch on the current remote
    /// - `<string>:<string>`: the owner of a fork, followed by the branch on that fork
    fn parse(sh: &'a Shell, branch_or_pr_number: &str, repo_data: &RepoData) -> Result<Self> {
        if branch_or_pr_number.parse::<u64>().is_ok() {
            let number = branch_or_pr_number;
            let json = cmd!(
                sh,
                "gh pr view {number} --json headRefName,headRepository,headRepositoryOwner"
            )
            .quiet()
            .read()
            .context("getting pr data")?;
            let value = serde_json::from_str::<Value>(&json).context("parsing pr data")?;
            let branch = value
                .pointer("/headRefName")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("github did not return headRefName in {json}"))?;
            let head_owner = value
                .pointer("/headRepositoryOwner/login")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("malformed response getting head repository owner"))?;
            let head_repo = value
                .pointer("/headRepository/name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("malformed response getting head repo"))?;
            let fork = (repo_data.owner_login != head_owner).then_some((head_owner, head_repo));
            Self::new(sh, fork, branch)
        } else if let Some((fork_owner, branch)) = branch_or_pr_number.split_once(':') {
            let json = cmd!(sh, "gh pr view {branch_or_pr_number} --json headRepository")
                .quiet()
                .read()
                .context("getting pr data")?;
            let value = serde_json::from_str::<Value>(&json).context("parsing pr data")?;
            let head_repo = value
                .pointer("/headRepository/name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("malformed response getting head repo"))?;
            Self::new(sh, Some((fork_owner, head_repo)), branch)
        } else {
            Self::from_branch(sh, branch_or_pr_number)
        }
    }

    fn qualified_branch(&self) -> Cow<'_, str> {
        if let Some(fork_owner) = self.fork_owner.as_deref() {
            format!("{fork_owner}:{}", self.branch).into()
        } else {
            (&self.branch).into()
        }
    }
}

fn poll_status(sh: &Shell, qualified_branch: &str) -> Result<Status> {
    let status = cmd!(
        sh,
        "gh pr view {qualified_branch} --json baseRefName,reviewDecision,statusCheckRollup"
    )
    .quiet()
    .read()
    .context("getting status from github")?;

    let status = serde_json::from_str::<Status>(&status).context("parsing github status")?;
    Ok(status)
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRun {
    database_id: u64,
    event: String,
    status: String,
    conclusion: String,
    workflow_database_id: u64,
    workflow_name: String,
}

fn list_runs(sh: &Shell, sha: &str) -> Result<Vec<WorkflowRun>> {
    let json = cmd!(
        sh,
        "gh run list --commit {sha} --limit 1000 --json databaseId,event,status,conclusion,workflowDatabaseId,workflowName"
    )
    .quiet()
    .read()
    .context("listing workflow runs")?;
    serde_json::from_str(&json).context("parsing workflow runs")
}

/// Cancel and delete the redundant `pull_request` workflow runs for `sha`.
///
/// When the rebased branch is pushed, github starts `pull_request` CI on its tip, which is exactly
/// the commit we then push to the base branch, where CI runs again. A `pull_request` run is
/// redundant if the same workflow also runs for the push to the base branch; workflows which only
/// run on `pull_request` are left alone, as they are the only CI coverage for the commit.
///
/// Merely cancelling a run would leave a "cancelled" check on the commit, which github renders as a
/// failure; deleting the run removes its checks from the commit entirely. Only runs which this
/// function cancelled, and which actually ended up cancelled, are deleted: a run which completed
/// on its own keeps its real result, whether success or failure.
fn remove_redundant_pr_runs(sh: &Shell, sha: &str, args: &Args) -> Result<()> {
    use std::collections::HashSet;

    let poll_interval = Duration::from_secs_f64(args.pr_ci_poll_interval);
    let timeout = Duration::from_secs_f64(args.pr_ci_timeout);

    let mut sp = Spinner::new(
        Spinners::Dots,
        "removing redundant pull_request CI runs...".into(),
    );
    let start = std::time::Instant::now();
    let mut seen = HashSet::new();
    // cancelled by us, not yet deleted or settled
    let mut pending = HashSet::new();
    let mut deleted = 0;
    let mut quiet_polls = 0;

    while quiet_polls < args.pr_ci_quiet_polls || !pending.is_empty() {
        if start.elapsed() > timeout {
            sp.stop_with_newline();
            bail!("timed out; some redundant pull_request runs for {sha} may remain");
        }

        let runs = list_runs(sh, sha)?;
        let mut new_runs = false;
        for run in &runs {
            new_runs |= seen.insert(run.database_id);
        }
        if new_runs {
            quiet_polls = 0;
        } else {
            quiet_polls += 1;
        }

        let push_workflows = runs
            .iter()
            .filter(|run| run.event == "push")
            .map(|run| run.workflow_database_id)
            .collect::<HashSet<_>>();

        for run in runs.iter().filter(|run| run.event == "pull_request") {
            let id = run.database_id.to_string();
            if pending.contains(&run.database_id) {
                if run.status != "completed" {
                    // still cancelling
                    continue;
                }
                pending.remove(&run.database_id);
                if run.conclusion == "cancelled" {
                    cmd!(sh, "gh run delete {id}")
                        .quiet()
                        .ignore_stdout()
                        .ignore_stderr()
                        .run()
                        .with_context(|| format!("deleting run {id}"))?;
                    deleted += 1;
                }
                // otherwise the run completed on its own before the cancellation took effect;
                // keep its real result
            } else if run.status != "completed"
                && push_workflows.contains(&run.workflow_database_id)
                // if cancelling fails (e.g. the run is just completing), we'll see it again next poll
                && cmd!(sh, "gh run cancel {id}")
                    .quiet()
                    .ignore_stdout()
                    .ignore_stderr()
                    .run()
                    .is_ok()
            {
                pending.insert(run.database_id);
                // clear the spinner's line first; it redraws itself on the next tick
                println!("\r\x1b[2Kcancelled {} (run {id})", run.workflow_name);
            }
        }

        std::thread::sleep(poll_interval);
    }

    sp.stop_with_newline();
    println!("removed {deleted} redundant pull_request CI run(s)");
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    let sh = Shell::new()?;
    ensure_tool(&sh, "git")?;
    ensure_tool(&sh, "gh")?;

    let current_branch = cmd!(sh, "git branch --show-current")
        .quiet()
        .read()
        .context("getting current branch")?;

    let repo_data = get_repo_data(&sh).context("getting repo data")?;

    let pr_data = match (args.branch_or_pr_number.as_deref(), current_branch.as_str()) {
        (None, branch) if branch == repo_data.default_branch => {
            bail!("on default branch; must specify the PR number or branch name to merge")
        }
        (None, _) => PrData::from_branch(&sh, &current_branch)?,
        (Some(branch), _) => PrData::parse(&sh, branch, &repo_data)?,
    };

    let branch = &pr_data.branch;
    let qualified_branch = pr_data.qualified_branch();
    let qualified_branch = qualified_branch.as_ref();
    let head_remote = pr_data
        .remote
        .as_ref()
        .map(|remote| remote.name.as_str())
        .unwrap_or(&args.remote);

    // get review and current ci status
    let mut status = poll_status(&sh, qualified_branch)?;
    if !status.is_approved() {
        bail!("{branch} has not been approved");
    }

    if args.wait_for_ci {
        // retry until success or fail
        let mut sp = Spinner::new(Spinners::Dots, "waiting for CI...".into());
        while status.ci_state() == CiState::Incomplete {
            std::thread::sleep(Duration::from_secs_f64(args.ci_poll_interval));
            status = poll_status(&sh, qualified_branch)?;
        }
        sp.stop_with_newline();
    }

    if !args.ignore_ci && status.ci_state() != CiState::Success {
        for non_success in status
            .check_runs()
            .filter(|check_run| !check_run.is_successy())
        {
            let state = non_success.state();
            let CheckRun {
                name,
                workflow_name,
                ..
            } = non_success;
            println!("{workflow_name} / {name}: {state:?}");
        }
        bail!("some ci checks are incomplete or unsuccessful");
    }

    if args.dry_run {
        println!("all checks OK but aborting due to dry run");
        return Ok(());
    }

    let remote = args.remote.as_str();

    // ensure that the branch is at the tip of its base for a linear history
    let base = status.base_ref_name;
    cmd!(sh, "git fetch --no-all --no-tags {head_remote} {branch}")
        .run()
        .context("git fetch")?;
    // try checking out a local branch
    if cmd!(sh, "git checkout --no-guess {branch}").run().is_err() {
        // try checking out a remote branch
        cmd!(
            sh,
            "git checkout --no-guess -b {branch} --track {head_remote}/{branch} --"
        )
        .run()
        .context("git checkout branch")?;
    }

    // Before we rebase, make sure that the state on the local branch corresponds to the one on
    // remote. Local branch state could differ if there was already a branch that wasn't in sync
    // with the remote. In this case we don't want to do a rebase and `push -f` as that would
    // overwrite the remote branch and merge local state, instead of remote.
    if !local_branch_matches_remote(&sh, head_remote, branch)? {
        bail!("local branch {branch} differs from remote branch {head_remote}/{branch}");
    }

    cmd!(sh, "git fetch {remote}")
        .run()
        .context(format!("fetching {remote}"))?;

    let rebase_result = if args.no_autosquash {
        cmd!(sh, "git rebase {remote}/{base}").run()
    } else {
        // the command is a little funky because autosquash is a noop on non-interactive rebase
        // but of course, we want a non-interactive rebase here
        // the solution is to pass a config which specifies a noop interactive editor
        cmd!(
            sh,
            "git -c sequence.editor=: rebase -i --autosquash {remote}/{base}"
        )
        .run()
    };
    if rebase_result.is_err() {
        cmd!(sh, "git rebase --abort")
            .run()
            .context("aborting rebase")?;
        bail!("{branch} did not cleanly rebase onto {remote}/{base}; do so manually and try again");
    }

    // if rebase moved the tip then force-push to ensure github is tracking the new history
    // this resets CI, but doesn't mess with the approvals. We can assume CI is OK, at this point
    let pushed_rebased_branch = !local_branch_matches_remote(&sh, head_remote, branch)?;
    if pushed_rebased_branch {
        cmd!(sh, "git push --force-with-lease {head_remote} {branch}")
            .run()
            .context("force-pushing branch")?;

        // Because we're pushing again to the remote base branch in a moment, let's wait, to let github
        // handle this push first. This is desirable, because checks get canceled and appear as failed
        // if we merge (and delete) the branch too quickly after updating it.
        std::thread::sleep(std::time::Duration::from_secs_f64(args.wait_after_rebase));
    }

    // we can now actually merge this to main without breaking anything
    cmd!(sh, "git checkout {base}")
        .run()
        .context("checking out base")?;
    cmd!(sh, "git merge {branch} --ff-only")
        .run()
        .context("performing ff-only merge to base")?;

    // in principle we can now just push; github has some magic to ensure that if you are pushing main
    // to a commit which is at the tip of an approved pr, then it counts it as a manual merge operation
    // and is permitted.
    //
    // sometimes it takes a few seconds for github to catch up, so in the event of a failure we try again
    // a bit later.
    let push_result = cmd!(sh, "git push {remote} {base}").run();
    if push_result.is_err() {
        println!("this is normal; retrying in {}s", args.push_retry_interval);
        std::thread::sleep(std::time::Duration::from_secs_f64(args.push_retry_interval));
        cmd!(sh, "git push {remote} {base}")
            .run()
            .context("2nd attempt to push to base")?;
    }

    if pushed_rebased_branch && !args.keep_pr_ci {
        let sha = cmd!(sh, "git rev-parse {base}")
            .quiet()
            .read()
            .context("reading merged sha")?;
        // the merge has already happened; failing to clean up is not worth failing the program over
        if let Err(err) = remove_redundant_pr_runs(&sh, &sha, &args) {
            eprintln!("warning: failed to remove redundant pull_request CI runs: {err:#}");
        }
    }

    if !args.retain_branch {
        cmd!(sh, "git branch -D {branch}")
            .run()
            .context("removing merged branch")?;
    }

    Ok(())
}
