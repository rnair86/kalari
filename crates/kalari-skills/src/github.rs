//! Downloads from the GitHub REST API. No `git` or `npx` process is ever started.

use crate::error::SkillError;
use crate::lifecycle::SkillFetcher;
use reqwest::{Client, Response, header};
use std::time::Duration;

const MAX_DOWNLOAD_BYTES: usize = 50 * 1024 * 1024;

pub struct GitHubFetcher {
    client: Client,
}

fn network(err: reqwest::Error) -> SkillError {
    SkillError::Invalid(format!("GitHub request failed: {err}"))
}

impl GitHubFetcher {
    pub fn new() -> Result<Self, SkillError> {
        let client = Client::builder()
            .user_agent("kalari")
            .https_only(true)
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(network)?;
        Ok(Self { client })
    }

    async fn get(&self, url: String, accept: &str) -> Result<Response, SkillError> {
        let response = self
            .client
            .get(url)
            .header(header::ACCEPT, accept)
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SkillError::Invalid(format!(
                "GitHub returned {status}; check the repository and ref (only public repositories are supported)"
            )));
        }
        Ok(response)
    }
}

async fn read_capped(mut response: Response) -> Result<Vec<u8>, SkillError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
            return Err(SkillError::Invalid("the download is too large".to_string()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl SkillFetcher for GitHubFetcher {
    async fn resolve_commit(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> Result<String, SkillError> {
        let url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{git_ref}");
        let body = read_capped(self.get(url, "application/vnd.github.sha").await?).await?;
        Ok(String::from_utf8_lossy(&body).trim().to_string())
    }

    async fn tarball(&self, owner: &str, repo: &str, commit: &str) -> Result<Vec<u8>, SkillError> {
        let url = format!("https://api.github.com/repos/{owner}/{repo}/tarball/{commit}");
        read_capped(self.get(url, "application/vnd.github+json").await?).await
    }
}
