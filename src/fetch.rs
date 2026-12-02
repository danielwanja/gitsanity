//! Download a repository over HTTPS, with no git program: the phone and
//! tablet app has none to call. The result is a bare repository, which is all
//! the index needs.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use gix::progress::prodash::tree::Root;

/// Writing to a connection the other side has closed raises SIGPIPE, which
/// ends the process unless it is ignored. A Rust program ignores it from the
/// start; an app that only links this library does not, and a server (or the
/// local `git` that serves a `file://` download) closing first would take the
/// whole app down. Ignored, the write fails with an error like any other.
fn ignore_broken_pipes() {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        const SIGPIPE: i32 = 13;
        const SIG_IGN: usize = 1;
        // SAFETY: setting a signal's disposition to "ignore" is async-signal-safe
        // and has no handler to run.
        unsafe { signal(SIGPIPE, SIG_IGN) };
    }
}

/// One line of what a download is doing: "read pack 12,345,678", "resolving 4,000 of 9,164".
pub struct Task {
    pub name: String,
    pub done: u64,
    /// None while the end is not known (bytes received have no total).
    pub total: Option<u64>,
}

#[derive(Debug)]
pub struct Outcome {
    pub head: String,
    pub refs: usize,
}

/// A download that can be watched and stopped from another thread.
pub struct Download {
    root: Arc<Root>,
    interrupt: Arc<AtomicBool>,
}

impl Default for Download {
    fn default() -> Self {
        Self::new()
    }
}

impl Download {
    pub fn new() -> Self {
        Download {
            root: Root::new(),
            interrupt: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Ask a running [`Download::run`] to stop; it returns an error soon after.
    pub fn cancel(&self) {
        self.interrupt.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.interrupt.load(Ordering::Relaxed)
    }

    /// What is being worked on right now, outermost first.
    pub fn tasks(&self) -> Vec<Task> {
        let mut snapshot = Vec::new();
        self.root.sorted_snapshot(&mut snapshot);
        snapshot
            .into_iter()
            .filter_map(|(_, task)| {
                let value = task.progress?;
                Some(Task {
                    name: task.name,
                    done: value.step.load(Ordering::Relaxed) as u64,
                    total: value.done_at.map(|n| n as u64),
                })
            })
            .collect()
    }

    /// Fetch everything `url` has into a new bare repository at `dest`, which
    /// must not exist yet. `token` is an access token for a private project,
    /// sent as the password of the user `oauth2` (what GitLab and GitHub both
    /// accept); it is never written into the repository's configuration.
    pub fn run(&self, url: &str, dest: &Path, token: Option<&str>) -> Result<Outcome> {
        ignore_broken_pipes();
        if dest.exists() {
            bail!("{} already exists", dest.display());
        }
        let mut prepare = gix::prepare_clone_bare(url, dest)
            .with_context(|| format!("cannot start a download of {url}"))?;
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            let token = token.to_owned();
            prepare = prepare.configure_connection(move |connection| {
                let token = token.clone();
                connection.set_credentials(move |action| {
                    use gix::credentials::helper::Action;
                    Ok(match action {
                        Action::Get(context) => Some(gix::credentials::protocol::Outcome {
                            identity: gix::sec::identity::Account {
                                username: "oauth2".into(),
                                password: token.clone(),
                                oauth_refresh_token: None,
                            },
                            next: context.into(),
                        }),
                        // Nothing is stored, so there is nothing to approve or erase.
                        Action::Store(_) | Action::Erase(_) => None,
                    })
                });
                Ok(())
            });
        }
        let progress = self.root.add_child("download");
        let (repo, outcome) = prepare.fetch_only(progress, &self.interrupt).map_err(|e| {
            if self.cancelled() {
                anyhow::anyhow!("download cancelled")
            } else {
                anyhow::Error::new(e).context(format!("could not download {url}"))
            }
        })?;
        let head = repo
            .head_id()
            .context("the repository has no commits")?
            .to_hex()
            .to_string();
        Ok(Outcome {
            head,
            refs: outcome.ref_map.mappings.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git is installed");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A download from a folder on this machine goes through the same code as
    /// one from a server, only the transport differs.
    #[test]
    fn downloads_a_repository_that_the_index_can_read() {
        let source = tempfile::tempdir().unwrap();
        let d = source.path();
        git(d, &["init", "-q", "-b", "main"]);
        for n in 1..=3 {
            std::fs::write(d.join("a.txt"), "line\n".repeat(n)).unwrap();
            git(d, &["add", "."]);
            git(d, &["commit", "-q", "-m", &format!("change {n}")]);
        }
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("copy.git");

        let download = Download::new();
        let url = format!("file://{}", d.display());
        let done = download.run(&url, &dest, None).unwrap();
        assert_eq!(done.head.len(), 40);
        assert!(!download.cancelled());

        let info = crate::store::open(&dest, None).unwrap();
        let (store, _) =
            crate::store::index(&info, &crate::git::Progress::default(), true, |_| {}).unwrap();
        assert_eq!(store.len(), 3);

        // The destination must be new: a second download there is refused.
        assert!(Download::new().run(&url, &dest, None).is_err());
    }

    #[test]
    fn a_cancelled_download_says_so() {
        let out = tempfile::tempdir().unwrap();
        let download = Download::new();
        download.cancel();
        let error = download
            .run(
                "file:///nowhere/at/all.git",
                &out.path().join("x.git"),
                None,
            )
            .unwrap_err();
        assert!(download.cancelled());
        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
    }
}
