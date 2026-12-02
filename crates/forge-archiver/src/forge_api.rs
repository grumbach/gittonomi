//! The archiver -> forge seam (Gitea-shaped).

use std::future::Future;

use forge_archive::mirror::RemoteSource;

/// Forge repository metadata used by the archiver (`GET /repositories/{id}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// Stable numeric id.
    pub id: u64,
    /// `owner/name`.
    pub full_name: String,
    /// Visibility.
    pub private: bool,
    /// Default branch name (without `refs/heads/`).
    pub default_branch: String,
}

/// One file attached to a release (Gitea `Attachment` of a `Release`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// Release id.
    pub release_id: u64,
    /// Release tag.
    pub tag: String,
    /// Release title.
    pub release_name: String,
    /// Attachment id.
    pub asset_id: u64,
    /// Attachment UUID (Gitea's storage and download key).
    pub uuid: String,
    /// File name.
    pub name: String,
    /// Size in bytes, as the forge reports it.
    pub size: u64,
    /// Whether its release is a draft (the forge shows drafts only to those
    /// who can write to the repository). Unknown counts as a draft.
    pub draft: bool,
}

/// Is `s` a canonical lower-case UUID (`8-4-4-4-12` hex)? Only such UUIDs
/// are ever put in a download URL or a file name.
#[must_use]
pub fn valid_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && s.bytes()
            .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Caller permission on a repository (`permissions` of `GET /repos/{o}/{r}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    /// No access.
    None,
    /// Pull.
    Read,
    /// Push.
    Write,
    /// Admin.
    Admin,
}

/// Forge call failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeError {
    /// Repository (or user) does not exist.
    #[error("not found")]
    NotFound,
    /// Token rejected.
    #[error("unauthorized")]
    Unauthorized,
    /// Forge unreachable.
    #[error("forge unavailable: {0}")]
    Unavailable(String),
    /// Anything else.
    #[error("forge error: {0}")]
    Other(String),
}

/// A repository's default branch as anyone reads it ([`ForgeApi::public_head`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicHead {
    /// The repository's id, as anonymous readers see it.
    pub id: u64,
    /// Its full name (`owner/name`), as anonymous readers see it.
    pub full_name: String,
    /// The default branch's name.
    pub branch: String,
    /// The commit it points at (`None`: no such branch, an empty repository).
    pub tip: Option<String>,
}

/// What the archiver needs from a forge.
pub trait ForgeApi: Send + Sync {
    /// Identifier of this forge instance (part of every archive id).
    fn instance_id(&self) -> String;
    /// Repository metadata by stable id (service credentials).
    fn repo_by_id(&self, id: u64) -> impl Future<Output = Result<RepoInfo, ForgeError>> + Send;
    /// Git source for the repository: configured origin + service credentials.
    ///
    /// # Errors
    /// [`ForgeError`] if no safe source can be built.
    fn git_source(&self, info: &RepoInfo) -> Result<RemoteSource, ForgeError>;
    /// The caller's permission, asked **with the caller's own token**.
    fn permission(
        &self,
        caller_token: &str,
        full_name: &str,
    ) -> impl Future<Output = Result<Permission, ForgeError>> + Send;
    /// The repository's default branch and the commit it points at, as
    /// anyone reads them from the forge now, signed in or not (`None`:
    /// anonymous readers cannot read the repository: it is private, or
    /// hidden through its owner). A public zip only ever holds this commit.
    fn public_head(
        &self,
        info: &RepoInfo,
    ) -> impl Future<Output = Result<Option<PublicHead>, ForgeError>> + Send;
    /// Whether the forge says this repository's Git working copy is missing (it
    /// answers 503 for that, as it does when merely busy; this tells them apart).
    fn working_copy_missing(&self, _info: &RepoInfo) -> impl Future<Output = bool> + Send {
        async { false }
    }
    /// Ids of every repository the service account can see (reconciliation
    /// discovery, so a repository whose first hook call was lost is still found).
    fn list_repo_ids(&self) -> impl Future<Output = Result<Vec<u64>, ForgeError>> + Send {
        async { Ok(Vec::new()) }
    }
    /// The forge's permanent id of the user or organization now named
    /// `login` (`None`: no such account). Archive accounts (budgets and
    /// payment history) are bound to it, because names can be changed and
    /// reused. Default: `None` (forges without such ids: nothing bound).
    fn account_id(
        &self,
        _login: &str,
    ) -> impl Future<Output = Result<Option<u64>, ForgeError>> + Send {
        async { Ok(None) }
    }
    /// Every file attached to the repository's releases, drafts included
    /// (service credentials). Default: none (forges without releases).
    fn release_assets(
        &self,
        _info: &RepoInfo,
    ) -> impl Future<Output = Result<Vec<ReleaseAsset>, ForgeError>> + Send {
        async { Ok(Vec::new()) }
    }
    /// The bytes of one release asset, at most `max_bytes` (service
    /// credentials). Default: not found.
    fn download_asset(
        &self,
        _info: &RepoInfo,
        _asset: &ReleaseAsset,
        _max_bytes: u64,
    ) -> impl Future<Output = Result<Vec<u8>, ForgeError>> + Send {
        async { Err(ForgeError::NotFound) }
    }
    /// Post a commit status (service credentials).
    fn post_status(
        &self,
        full_name: &str,
        sha: &str,
        state: &str,
        description: &str,
    ) -> impl Future<Output = Result<(), ForgeError>> + Send;
}
