//! Downloading a repository, for the phone and tablet app.

use std::sync::Arc;
use std::time::Instant;

use gitsanity::fetch;

use crate::{Res, failed};

/// One thing a download is working on. `total` is 0 while the end is unknown.
#[derive(uniffi::Record)]
pub struct DownloadTask {
    pub name: String,
    pub done: u64,
    pub total: u64,
}

#[derive(uniffi::Record)]
pub struct DownloadReport {
    pub head: String,
    pub refs: u32,
    pub seconds: f64,
    /// False when an update found nothing new on the branch being read.
    pub changed: bool,
}

/// A download of one repository. [`Download::run`] blocks, so call it off the
/// main thread; [`Download::tasks`] and [`Download::cancel`] are safe to call
/// from any other thread while it runs.
#[derive(uniffi::Object)]
pub struct Download {
    inner: fetch::Download,
}

#[uniffi::export]
impl Download {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Download {
            inner: fetch::Download::new(),
        })
    }

    /// Fetch all of `url` into a new bare repository at `dest` (which must not
    /// exist). `token` is an access token for a private project.
    pub fn run(&self, url: String, dest: String, token: Option<String>) -> Res<DownloadReport> {
        let started = Instant::now();
        let done = self
            .inner
            .run(&url, std::path::Path::new(&dest), token.as_deref())
            .map_err(failed)?;
        Ok(DownloadReport {
            head: done.head,
            refs: done.refs as u32,
            seconds: started.elapsed().as_secs_f64(),
            changed: done.changed,
        })
    }

    /// Bring a repository made by [`Download::run`] up to date, fetching only
    /// what is new. `repo` is its folder.
    pub fn update(&self, repo: String, token: Option<String>) -> Res<DownloadReport> {
        let started = Instant::now();
        let done = self
            .inner
            .update(std::path::Path::new(&repo), token.as_deref())
            .map_err(failed)?;
        Ok(DownloadReport {
            head: done.head,
            refs: done.refs as u32,
            seconds: started.elapsed().as_secs_f64(),
            changed: done.changed,
        })
    }

    pub fn tasks(&self) -> Vec<DownloadTask> {
        self.inner
            .tasks()
            .into_iter()
            .map(|t| DownloadTask {
                name: t.name,
                done: t.done,
                total: t.total.unwrap_or(0),
            })
            .collect()
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }
}
