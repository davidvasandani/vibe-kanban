//! AWS SSO: complete `aws sso login`'s device authorization with no human.
//!
//! The same command Settings runs in a PTY (`--use-device-code`), plus
//! `--no-browser`, with output piped. The printed verification URL is opened
//! in the firecrawl browser on the persistent Entra profile: the SAML hop to
//! Entra is usually silent there, and [`entra_mint::drive`] completes it from
//! 1Password when it is not. The AWS pages that follow (*Confirm and
//! continue*, *Allow access*) are clicked, and the CLI — which has been
//! polling all along — exits once the grant is approved and writes its own
//! `~/.aws/sso/cache`. The device grant is AWS's, not Microsoft's, so the
//! tenant's device-code block does not apply to it.

use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use super::{ReauthError, ReauthTargetId};
use crate::services::{
    aws_sso,
    entra_mint::{self, BrowserSession, EntraConfig, EntraError, PageVerdict, Probe, Progress},
};

/// How long the CLI may take to print its prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);
/// Browser budget per attempt: the device grant itself lasts ~10 minutes.
const DRIVE_TIMEOUT: Duration = Duration::from_secs(240);
/// After the approval page, how long the CLI's poll may take to notice.
const EXIT_TIMEOUT: Duration = Duration::from_secs(45);

fn user_code_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Z0-9]{4}-[A-Z0-9]{4}\b").expect("valid regex"))
}

/// The URL to open from `aws sso login --no-browser` output: the pre-filled
/// one when printed, else the bare verification URL plus the code.
pub(crate) fn parse_device_prompt(output: &str) -> Option<String> {
    let urls: Vec<&str> = output
        .split_whitespace()
        .filter(|w| w.starts_with("https://"))
        .collect();
    if let Some(url) = urls.iter().find(|u| u.contains("user_code=")) {
        return Some((*url).to_string());
    }
    let url = urls.first()?;
    let code = user_code_re().find(output)?.as_str();
    let sep = if url.contains('?') { '&' } else { '?' };
    Some(format!("{url}{sep}user_code={code}"))
}

/// Output with the device code and URL queries removed, safe to log.
fn scrub(output: &str) -> String {
    let no_codes = user_code_re().replace_all(output, "****-****");
    no_codes
        .split_whitespace()
        .map(|w| {
            if w.starts_with("http") {
                entra_mint::redact_url(w)
            } else {
                w.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// AWS hosts the device approval can render on: the legacy SSO portal
/// (`*.awsapps.com`), the device endpoint (`device.sso.<region>.amazonaws.com`)
/// and the newer regional sign-in pages (`<region>.signin.aws`).
fn is_aws_host(host: &str) -> bool {
    // Defender for Cloud Apps proxies these pages under `<host>.mcas.ms`.
    let host = entra_mint::unproxied_host(host);
    host.ends_with(".amazonaws.com")
        || host.ends_with(".awsapps.com")
        || host == "signin.aws"
        || host.ends_with(".signin.aws")
}

/// Presses *Confirm and continue*, and nothing else, after re-checking in the
/// page itself that it is still an AWS page offering `expected` (the probe that
/// led here may be stale). `__CODE__` is replaced with the JSON-quoted code.
const CONFIRM_JS: &str = r#"
const expected = __CODE__;
let host = new URL(page.url()).hostname.toLowerCase();
if (host.endsWith('.mcas.ms')) host = host.slice(0, -'.mcas.ms'.length);
const aws = host.endsWith('.amazonaws.com') || host.endsWith('.awsapps.com')
  || host === 'signin.aws' || host.endsWith('.signin.aws');
if (!aws) return null;
const text = (await page.locator('body').innerText().catch(() => '')).toUpperCase().replace(/\s*-\s*/g, '-');
const at = text.search(/MATCHES THE ONE[^A-Z0-9]*(GIVEN TO YOU)?/);
if (at < 0) return null;
const window = text.slice(at, at + 160);
const shown = window.match(/\b[A-Z0-9]{4}-[A-Z0-9]{4}\b/);
if (!shown || shown[0] !== expected) return null;
const b = page.getByRole('button', { name: /confirm and continue/i });
if (await b.count() && await b.first().isVisible().catch(() => false)) {
  await b.first().click();
  return 'confirm';
}
return null;
"#;

/// Presses the consent button that follows the confirmation. It never touches
/// *Confirm and continue*, so it cannot bypass the user-code check.
const ALLOW_JS: &str = r#"
for (const name of [/allow access/i, /^\s*allow\s*$/i]) {
  const b = page.getByRole('button', { name });
  if (await b.count() && await b.first().isVisible().catch(() => false)) {
    await b.first().click();
    return name.source;
  }
}
return null;
"#;

/// Whitespace around a hyphen, which pages may render inside a code.
fn hyphen_ws_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*-\s*").expect("valid regex"))
}

/// The user code carried by the device URL the CLI printed.
fn user_code_from_url(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query
        .split(['&', '#'])
        .find_map(|kv| kv.strip_prefix("user_code="))
        .map(|c| c.to_ascii_uppercase())
        // A truncated or empty value must never match a page.
        .filter(|c| user_code_re().find(c).is_some_and(|m| m.as_str() == c))
}

/// Outcome of comparing the code on AWS's confirm page with the issued one.
#[derive(Debug, PartialEq, Eq)]
enum CodeCheck {
    /// The issued code is on the page.
    Match,
    /// The page names a different code. Never confirm it.
    Mismatch,
    /// No code rendered yet (or the page does not show one): wait.
    NotShown,
}

/// Compare the code AWS asks the user to confirm with `expected`. `txt` is the
/// lower-cased page text; nothing here is logged.
fn check_user_code(txt: &str, expected: &str) -> CodeCheck {
    let upper = hyphen_ws_re()
        .replace_all(&txt.to_uppercase(), "-")
        .into_owned();
    // The code on offer is the one right after the page's own "confirm this
    // code matches the one given to you" copy. A matching string elsewhere,
    // or a hyphenated word further down ("user-code"), does not count.
    let Some(at) = upper.find("MATCHES THE ONE") else {
        return CodeCheck::NotShown;
    };
    let window: String = upper[at..].chars().take(160).collect();
    match user_code_re().find(&window) {
        Some(shown) if shown.as_str() == expected.to_uppercase() => CodeCheck::Match,
        Some(_) => CodeCheck::Mismatch,
        None => CodeCheck::NotShown,
    }
}

/// What to do on an AWS page (Entra pages are left to the driver).
/// `expected_code` is the user code the CLI issued; the confirm button is only
/// pressed when the page shows that code.
pub(crate) fn aws_page_verdict(p: &Probe, expected_code: Option<&str>) -> PageVerdict<()> {
    if !is_aws_host(&p.host()) {
        return PageVerdict::Continue;
    }
    if p.txt.contains("request approved") || p.txt.contains("you can close this window") {
        return PageVerdict::Done(());
    }
    if p.txt.contains("request has expired")
        || p.txt.contains("code has expired")
        || p.txt.contains("expired or is invalid")
    {
        return PageVerdict::Fail("AWS reported the device authorization expired".to_string());
    }
    if p.txt.contains("confirm and continue") {
        match expected_code.map(|c| check_user_code(&p.txt, c)) {
            Some(CodeCheck::Match) => {
                let code = expected_code.unwrap_or_default().to_ascii_uppercase();
                return PageVerdict::Run(
                    CONFIRM_JS.replace("__CODE__", &entra_mint::js_string(&code)),
                );
            }
            Some(CodeCheck::Mismatch) => {
                return PageVerdict::Fail(
                    "AWS asked to confirm a different code than the one this run issued; not confirming it"
                        .to_string(),
                );
            }
            Some(CodeCheck::NotShown) => return PageVerdict::Continue,
            // No issued code known: there is nothing to verify against.
            None => return PageVerdict::Fail("no issued user code to verify".to_string()),
        }
    }
    if p.txt.contains("allow") {
        return PageVerdict::Run(ALLOW_JS.to_string());
    }
    PageVerdict::Continue
}

/// The login child, watched by a task that owns it (so it can be killed on
/// retry and is always reaped).
struct LoginChild {
    output: Arc<Mutex<String>>,
    exit: Arc<Mutex<Option<bool>>>,
    cancel: CancellationToken,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for LoginChild {
    /// However the attempt ends (including an engine timeout dropping it),
    /// the watcher kills and reaps the login child.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl LoginChild {
    fn spawn(command: &aws_sso::AwsLoginCommand) -> Result<Self, ReauthError> {
        let mut child = tokio::process::Command::new(&command.executable)
            .args(&command.args)
            .arg("--no-browser")
            .envs(&command.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ReauthError::Failed(format!("could not start aws sso login: {e}")))?;
        let output = Arc::new(Mutex::new(String::new()));
        for mut pipe in [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        ]
        .into_iter()
        .flatten()
        {
            let output = output.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
                    if out.len() < 64 * 1024 {
                        out.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            });
        }
        let exit = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        let watcher = {
            let exit = exit.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    status = child.wait() => {
                        *exit.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(status.map(|s| s.success()).unwrap_or(false));
                    }
                    _ = cancel.cancelled() => {
                        let _ = child.kill().await;
                    }
                }
            })
        };
        Ok(Self {
            output,
            exit,
            cancel,
            watcher: Some(watcher),
        })
    }

    fn output(&self) -> String {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn exited(&self) -> Option<bool> {
        *self.exit.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn wait_exit(&self, timeout: Duration) -> Option<bool> {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if let Some(ok) = self.exited() {
                return Some(ok);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        self.exited()
    }

    async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.await;
        }
    }

    fn failure(&self) -> ReauthError {
        ReauthError::Failed(format!(
            "aws sso login failed: {}",
            tail(&scrub(&self.output()), 400)
        ))
    }
}

fn tail(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

async fn login_command(id: &ReauthTargetId) -> Result<aws_sso::AwsLoginCommand, ReauthError> {
    match id {
        ReauthTargetId::AwsSession(name) => Ok(aws_sso::login_command_for_session(name).await?),
        ReauthTargetId::AwsProfile(name) => Ok(aws_sso::login_command_for_profile(name).await?),
        other => Err(ReauthError::InvalidTarget(other.to_string())),
    }
}

/// One attempt: fresh device code, fresh browser session.
async fn attempt(
    cfg: &EntraConfig,
    command: &aws_sso::AwsLoginCommand,
    progress: &Progress,
) -> Result<(), ReauthError> {
    let child = LoginChild::spawn(command)?;
    let result = async {
        let deadline = tokio::time::Instant::now() + PROMPT_TIMEOUT;
        let url = loop {
            if let Some(url) = parse_device_prompt(&child.output()) {
                break url;
            }
            match child.exited() {
                Some(true) => {
                    progress.say("aws sso login completed without a browser (token still valid).");
                    return Ok(());
                }
                Some(false) => return Err(child.failure()),
                None => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ReauthError::Failed(
                    "aws sso login never printed a verification URL".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let session = BrowserSession::open_default(cfg, true).await?;
        progress.say(format!(
            "Opened the AWS device page {} on profile '{}'.",
            entra_mint::redact_url(&url),
            cfg.browser_profile
        ));
        let expected_code = user_code_from_url(&url);
        let driven = async {
            session.navigate(&url).await?;
            entra_mint::drive(cfg, &session, progress, DRIVE_TIMEOUT, |p| {
                // The CLI finishing is the strongest signal of all.
                match child.exited() {
                    Some(true) => return PageVerdict::Done(()),
                    Some(false) => return PageVerdict::Fail("aws sso login exited".into()),
                    None => {}
                }
                aws_page_verdict(p, expected_code.as_deref())
            })
            .await
        }
        .await;
        session.close().await;
        driven?;
        progress.say("AWS approved the request; waiting for the CLI to store its token…");
        match child.wait_exit(EXIT_TIMEOUT).await {
            Some(true) => Ok(()),
            Some(false) => Err(child.failure()),
            None => Err(ReauthError::Failed(
                "aws sso login did not finish after the approval".into(),
            )),
        }
    }
    .await;
    child.stop().await;
    result
}

pub async fn run(id: &ReauthTargetId, progress: &Progress) -> Result<(), ReauthError> {
    let cfg = EntraConfig::from_env().map_err(|e| ReauthError::NotConfigured(e.to_string()))?;
    let command = login_command(id).await?;
    let _guard = aws_sso::try_begin_profile_login(&command.lock_key).ok_or_else(|| {
        ReauthError::Busy("an interactive AWS sign-in for this scope is in progress".into())
    })?;
    let mut n = 1;
    loop {
        progress.say(format!("AWS SSO sign-in, attempt {n}"));
        match attempt(&cfg, &command, progress).await {
            Err(ReauthError::Entra(e)) if entra_mint::should_retry(&e, n) => {
                progress.say(format!("{e}; retrying with a fresh device code"));
                n += 1;
            }
            Err(ReauthError::Entra(EntraError::Config(m))) => {
                return Err(ReauthError::NotConfigured(m));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V2_OUTPUT: &str = "Browser will not be automatically opened.\n\
        Please visit the following URL:\n\nhttps://device.sso.us-east-1.amazonaws.com/\n\n\
        Then enter the code:\n\nWXYZ-1234\n\n\
        Alternatively, you may visit the following URL which will autofill the code upon loading:\n\
        https://device.sso.us-east-1.amazonaws.com/?user_code=WXYZ-1234\n";

    #[test]
    fn prefers_the_prefilled_url() {
        assert_eq!(
            parse_device_prompt(V2_OUTPUT).as_deref(),
            Some("https://device.sso.us-east-1.amazonaws.com/?user_code=WXYZ-1234")
        );
    }

    #[test]
    fn joins_url_and_code_when_only_both_are_printed() {
        let out = "Please visit https://sweetgreen.awsapps.com/start/#/device\nand enter ABCD-EFGH";
        assert_eq!(
            parse_device_prompt(out).as_deref(),
            Some("https://sweetgreen.awsapps.com/start/#/device?user_code=ABCD-EFGH")
        );
        assert_eq!(parse_device_prompt("starting…"), None);
        assert_eq!(parse_device_prompt("https://x.example/ only"), None);
    }

    #[test]
    fn scrubbed_output_has_no_code_or_query() {
        let s = scrub(V2_OUTPUT);
        assert!(!s.contains("WXYZ-1234"), "{s}");
        assert!(!s.contains("user_code"), "{s}");
        assert!(s.contains("https://device.sso.us-east-1.amazonaws.com/"));
    }

    fn page(url: &str, txt: &str) -> Probe {
        Probe {
            url: url.into(),
            txt: txt.into(),
            ..Default::default()
        }
    }

    #[test]
    fn approval_pages_are_clicked_and_completion_is_detected() {
        let device = "https://device.sso.us-east-1.amazonaws.com/";
        assert!(matches!(
            aws_page_verdict(
                &page(
                    device,
                    "authorization requested confirm this code matches the one given to you wxyz-1234 confirm and continue"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Run(_)
        ));
        assert!(matches!(
            aws_page_verdict(
                &page(
                    "https://sweetgreen.awsapps.com/start/#/device",
                    "allow botocore-client-x to access your data? allow access"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Run(_)
        ));
        assert!(matches!(
            aws_page_verdict(
                &page(device, "request approved you can close this window"),
                None
            ),
            PageVerdict::Done(())
        ));
        assert!(matches!(
            aws_page_verdict(&page(device, "your request has expired"), None),
            PageVerdict::Fail(_)
        ));
    }

    #[test]
    fn regional_signin_hosts_are_aws_pages() {
        assert!(matches!(
            aws_page_verdict(
                &page(
                    "https://us-east-1.signin.aws/platform/login",
                    "authorization requested confirm this code matches the one given to you wxyz-1234 confirm and continue"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Run(_)
        ));
        assert!(matches!(
            aws_page_verdict(&page("https://evil.signin.aws.example/", "allow"), None),
            PageVerdict::Continue
        ));
    }

    #[test]
    fn non_aws_pages_are_left_to_the_entra_driver() {
        // Entra's "allow" copy must never trigger an AWS click.
        assert!(matches!(
            aws_page_verdict(
                &page(
                    "https://login.microsoftonline.com/t/saml2",
                    "allow access? stay signed in"
                ),
                None
            ),
            PageVerdict::Continue
        ));
        assert!(matches!(
            aws_page_verdict(&page("https://evil-amazonaws.com.example/", "allow"), None),
            PageVerdict::Continue
        ));
    }

    const MCAS_CONFIRM: &str = "authorization request confirm this code matches the one given to you. \
        wxyz-1234 confirm and continue cancel";

    #[test]
    fn mcas_proxied_aws_pages_are_recognised() {
        let url = "https://us-east-1.signin.aws.mcas.ms/platform/d-90676194a8/login";
        assert!(matches!(
            aws_page_verdict(&page(url, MCAS_CONFIRM), Some("WXYZ-1234")),
            PageVerdict::Run(_)
        ));
        assert!(matches!(
            aws_page_verdict(&page(url, "request approved"), Some("WXYZ-1234")),
            PageVerdict::Done(())
        ));
        for evil in [
            "https://signin.aws.mcas.ms.evil.example/",
            "https://evilmcas.ms/",
            "https://evil.mcas.ms/",
        ] {
            assert!(
                matches!(
                    aws_page_verdict(&page(evil, MCAS_CONFIRM), Some("WXYZ-1234")),
                    PageVerdict::Continue
                ),
                "{evil}"
            );
        }
    }

    #[test]
    fn a_foreign_or_missing_code_is_never_confirmed() {
        let url = "https://us-east-1.signin.aws/platform/login";
        let other = MCAS_CONFIRM.replace("wxyz-1234", "abcd-efgh");
        match aws_page_verdict(&page(url, &other), Some("WXYZ-1234")) {
            PageVerdict::Fail(m) => {
                assert!(!m.to_uppercase().contains("ABCD-EFGH"), "{m}");
                assert!(!m.to_uppercase().contains("WXYZ-1234"), "{m}");
            }
            _ => panic!("expected a failure"),
        }
        assert!(matches!(
            aws_page_verdict(
                &page(
                    url,
                    "confirm this code matches the one given to you. confirm and continue"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Continue
        ));
        // The expected code elsewhere on the page does not excuse another one
        // being offered for confirmation.
        assert!(matches!(
            aws_page_verdict(
                &page(
                    url,
                    "confirm this code matches the one given to you abcd-efgh confirm and continue wxyz-1234"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Fail(_)
        ));
        // A code split by whitespace around the hyphen still matches.
        assert!(matches!(
            aws_page_verdict(
                &page(
                    url,
                    "confirm this code matches the one given to you. wxyz - 1234 confirm and continue"
                ),
                Some("WXYZ-1234")
            ),
            PageVerdict::Run(_)
        ));
        // Hyphenated words are not codes.
        assert!(matches!(
            aws_page_verdict(
                &page(url, "user-code help confirm and continue"),
                Some("WXYZ-1234")
            ),
            PageVerdict::Continue
        ));
    }

    #[test]
    fn the_issued_code_is_read_from_the_device_url() {
        assert_eq!(
            user_code_from_url("https://x.example/?user_code=wxyz-1234").as_deref(),
            Some("WXYZ-1234")
        );
        assert_eq!(user_code_from_url("https://x.example/"), None);
        assert_eq!(user_code_from_url("https://x.example/?user_code="), None);
        assert_eq!(
            user_code_from_url("https://x.example/?user_code=WXYZ-12"),
            None
        );
    }
}
