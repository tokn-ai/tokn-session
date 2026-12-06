//! Explicitly leased creation and updates of a worker branch on GitHub.
use std::{
  io::Read,
  path::Path,
  process::{Command, ExitStatus, Stdio},
  sync::mpsc::{self, TryRecvError},
  thread,
  time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use uuid::Uuid;

use super::{LOCAL_REFS, WorktreeTarget, git_command, github_slug, validate_remote_name};

const LOCAL_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_OUTPUT: u64 = 64 * 1024;

pub(crate) struct PublicationRemote {
  push_url: String,
}

pub(crate) fn discover(worktree: &Path, remote: &str, repository: &str) -> Result<PublicationRemote> {
  validate_remote_name(remote)?;
  crate::forge::validate_repository(repository)?;
  let fetch = local_output(worktree, &["remote", "get-url", "--all", "--", remote])?;
  let push = local_output(worktree, &["remote", "get-url", "--push", "--all", "--", remote])?;
  let fetch_url = single_url(&fetch)?;
  let push_url = single_url(&push)?;
  for url in [fetch_url, push_url] {
    ensure!(
      github_slug(url)?.eq_ignore_ascii_case(repository),
      "The fetch and push destinations must both match the linked GitHub repository"
    );
  }
  Ok(PublicationRemote {
    push_url: push_url.into(),
  })
}

impl PublicationRemote {
  pub(crate) fn read_heads(&self, worktree: &Path, base_branch: &str, head_branch: &str) -> Result<(String, String)> {
    let (base, head) = self.read_opening_heads(worktree, base_branch, head_branch)?;
    Ok((base, head.context("The exact remote head branch was not found")?))
  }

  pub(crate) fn read_opening_heads(
    &self,
    worktree: &Path,
    base_branch: &str,
    head_branch: &str,
  ) -> Result<(String, Option<String>)> {
    let base = branch_ref(worktree, base_branch)?;
    let head = branch_ref(worktree, head_branch)?;
    ensure!(base != head, "The pull request must use a distinct head branch");
    let (mut command, endpoint) = self.network_command(worktree);
    command.args(["ls-remote", "--exit-code", "--refs", "--", &endpoint, &base, &head]);
    let (status, result) =
      capture(&mut command, REMOTE_TIMEOUT).context("Could not confirm the linked GitHub branches")?;
    ensure!(status.success(), "Could not read the exact GitHub branch heads");
    opening_heads(&result, &base, &head)
  }

  pub(crate) fn push(&self, worktree: &Path, head_branch: &str, previous: &str, commit: &str) -> Result<()> {
    let head = branch_ref(worktree, head_branch)?;
    verify_ancestry(worktree, previous, commit)?;
    self.push_leased(worktree, &head, previous, commit)
  }

  pub(crate) fn push_new(&self, worktree: &Path, head_branch: &str, base_commit: &str, commit: &str) -> Result<()> {
    let head = branch_ref(worktree, head_branch)?;
    verify_ancestry(worktree, base_commit, commit)?;
    // An explicitly empty expectation allows Git to create this ref only
    // when it does not exist. The selected base anchors ancestry, not the lease.
    self.push_leased(worktree, &head, "", commit)
  }

  fn push_leased(&self, worktree: &Path, head: &str, expected: &str, commit: &str) -> Result<()> {
    let (mut command, endpoint) = self.network_command(worktree);
    command.args(push_arguments(&endpoint, head, expected, commit));
    let (status, _) =
      capture(&mut command, REMOTE_TIMEOUT).context("Git did not confirm publication of the exact revision")?;
    ensure!(
      status.success(),
      "Git did not confirm the leased branch update; inspect the remote before retrying"
    );
    Ok(())
  }

  fn network_command(&self, worktree: &Path) -> (Command, String) {
    // Feed one fresh alias through Git's rewrite pass. The resulting validated
    // URL is used literally, independent of subsequent edits to the named remote.
    let endpoint = format!("swarm-publication-{}://", Uuid::new_v4());
    let mut command = safe_command(worktree);
    command.args([
      "-c",
      &format!("url.{}.insteadOf={endpoint}", self.push_url),
      "-c",
      &format!("url.{}.pushInsteadOf={endpoint}", self.push_url),
    ]);
    if self.push_url.starts_with("https://") {
      command.env("GIT_ALLOW_PROTOCOL", "https").args([
        "-c",
        &format!("http.{}.followRedirects=false", self.push_url),
        "-c",
        &format!("http.{}.sslVerify=true", self.push_url),
      ]);
    } else {
      command.env("GIT_ALLOW_PROTOCOL", "ssh");
    }
    (command, endpoint)
  }
}

pub(crate) fn verify_fast_forward(target: &WorktreeTarget, previous: &str, commit: &str) -> Result<()> {
  ensure!(
    !target.dirty && target.head == commit,
    "The clean worker checkout no longer matches the selected revision"
  );
  verify_ancestry(&target.worktree, previous, commit)
}

fn verify_ancestry(worktree: &Path, previous: &str, commit: &str) -> Result<()> {
  ensure!(
    github_sha(previous) && github_sha(commit) && previous != commit,
    "Select two distinct full GitHub commit IDs"
  );
  // A local graft may invent parent links even with replace refs disabled.
  let grafts = tempfile::NamedTempFile::new().context("Could not isolate the Git ancestry check")?;
  for sha in [previous, commit] {
    let output = local_output(worktree, &["cat-file", "-t", sha])?;
    ensure!(
      output == b"commit\n",
      "Publication requires both selected commits in the local checkout"
    );
  }
  let (status, _) = capture(
    safe_command(worktree)
      .env("GIT_GRAFT_FILE", grafts.path())
      .args(["merge-base", "--is-ancestor", previous, commit]),
    LOCAL_TIMEOUT,
  )?;
  ensure!(
    status.success(),
    "The selected commit is not a verified fast-forward of the remote head"
  );
  Ok(())
}

fn branch_ref(worktree: &Path, branch: &str) -> Result<String> {
  let reference = format!("{LOCAL_REFS}{branch}");
  let (status, _) = capture(
    safe_command(worktree).args(["check-ref-format", &reference]),
    LOCAL_TIMEOUT,
  )?;
  ensure!(status.success(), "Specify an exact Git branch name");
  Ok(reference)
}

fn github_sha(value: &str) -> bool {
  value.len() == 40
    && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    && value.bytes().any(|byte| byte != b'0')
}

fn single_url(output: &[u8]) -> Result<&str> {
  let mut urls = std::str::from_utf8(output)?.lines();
  let url = urls
    .next()
    .filter(|url| !url.is_empty())
    .context("Missing an effective Git remote destination")?;
  ensure!(
    urls.next().is_none(),
    "Publication requires exactly one effective URL per Git remote direction"
  );
  Ok(url)
}

fn opening_heads(output: &[u8], base_ref: &str, head_ref: &str) -> Result<(String, Option<String>)> {
  let mut base = None;
  let mut head = None;
  for line in std::str::from_utf8(output)?.lines() {
    let (sha, reference) = line.split_once('\t').context("Invalid Git branch observation")?;
    let slot = match reference {
      reference if reference == base_ref => &mut base,
      reference if reference == head_ref => &mut head,
      _ => bail!("Git reported an unrelated remote ref"),
    };
    ensure!(
      github_sha(sha) && slot.replace(sha.into()).is_none(),
      "Invalid or duplicate Git branch head"
    );
  }
  Ok((base.context("The exact remote base branch was not found")?, head))
}

fn push_arguments(endpoint: &str, head: &str, expected: &str, commit: &str) -> Vec<String> {
  let mut args = [
    "-c",
    "push.pushOption=",
    "push",
    "--porcelain",
    "--no-mirror",
    "--no-follow-tags",
    "--no-recurse-submodules",
    "--no-signed",
  ]
  .map(str::to_owned)
  .to_vec();
  args.push(format!("--force-with-lease={head}:{expected}"));
  args.extend(["--".into(), endpoint.into(), format!("{commit}:{head}")]);
  args
}

fn safe_command(worktree: &Path) -> Command {
  let mut command = git_command(worktree);
  command
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_ALLOW_PROTOCOL", "")
    .env("GIT_TRACE", "0")
    .env("GIT_TRACE_PACKET", "0")
    .env("GIT_TRACE_CURL", "0")
    .env("GIT_TRACE2", "0")
    .env("GIT_TRACE2_EVENT", "0")
    .env("GIT_TRACE2_PERF", "0")
    .env_remove("GIT_CURL_VERBOSE")
    .env_remove("GIT_SSL_NO_VERIFY");
  command
}

fn local_output(worktree: &Path, args: &[&str]) -> Result<Vec<u8>> {
  let (status, output) = capture(safe_command(worktree).args(args), LOCAL_TIMEOUT)?;
  ensure!(
    status.success(),
    "Git could not verify the local publication configuration"
  );
  Ok(output)
}

fn capture(command: &mut Command, timeout: Duration) -> Result<(ExitStatus, Vec<u8>)> {
  let mut child = command
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .context("Could not start Git publication command")?;
  let stdout = child.stdout.take().expect("piped Git stdout");
  let (send, receive) = mpsc::sync_channel(1);
  thread::spawn(move || {
    let mut output = Vec::new();
    let result = stdout.take(MAX_OUTPUT + 1).read_to_end(&mut output).map(|_| output);
    let _ = send.send(result);
  });
  let deadline = Instant::now() + timeout;
  let mut output = None;
  let result = loop {
    if output.is_none() {
      match receive.try_recv() {
        Ok(Ok(bytes)) if bytes.len() as u64 <= MAX_OUTPUT => output = Some(bytes),
        Ok(Ok(_)) => break Err(anyhow::anyhow!("Git publication output exceeded its size limit")),
        Ok(Err(error)) => break Err(error.into()),
        Err(TryRecvError::Disconnected) => break Err(anyhow::anyhow!("Git publication output was interrupted")),
        Err(TryRecvError::Empty) => {}
      }
    }
    match child.try_wait() {
      Ok(Some(status)) if output.is_some() => break Ok((status, output.take().unwrap())),
      Ok(_) => {}
      Err(error) => break Err(error.into()),
    }
    if Instant::now() >= deadline {
      break Err(anyhow::anyhow!("Git publication command timed out"));
    }
    thread::sleep(Duration::from_millis(10));
  };
  if result.is_err() {
    let _ = child.kill();
    let _ = child.wait();
  }
  result
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixture_git(worktree: &Path, args: &[&str]) -> Result<String> {
    let output = git_command(worktree)
      .args([
        "-c",
        "user.name=Publication Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
      ])
      .args(args)
      .output()?;
    ensure!(
      output.status.success(),
      "Fixture Git failed: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().into())
  }

  #[test]
  fn discovery_requires_one_effective_url_per_direction_and_the_linked_repository() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    fixture_git(path, &["init"])?;
    fixture_git(
      path,
      &["remote", "add", "origin", "https://github.com/example/repo.git"],
    )?;
    fixture_git(
      path,
      &[
        "remote",
        "set-url",
        "--push",
        "origin",
        "git@github.com:example/repo.git",
      ],
    )?;
    let remote = discover(path, "origin", "Example/Repo")?;
    assert_eq!(remote.push_url, "git@github.com:example/repo.git");
    assert!(discover(path, "origin", "example/other").is_err());
    fixture_git(
      path,
      &[
        "config",
        "--add",
        "remote.origin.pushurl",
        "git@github.com:example/repo.git",
      ],
    )?;
    assert!(discover(path, "origin", "example/repo").is_err());
    fixture_git(path, &["config", "--unset-all", "remote.origin.pushurl"])?;
    fixture_git(
      path,
      &[
        "config",
        "--add",
        "url.git@github.com:fixture/.pushInsteadOf",
        "https://github.com/example/",
      ],
    )?;
    assert!(discover(path, "origin", "example/repo").is_err());
    Ok(())
  }

  #[test]
  fn observes_one_exact_base_and_head_in_either_order() -> Result<()> {
    let base = "a".repeat(40);
    let head = "b".repeat(40);
    let base_ref = "refs/heads/dev";
    let head_ref = "refs/heads/work";
    let complete = format!("{head}\t{head_ref}\n{base}\t{base_ref}\n");
    assert_eq!(
      opening_heads(complete.as_bytes(), base_ref, head_ref)?,
      (base.clone(), Some(head.clone()))
    );
    assert_eq!(
      opening_heads(format!("{base}\t{base_ref}\n").as_bytes(), base_ref, head_ref)?,
      (base.clone(), None)
    );
    for invalid in [
      format!("{complete}{head}\t{head_ref}\n"),
      format!("{complete}{base}\t{base_ref}\n"),
      format!("{complete}{head}\trefs/tags/work\n"),
      format!("{head}\t{head_ref}\n"),
      format!("{base}\t{base_ref}\ninvalid\t{head_ref}\n"),
      format!("{}\t{base_ref}\n{head}\t{head_ref}\n", "0".repeat(40)),
    ] {
      assert!(opening_heads(invalid.as_bytes(), base_ref, head_ref).is_err());
    }
    Ok(())
  }

  #[test]
  fn refuses_ancestry_invented_by_a_local_graft() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    fixture_git(path, &["init", "-b", "dev"])?;
    fixture_git(path, &["commit", "--allow-empty", "-m", "initial"])?;
    let base = fixture_git(path, &["rev-parse", "HEAD"])?;
    fixture_git(path, &["switch", "-c", "independent"])?;
    fixture_git(path, &["commit", "--allow-empty", "-m", "independent revision"])?;
    let other = fixture_git(path, &["rev-parse", "HEAD"])?;
    fixture_git(path, &["switch", "-c", "work", &base])?;
    fixture_git(path, &["commit", "--allow-empty", "-m", "reviewed revision"])?;
    let head = fixture_git(path, &["rev-parse", "HEAD"])?;
    std::fs::write(path.join(".git/info/grafts"), format!("{head} {other}\n"))?;
    verify_ancestry(path, &base, &head)?;
    assert!(verify_ancestry(path, &other, &head).is_err());
    Ok(())
  }

  #[cfg(unix)]
  #[test]
  fn leased_push_honors_the_hook_and_only_creates_or_updates_the_exact_ref() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    std::fs::create_dir_all(&scratch)?;
    let directory = tempfile::tempdir_in(scratch)?;
    let source = directory.path().join("source");
    let remote = directory.path().join("remote.git");
    std::fs::create_dir(&source)?;
    fixture_git(&source, &["init", "-b", "dev"])?;
    fixture_git(&source, &["commit", "--allow-empty", "-m", "initial"])?;
    let old = fixture_git(&source, &["rev-parse", "HEAD"])?;
    fixture_git(&source, &["switch", "-c", "work"])?;
    fixture_git(&source, &["clone", "--bare", "--", ".", remote.to_str().unwrap()])?;
    fixture_git(&source, &["commit", "--allow-empty", "-m", "candidate"])?;
    let candidate = fixture_git(&source, &["rev-parse", "HEAD"])?;
    fixture_git(&source, &["tag", "-am", "fixture tag", "unpublished"])?;
    fixture_git(&source, &["config", "push.followTags", "true"])?;
    fixture_git(&source, &["config", "push.pushOption", "inherited-option"])?;
    fixture_git(
      &source,
      &["config", "url.ssh://fixture.invalid/.insteadOf", "git@github.com:"],
    )?;
    let ssh = directory.path().join("ssh-fixture");
    std::fs::write(
      &ssh,
      "#!/bin/sh\nset -eu\ntest \"$1\" = 'git@github.com'\ncase \"$2\" in\n  \"git-receive-pack 'example/repo.git'\") exec git receive-pack \"$SWARM_TEST_REMOTE\" ;;\n  \"git-upload-pack 'example/repo.git'\") exec git upload-pack \"$SWARM_TEST_REMOTE\" ;;\n  *) exit 11 ;;\nesac\n",
    )?;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700))?;
    let hook = source.join(".git/hooks/pre-push");
    fixture_git(&source, &["config", "core.hooksPath", ".git/hooks"])?;
    std::fs::write(&hook, "#!/bin/sh\nprintf '%s\n' \"$2\" >> \"$SWARM_TEST_HOOK\"\n")?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))?;
    let hook_result = directory.path().join("hook.log");
    let destination = PublicationRemote {
      push_url: "git@github.com:example/repo.git".into(),
    };
    let network = || {
      let (mut command, endpoint) = destination.network_command(&source);
      command
        .env("GIT_SSH_COMMAND", &ssh)
        .env("GIT_SSH_VARIANT", "simple")
        .env("SWARM_TEST_REMOTE", &remote)
        .env("SWARM_TEST_HOOK", &hook_result);
      (command, endpoint)
    };
    let publish = |branch: &str, expected: &str, head: &str| {
      let (mut command, endpoint) = network();
      capture(
        command.args(push_arguments(&endpoint, branch, expected, head)),
        REMOTE_TIMEOUT,
      )
    };
    let read = |branch: &str| {
      let base = "refs/heads/dev";
      let (mut command, endpoint) = network();
      let (status, output) = capture(
        command.args(["ls-remote", "--exit-code", "--refs", "--", &endpoint, base, branch]),
        REMOTE_TIMEOUT,
      )?;
      ensure!(status.success(), "The test could not read remote branches");
      opening_heads(&output, base, branch)
    };
    verify_ancestry(&source, &old, &candidate)?;
    assert!(verify_ancestry(&source, &old, &old).is_err());
    assert!(publish("refs/heads/work", &old, &candidate)?.0.success());
    assert_eq!(fixture_git(&remote, &["rev-parse", "refs/heads/work"])?, candidate);
    assert_eq!(fixture_git(&remote, &["rev-parse", "refs/heads/dev"])?, old);
    assert_eq!(fixture_git(&remote, &["tag", "--list"])?, "");
    assert_eq!(
      std::fs::read_to_string(&hook_result)?,
      "git@github.com:example/repo.git\n"
    );
    fixture_git(&source, &["commit", "--allow-empty", "-m", "later candidate"])?;
    let later = fixture_git(&source, &["rev-parse", "HEAD"])?;
    assert!(!publish("refs/heads/work", &old, &later)?.0.success());
    assert_eq!(read("refs/heads/work")?, (old.clone(), Some(candidate.clone())));

    let opening = "refs/heads/opening";
    assert_eq!(read(opening)?, (old.clone(), None));
    assert!(publish(opening, "", &candidate)?.0.success());
    // A later commit is a fast-forward, so the rejection proves the empty
    // expectation blocked it instead of an ancestry check blocking it.
    verify_ancestry(&source, &candidate, &later)?;
    assert!(!publish(opening, "", &later)?.0.success());
    assert_eq!(read(opening)?, (old.clone(), Some(candidate.clone())));
    assert_eq!(
      fixture_git(&remote, &["for-each-ref", "--format=%(refname) %(objectname)"])?,
      format!("refs/heads/dev {old}\n{opening} {candidate}\nrefs/heads/work {candidate}")
    );
    Ok(())
  }
}
