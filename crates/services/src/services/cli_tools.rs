//! App-managed CLI tool installer.
//!
//! Installs a curated, version-pinned catalog of vendor CLI tools (aws, az,
//! op, gam, mgc-beta, acli, gws, graph-powershell-1.0) into the single
//! app-owned directory `assets::cli_tools_dir()`. Only `cli-tools/bin` is
//! ever exposed on spawned agents' PATH, and it is appended after host paths
//! so a host-provided copy (e.g. from nix) always wins over an app-installed
//! one.
//!
//! Install is atomic with respect to agents: download + extraction happen
//! under `.staging/`, the version directory is renamed into place, and the
//! `bin/` symlink is swapped last (symlink + rename). A crash at any point
//! leaves either the previous install fully working or no symlink at all —
//! never a half-written binary on PATH.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OwnedMutexGuard};
use ts_rs::TS;
use utils::{
    agent_tools::{
        self, AgentToolCheck, CHECK_MODE_ENV, RUNTIME_DEPENDENCY_MESSAGE_PREFIX,
        RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT,
    },
    assets::cli_tools_dir,
    shell::resolve_executable_path,
};

use crate::services::entra_mint;

// Version pins. Bumping a version REQUIRES refreshing the matching
// per-platform sha256 pins below — a stale hash makes installs fail loudly
// (nothing is written), it never installs an unverified artifact. The
// renovate custom manager opens bump PRs; they are labeled needs-review so a
// human refreshes the hashes before merge (see renovate.json).

// renovate: datasource=github-tags depName=aws/aws-cli
const AWS_CLI_VERSION: &str = "2.35.20";
// renovate: datasource=pypi depName=azure-cli
const AZURE_CLI_VERSION: &str = "2.88.0";
// 1Password publishes no renovate-compatible datasource; bump by hand.
const OP_CLI_VERSION: &str = "2.34.1";
// renovate: datasource=github-releases depName=GAM-team/GAM
const GAM_VERSION: &str = "7.46.08";
// renovate: datasource=github-releases depName=microsoftgraph/msgraph-beta-cli
const MGC_BETA_VERSION: &str = "0.2.3";
// Atlassian CLI currently publishes stable channel archives at a stable URL path.
const ACLI_VERSION: &str = "1.3.22-stable";
// renovate: datasource=github-releases depName=googleworkspace/cli
const GWS_VERSION: &str = "0.22.5";
// PSGallery only serves a NuGet v2 feed; the registryUrl routes renovate's
// nuget datasource there. No sha256 twin exists for this pin — the gallery
// dependency closure is resolved at install time (see install_powershell_module).
// renovate: datasource=nuget depName=Microsoft.Graph registryUrl=https://www.powershellgallery.com/api/v2
const MICROSOFT_GRAPH_PS_VERSION: &str = "2.38.1";

/// How long a `<tool> --version` probe of a host-provided copy may run.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Auth checks get their own, longer budget: unlike `--version` they can start
/// a whole runtime and talk to the network. `graph-powershell` in particular
/// pays pwsh startup, a Graph SDK module import, and a token refresh before it
/// can answer — comfortably past the version-probe budget, and timing out here
/// would report a successful sign-in as unverified.
const AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, thiserror::Error)]
pub enum CliToolError {
    #[error("unknown CLI tool")]
    UnknownTool,
    #[error("{0} is not supported on this platform/host: {1}")]
    Unsupported(String, String),
    #[error("download failed: {0}")]
    Download(String),
    #[error("checksum verification failed for {url}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("extraction failed: {0}")]
    Extract(String),
    #[error("install failed: {0}")]
    Install(String),
    #[error("sign-in failed: {0}")]
    Login(String),
    /// A failed Entra/1Password flow, kept typed so unattended re-auth can
    /// tell a refusal (never retried) from a flow timeout (retryable).
    #[error("sign-in failed: {0}")]
    Entra(#[from] entra_mint::EntraError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "kebab-case")]
pub enum CliToolId {
    Aws,
    Az,
    Op,
    Gam,
    MgcBeta,
    Acli,
    Gws,
    /// `1.0` is the stable Graph API channel, not the SDK package major
    /// (packages are 2.x). Renamed explicitly: kebab-case autorename would
    /// yield `graph-powershell10`.
    #[serde(rename = "graph-powershell-1.0")]
    GraphPowershell10,
}

impl CliToolId {
    pub const ALL: [CliToolId; 8] = [
        CliToolId::Aws,
        CliToolId::Az,
        CliToolId::Op,
        CliToolId::Gam,
        CliToolId::MgcBeta,
        CliToolId::Acli,
        CliToolId::Gws,
        CliToolId::GraphPowershell10,
    ];

    /// Directory name under `cli-tools/` (also the serde wire id).
    fn dir_name(&self) -> &'static str {
        match self {
            CliToolId::Aws => "aws",
            CliToolId::Az => "az",
            CliToolId::Op => "op",
            CliToolId::Gam => "gam",
            CliToolId::MgcBeta => "mgc-beta",
            CliToolId::Acli => "acli",
            CliToolId::Gws => "gws",
            CliToolId::GraphPowershell10 => "graph-powershell-1.0",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    TarGz,
    TarXz,
}

#[derive(Debug, Clone, Copy)]
pub enum InstallStrategy {
    /// Download an archive, extract it in staging, expose one binary via the
    /// `bin/` symlink.
    ArchiveBinary { archive: ArchiveKind },
    /// `python3 -m venv` + `pip install <package>==<version>`; expose the
    /// venv's entry-point script. Requires a host python3.
    PythonVenv { package: &'static str },
    /// `Save-PSResource` the pinned module (plus its dependency closure) from
    /// PSGallery into an app-owned module tree; expose a generated wrapper
    /// that prepends the tree to `PSModulePath` and execs `pwsh`. Requires a
    /// host PowerShell 7.
    PowerShellModule { module: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub struct PlatformSource {
    pub os: &'static str,   // std::env::consts::OS values: "linux", "macos"
    pub arch: &'static str, // std::env::consts::ARCH values: "x86_64", "aarch64"
    /// Download URL; `{version}` is replaced with the pinned version.
    pub url: &'static str,
    /// Pinned sha256 of the artifact at the pinned version (hex, lowercase).
    pub sha256: &'static str,
    /// Path of the executable inside the extracted archive for this platform.
    pub binary_path_in_archive: &'static str,
}

/// Extra runtime a tool needs that a bare exec does not provide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeWrapper {
    /// The .NET Graph CLI keeps its MSAL cache in the D-Bus secret service and
    /// refuses to start without one, and NixOS ships no libicu for it. Every
    /// invocation needs that environment, not just the sign-in, so `bin/`
    /// points at a wrapper rather than the binary.
    GraphCliSecretService,
}

pub struct CliToolCatalogEntry {
    pub id: CliToolId,
    pub binary_name: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub version: &'static str,
    /// Args used to probe a host-provided copy's version.
    pub version_args: &'static [&'static str],
    pub sources: &'static [PlatformSource],
    pub strategy: InstallStrategy,
    /// Vendor docs for authentication/setup — the app never manages
    /// credentials for these tools.
    pub docs_url: &'static str,
    pub auth: CliToolAuthStrategy,
    /// When set, `bin/<name>` is a generated wrapper instead of a symlink.
    pub runtime_wrapper: Option<RuntimeWrapper>,
}

#[derive(Debug, Clone, Copy)]
pub enum CliToolAuthStrategy {
    Command {
        login_args: &'static [&'static str],
        probe_args: &'static [&'static str],
    },
    /// The tool runs its OWN browser sign-in; vibe-kanban only supplies a
    /// browser that can reach the loopback listener it opens.
    ///
    /// The remote browser cannot — it runs in a sandbox with no route to this
    /// host — so this path drives a local one, seeded with the shared
    /// profile's Entra session. The tool then writes its own native
    /// credential store, so there is no cache format to reproduce here.
    EntraNativeBrowser {
        login_args: &'static [&'static str],
        probe_args: &'static [&'static str],
    },
    /// Delegated Entra sign-in performed by [`crate::services::entra_mint`] and
    /// then written into the tool's own credential store.
    ///
    /// Used where the tool's built-in headless login cannot work: this tenant's
    /// Conditional Access refuses the device-code flow outright (AADSTS53003,
    /// even from a Compliant device), so `az login --use-device-code` and
    /// `Connect-MgGraph -UseDeviceAuthentication` are both dead ends. The
    /// authorization-code flow is not restricted, so we run that instead.
    EntraMint {
        client_id: &'static str,
        scope: &'static str,
        probe_args: &'static [&'static str],
    },
    /// Signed in unattended from an API token held in 1Password (see
    /// [`crate::services::reauth::acli`]). The probe is built at runtime because
    /// it names deployment configuration (a readable page), and a site-specific
    /// read is the only honest proof: acli's own `auth status` is not trusted.
    ApiToken {
        probe: fn() -> Result<Vec<String>, String>,
    },
    Unsupported(&'static str),
}

/// Args used to check whether a tool is authenticated, or the reason it has no
/// such check.
fn probe_args_of(e: &CliToolCatalogEntry) -> Result<Vec<String>, String> {
    let owned = |args: &[&str]| args.iter().map(|a| (*a).to_string()).collect();
    match e.auth {
        CliToolAuthStrategy::Command { probe_args, .. }
        | CliToolAuthStrategy::EntraMint { probe_args, .. }
        | CliToolAuthStrategy::EntraNativeBrowser { probe_args, .. } => Ok(owned(probe_args)),
        CliToolAuthStrategy::ApiToken { probe } => probe(),
        CliToolAuthStrategy::Unsupported(reason) => Err(reason.to_string()),
    }
}

/// Whether `id` can be signed in with no human at a terminal — the set
/// unattended re-authentication may drive.
pub fn unattended_login(id: CliToolId) -> bool {
    matches!(
        entry(id).auth,
        CliToolAuthStrategy::EntraMint { .. }
            | CliToolAuthStrategy::EntraNativeBrowser { .. }
            | CliToolAuthStrategy::ApiToken { .. }
    )
}

/// Page read that proves `acli confluence` is authorized.
fn acli_probe_args() -> Result<Vec<String>, String> {
    acli_probe_args_for(std::env::var("VK_ATLASSIAN_VERIFY_PAGE_ID").ok())
}

fn acli_probe_args_for(page: Option<String>) -> Result<Vec<String>, String> {
    let page = page
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            "unattended sign-in is not configured: VK_ATLASSIAN_VERIFY_PAGE_ID is not set"
                .to_string()
        })?;
    if !page.bytes().all(|b| b.is_ascii_digit()) {
        return Err("VK_ATLASSIAN_VERIFY_PAGE_ID must be a numeric Confluence page id".to_string());
    }
    Ok(vec![
        "confluence".to_string(),
        "page".to_string(),
        "view".to_string(),
        "--id".to_string(),
        page,
        "--json".to_string(),
    ])
}

pub fn catalog() -> &'static [CliToolCatalogEntry] {
    static CATALOG: &[CliToolCatalogEntry] = &[
        CliToolCatalogEntry {
            id: CliToolId::Aws,
            binary_name: "aws",
            display_name: "AWS CLI v2",
            description: "Amazon Web Services command line interface",
            version: AWS_CLI_VERSION,
            version_args: &["--version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://awscli.amazonaws.com/awscli-exe-linux-x86_64-{version}.zip",
                    sha256: "a4aa00212a97e6a5abd38cde5524719f7f5f122a6dcfdbc974eefdf741de1be6",
                    binary_path_in_archive: "aws/dist/aws",
                },
                PlatformSource {
                    os: "linux",
                    arch: "aarch64",
                    url: "https://awscli.amazonaws.com/awscli-exe-linux-aarch64-{version}.zip",
                    sha256: "58799ce9276d4e8815fd19e4dc35649626c6b4fbd4d0e3df7433af9cfde41882",
                    binary_path_in_archive: "aws/dist/aws",
                },
                // macOS ships only a .pkg installer; no app-owned extraction.
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::Zip,
            },
            docs_url: "https://docs.aws.amazon.com/cli/latest/userguide/cli-configure-files.html",
            runtime_wrapper: None,
            auth: CliToolAuthStrategy::Unsupported(
                "AWS SSO login is profile-specific; manage SSO profiles and sign in from the Auth section in Settings",
            ),
        },
        CliToolCatalogEntry {
            id: CliToolId::Az,
            binary_name: "az",
            display_name: "Azure CLI",
            description: "Microsoft Azure command line interface (installed from PyPI into an app-owned venv)",
            version: AZURE_CLI_VERSION,
            version_args: &["--version"],
            sources: &[], // PyPI via pip; no direct artifact URL
            strategy: InstallStrategy::PythonVenv {
                package: "azure-cli",
            },
            docs_url: "https://learn.microsoft.com/en-us/cli/azure/authenticate-azure-cli",
            runtime_wrapper: None,
            // NOT `login --use-device-code`: Conditional Access refuses that
            // flow tenant-wide. See CliToolAuthStrategy::EntraMint.
            auth: CliToolAuthStrategy::EntraMint {
                client_id: crate::services::entra_mint::AZ_CLIENT_ID,
                scope: crate::services::entra_mint::AZ_SCOPE,
                // Acquire a token, not `account show`: the latter reads
                // cached subscriptions and stays green after the refresh
                // token dies, which would hide exactly the expiry that
                // unattended re-auth exists to repair. `--output none` keeps
                // the token off stdout.
                probe_args: &["account", "get-access-token", "--output", "none"],
            },
        },
        CliToolCatalogEntry {
            id: CliToolId::Op,
            binary_name: "op",
            display_name: "1Password CLI",
            description: "1Password command line interface",
            version: OP_CLI_VERSION,
            version_args: &["--version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://cache.agilebits.com/dist/1P/op2/pkg/v{version}/op_linux_amd64_v{version}.zip",
                    sha256: "b13ed106335419ea0fb0ebd7ebbb3b48cf26a2f214eb4b2fd8d950548e7980ed",
                    binary_path_in_archive: "op",
                },
                PlatformSource {
                    os: "linux",
                    arch: "aarch64",
                    url: "https://cache.agilebits.com/dist/1P/op2/pkg/v{version}/op_linux_arm64_v{version}.zip",
                    sha256: "fd730a28ffa68376ac62b563d30e20e30ef59d3e2f142d9c6a959cfac5b50f60",
                    binary_path_in_archive: "op",
                },
                PlatformSource {
                    os: "macos",
                    arch: "aarch64",
                    url: "https://cache.agilebits.com/dist/1P/op2/pkg/v{version}/op_darwin_arm64_v{version}.zip",
                    sha256: "101b54dd194fbb6c63276b84f5eee1968be3558e2212519d9f5e26ab24a4ad05",
                    binary_path_in_archive: "op",
                },
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::Zip,
            },
            docs_url: "https://developer.1password.com/docs/cli/get-started/",
            runtime_wrapper: None,
            auth: CliToolAuthStrategy::Unsupported(
                "1Password sign-in sessions are shell-scoped; authenticate the host CLI using the vendor setup guide",
            ),
        },
        CliToolCatalogEntry {
            id: CliToolId::Gam,
            binary_name: "gam",
            display_name: "GAM7",
            description: "Google Workspace admin CLI (GAM-team/GAM). Credentials/config stay host-managed.",
            version: GAM_VERSION,
            version_args: &["version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://github.com/GAM-team/GAM/releases/download/v{version}/gam-{version}-linux-x86_64-glibc2.35.tar.xz",
                    sha256: "7b5219ef0d4c797cb7016439d4a7e335bf23eef7d439df5c6878f69cacd1f36b",
                    binary_path_in_archive: "gam7/gam",
                },
                PlatformSource {
                    os: "linux",
                    arch: "aarch64",
                    url: "https://github.com/GAM-team/GAM/releases/download/v{version}/gam-{version}-linux-arm64-glibc2.35.tar.xz",
                    sha256: "edaff168b0a4e35aaacc8c85aa15c048e4a78d1e09dc19e100e45194eb3d54d1",
                    binary_path_in_archive: "gam7/gam",
                },
                PlatformSource {
                    os: "macos",
                    arch: "aarch64",
                    url: "https://github.com/GAM-team/GAM/releases/download/v{version}/gam-{version}-macos14.8-arm64.tar.xz",
                    sha256: "7995b64f96351fac9b45c19e28c349806a37f6f5efdcebeeb9d090057f888516",
                    binary_path_in_archive: "gam7/gam",
                },
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::TarXz,
            },
            docs_url: "https://github.com/GAM-team/GAM/wiki",
            runtime_wrapper: None,
            auth: CliToolAuthStrategy::Command {
                login_args: &["oauth", "create"],
                probe_args: &["oauth", "verify"],
            },
        },
        CliToolCatalogEntry {
            id: CliToolId::MgcBeta,
            binary_name: "mgc-beta",
            display_name: "Microsoft Graph CLI (beta)",
            description: "Microsoft Graph command line interface, beta API channel",
            version: MGC_BETA_VERSION,
            version_args: &["--version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://github.com/microsoftgraph/msgraph-beta-cli/releases/download/v{version}/msgraph-beta-cli-linux-x64-{version}.tar.gz",
                    sha256: "d03394d1a7c3c9f23c0fc1429ee2bd9dca2ba5d36f996a68d4b58f06e18f3e9d",
                    binary_path_in_archive: "mgc-beta",
                },
                PlatformSource {
                    os: "macos",
                    arch: "aarch64",
                    url: "https://github.com/microsoftgraph/msgraph-beta-cli/releases/download/v{version}/msgraph-beta-cli-osx-arm64-{version}.tar.gz",
                    sha256: "5ba2ad2750c7d745b129a1cde5ec348f811440df66138de293d85f9e64c75570",
                    binary_path_in_archive: "mgc-beta",
                },
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::TarGz,
            },
            docs_url: "https://learn.microsoft.com/en-us/graph/cli/overview",
            runtime_wrapper: Some(RuntimeWrapper::GraphCliSecretService),
            // Its own InteractiveBrowser flow works — it just needs a browser
            // that can reach the loopback listener it opens, which the remote
            // one cannot. Device code is refused tenant-wide, so that is out.
            auth: CliToolAuthStrategy::EntraNativeBrowser {
                login_args: &[
                    "login",
                    "--strategy",
                    "InteractiveBrowser",
                    "--scopes",
                    "User.Read",
                ],
                probe_args: &["users", "list", "--top", "1", "--select", "id"],
            },
        },
        CliToolCatalogEntry {
            id: CliToolId::Acli,
            binary_name: "acli",
            display_name: "Atlassian CLI",
            description: "Atlassian Cloud command line interface",
            version: ACLI_VERSION,
            version_args: &["--version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://acli.atlassian.com/linux/{version}/acli_{version}_linux_amd64.tar.gz",
                    sha256: "de9e0a60a556e4119428b9072f6ca787e75b9f9a538aa71ebcc8084deb8ca1a6",
                    binary_path_in_archive: "acli_1.3.22-stable_linux_amd64/acli",
                },
                PlatformSource {
                    os: "linux",
                    arch: "aarch64",
                    url: "https://acli.atlassian.com/linux/{version}/acli_{version}_linux_arm64.tar.gz",
                    sha256: "1a9e86d0b46a62a8f1992c1ef98b3af7e9a9ee3f76d0efa215fe1f2d1b2fd139",
                    binary_path_in_archive: "acli_1.3.22-stable_linux_arm64/acli",
                },
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::TarGz,
            },
            docs_url: "https://developer.atlassian.com/cloud/acli/guides/install-acli/",
            runtime_wrapper: None,
            // Site and account come from deployment configuration, the token
            // from 1Password; without them the probe reports why.
            auth: CliToolAuthStrategy::ApiToken {
                probe: acli_probe_args,
            },
        },
        CliToolCatalogEntry {
            id: CliToolId::Gws,
            binary_name: "gws",
            display_name: "Google Workspace CLI",
            description: "Google Workspace command line interface for Drive, Gmail, Calendar, and more",
            version: GWS_VERSION,
            version_args: &["--version"],
            sources: &[
                PlatformSource {
                    os: "linux",
                    arch: "x86_64",
                    url: "https://github.com/googleworkspace/cli/releases/download/v{version}/google-workspace-cli-x86_64-unknown-linux-gnu.tar.gz",
                    sha256: "de78ecdbd2f1a84cca0063a7ecbc440240fc14b6ebccbb17f4646b792a8c5c1f",
                    binary_path_in_archive: "gws",
                },
                PlatformSource {
                    os: "linux",
                    arch: "aarch64",
                    url: "https://github.com/googleworkspace/cli/releases/download/v{version}/google-workspace-cli-aarch64-unknown-linux-gnu.tar.gz",
                    sha256: "94490295d9580e1e88574e715a0a162991747d12d62f8c7b8dcc8268b6c1cea0",
                    binary_path_in_archive: "gws",
                },
                PlatformSource {
                    os: "macos",
                    arch: "x86_64",
                    url: "https://github.com/googleworkspace/cli/releases/download/v{version}/google-workspace-cli-x86_64-apple-darwin.tar.gz",
                    sha256: "51f9bd731404d4bba26c36e2e30dd68c56dccd1f834c01252cb0b14d6a6544b2",
                    binary_path_in_archive: "gws",
                },
                PlatformSource {
                    os: "macos",
                    arch: "aarch64",
                    url: "https://github.com/googleworkspace/cli/releases/download/v{version}/google-workspace-cli-aarch64-apple-darwin.tar.gz",
                    sha256: "1d2a9ffd5bc9b2c2c4b48630daf082fad13d9e57d741988a2c248eed562f7dac",
                    binary_path_in_archive: "gws",
                },
            ],
            strategy: InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::TarGz,
            },
            docs_url: "https://github.com/googleworkspace/cli#authentication",
            runtime_wrapper: None,
            auth: CliToolAuthStrategy::Unsupported(
                "gws auth status exits successfully even when unauthenticated; run gws auth login externally",
            ),
        },
        CliToolCatalogEntry {
            id: CliToolId::GraphPowershell10,
            binary_name: "graph-powershell-1.0",
            display_name: "Microsoft Graph PowerShell (v1.0)",
            description: "Microsoft Graph PowerShell SDK, stable v1.0 API channel, run through PowerShell 7 (pwsh)",
            version: MICROSOFT_GRAPH_PS_VERSION,
            version_args: &["--version"],
            sources: &[], // PSGallery via Save-PSResource; no direct artifact URL
            strategy: InstallStrategy::PowerShellModule {
                module: "Microsoft.Graph",
            },
            docs_url: "https://learn.microsoft.com/en-us/powershell/microsoftgraph/installation?view=graph-powershell-1.0",
            runtime_wrapper: None,
            // `Connect-MgGraph -AccessToken` authenticates only the current
            // process, so the mint also writes a profile block that reconnects
            // (refreshing first) at pwsh startup. `-NoProfile` skips that.
            auth: CliToolAuthStrategy::EntraMint {
                client_id: crate::services::entra_mint::GRAPH_CLIENT_ID,
                scope: crate::services::entra_mint::GRAPH_SCOPE,
                probe_args: &[
                    "-NoLogo",
                    "-Command",
                    "if (Get-MgContext) { exit 0 } else { exit 1 }",
                ],
            },
        },
    ];
    CATALOG
}

fn entry(id: CliToolId) -> &'static CliToolCatalogEntry {
    catalog()
        .iter()
        .find(|e| e.id == id)
        .expect("every CliToolId has a catalog entry")
}

/// The only directory ever exposed on spawned agents' PATH.
pub fn cli_tools_bin_dir() -> PathBuf {
    cli_tools_dir().join("bin")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledManifest {
    version: String,
    installed_at: String,
    verification: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct HostCopy {
    pub path: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct AppCopy {
    pub version: String,
    pub outdated: bool,
    pub installed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct CliToolStatus {
    pub id: CliToolId,
    pub binary_name: String,
    pub display_name: String,
    pub description: String,
    pub catalog_version: String,
    pub supported: bool,
    pub unsupported_reason: Option<String>,
    pub host: Option<HostCopy>,
    pub app: Option<AppCopy>,
    pub docs_url: String,
    pub login_supported: bool,
    pub auth_state: CliToolAuthState,
    pub auth_message: Option<String>,
    /// Whether agents on this host can run the tool. Independent of
    /// `auth_state`: a tool can be signed in yet unreachable from agent
    /// shells, or reachable but unable to start.
    pub agent: AgentToolCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CliToolAuthState {
    Authenticated,
    Unauthenticated,
    Unknown,
    Unsupported,
}

#[derive(Debug, Clone)]
pub struct CliToolLoginCommand {
    pub executable: PathBuf,
    pub args: Vec<String>,
}

/// Per-tool install locks: one writer per tool directory.
fn lock_for(id: CliToolId) -> &'static Mutex<()> {
    static LOCKS: OnceLock<HashMap<CliToolId, Mutex<()>>> = OnceLock::new();
    LOCKS
        .get_or_init(|| {
            CliToolId::ALL
                .iter()
                .map(|id| (*id, Mutex::new(())))
                .collect()
        })
        .get(&id)
        .expect("lock map covers all tool ids")
}

fn login_lock_for(id: CliToolId) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<HashMap<CliToolId, Arc<Mutex<()>>>> = OnceLock::new();
    LOCKS
        .get_or_init(|| {
            CliToolId::ALL
                .iter()
                .map(|id| (*id, Arc::new(Mutex::new(()))))
                .collect()
        })
        .get(&id)
        .expect("login lock map covers all tool ids")
        .clone()
}

pub fn try_begin_login(id: CliToolId) -> Option<OwnedMutexGuard<()>> {
    login_lock_for(id).try_lock_owned().ok()
}

fn platform_source(e: &CliToolCatalogEntry) -> Option<&'static PlatformSource> {
    platform_source_for(e, std::env::consts::OS, std::env::consts::ARCH)
}

fn platform_source_for(
    e: &CliToolCatalogEntry,
    os: &str,
    arch: &str,
) -> Option<&'static PlatformSource> {
    e.sources.iter().find(|s| s.os == os && s.arch == arch)
}

/// Why this tool can't be installed here, if it can't.
async fn unsupported_reason(e: &CliToolCatalogEntry) -> Option<String> {
    match e.strategy {
        InstallStrategy::ArchiveBinary { .. } => {
            if cfg!(windows) {
                return Some("not supported on Windows".to_string());
            }
            if platform_source(e).is_none() {
                return Some(format!(
                    "no {}/{} build published by the vendor",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ));
            }
            None
        }
        InstallStrategy::PythonVenv { .. } => {
            if cfg!(windows) {
                return Some("not supported on Windows".to_string());
            }
            if resolve_executable_path("python3").await.is_none() {
                return Some("requires python3 (>=3.8) on the host".to_string());
            }
            None
        }
        InstallStrategy::PowerShellModule { .. } => {
            if cfg!(windows) {
                return Some("not supported on Windows".to_string());
            }
            if resolve_executable_path("pwsh").await.is_none() {
                return Some("requires PowerShell 7 (pwsh) on the host".to_string());
            }
            None
        }
    }
}

async fn probe_version(path: &Path, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(path);
    command.args(args);
    utils::process::no_session_bus_autolaunch(&mut command);
    let output = utils::process::output_with_deadline(&mut command, VERSION_PROBE_TIMEOUT)
        .await
        .ok()??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().find(|l| !l.trim().is_empty())?;
    Some(line.trim().chars().take(120).collect())
}

/// Host-provided copy of the tool, ignoring our own `cli-tools/bin`.
async fn detect_host_copy(e: &CliToolCatalogEntry) -> Option<HostCopy> {
    let path = resolve_executable_path(e.binary_name).await?;
    if path.starts_with(cli_tools_bin_dir()) {
        return None;
    }
    let version = probe_version(&path, e.version_args).await;
    Some(HostCopy {
        path: path.to_string_lossy().into_owned(),
        version,
    })
}

async fn effective_binary(e: &CliToolCatalogEntry) -> Option<PathBuf> {
    if let Some(host) = detect_host_copy(e).await {
        return Some(PathBuf::from(host.path));
    }
    // link_target, not the raw binary: a wrapped tool is only usable through
    // its wrapper, which supplies the runtime its credential store needs.
    detect_app_copy(e).map(|_| link_target(e))
}

/// Effective binary for a catalog tool (host copy wins over the app-managed
/// copy, exactly as agent execution resolves it). For features that build
/// runtime-parameterized commands on top of a managed tool, e.g. AWS SSO
/// profile login.
pub async fn effective_binary_for(id: CliToolId) -> Option<PathBuf> {
    effective_binary(entry(id)).await
}

/// How a tool's "Authenticate" action is carried out.
pub enum CliToolLoginPlan {
    /// Run the vendor's own login command in a PTY and let the user drive it.
    Command(CliToolLoginCommand),
    /// Mint a delegated Entra token in-process and write it into the tool's
    /// credential store; there is no interactive terminal to attach to.
    EntraMint {
        client_id: &'static str,
        scope: &'static str,
    },
    /// Run the tool's own browser sign-in, supplying a local browser.
    EntraNativeBrowser { args: Vec<String> },
    /// Log in from an API token held in 1Password; no browser at all.
    ApiToken,
}

pub async fn login_plan(id: CliToolId) -> Result<CliToolLoginPlan, CliToolError> {
    let e = entry(id);
    let unsupported =
        |reason: &str| CliToolError::Unsupported(e.display_name.to_string(), reason.to_string());
    match e.auth {
        CliToolAuthStrategy::Unsupported(reason) => Err(unsupported(reason)),
        CliToolAuthStrategy::ApiToken { probe } => {
            probe().map_err(|reason| unsupported(&reason))?;
            effective_binary(e)
                .await
                .ok_or_else(|| unsupported("tool is not available"))?;
            Ok(CliToolLoginPlan::ApiToken)
        }
        CliToolAuthStrategy::EntraMint {
            client_id, scope, ..
        } => {
            // The tool must exist before we can write credentials into it.
            effective_binary(e)
                .await
                .ok_or_else(|| unsupported("tool is not available"))?;
            Ok(CliToolLoginPlan::EntraMint { client_id, scope })
        }
        CliToolAuthStrategy::EntraNativeBrowser { login_args, .. } => {
            effective_binary(e)
                .await
                .ok_or_else(|| unsupported("tool is not available"))?;
            write_runtime_wrapper(e)?;
            Ok(CliToolLoginPlan::EntraNativeBrowser {
                args: login_args.iter().map(|a| (*a).to_string()).collect(),
            })
        }
        CliToolAuthStrategy::Command { login_args, .. } => {
            let executable = effective_binary(e)
                .await
                .ok_or_else(|| unsupported("tool is not available"))?;
            Ok(CliToolLoginPlan::Command(CliToolLoginCommand {
                executable,
                args: login_args.iter().map(|arg| (*arg).to_string()).collect(),
            }))
        }
    }
}

/// Directory `az` keeps its MSAL cache and subscription profile in.
fn az_config_dir() -> PathBuf {
    std::env::var_os("AZURE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".azure")))
        .unwrap_or_else(|| PathBuf::from(".azure"))
}

/// The interpreter inside az's app-managed venv. It already has `msal`, which
/// is what writes the token cache — so this path only exists for an app-owned
/// az, not a host-provided one.
fn az_venv_python() -> Option<PathBuf> {
    let e = entry(CliToolId::Az);
    let python = tool_dir(e.id).join(e.version).join("venv/bin/python3");
    python.is_file().then_some(python)
}

fn graph_token_path() -> PathBuf {
    tool_dir(CliToolId::GraphPowershell10).join("entra-token.json")
}

/// Rewrite an older vk-owned Graph block in the PowerShell profile to the
/// current one (only that block; the rest of the profile is untouched).
/// Best effort: a profile that cannot be read or written is left alone.
pub fn migrate_graph_powershell_profile() {
    let Some(profile) = powershell_profile_path() else {
        return;
    };
    let Ok(existing) = std::fs::read_to_string(&profile) else {
        return;
    };
    if let Some(updated) = entra_mint::migrate_ps_block(&existing, &graph_token_path()) {
        let _ = std::fs::write(&profile, updated);
    }
}

fn powershell_profile_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| {
        PathBuf::from(h)
            .join(".config/powershell")
            .join("Microsoft.PowerShell_profile.ps1")
    })
}

/// Mint a delegated Entra token for `id` and write it into that tool's own
/// credential store, streaming progress to the caller.
pub async fn run_entra_login(
    id: CliToolId,
    client_id: &str,
    scope: &str,
    progress: &entra_mint::Progress,
) -> Result<(), CliToolError> {
    let e = entry(id);
    let cfg = entra_mint::EntraConfig::from_env()
        .map_err(|err| CliToolError::Unsupported(e.display_name.to_string(), err.to_string()))?;
    let token = entra_mint::mint(&cfg, client_id, scope, progress).await?;

    match id {
        CliToolId::Az => {
            let python = az_venv_python().ok_or_else(|| {
                CliToolError::Unsupported(
                    e.display_name.to_string(),
                    "signing in writes az's MSAL cache using the venv this app installs; \
                     install the app-managed az first"
                        .to_string(),
                )
            })?;
            entra_mint::apply_az(&token, &python, &az_config_dir(), &cfg, progress)
                .await
                .map_err(|err| CliToolError::Login(err.to_string()))?;
        }
        CliToolId::GraphPowershell10 => {
            let profile = powershell_profile_path()
                .ok_or_else(|| CliToolError::Login("HOME is not set".to_string()))?;
            entra_mint::apply_graph_powershell(
                &token,
                &graph_token_path(),
                &profile,
                &cfg,
                progress,
            )
            .await
            .map_err(|err| CliToolError::Login(err.to_string()))?;
        }
        other => {
            return Err(CliToolError::Login(format!(
                "{other:?} has no Entra credential store wired up"
            )));
        }
    }
    Ok(())
}

/// Run a tool's own browser sign-in, supplying a local browser that can reach
/// the loopback listener it opens.
pub async fn run_entra_native_browser_login(
    id: CliToolId,
    args: &[String],
    progress: &entra_mint::Progress,
) -> Result<(), CliToolError> {
    let e = entry(id);
    let unsupported = |m: String| CliToolError::Unsupported(e.display_name.to_string(), m);
    let cfg = entra_mint::EntraConfig::from_env().map_err(|err| unsupported(err.to_string()))?;
    let tools =
        entra_mint::LocalBrowserTools::from_env().map_err(|err| unsupported(err.to_string()))?;
    let executable = effective_binary(e)
        .await
        .ok_or_else(|| unsupported("tool is not available".to_string()))?;
    entra_mint::refresh_session(&cfg, progress).await?;
    Ok(entra_mint::native_browser_login(&cfg, &tools, &executable, args, progress).await?)
}

/// Probe output kept in-process (never returned or logged) so unattended
/// re-auth can tell an expired credential from an outage; see
/// [`status_with_probe_output`].
type ProbeOutput = Option<String>;

async fn probe_auth_with_output(
    e: &CliToolCatalogEntry,
) -> (CliToolAuthState, Option<String>, ProbeOutput) {
    let probe_args = match probe_args_of(e) {
        Ok(args) => args,
        Err(reason) => return (CliToolAuthState::Unsupported, Some(reason), None),
    };
    let Some(executable) = effective_binary(e).await else {
        return (
            CliToolAuthState::Unknown,
            Some("Tool is not available".to_string()),
            None,
        );
    };
    let mut command = tokio::process::Command::new(executable);
    command.args(probe_args).env_clear();
    // Never leave the bus unset: a probe that reaches libsecret would otherwise
    // autolaunch a dbus-daemon that outlives it. A wrapper that needs its own
    // bus starts one.
    utils::process::no_session_bus_autolaunch(&mut command);
    for key in [
        "HOME",
        "USER",
        "PATH",
        "TMPDIR",
        "TEMP",
        "LANG",
        "LC_ALL",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "XDG_CONFIG_HOME",
        "AZURE_CONFIG_DIR",
        "GAMCFGDIR",
        // A wrapped tool cannot start without the toolchain its wrapper
        // requires; dropping these makes the wrapper abort, and a tool that
        // just signed in successfully reports back unauthenticated.
        "VK_ENTRA_CHROMIUM",
        "VK_ENTRA_DBUS_RUN_SESSION",
        "VK_ENTRA_KEYRING_DAEMON",
        "VK_ENTRA_LIBSECRET_LIB",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    // On timeout the whole process group goes, so a hung wrapper cannot leave
    // its session bus, keyring or tool behind.
    let result = match utils::process::output_with_deadline(&mut command, AUTH_PROBE_TIMEOUT).await
    {
        Ok(Some(output)) => Ok(Ok(output)),
        Ok(None) => Err(()),
        Err(error) => Ok(Err(error)),
    };
    match result {
        Ok(Ok(output)) if output.status.success() => (CliToolAuthState::Authenticated, None, None),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            // A wrapper whose runtime is missing is "unknown", not signed out,
            // so re-auth is not attempted for a fault it cannot fix.
            let (state, message) = classify_auth_probe(false, output.status.code(), &stderr);
            // Failure output only: a successful probe's stdout is never kept.
            let mut text = stderr;
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&output.stdout));
            let mut end = text.len().min(8 * 1024);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            (state, message, Some(text))
        }
        Ok(Err(_)) => (
            CliToolAuthState::Unknown,
            Some("Authentication check failed".to_string()),
            None,
        ),
        Err(_) => (
            CliToolAuthState::Unknown,
            Some("Authentication check timed out".to_string()),
            None,
        ),
    }
}

/// Map a finished auth probe to a state. A wrapper that could not start
/// because its runtime is missing says nothing about sign-in, so it is
/// `Unknown` with the (sanitized) reason, never `Unauthenticated`.
fn classify_auth_probe(
    success: bool,
    code: Option<i32>,
    stderr: &str,
) -> (CliToolAuthState, Option<String>) {
    if success {
        return (CliToolAuthState::Authenticated, None);
    }
    match agent_tools::runtime_dependency_message(code, stderr) {
        Some(message) => (CliToolAuthState::Unknown, Some(capitalize(&message))),
        None => (CliToolAuthState::Unauthenticated, None),
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Whether agents on this host can run the tool, checked the way they reach
/// it: the agent environment, in login and non-login shells.
async fn agent_check(e: &CliToolCatalogEntry) -> AgentToolCheck {
    let wrapper = bin_link_path(e.id);
    let probe = match e.runtime_wrapper {
        Some(_) => agent_tools::Probe::Wrapper {
            wrapper: &wrapper,
            args: e.version_args,
        },
        None => agent_tools::Probe::Version(e.version_args),
    };
    agent_tools::check(e.binary_name, probe).await
}

/// Regenerate an installed tool's runtime wrapper if this build writes a
/// different one, so existing installs pick up wrapper fixes without a
/// reinstall. Skipped while an install/remove holds the tool's lock.
fn refresh_runtime_wrapper(e: &CliToolCatalogEntry) {
    if e.runtime_wrapper.is_none() || detect_app_copy(e).is_none() {
        return;
    }
    let Ok(_guard) = lock_for(e.id).try_lock() else {
        return;
    };
    if let Err(error) = write_runtime_wrapper(e) {
        tracing::warn!(tool = e.binary_name, %error, "could not refresh CLI tool wrapper");
    }
}

fn tool_dir(id: CliToolId) -> PathBuf {
    cli_tools_dir().join(entry(id).id.dir_name())
}

fn manifest_path(id: CliToolId) -> PathBuf {
    tool_dir(id).join("manifest.json")
}

fn bin_link_path(id: CliToolId) -> PathBuf {
    cli_tools_bin_dir().join(entry(id).binary_name)
}

fn read_manifest(id: CliToolId) -> Option<InstalledManifest> {
    let raw = std::fs::read_to_string(manifest_path(id)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn detect_app_copy(e: &CliToolCatalogEntry) -> Option<AppCopy> {
    let manifest = read_manifest(e.id)?;
    // A manifest without a working bin symlink is a broken install: report
    // nothing so the UI offers a fresh install (which cleans it up).
    let link = bin_link_path(e.id);
    let target = std::fs::read_link(&link).ok()?;
    let resolved = if target.is_absolute() {
        target
    } else {
        link.parent()?.join(target)
    };
    if !resolved.exists() {
        return None;
    }
    Some(AppCopy {
        outdated: manifest.version != e.version,
        version: manifest.version,
        installed_at: manifest.installed_at,
    })
}

pub async fn status(id: CliToolId) -> CliToolStatus {
    status_with_probe_output(id).await.0
}

/// [`status`], plus the failed probe's output. The output stays inside the
/// server: unattended re-auth reads it to tell an expired credential from a
/// network or permission failure, which a bare exit code cannot.
pub async fn status_with_probe_output(id: CliToolId) -> (CliToolStatus, ProbeOutput) {
    let e = entry(id);
    refresh_runtime_wrapper(e);
    let reason = unsupported_reason(e).await;
    let (auth_state, auth_message, output) = probe_auth_with_output(e).await;
    let agent = agent_check(e).await;
    let status = CliToolStatus {
        id: e.id,
        binary_name: e.binary_name.to_string(),
        display_name: e.display_name.to_string(),
        description: e.description.to_string(),
        catalog_version: e.version.to_string(),
        supported: reason.is_none(),
        unsupported_reason: reason,
        host: detect_host_copy(e).await,
        app: detect_app_copy(e),
        docs_url: e.docs_url.to_string(),
        login_supported: match e.auth {
            CliToolAuthStrategy::Command { .. }
            | CliToolAuthStrategy::EntraMint { .. }
            | CliToolAuthStrategy::EntraNativeBrowser { .. } => true,
            CliToolAuthStrategy::ApiToken { probe } => probe().is_ok(),
            CliToolAuthStrategy::Unsupported(_) => false,
        },
        auth_state,
        auth_message,
        agent,
    };
    (status, output)
}

pub async fn status_all() -> Vec<CliToolStatus> {
    futures::future::join_all(CliToolId::ALL.into_iter().map(status)).await
}

/// Install (or update to) the catalog's pinned version. Idempotent.
pub async fn install(id: CliToolId) -> Result<CliToolStatus, CliToolError> {
    let e = entry(id);
    let _guard = lock_for(id).lock().await;

    if let Some(reason) = unsupported_reason(e).await {
        return Err(CliToolError::Unsupported(
            e.display_name.to_string(),
            reason,
        ));
    }
    if let Some(m) = read_manifest(id)
        && m.version == e.version
        && detect_app_copy(e).is_some()
    {
        drop(_guard);
        return Ok(status(id).await);
    }

    clean_staging(id).await;
    let verification = match e.strategy {
        InstallStrategy::ArchiveBinary { archive } => install_archive(e, archive).await?,
        InstallStrategy::PythonVenv { package } => install_python_venv(e, package).await?,
        InstallStrategy::PowerShellModule { module } => {
            install_powershell_module(e, module).await?
        }
    };

    let manifest = InstalledManifest {
        version: e.version.to_string(),
        installed_at: chrono::Utc::now().to_rfc3339(),
        verification,
    };
    std::fs::write(
        manifest_path(id),
        serde_json::to_string_pretty(&manifest).expect("manifest serializes"),
    )?;

    write_runtime_wrapper(e)?;

    // Expose last: symlink into a temp name, then atomically rename over the
    // final name.
    #[cfg(unix)]
    {
        let bin_dir = cli_tools_bin_dir();
        std::fs::create_dir_all(&bin_dir)?;
        let target = link_target(e);
        let tmp = bin_dir.join(format!(".tmp-{}", e.binary_name));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(&target, &tmp)?;
        std::fs::rename(&tmp, bin_link_path(id))?;
    }

    remove_stale_versions(e);
    drop(_guard);
    Ok(status(id).await)
}

/// Remove the app-installed copy entirely. Idempotent.
pub async fn remove(id: CliToolId) -> Result<CliToolStatus, CliToolError> {
    let e = entry(id);
    let _guard = lock_for(id).lock().await;

    let link = bin_link_path(id);
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link)?;
    }
    let dir = tool_dir(id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    drop(_guard);
    Ok(status(e.id).await)
}

/// Absolute path of the pinned version's binary inside the tool dir.
fn installed_binary_path(e: &CliToolCatalogEntry) -> PathBuf {
    let version_dir = tool_dir(e.id).join(e.version);
    match e.strategy {
        InstallStrategy::ArchiveBinary { .. } => {
            let source = platform_source(e).expect("checked by unsupported_reason");
            version_dir.join(source.binary_path_in_archive)
        }
        InstallStrategy::PythonVenv { .. } => version_dir.join("venv/bin").join(e.binary_name),
        // The generated pwsh wrapper sits at the version dir's root.
        InstallStrategy::PowerShellModule { .. } => version_dir.join(e.binary_name),
    }
}

/// Path of the generated runtime wrapper for a tool that declares one.
fn wrapper_path(e: &CliToolCatalogEntry) -> PathBuf {
    tool_dir(e.id)
        .join(e.version)
        .join(format!("{}-wrapper", e.binary_name))
}

/// What `bin/<name>` should point at: the wrapper when the tool needs a
/// runtime it cannot get from a bare exec, otherwise the binary itself.
fn link_target(e: &CliToolCatalogEntry) -> PathBuf {
    match e.runtime_wrapper {
        Some(_) => wrapper_path(e),
        None => installed_binary_path(e),
    }
}

/// Wrapper for the .NET Graph CLI.
///
/// Three things this host does not provide by default, all required on *every*
/// invocation rather than just at sign-in:
///   * invariant globalization — NixOS ships no libicu, and the CLI aborts
///     on startup without one;
///   * libsecret on the loader path — it lives in the store, so the dynamic
///     loader cannot find it unaided;
///   * a D-Bus session with an unlocked keyring — the MSAL cache is stored
///     through the secret service, and its persistence check fails without it.
///
/// The keyring password is generated once and kept beside the tool; it guards
/// a local token cache on a host the service user already owns.
fn graph_cli_wrapper_script(binary: &Path, password_file: &Path, state_dir: &Path) -> String {
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
    format!(
        r#"#!/bin/sh
# Generated by vibe-kanban; do not edit.
set -e
BIN={bin}
PW={pw}

# The runtime comes from the service environment of whichever host runs this
# (every host sharing this directory needs it). A missing piece exits {exit}
# with a message naming the variable -- never its value -- so status reports
# "runtime unavailable" rather than "not signed in".
unavailable() {{
  echo "{prefix} $1 ($2)" >&2
  exit {exit}
}}
[ -n "${{VK_ENTRA_DBUS_RUN_SESSION:-}}" ] || unavailable VK_ENTRA_DBUS_RUN_SESSION "not set"
[ -x "$VK_ENTRA_DBUS_RUN_SESSION" ] || unavailable VK_ENTRA_DBUS_RUN_SESSION "not executable"
# The session shell asks the bus whether the keyring is up and what its own
# pid is; dbus-send ships in the same package as dbus-run-session.
[ -x "${{VK_ENTRA_DBUS_RUN_SESSION%/*}}/dbus-send" ] || unavailable VK_ENTRA_DBUS_RUN_SESSION "no dbus-send beside it"
[ -n "${{VK_ENTRA_KEYRING_DAEMON:-}}" ] || unavailable VK_ENTRA_KEYRING_DAEMON "not set"
[ -x "$VK_ENTRA_KEYRING_DAEMON" ] || unavailable VK_ENTRA_KEYRING_DAEMON "not executable"
[ -n "${{VK_ENTRA_LIBSECRET_LIB:-}}" ] || unavailable VK_ENTRA_LIBSECRET_LIB "not set"
[ -d "$VK_ENTRA_LIBSECRET_LIB" ] || unavailable VK_ENTRA_LIBSECRET_LIB "not a directory"
[ -x "$BIN" ] || unavailable "installed binary" "missing"
# Dependency check only: launch nothing, touch no credential state.
if [ "${{{check}:-}}" = 1 ]; then exit 0; fi

DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1
export DOTNET_SYSTEM_GLOBALIZATION_INVARIANT
LD_LIBRARY_PATH="$VK_ENTRA_LIBSECRET_LIB${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
export LD_LIBRARY_PATH

# Keep the keyring in a directory we own. gnome-keyring unlocks the *login*
# keyring under $XDG_DATA_HOME, and it can only do so with the password that
# created it -- so a keyring left by anything else is one we can never open,
# and the failure surfaces as MSAL's opaque "data was written but it could not
# be read". Pointing XDG_DATA_HOME here means the keyring is always ours. The
# tool's own cache lives alongside it, which is what we want: the credential
# and the keyring that protects it stay together.
XDG_DATA_HOME={state}
mkdir -p "$XDG_DATA_HOME"
chmod 700 "$XDG_DATA_HOME"
export XDG_DATA_HOME

# dbus-run-session wants a runtime dir it owns; fall back to a private one.
if [ -z "${{XDG_RUNTIME_DIR:-}}" ] || [ ! -w "${{XDG_RUNTIME_DIR:-/nonexistent}}" ]; then
  XDG_RUNTIME_DIR="${{TMPDIR:-/tmp}}/vk-runtime-$(id -u)"
  mkdir -p "$XDG_RUNTIME_DIR"
  chmod 700 "$XDG_RUNTIME_DIR"
  export XDG_RUNTIME_DIR
fi

if [ ! -f "$PW" ]; then
  (umask 077; od -An -tx1 -N32 /dev/urandom | tr -d ' 
' > "$PW")
fi

# The keyring runs in the foreground of this session, never daemonized: a
# daemonized keyring detaches from dbus-run-session and outlives it (one leaked
# process per invocation). We start it, wait until it owns the secret service
# on this session's bus, run the tool as a tracked child, and stop everything
# we started when the tool exits, when we are signalled, or when the
# dbus-run-session above us dies (a caller that kills only the wrapper pid
# reaches dbus-run-session, which forwards nothing). Every helper we start is
# also reaped, so nothing is left even as a zombie.
exec "$VK_ENTRA_DBUS_RUN_SESSION" -- sh -c '
  # The launcher pid comes from outside: $1 is the wrapper pid, which exec
  # hands to dbus-run-session. $PPID would already be wrong if the launcher
  # were killed before we read it.
  session=$1
  me=$$
  kr=
  kr_id=
  tool=
  tool_id=
  watch=
  ctl=
  bus_id=
  bus=
  orphan=
  send="${{VK_ENTRA_DBUS_RUN_SESSION%/*}}/dbus-send"
  ask() {{
    "$send" --session --print-reply --reply-timeout=1000 --dest=org.freedesktop.DBus /org/freedesktop/DBus "org.freedesktop.DBus.$1" "string:$2" 2>/dev/null
  }}
  # Background helpers sleep with `sleep N & wait $!` and, on SIGTERM, kill
  # and reap that sleep before exiting. The trap reads $! itself: the shell
  # sets it as the job starts and traps run only between commands, so no
  # signal can land after the sleep exists but before we know its pid. A
  # helper records the $! it inherited and never touches that one.
  NAP_TRAP="[ \"\$!\" = \"\$inherited\" ] || {{ kill \"\$!\"; wait \"\$!\"; }}; exit 0"
  reap() {{
    [ -z "$1" ] || {{ kill "$1" 2>/dev/null; wait "$1" 2>/dev/null; }}
  }}
  # Sets id to the start time of pid $1 if it is alive and not a zombie,
  # else to empty. Recorded at launch and compared before every signal,
  # because the shell may reap a child behind our back and its pid can then
  # be reused. Builtins only: this must work even when no process can be
  # spawned, and an unreadable /proc entry means the process is gone.
  ident() {{
    id=
    read -r st 2>/dev/null < "/proc/$1/stat" || return 0
    st=${{st##*) }}
    set -- $st
    [ "$1" != Z ] || return 0
    shift 19
    id=$1
  }}
  # Whether child $1 (recorded identity $2) is still running.
  running() {{
    if [ -r /proc/self/stat ]; then
      ident "$1"
      [ -n "$2" ] && [ "$id" = "$2" ]
    else
      kill -0 "$1" 2>/dev/null
    fi
  }}
  # SIGTERM, then SIGKILL after 2s; always reaped. Signals go only to the
  # process we started, never to whatever now holds its pid.
  stop() {{
    [ -n "$1" ] || return 0
    ! running "$1" "$2" || kill "$1" 2>/dev/null || true
    i=0
    while [ "$i" -lt 20 ] && running "$1" "$2"; do
      sleep 0.1
      i=$((i + 1))
    done
    ! running "$1" "$2" || kill -9 "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
  }}
  # Signals that land between starting a child and recording its pid are
  # held until it is recorded, so cleanup always knows what to stop.
  hold() {{
    held=
    trap "held=143" HUP INT TERM
    trap "held=143; orphan=1" USR1
  }}
  release() {{
    trap "exit 143" HUP INT TERM
    trap "orphan=1; exit 143" USR1
    [ -z "$held" ] || exit "$held"
  }}
  # Reparented means dbus-run-session is gone. A launcher that execs us
  # instead of forking leaves nothing to watch.
  orphaned() {{
    [ "$session" != "$me" ] || return 1
    if [ -r "/proc/$me/stat" ]; then
      read -r _ _ _ parent _ < "/proc/$me/stat" || return 0
      [ "$parent" != "$session" ]
    else
      ! kill -0 "$session" 2>/dev/null
    fi
  }}
  cleanup() {{
    # Nothing may cut cleanup short, including the watchdog repeating itself.
    trap "" HUP INT TERM USR1
    reap "$watch"
    stop "$tool" "$tool_id"
    stop "$kr" "$kr_id"
    [ -z "$ctl" ] || rm -rf "$ctl"
    # dbus-run-session normally stops its bus; with it gone, we must. Checked
    # as the very last step, since the launcher may have died since the
    # watchdog looked. (Stopping the bus unconditionally would close even
    # this last instant, but makes dbus-run-session print a spurious
    # "dbus-daemon exited" on every run.)
    [ -n "$orphan" ] || ! orphaned || orphan=1
    [ -z "$orphan" ] || [ -z "$bus" ] || ! running "$bus" "$bus_id" || kill "$bus" 2>/dev/null || true
  }}
  trap cleanup EXIT
  trap "exit 143" HUP INT TERM
  trap "orphan=1; exit 143" USR1
  fail() {{
    echo "{prefix} $1 ($2)" >&2
    exit {exit}
  }}
  # Startup, bounded by elapsed time: each query may itself wait a second.
  deadline=$(( $(date +%s) + 10 ))
  # The bus pid, known before anything can go wrong, so an orphaned session
  # can always stop its own bus; without it we do not start.
  until [ -n "$bus" ]; do
    bus=$(ask GetConnectionUnixProcessID org.freedesktop.DBus)
    bus=${{bus##*uint32 }}
    case "$bus" in ""|*[!0-9]*) bus= ;; esac
    [ -z "$bus" ] || break
    [ "$(date +%s)" -lt "$deadline" ] || fail VK_ENTRA_DBUS_RUN_SESSION "bus did not report its pid"
    sleep 0.1
  done
  ident "$bus"
  bus_id=$id
  # Watchdog: notices the launcher dying while the tool runs.
  (
    inherited=$!
    trap "$NAP_TRAP" TERM
    until orphaned; do
      sleep 1 &
      wait $!
    done
    # Repeat until cleanup reaps us: bash defers a trap that lands just as
    # `wait` starts until the awaited child exits, which a hung tool never
    # does.
    while kill -USR1 "$me" 2>/dev/null; do
      sleep 1 &
      wait $!
    done
  ) </dev/null >/dev/null 2>&1 &
  watch=$!
  # A control directory of our own: the default, $XDG_RUNTIME_DIR/keyring,
  # is shared, and a new daemon takes its socket over from whatever holds it
  # (on a desktop, the user keyring). Ours live under a parent only we use,
  # named host-pid-starttime; one left by a killed run is swept once that
  # process is verifiably gone, never anything else.
  # A unix socket path is capped at 108 bytes: keep the parent short and the
  # entry name bounded (host as a checksum), so .../<entry>/control fits.
  # Measured in bytes, as the limit is. The /tmp fallback has a predictable
  # name, so it must be a real directory of ours, never a symlink.
  keyrings="$XDG_RUNTIME_DIR/vk-keyrings"
  [ "$(printf %s "$keyrings" | wc -c)" -le 60 ] || keyrings="/tmp/vk-keyrings-$(id -u)"
  [ ! -L "$keyrings" ] && mkdir -p "$keyrings" && [ ! -L "$keyrings" ] &&
    [ -O "$keyrings" ] && chmod 700 "$keyrings" ||
    fail VK_ENTRA_KEYRING_DAEMON "no private control directory"
  host=$(uname -n 2>/dev/null | cksum)
  host=${{host%% *}}
  if [ -r /proc/self/stat ]; then
    for stale in "$keyrings/$host"-*; do
      [ -d "$stale" ] && [ -O "$stale" ] || continue
      rest=${{stale#"$keyrings/$host"-}}
      pid=${{rest%%-*}}
      start=${{rest#*-}}
      case "$pid:$start" in *[!0-9:]*|:*|*:) continue ;; esac
      ident "$pid"
      [ "$id" = "$start" ] || rm -rf "$stale"
    done
  fi
  ident "$me"
  ctl="$keyrings/$host-$me-$id"
  rm -rf "$ctl"
  mkdir -m 700 "$ctl" || fail VK_ENTRA_KEYRING_DAEMON "no private control directory"
  hold
  printf %s "$(cat "$2")" | "$VK_ENTRA_KEYRING_DAEMON" --foreground --unlock --components=secrets --control-directory="$ctl" >/dev/null 2>&1 &
  kr=$!
  ident "$kr"
  kr_id=$id
  release
  shift 2
  # Ready means the secret service is on the bus, not merely that the daemon
  # has started.
  until case "$(ask NameHasOwner org.freedesktop.secrets)" in *"boolean true"*) true ;; *) false ;; esac; do
    running "$kr" "$kr_id" || fail VK_ENTRA_KEYRING_DAEMON "exited during startup"
    [ "$(date +%s)" -lt "$deadline" ] || fail VK_ENTRA_KEYRING_DAEMON "did not start within 10s"
    sleep 0.1
  done
  # In the background so a signal reaches our traps instead of waiting for the
  # tool; an async command would get /dev/null as stdin, so pass ours through.
  exec 3<&0
  hold
  "$0" "$@" <&3 3<&- &
  tool=$!
  ident "$tool"
  tool_id=$id
  release
  exec 3<&-
  rc=0
  wait "$tool" || rc=$?
  tool=
  exit "$rc"
' "$BIN" "$$" "$PW" "$@"
"#,
        bin = q(binary),
        pw = q(password_file),
        state = q(state_dir),
        exit = RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT,
        prefix = RUNTIME_DEPENDENCY_MESSAGE_PREFIX,
        check = CHECK_MODE_ENV,
    )
}

/// Write the generated runtime wrapper, if this tool declares one.
///
/// Also called before a sign-in: a copy installed by an older build has no
/// wrapper, and without one the tool cannot reach its own credential store.
/// Healing here means an upgrade does not silently leave the tool broken until
/// someone happens to reinstall it.
fn write_runtime_wrapper(e: &CliToolCatalogEntry) -> Result<(), CliToolError> {
    let Some(RuntimeWrapper::GraphCliSecretService) = e.runtime_wrapper else {
        return Ok(());
    };
    let binary = installed_binary_path(e);
    if !binary.is_file() {
        // Host-provided copy, or not installed: nothing of ours to wrap.
        return Ok(());
    }
    let wrapper = wrapper_path(e);
    let password_file = tool_dir(e.id).join(".keyring-password");
    let state_dir = tool_dir(e.id).join("state");
    std::fs::create_dir_all(&state_dir)?;
    write_if_changed(
        &wrapper,
        &graph_cli_wrapper_script(&binary, &password_file, &state_dir),
    )?;
    // Point bin/ at the wrapper; an older install still links the binary.
    #[cfg(unix)]
    {
        let link = bin_link_path(e.id);
        if link.read_link().ok().as_deref() != Some(wrapper.as_path()) {
            let tmp = cli_tools_bin_dir().join(format!(".tmp-{}", e.binary_name));
            let _ = std::fs::remove_file(&tmp);
            std::os::unix::fs::symlink(&wrapper, &tmp)?;
            std::fs::rename(&tmp, link)?;
        }
    }
    Ok(())
}

/// Replace an executable script only when its content changed, atomically.
///
/// The tools directory is shared by every host in a cluster and agents may be
/// executing the script right now, so it must never be observed half-written:
/// write a sibling unique to this process, then rename over the old file.
/// Comparing first keeps a routine status refresh from rewriting it at all.
fn write_if_changed(path: &Path, content: &str) -> Result<(), CliToolError> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| {
        std::fs::write(&tmp, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(result?)
}

/// Per-tool staging root, so concurrent installs of *different* tools never
/// touch each other's staging (the per-tool lock only guards one tool).
fn staging_dir(id: CliToolId) -> PathBuf {
    cli_tools_dir()
        .join(".staging")
        .join(entry(id).id.dir_name())
}

/// Best-effort removal of this tool's leftovers from crashed/failed installs.
/// Called under the tool's lock.
async fn clean_staging(id: CliToolId) {
    let dir = staging_dir(id);
    if dir.exists() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}

/// Delete version dirs other than the pinned one (kept layout: one version).
fn remove_stale_versions(e: &CliToolCatalogEntry) {
    let dir = tool_dir(e.id);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for d in entries.flatten() {
        let name = d.file_name();
        if d.path().is_dir() && name != std::ffi::OsStr::new(e.version) {
            let _ = std::fs::remove_dir_all(d.path());
        }
    }
}

/// Download `url` to `dest`, returning the artifact's sha256 (hex).
async fn download(url: &str, dest: &Path) -> Result<String, CliToolError> {
    let client = reqwest::Client::builder()
        .user_agent(format!("vibe-kanban/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| CliToolError::Download(e.to_string()))?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| CliToolError::Download(format!("{url}: {e}")))?;

    let mut file = tokio::fs::File::create(dest).await?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CliToolError::Download(format!("{url}: {e}")))?
    {
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Shared tail of both install strategies: move the fully-built staging
/// version dir into place under the tool dir.
fn promote_staged_version(e: &CliToolCatalogEntry, staged: &Path) -> Result<(), CliToolError> {
    let dir = tool_dir(e.id);
    std::fs::create_dir_all(&dir)?;
    let version_dir = dir.join(e.version);
    if version_dir.exists() {
        std::fs::remove_dir_all(&version_dir)?;
    }
    std::fs::rename(staged, &version_dir).map_err(|err| {
        CliToolError::Install(format!(
            "failed to move staged install into place: {err} (staging and data dirs must share a filesystem)"
        ))
    })
}

async fn install_archive(
    e: &'static CliToolCatalogEntry,
    archive: ArchiveKind,
) -> Result<String, CliToolError> {
    let source = platform_source(e).expect("checked by unsupported_reason");
    let url = source.url.replace("{version}", e.version);

    let stage = staging_dir(e.id).join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&stage)?;
    let result = async {
        let archive_path = stage.join("artifact");
        let actual = download(&url, &archive_path).await?;
        if actual != source.sha256 {
            return Err(CliToolError::ChecksumMismatch {
                url: url.clone(),
                expected: source.sha256.to_string(),
                actual,
            });
        }

        let extract_dir = stage.join("extracted");
        std::fs::create_dir_all(&extract_dir)?;
        let extract_to = extract_dir.clone();
        tokio::task::spawn_blocking(move || extract(archive, &archive_path, &extract_to))
            .await
            .map_err(|e| CliToolError::Extract(format!("extraction task panicked: {e}")))??;

        let binary = extract_dir.join(source.binary_path_in_archive);
        if !binary.is_file() {
            return Err(CliToolError::Extract(format!(
                "expected binary {} not found in archive",
                source.binary_path_in_archive
            )));
        }
        promote_staged_version(e, &extract_dir)?;
        Ok(format!("sha256:{}", source.sha256))
    }
    .await;

    let _ = std::fs::remove_dir_all(&stage);
    result
}

fn extract(kind: ArchiveKind, archive_path: &Path, dest: &Path) -> Result<(), CliToolError> {
    match kind {
        ArchiveKind::Zip => {
            let file = std::fs::File::open(archive_path)?;
            let mut zip = zip::ZipArchive::new(file)
                .map_err(|e| CliToolError::Extract(format!("invalid zip: {e}")))?;
            zip.extract(dest)
                .map_err(|e| CliToolError::Extract(format!("unzip failed: {e}")))?;
            Ok(())
        }
        ArchiveKind::TarGz => {
            let file = std::fs::File::open(archive_path)?;
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
            tar.unpack(dest)
                .map_err(|e| CliToolError::Extract(format!("untar (gz) failed: {e}")))?;
            Ok(())
        }
        ArchiveKind::TarXz => {
            let file = std::fs::File::open(archive_path)?;
            let mut tar = tar::Archive::new(xz2::read::XzDecoder::new(file));
            tar.unpack(dest)
                .map_err(|e| CliToolError::Extract(format!("untar (xz) failed: {e}")))?;
            Ok(())
        }
    }
}

/// az: build the venv directly at its final location — venvs hardcode their
/// creation path in `pyvenv.cfg` and script shebangs, so they cannot be moved
/// after creation. Atomicity holds because exposure still happens only via
/// the `bin/` symlink, created after pip succeeds.
///
/// Supply-chain caveat (recorded in the manifest verification string): the
/// top-level package version is pinned, and pip checks each downloaded
/// artifact against the sha256 the PyPI index advertises, but the transitive
/// dependency closure is resolved live — weaker than the pinned-hash archive
/// strategy. A hashed requirements set (`--require-hashes`) is the recorded
/// follow-up if az's venv path ever graduates from laptop-fallback status;
/// on the NixOS host az is expected to stay nix-managed.
async fn install_python_venv(
    e: &'static CliToolCatalogEntry,
    package: &'static str,
) -> Result<String, CliToolError> {
    let python3 = resolve_executable_path("python3")
        .await
        .expect("checked by unsupported_reason");

    let version_dir = tool_dir(e.id).join(e.version);
    if version_dir.exists() {
        std::fs::remove_dir_all(&version_dir)?;
    }
    let venv_dir = version_dir.join("venv");
    std::fs::create_dir_all(&version_dir)?;

    let result = async {
        run_checked(
            tokio::process::Command::new(&python3)
                .args(["-m", "venv"])
                .arg(&venv_dir),
            "python3 -m venv",
        )
        .await?;
        run_checked(
            tokio::process::Command::new(venv_dir.join("bin/pip"))
                .args(["install", "--no-input", "--disable-pip-version-check"])
                .arg(format!("{package}=={}", e.version)),
            "pip install",
        )
        .await?;
        if !venv_dir.join("bin").join(e.binary_name).is_file() {
            return Err(CliToolError::Install(format!(
                "venv did not produce a {} entry point",
                e.binary_name
            )));
        }
        Ok(format!(
            "pypi (pinned {package}=={}; per-artifact index hashes; transitive deps resolver-dependent)",
            e.version
        ))
    }
    .await;

    if result.is_err() {
        let _ = std::fs::remove_dir_all(&version_dir);
    }
    result
}

/// POSIX wrapper exposing the app-installed module tree to `pwsh`. The app
/// module root is *prepended* to any inherited `PSModulePath` so the pinned
/// SDK wins over user/global copies while `$PSHOME` built-in modules stay
/// available (pwsh always keeps its own module dir reachable). `pwsh` itself
/// is resolved from PATH at run time, so a host-provided copy keeps winning.
/// The module root is single-quoted so shell-special characters in the app
/// data path (spaces, `$`, quotes) can't alter the script.
fn powershell_wrapper_script(modules_dir: &Path) -> String {
    let quoted = format!(
        "'{}'",
        modules_dir.display().to_string().replace('\'', r"'\''")
    );
    format!(
        "#!/bin/sh\n\
         # Generated by vibe-kanban; do not edit.\n\
         PSModulePath={quoted}\"${{PSModulePath:+:$PSModulePath}}\"\n\
         export PSModulePath\n\
         exec pwsh \"$@\"\n",
    )
}

/// graph-powershell-1.0: `Save-PSResource` the pinned rollup module and its
/// dependency closure from PSGallery into staging, generate the pwsh wrapper,
/// then promote atomically. Never touches user/global PowerShell module
/// scopes.
///
/// Supply-chain caveat (recorded in the manifest verification string): the
/// rollup version is pinned and fetched from PSGallery over HTTPS, but the
/// workload-module dependency closure is resolved at install time and no
/// per-artifact hashes are pinned — weaker than the archive strategy.
async fn install_powershell_module(
    e: &'static CliToolCatalogEntry,
    module: &'static str,
) -> Result<String, CliToolError> {
    let pwsh = resolve_executable_path("pwsh")
        .await
        .expect("checked by unsupported_reason");

    let stage = staging_dir(e.id).join(uuid::Uuid::new_v4().to_string());
    let modules_stage = stage.join("modules");
    std::fs::create_dir_all(&modules_stage)?;

    let result = async {
        // PSResourceGet ships in-box with pwsh 7.4+; if it's missing,
        // run_checked surfaces pwsh's own error. The staging path travels via
        // an env var so no filesystem path is ever interpolated into
        // PowerShell source (module/version are compile-time constants).
        run_checked(
            tokio::process::Command::new(&pwsh)
                .env("VK_PSRESOURCE_PATH", &modules_stage)
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!(
                    "Save-PSResource -Name '{module}' -Version '{version}' -Repository PSGallery -Path $env:VK_PSRESOURCE_PATH -TrustRepository -ErrorAction Stop",
                    version = e.version,
                )),
            "pwsh Save-PSResource",
        )
        .await?;

        if !modules_stage.join(module).join(e.version).is_dir() {
            return Err(CliToolError::Install(format!(
                "Save-PSResource did not produce {module}/{}",
                e.version
            )));
        }
        // The rollup nupkg alone is just a manifest declaring its workload
        // modules as dependencies; an empty closure means nothing usable was
        // installed.
        let has_dependency = std::fs::read_dir(&modules_stage)?
            .flatten()
            .any(|d| d.path().is_dir() && d.file_name() != std::ffi::OsStr::new(module));
        if !has_dependency {
            return Err(CliToolError::Install(format!(
                "Save-PSResource saved {module} without its dependency modules"
            )));
        }

        // The wrapper points at the post-promotion module root.
        let final_modules = tool_dir(e.id).join(e.version).join("modules");
        let wrapper = stage.join(e.binary_name);
        std::fs::write(&wrapper, powershell_wrapper_script(&final_modules))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
        }

        promote_staged_version(e, &stage)?;
        Ok(format!(
            "psgallery (pinned {module}=={}; dependency closure resolved at install time; no per-artifact hash pinning)",
            e.version
        ))
    }
    .await;

    let _ = std::fs::remove_dir_all(&stage);
    result
}

async fn run_checked(
    command: &mut tokio::process::Command,
    label: &str,
) -> Result<(), CliToolError> {
    let output = command
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| CliToolError::Install(format!("{label}: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut start = stderr.len().saturating_sub(800);
        while !stderr.is_char_boundary(start) {
            start += 1;
        }
        let tail = &stderr[start..];
        return Err(CliToolError::Install(format!(
            "{label} exited with {}: {tail}",
            output.status
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_ids() -> Vec<CliToolId> {
        catalog().iter().map(|e| e.id).collect()
    }

    #[test]
    fn catalog_covers_every_tool_id_exactly_once() {
        let ids = catalog_ids();
        assert_eq!(ids.len(), CliToolId::ALL.len());
        for id in CliToolId::ALL {
            assert_eq!(ids.iter().filter(|i| **i == id).count(), 1);
        }
    }

    #[test]
    fn every_archive_source_has_a_pinned_sha256() {
        for e in catalog() {
            for s in e.sources {
                assert_eq!(
                    s.sha256.len(),
                    64,
                    "{}: sha256 must be pinned",
                    e.binary_name
                );
                assert!(
                    s.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                    "{}: sha256 must be hex",
                    e.binary_name
                );
                assert!(
                    s.url.starts_with("https://"),
                    "{}: downloads must be HTTPS",
                    e.binary_name
                );
            }
        }
    }

    #[test]
    fn wire_ids_round_trip_kebab_case() {
        for id in CliToolId::ALL {
            let wire = serde_json::to_string(&id).unwrap();
            assert_eq!(wire.trim_matches('"'), entry(id).id.dir_name());
            let back: CliToolId = serde_json::from_str(&wire).unwrap();
            assert_eq!(back, id);
        }
    }

    #[test]
    fn acli_catalog_entry_is_pinned_and_linux_only() {
        let e = entry(CliToolId::Acli);
        assert_eq!(e.id.dir_name(), "acli");
        assert_eq!(
            serde_json::to_string(&CliToolId::Acli).unwrap(),
            r#""acli""#
        );
        assert_eq!(
            serde_json::from_str::<CliToolId>(r#""acli""#).unwrap(),
            CliToolId::Acli
        );
        assert_eq!(e.binary_name, "acli");
        assert_eq!(e.display_name, "Atlassian CLI");
        assert_eq!(e.description, "Atlassian Cloud command line interface");
        assert_eq!(e.version, "1.3.22-stable");
        assert_eq!(
            e.docs_url,
            "https://developer.atlassian.com/cloud/acli/guides/install-acli/"
        );
        assert_eq!(e.version_args, &["--version"]);
        assert!(matches!(
            e.strategy,
            InstallStrategy::ArchiveBinary {
                archive: ArchiveKind::TarGz
            }
        ));

        assert_eq!(e.sources.len(), 2);
        let amd64 = platform_source_for(e, "linux", "x86_64").unwrap();
        assert_eq!(
            amd64.url,
            "https://acli.atlassian.com/linux/{version}/acli_{version}_linux_amd64.tar.gz"
        );
        assert_eq!(
            amd64.sha256,
            "de9e0a60a556e4119428b9072f6ca787e75b9f9a538aa71ebcc8084deb8ca1a6"
        );
        assert_eq!(
            amd64.binary_path_in_archive,
            "acli_1.3.22-stable_linux_amd64/acli"
        );

        let arm64 = platform_source_for(e, "linux", "aarch64").unwrap();
        assert_eq!(
            arm64.url,
            "https://acli.atlassian.com/linux/{version}/acli_{version}_linux_arm64.tar.gz"
        );
        assert_eq!(
            arm64.sha256,
            "1a9e86d0b46a62a8f1992c1ef98b3af7e9a9ee3f76d0efa215fe1f2d1b2fd139"
        );
        assert_eq!(
            arm64.binary_path_in_archive,
            "acli_1.3.22-stable_linux_arm64/acli"
        );
        assert!(e.sources.iter().all(|s| s.os == "linux"));
    }

    #[test]
    fn archive_sources_preserve_existing_binary_paths() {
        let expected = [
            (CliToolId::Aws, "aws/dist/aws"),
            (CliToolId::Op, "op"),
            (CliToolId::Gam, "gam7/gam"),
            (CliToolId::MgcBeta, "mgc-beta"),
            (CliToolId::Gws, "gws"),
        ];

        for (id, binary_path) in expected {
            let e = entry(id);
            assert!(matches!(e.strategy, InstallStrategy::ArchiveBinary { .. }));
            assert!(
                !e.sources.is_empty(),
                "{} should keep explicit archive sources",
                e.binary_name
            );
            for source in e.sources {
                assert_eq!(
                    source.binary_path_in_archive, binary_path,
                    "{} {}/{} archive binary path changed",
                    e.binary_name, source.os, source.arch
                );
            }
        }
    }

    #[test]
    fn a_wrapped_tool_is_reached_through_its_wrapper() {
        // Running the bare binary skips the environment its credential store
        // needs, so it fails auth before it can even open a browser.
        let mgc = entry(CliToolId::MgcBeta);
        assert_eq!(link_target(mgc), wrapper_path(mgc));
        assert_ne!(link_target(mgc), installed_binary_path(mgc));
        // Unwrapped tools are unaffected.
        let aws = entry(CliToolId::Aws);
        assert_eq!(link_target(aws), installed_binary_path(aws));
    }

    #[test]
    fn only_durably_verifiable_tools_offer_login() {
        // Vendor login driven in a PTY.
        assert!(matches!(
            entry(CliToolId::Gam).auth,
            CliToolAuthStrategy::Command { .. }
        ));
        // Entra tools: their own headless login is Conditional-Access blocked,
        // so vibe-kanban mints the token and writes it to their credential
        // store instead. Still login-capable, and still durably verifiable.
        for id in [CliToolId::Az, CliToolId::GraphPowershell10] {
            assert!(matches!(
                entry(id).auth,
                CliToolAuthStrategy::EntraMint { .. }
            ));
        }
        // mgc-beta's own browser flow does work; it only needed a browser that
        // could reach its loopback listener. It carries a runtime wrapper
        // because that flow's credential store needs a secret service.
        assert!(matches!(
            entry(CliToolId::MgcBeta).auth,
            CliToolAuthStrategy::EntraNativeBrowser { .. }
        ));
        assert_eq!(
            entry(CliToolId::MgcBeta).runtime_wrapper,
            Some(RuntimeWrapper::GraphCliSecretService),
        );
        // acli signs in from a 1Password API token, verified by a page read.
        assert!(matches!(
            entry(CliToolId::Acli).auth,
            CliToolAuthStrategy::ApiToken { .. }
        ));
        for id in [CliToolId::Aws, CliToolId::Op, CliToolId::Gws] {
            assert!(matches!(
                entry(id).auth,
                CliToolAuthStrategy::Unsupported(_)
            ));
        }
    }

    #[test]
    fn az_probe_acquires_a_token_rather_than_reading_the_cache() {
        let args = probe_args_of(entry(CliToolId::Az)).unwrap();
        assert_eq!(args, ["account", "get-access-token", "--output", "none"]);
    }

    #[test]
    fn acli_probe_reads_the_configured_page_and_names_missing_config() {
        assert_eq!(
            acli_probe_args_for(Some(" 4796448789 ".into())).unwrap(),
            ["confluence", "page", "view", "--id", "4796448789", "--json"]
        );
        let missing = acli_probe_args_for(None).unwrap_err();
        assert!(missing.contains("VK_ATLASSIAN_VERIFY_PAGE_ID"), "{missing}");
        // Never interpolate anything but a page id into the argv.
        assert!(acli_probe_args_for(Some("1 --site evil".into())).is_err());
        assert!(unattended_login(CliToolId::Acli));
        assert!(unattended_login(CliToolId::Az));
        assert!(!unattended_login(CliToolId::Gam), "gam needs a terminal");
        assert!(!unattended_login(CliToolId::Aws), "AWS is a scope target");
    }

    #[test]
    fn graph_powershell_catalog_entry_is_pinned_and_stable() {
        let e = entry(CliToolId::GraphPowershell10);
        assert_eq!(e.id.dir_name(), "graph-powershell-1.0");
        // The explicit serde rename must survive: kebab-case autorename
        // would produce "graph-powershell10".
        assert_eq!(
            serde_json::to_string(&CliToolId::GraphPowershell10).unwrap(),
            r#""graph-powershell-1.0""#
        );
        assert_eq!(
            serde_json::from_str::<CliToolId>(r#""graph-powershell-1.0""#).unwrap(),
            CliToolId::GraphPowershell10
        );
        assert_eq!(e.binary_name, "graph-powershell-1.0");
        assert_eq!(e.display_name, "Microsoft Graph PowerShell (v1.0)");
        assert_eq!(e.version, "2.38.1");
        assert_eq!(e.version_args, &["--version"]);
        assert_eq!(
            e.docs_url,
            "https://learn.microsoft.com/en-us/powershell/microsoftgraph/installation?view=graph-powershell-1.0"
        );
        assert!(
            e.sources.is_empty(),
            "gallery installs have no direct artifact source"
        );
        assert!(matches!(
            e.strategy,
            InstallStrategy::PowerShellModule {
                module: "Microsoft.Graph"
            }
        ));
        // Sign-in is minted by vibe-kanban rather than delegated to the SDK:
        // the device-code flow it would otherwise use is refused tenant-wide.
        assert!(matches!(
            e.auth,
            CliToolAuthStrategy::EntraMint {
                client_id: crate::services::entra_mint::GRAPH_CLIENT_ID,
                ..
            }
        ));
    }

    #[test]
    fn powershell_wrapper_prepends_module_path_and_forwards_args() {
        let script = powershell_wrapper_script(Path::new("/opt/vk/graph/2.38.1/modules"));
        assert!(script.starts_with("#!/bin/sh\n"));
        // Prepend, never clobber: an inherited PSModulePath must survive
        // behind the app module root.
        assert!(script.contains(
            "PSModulePath='/opt/vk/graph/2.38.1/modules'\"${PSModulePath:+:$PSModulePath}\""
        ));
        assert!(script.contains("export PSModulePath"));
        assert!(script.ends_with("exec pwsh \"$@\"\n"));

        // Shell-special characters in the app data path stay inert.
        let hostile = powershell_wrapper_script(Path::new("/data/o'brien $HOME/modules"));
        assert!(hostile.contains(r#"PSModulePath='/data/o'\''brien $HOME/modules'"#));
    }

    #[cfg(unix)]
    fn graph_cli_wrapper_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        // Hostile path: quotes and `$` must stay literal in the script.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("o'brien $HOME");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let exe = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        // Stand-ins: dbus-run-session, like the real one, runs a bus and the
        // session as children and stops the bus when the session ends; the
        // keyring daemon swallows the password; the tool echoes its args and
        // exits with a distinctive status.
        exe(
            "dbus-run-session",
            "d=$(dirname \"$0\")\ntouch \"$d/dbus-ran\"\nsleep 60 </dev/null >/dev/null 2>&1 &\nbus=$!\necho $bus > \"$d/bus-pid\"\nshift\n\"$@\" &\nchild=$!\nwait $child\nrc=$?\nkill $bus\nexit $rc",
        );
        // Stand-in keyring: records its pid, announces itself like the real
        // one, then lingers like a daemon would until it is killed.
        exe(
            "gnome-keyring-daemon",
            "echo \"$*\" > \"$(dirname \"$0\")/keyring-args\"\necho $$ > \"$(dirname \"$0\")/keyring-pid\"\necho GNOME_KEYRING_CONTROL=x\ncat >/dev/null\nexec sleep 60",
        );
        // Answers the two questions the session shell asks: the keyring owns
        // the secret service once it has started, and the bus pid is the one
        // the stand-in launcher recorded.
        exe(
            "dbus-send",
            "d=$(dirname \"$0\")\ncase \"$*\" in\n  *NameHasOwner*) [ -s \"$d/keyring-pid\" ] && echo '   boolean true' || echo '   boolean false' ;;\n  *GetConnectionUnixProcessID*) [ -s \"$d/bus-pid\" ] && echo \"   uint32 $(cat \"$d/bus-pid\")\" ;;\nesac\nexit 0",
        );
        let binary = exe("mgc-beta", "printf '%s' \"$*\"\nexit 7");
        let wrapper = root.join("mgc-beta-wrapper");
        std::fs::write(
            &wrapper,
            graph_cli_wrapper_script(
                &binary,
                &root.join(".keyring-password"),
                &root.join("state"),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, root, binary, wrapper)
    }

    #[cfg(unix)]
    fn run_graph_cli_wrapper(
        wrapper: &Path,
        vars: &[(&str, &Path)],
        check_mode: bool,
    ) -> std::process::Output {
        let mut command = std::process::Command::new(wrapper);
        command
            .args(["users", "list"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        for (key, value) in vars {
            command.env(key, value);
        }
        if check_mode {
            command.env(CHECK_MODE_ENV, "1");
        }
        // A fork in a concurrent test can briefly hold the just-written script
        // open for writing; exec then fails with ETXTBSY. Retry only that.
        for _ in 0..50 {
            match command.output() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                result => return result.unwrap(),
            }
        }
        panic!("wrapper stayed busy (ETXTBSY)")
    }

    #[cfg(unix)]
    #[test]
    fn graph_cli_wrapper_names_a_missing_dependency_without_its_value() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();

        let unset = run_graph_cli_wrapper(&wrapper, &[], false);
        assert_eq!(
            unset.status.code(),
            Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT)
        );
        let stderr = String::from_utf8_lossy(&unset.stderr);
        assert!(stderr.contains(&format!(
            "{RUNTIME_DEPENDENCY_MESSAGE_PREFIX} VK_ENTRA_DBUS_RUN_SESSION (not set)"
        )));

        // A garbage-collected store path is as unavailable as an unset one,
        // and the path itself never reaches the message.
        let stale = Path::new("/nix/store/gone-dbus/bin/dbus-run-session");
        let collected = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", stale),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            false,
        );
        assert_eq!(
            collected.status.code(),
            Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT)
        );
        let stderr = String::from_utf8_lossy(&collected.stderr);
        assert!(stderr.contains("VK_ENTRA_DBUS_RUN_SESSION (not executable)"));
        assert!(!stderr.contains("gone-dbus"));

        let no_lib = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("missing-lib")),
            ],
            false,
        );
        assert!(
            String::from_utf8_lossy(&no_lib.stderr)
                .contains("VK_ENTRA_LIBSECRET_LIB (not a directory)")
        );
        // Nothing was launched and no credential state was created.
        assert!(!root.join("dbus-ran").exists());
        assert!(!root.join(".keyring-password").exists());
    }

    #[cfg(unix)]
    #[test]
    fn graph_cli_wrapper_requires_dbus_send_beside_the_launcher() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        std::fs::remove_file(root.join("dbus-send")).unwrap();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            true,
        );
        assert_eq!(out.status.code(), Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("VK_ENTRA_DBUS_RUN_SESSION (no dbus-send beside it)"));
        assert!(!stderr.contains(&*root.to_string_lossy()));
    }

    #[cfg(unix)]
    #[test]
    fn graph_cli_wrapper_check_mode_validates_without_launching() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            true,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert!(!root.join("dbus-ran").exists());
        assert!(!root.join(".keyring-password").exists());
        assert!(!root.join("state").exists());
    }

    #[cfg(unix)]
    #[test]
    fn graph_cli_wrapper_runs_the_tool_with_its_isolated_credential_store() {
        let (_dir, root, binary, wrapper) = graph_cli_wrapper_fixture();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            false,
        );
        // The tool's own status and args come through unchanged.
        assert_eq!(
            out.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "users list");
        assert!(root.join("dbus-ran").exists());
        // The keyring belongs to the session: once the tool is done, none is
        // left behind (daemonizing it leaked one process per invocation).
        let pid = std::fs::read_to_string(root.join("keyring-pid"))
            .unwrap()
            .trim()
            .to_string();
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "keyring daemon {pid} outlived the wrapper");
        // Each run has a control directory of its own, gone afterwards: the
        // shared default would take the socket over from another keyring.
        let args = std::fs::read_to_string(root.join("keyring-args")).unwrap();
        let ctl = args
            .split_whitespace()
            .find_map(|a| a.strip_prefix("--control-directory="))
            .expect("keyring started without a private control directory");
        assert!(
            Path::new(ctl)
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "vk-keyrings"),
            "{ctl}"
        );
        assert!(!Path::new(ctl).exists(), "{ctl} was left behind");
        // Credential isolation is part of the contract: the keyring and the
        // MSAL cache stay in the wrapper-owned paths beside the tool.
        assert!(root.join(".keyring-password").exists());
        assert!(root.join("state").is_dir());
        let script = std::fs::read_to_string(&wrapper).unwrap();
        let quoted = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
        assert!(script.contains(&format!("BIN={}", quoted(&binary))));
        assert!(script.contains(&format!("PW={}", quoted(&root.join(".keyring-password")))));
        assert!(script.contains(&format!("XDG_DATA_HOME={}", quoted(&root.join("state")))));
    }

    #[cfg(unix)]
    #[test]
    fn a_keyring_that_dies_at_startup_is_a_runtime_failure_not_a_tool_run() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        // Dies without ever announcing itself.
        std::fs::write(
            root.join("gnome-keyring-daemon"),
            "#!/bin/sh\ncat >/dev/null\nexit 1\n",
        )
        .unwrap();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            false,
        );
        assert_eq!(out.status.code(), Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT));
        // The tool never ran, and the message names the dependency only.
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            agent_tools::runtime_dependency_message(out.status.code(), &stderr).as_deref(),
            Some("runtime dependency unavailable: VK_ENTRA_KEYRING_DAEMON (exited during startup)")
        );
        assert!(!stderr.contains(&*root.to_string_lossy()));
    }

    #[cfg(unix)]
    #[test]
    fn a_long_runtime_dir_still_gets_a_control_socket_path_that_fits() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        let long = root.join("x".repeat(80));
        std::fs::create_dir_all(&long).unwrap();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
                ("XDG_RUNTIME_DIR", &long),
            ],
            false,
        );
        assert_eq!(
            out.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let args = std::fs::read_to_string(root.join("keyring-args")).unwrap();
        let ctl = args
            .split_whitespace()
            .find_map(|a| a.strip_prefix("--control-directory="))
            .unwrap()
            .to_string();
        // Linux's sun_path holds 108 bytes, terminator included.
        assert!(format!("{ctl}/control").len() < 108, "{ctl}");
        assert!(ctl.starts_with("/tmp/vk-keyrings-"), "{ctl}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_keyring_parent_is_refused() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        // Short enough that the wrapper uses <runtime>/vk-keyrings rather than
        // its /tmp fallback, wherever the platform keeps temp files.
        let short = tempfile::Builder::new()
            .prefix("vk")
            .tempdir_in("/tmp")
            .unwrap();
        let runtime = short.path().join("rt");
        assert!(runtime.join("vk-keyrings").as_os_str().len() <= 60);
        let elsewhere = short.path().join("elsewhere");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, runtime.join("vk-keyrings")).unwrap();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
                ("XDG_RUNTIME_DIR", &runtime),
            ],
            false,
        );
        assert_eq!(out.status.code(), Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT));
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("VK_ENTRA_KEYRING_DAEMON (no private control directory)")
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_bus_that_never_reports_its_pid_fails_before_the_tool_runs() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        std::fs::write(
            root.join("dbus-send"),
            "#!/bin/sh\ncase \"$*\" in *NameHasOwner*) echo '   boolean true' ;; esac\nexit 0\n",
        )
        .unwrap();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            false,
        );
        assert_eq!(out.status.code(), Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT));
        assert!(out.stdout.is_empty(), "the tool ran");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("VK_ENTRA_DBUS_RUN_SESSION (bus did not report its pid)")
        );
        // The keyring was never started.
        assert!(!root.join("keyring-pid").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_keyring_that_ignores_sigterm_cannot_hang_the_wrapper() {
        let (_dir, root, _, wrapper) = graph_cli_wrapper_fixture();
        std::fs::write(
            root.join("gnome-keyring-daemon"),
            "#!/bin/sh\ntrap '' TERM\necho $$ > \"$(dirname \"$0\")/keyring-pid\"\necho GNOME_KEYRING_CONTROL=x\ncat >/dev/null\nexec sleep 60\n",
        )
        .unwrap();
        let started = std::time::Instant::now();
        let out = run_graph_cli_wrapper(
            &wrapper,
            &[
                ("VK_ENTRA_DBUS_RUN_SESSION", &root.join("dbus-run-session")),
                (
                    "VK_ENTRA_KEYRING_DAEMON",
                    &root.join("gnome-keyring-daemon"),
                ),
                ("VK_ENTRA_LIBSECRET_LIB", &root.join("lib")),
            ],
            false,
        );
        // The tool's own status, after a bounded shutdown grace period.
        assert_eq!(out.status.code(), Some(7));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "cleanup waited {:?} on the keyring",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(root.join("keyring-pid")).unwrap();
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "keyring {} survived", pid.trim());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_launcher_killed_just_before_the_tool_exits_still_loses_its_bus() {
        let (_dir, root, binary, wrapper) = graph_cli_wrapper_fixture();
        std::fs::write(
            root.join("dbus-run-session"),
            "#!/bin/sh\nd=$(dirname \"$0\")\nsleep 60 &\necho $! > \"$d/bus-pid\"\nshift\n\"$@\" &\nwait $!\n",
        )
        .unwrap();
        // The tool exits as soon as it is told to: well inside the
        // watchdog's one-second poll.
        std::fs::write(
            &binary,
            "#!/bin/sh\nd=$(dirname \"$0\")\necho $$ > \"$d/tool-pid\"\nwhile [ ! -e \"$d/go\" ]; do sleep 0.05; done\nexit 0\n",
        )
        .unwrap();
        let mut command = std::process::Command::new(&wrapper);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", &root)
            .env("VK_ENTRA_DBUS_RUN_SESSION", root.join("dbus-run-session"))
            .env("VK_ENTRA_KEYRING_DAEMON", root.join("gnome-keyring-daemon"))
            .env("VK_ENTRA_LIBSECRET_LIB", root.join("lib"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut launcher = None;
        for _ in 0..50 {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                result => {
                    launcher = Some(result.unwrap());
                    break;
                }
            }
        }
        let mut launcher = launcher.expect("wrapper never started");
        for _ in 0..250 {
            if std::fs::read_to_string(root.join("tool-pid")).is_ok_and(|p| !p.trim().is_empty()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let bus = std::fs::read_to_string(root.join("bus-pid")).unwrap();
        let bus = bus.trim();
        launcher.kill().unwrap();
        launcher.wait().unwrap();
        std::fs::write(root.join("go"), "").unwrap();
        let alive = |pid: &str| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        let mut left = true;
        for _ in 0..400 {
            left = alive(bus);
            if !left {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(!left, "bus {bus} outlived its session");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn killing_only_the_launcher_still_stops_the_session() {
        let (_dir, root, binary, wrapper) = graph_cli_wrapper_fixture();
        // Like the real dbus-run-session: the session runs as a *child* of the
        // launcher, which forwards no signal to it.
        // It also runs a stand-in bus, which only the session shell can stop
        // once the launcher is gone.
        std::fs::write(
            root.join("dbus-run-session"),
            "#!/bin/sh\nd=$(dirname \"$0\")\nsleep 60 &\necho $! > \"$d/bus-pid\"\nshift\n\"$@\" &\nwait $!\n",
        )
        .unwrap();
        // A hung tool that ignores SIGTERM must still be stopped.
        std::fs::write(
            &binary,
            "#!/bin/sh\ntrap '' TERM\necho $$ > \"$(dirname \"$0\")/tool-pid\"\nexec sleep 60\n",
        )
        .unwrap();

        let mut command = std::process::Command::new(&wrapper);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TMPDIR", &root)
            .env("VK_ENTRA_DBUS_RUN_SESSION", root.join("dbus-run-session"))
            .env("VK_ENTRA_KEYRING_DAEMON", root.join("gnome-keyring-daemon"))
            .env("VK_ENTRA_LIBSECRET_LIB", root.join("lib"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut launcher = None;
        for _ in 0..50 {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                result => {
                    launcher = Some(result.unwrap());
                    break;
                }
            }
        }
        let mut launcher = launcher.expect("wrapper never started");
        let read_pid = |name: &str| {
            for _ in 0..250 {
                if let Ok(pid) = std::fs::read_to_string(root.join(name))
                    && !pid.trim().is_empty()
                {
                    return pid.trim().to_string();
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("{name} never written");
        };
        let tool = read_pid("tool-pid");
        let keyring = read_pid("keyring-pid");
        let bus = read_pid("bus-pid");

        // SIGKILL the launcher pid alone: nothing can be forwarded.
        launcher.kill().unwrap();
        launcher.wait().unwrap();

        let alive = |pid: &str| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        let mut left = true;
        // The watchdog polls once a second; SIGKILL follows SIGTERM after 2s.
        for _ in 0..400 {
            left = alive(&tool) || alive(&keyring) || alive(&bus);
            if !left {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            !left,
            "tool {tool}, keyring {keyring} or bus {bus} outlived the killed launcher"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_hung_wrapper_leaves_no_keyring_behind() {
        let (_dir, root, binary, wrapper) = graph_cli_wrapper_fixture();
        // The tool hangs, recording its pid so we can check it died too.
        std::fs::write(
            &binary,
            "#!/bin/sh\necho $$ > \"$(dirname \"$0\")/tool-pid\"\nexec sleep 60\n",
        )
        .unwrap();
        let mut command = tokio::process::Command::new(&wrapper);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("VK_ENTRA_DBUS_RUN_SESSION", root.join("dbus-run-session"))
            .env("VK_ENTRA_KEYRING_DAEMON", root.join("gnome-keyring-daemon"))
            .env("VK_ENTRA_LIBSECRET_LIB", root.join("lib"))
            .env("TMPDIR", &root);
        let read_pid = |name: &str| std::fs::read_to_string(root.join(name)).ok();
        let mut out = None;
        // Retry only ETXTBSY from a concurrent test's fork (see run_graph_cli_wrapper).
        for _ in 0..50 {
            match utils::process::output_with_deadline(
                &mut command,
                std::time::Duration::from_secs(3),
            )
            .await
            {
                Err(e) if e.raw_os_error() == Some(26) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await
                }
                result => {
                    out = Some(result.unwrap());
                    break;
                }
            }
        }
        assert!(
            out.expect("wrapper never started").is_none(),
            "tool should hang"
        );
        let alive = |pid: &str| {
            let pid = pid.trim();
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|stat| !stat.contains(") Z "))
                .unwrap_or_else(|_| {
                    std::process::Command::new("kill")
                        .args(["-0", pid])
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                })
        };
        let keyring = read_pid("keyring-pid").expect("keyring started");
        let tool = read_pid("tool-pid").expect("tool started");
        let mut left = true;
        for _ in 0..100 {
            left = alive(&keyring) || alive(&tool);
            if !left {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !left,
            "keyring {keyring} or tool {tool} outlived the cancelled wrapper"
        );
        // SIGKILL runs no trap, so the private runtime dir (under TMPDIR) may
        // hold this run's keyring control directory, and nothing else; the
        // next run sweeps it.
        let runtime = || {
            std::fs::read_dir(&root)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_string_lossy().starts_with("vk-runtime-"))
                .expect("private runtime dir")
                .path()
        };
        // Only the dbus session dir and our own keyring parent, which holds
        // at most this run's control directory.
        let top: Vec<_> = std::fs::read_dir(runtime())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "dbus-1" && name != "vk-keyrings")
            .collect();
        assert!(top.is_empty(), "left behind: {top:?}");
        // A directory that is not ours to sweep survives every run.
        let foreign = runtime().join("vk-keyrings").join("not-a-run");
        std::fs::create_dir_all(&foreign).unwrap();
        let ours = || -> Vec<String> {
            std::fs::read_dir(runtime().join("vk-keyrings"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name != "not-a-run")
                .collect()
        };
        assert!(ours().len() <= 1, "{:?}", ours());
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        let next =
            utils::process::output_with_deadline(&mut command, std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .expect("second run finished");
        assert!(
            next.status.success(),
            "{}",
            String::from_utf8_lossy(&next.stderr)
        );
        // The sweep verifies a run is gone through /proc, so it only runs
        // (and is only checked) where /proc exists.
        if cfg!(target_os = "linux") {
            assert!(ours().is_empty(), "not swept: {:?}", ours());
        }
        assert!(foreign.is_dir(), "swept a directory that was not ours");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_probes_cannot_autolaunch_a_session_bus() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // The service's own bus if it has one, otherwise disabled -- never
        // unset. The script compares (the address may be long) and prints a
        // short verdict, since version output is truncated.
        let expected = dir.path().join("expected");
        std::fs::write(
            &expected,
            utils::process::service_session_bus_address().as_encoded_bytes(),
        )
        .unwrap();
        let script = dir.path().join("tool");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"${{DBUS_SESSION_BUS_ADDRESS-unset}}\" = \"$(cat '{}')\" ] && echo same || echo different\n",
                expected.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe_version(&script, &[]).await.as_deref(), Some("same"));
    }

    #[test]
    fn a_missing_runtime_is_never_reported_as_signed_out() {
        let stderr =
            format!("{RUNTIME_DEPENDENCY_MESSAGE_PREFIX} VK_ENTRA_LIBSECRET_LIB (not set)");
        let (state, message) =
            classify_auth_probe(false, Some(RUNTIME_DEPENDENCY_UNAVAILABLE_EXIT), &stderr);
        assert_eq!(state, CliToolAuthState::Unknown);
        assert_eq!(
            message.as_deref(),
            Some("Runtime dependency unavailable: VK_ENTRA_LIBSECRET_LIB (not set)")
        );
        // An ordinary failed probe is still "not signed in", with no stderr.
        assert_eq!(
            classify_auth_probe(false, Some(1), "AADSTS700082: token expired"),
            (CliToolAuthState::Unauthenticated, None)
        );
        assert_eq!(
            classify_auth_probe(true, Some(0), ""),
            (CliToolAuthState::Authenticated, None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_rewrites_are_atomic_and_skip_unchanged_content() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool-wrapper");
        write_if_changed(&path, "#!/bin/sh\necho one\n").unwrap();
        let first = std::fs::metadata(&path).unwrap().ino();
        write_if_changed(&path, "#!/bin/sh\necho one\n").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), first);
        write_if_changed(&path, "#!/bin/sh\necho two\n").unwrap();
        // Replaced by rename, never truncated in place under a running reader.
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), first);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/sh\necho two\n"
        );
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 1);
    }

    #[cfg(unix)]
    #[test]
    fn powershell_wrapper_executes_and_forwards_args() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let modules = dir.path().join("modules");
        // Stand-in `pwsh` that proves exec + arg forwarding + env without
        // needing a real PowerShell on the test host.
        let fake_pwsh = dir.path().join("pwsh");
        std::fs::write(
            &fake_pwsh,
            "#!/bin/sh\nprintf '%s|%s' \"$PSModulePath\" \"$*\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_pwsh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wrapper = dir.path().join("graph-powershell-1.0");
        std::fs::write(&wrapper, powershell_wrapper_script(&modules)).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = std::process::Command::new(&wrapper)
            .args(["-NoLogo", "-Command", "Get-MgContext"])
            .env("PATH", dir.path())
            .env("PSModulePath", "/inherited")
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout,
            format!(
                "{}:/inherited|-NoLogo -Command Get-MgContext",
                modules.display()
            )
        );
    }

    #[test]
    fn acli_uses_existing_unsupported_platform_matrix() {
        let e = entry(CliToolId::Acli);
        assert!(platform_source_for(e, "linux", "x86_64").is_some());
        assert!(platform_source_for(e, "linux", "aarch64").is_some());
        assert!(platform_source_for(e, "linux", "arm").is_none());
        assert!(platform_source_for(e, "macos", "aarch64").is_none());
        assert!(platform_source_for(e, "windows", "x86_64").is_none());
    }

    #[test]
    fn login_lock_rejects_a_concurrent_session() {
        let first = try_begin_login(CliToolId::Az).expect("first login owns lock");
        assert!(try_begin_login(CliToolId::Az).is_none());
        drop(first);
        assert!(try_begin_login(CliToolId::Az).is_some());
    }

    #[test]
    fn manifest_round_trips() {
        let m = InstalledManifest {
            version: "1.2.3".into(),
            installed_at: "2026-07-10T00:00:00Z".into(),
            verification: "sha256:abc".into(),
        };
        let raw = serde_json::to_string(&m).unwrap();
        let back: InstalledManifest = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.version, m.version);
        assert_eq!(back.installed_at, m.installed_at);
        assert_eq!(back.verification, m.verification);
    }

    /// Real end-to-end install/remove against vendor download servers.
    /// Ignored by default (network + ~70MB); run explicitly for the
    /// acceptance pass: `cargo test -p services -- --ignored cli_tools`.
    /// Uses the debug-build asset dir (dev_assets/cli-tools) and cleans up.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore]
    async fn install_and_remove_archive_tools_end_to_end() {
        for id in [
            CliToolId::Op,
            CliToolId::Aws,
            CliToolId::Acli,
            CliToolId::Gws,
        ] {
            let e = entry(id);
            let installed = install(id).await.expect("install should succeed");
            let app = installed.app.expect("app copy should be reported");
            assert_eq!(app.version, e.version);

            let link = bin_link_path(id);
            let target = std::fs::read_link(&link).expect("bin symlink exists");
            assert!(
                target.starts_with(cli_tools_dir()),
                "symlink must point inside the app-owned dir"
            );
            let out = std::process::Command::new(&link)
                .args(e.version_args)
                .output()
                .expect("installed binary runs");
            assert!(out.status.success(), "{} --version failed", e.binary_name);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains(e.version),
                "{} reported '{}', expected it to contain {}",
                e.binary_name,
                stdout.trim(),
                e.version
            );
            // Idempotent re-install is a no-op success.
            install(id).await.expect("re-install is idempotent");
            // Staging left clean.
            assert!(
                !staging_dir(id).exists()
                    || std::fs::read_dir(staging_dir(id)).unwrap().next().is_none()
            );

            let removed = remove(id).await.expect("remove should succeed");
            assert!(removed.app.is_none());
            assert!(link.symlink_metadata().is_err(), "symlink must be gone");
            assert!(!tool_dir(id).exists(), "tool dir must be gone");
        }
    }

    /// Real end-to-end Graph PowerShell install/remove against PSGallery.
    /// Ignored by default (network + host pwsh + large rollup download);
    /// run explicitly: `cargo test -p services -- --ignored graph_powershell`.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore]
    async fn install_and_remove_graph_powershell_end_to_end() {
        let id = CliToolId::GraphPowershell10;
        let e = entry(id);
        assert!(
            resolve_executable_path("pwsh").await.is_some(),
            "host pwsh required for this test"
        );

        // Snapshot the user-global module dir: the install must not add to it.
        let user_modules = dirs::home_dir()
            .expect("home dir")
            .join(".local/share/powershell/Modules");
        let snapshot = |p: &Path| -> Vec<String> {
            std::fs::read_dir(p)
                .map(|entries| {
                    let mut names: Vec<String> = entries
                        .flatten()
                        .map(|d| d.file_name().to_string_lossy().into_owned())
                        .collect();
                    names.sort();
                    names
                })
                .unwrap_or_default()
        };
        let user_modules_before = snapshot(&user_modules);

        let installed = install(id).await.expect("install should succeed");
        let app = installed.app.expect("app copy should be reported");
        assert_eq!(app.version, e.version);
        assert_eq!(
            snapshot(&user_modules),
            user_modules_before,
            "install must not write to the user-global module dir"
        );

        let version_dir = tool_dir(id).join(e.version);
        assert!(
            version_dir
                .join("modules/Microsoft.Graph")
                .join(e.version)
                .is_dir()
        );
        assert!(
            version_dir.join("modules/Microsoft.Graph.Users").exists(),
            "workload modules must be pulled in as dependencies"
        );

        let link = bin_link_path(id);
        let target = std::fs::read_link(&link).expect("bin symlink exists");
        assert!(target.starts_with(cli_tools_dir()));

        // Wrapper forwards args to pwsh under the app module path.
        let out = std::process::Command::new(&link)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Import-Module Microsoft.Graph.Users; (Get-Command Get-MgUser).Name",
            ])
            .output()
            .expect("wrapper runs");
        assert!(
            out.status.success(),
            "wrapper failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("Get-MgUser"));
        // Exit-code forwarding.
        let status = std::process::Command::new(&link)
            .args(["-NoLogo", "-NoProfile", "-Command", "exit 42"])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(42));

        install(id).await.expect("re-install is idempotent");
        assert!(
            !staging_dir(id).exists()
                || std::fs::read_dir(staging_dir(id)).unwrap().next().is_none()
        );

        let removed = remove(id).await.expect("remove should succeed");
        assert!(removed.app.is_none());
        assert!(link.symlink_metadata().is_err());
        assert!(!tool_dir(id).exists());
    }

    #[cfg(unix)]
    #[test]
    fn extract_rejects_garbage_archives() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk");
        std::fs::write(&junk, b"not an archive").unwrap();
        for kind in [ArchiveKind::Zip, ArchiveKind::TarGz, ArchiveKind::TarXz] {
            let out = dir.path().join(format!("out-{kind:?}"));
            std::fs::create_dir_all(&out).unwrap();
            assert!(
                extract(kind, &junk, &out).is_err(),
                "{kind:?} accepted junk"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_gz_preserves_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        // Build a tar.gz containing one executable file.
        let tar_gz = dir.path().join("t.tar.gz");
        {
            let f = std::fs::File::create(&tar_gz).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let payload = b"#!/bin/sh\necho hi\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "tool", payload.as_slice())
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        extract(ArchiveKind::TarGz, &tar_gz, &out).unwrap();
        let mode = std::fs::metadata(out.join("tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "executable bit lost");
    }
}
