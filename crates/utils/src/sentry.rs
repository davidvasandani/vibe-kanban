use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, OnceLock, mpsc},
    time::{Duration, Instant},
};

use sentry_tracing::{EventFilter, SentryLayer};
use tracing::Level;

static INIT_GUARD: OnceLock<sentry::ClientInitGuard> = OnceLock::new();

#[derive(Clone, Copy, Debug)]
pub enum SentrySource {
    Backend,
    Desktop,
    Mcp,
    Remote,
}

impl SentrySource {
    fn tag(self) -> &'static str {
        match self {
            SentrySource::Backend => "backend",
            SentrySource::Desktop => "desktop",
            SentrySource::Mcp => "mcp",
            SentrySource::Remote => "remote",
        }
    }

    fn dsn(self) -> Option<String> {
        let value = match self {
            SentrySource::Remote => option_env!("SENTRY_DSN_REMOTE")
                .map(|s| s.to_string())
                .or_else(|| std::env::var("SENTRY_DSN_REMOTE").ok()),
            _ => option_env!("SENTRY_DSN")
                .map(|s| s.to_string())
                .or_else(|| std::env::var("SENTRY_DSN").ok()),
        };
        value.filter(|s| !s.is_empty())
    }
}

fn environment() -> &'static str {
    if cfg!(debug_assertions) {
        "dev"
    } else {
        "production"
    }
}

fn rustrak_transport(
    credentials: &str,
) -> Result<sentry::transports::ReqwestHttpTransport, &'static str> {
    let mut fields = credentials.lines();
    let dsn: sentry::types::Dsn = fields
        .next()
        .ok_or("missing DSN")?
        .parse()
        .map_err(|_| "invalid DSN")?;
    let endpoint = dsn.envelope_api_url();
    if endpoint.origin().ascii_serialization() != "https://errors.vasandani.dev" {
        return Err("unexpected DSN origin");
    }
    let mut headers = reqwest_sentry::header::HeaderMap::new();
    for (header, file) in [
        ("cf-access-client-id", "client_id"),
        ("cf-access-client-secret", "client_secret"),
    ] {
        let value = fields.next().ok_or(file)?;
        if value.trim().is_empty() {
            return Err(file);
        }
        let mut value =
            reqwest_sentry::header::HeaderValue::from_str(value.trim()).map_err(|_| file)?;
        value.set_sensitive(true);
        headers.insert(header, value);
    }
    if fields.next().is_some() {
        return Err("unexpected credential format");
    }
    let client = reqwest_sentry::Client::builder()
        .default_headers(headers)
        .redirect(reqwest_sentry::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "HTTP client initialization failed")?;
    let options = sentry::ClientOptions {
        dsn: Some(dsn),
        ..Default::default()
    };
    Ok(sentry::transports::ReqwestHttpTransport::with_client(
        &options, client,
    ))
}

enum Delivery {
    Envelope(sentry::Envelope),
    Flush(Instant, mpsc::Sender<bool>),
}

struct RustrakTransport(mpsc::SyncSender<Delivery>);

impl sentry::Transport for RustrakTransport {
    fn send_envelope(&self, envelope: sentry::Envelope) {
        // Match the SDK's bounded, best-effort delivery while the vault is unavailable.
        let _ = self.0.try_send(Delivery::Envelope(envelope));
    }

    fn flush(&self, timeout: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.0
            .try_send(Delivery::Flush(Instant::now() + timeout, tx))
            .is_ok()
            && rx.recv_timeout(timeout).unwrap_or(false)
    }

    fn shutdown(&self, timeout: Duration) -> bool {
        self.flush(timeout)
    }
}

fn authenticated_transport(
    helper: &Path,
) -> Result<sentry::transports::ReqwestHttpTransport, &'static str> {
    let output = Command::new(helper)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|_| "could not run credential helper")?;
    if !output.status.success() {
        return Err("credential helper failed");
    }
    rustrak_transport(
        std::str::from_utf8(&output.stdout).map_err(|_| "invalid credential encoding")?,
    )
}

fn start_delivery(helper: PathBuf) -> Arc<dyn sentry::Transport> {
    use sentry::Transport;
    let (tx, rx) = mpsc::sync_channel(32);
    let worker = std::thread::Builder::new()
        .name("rustrak-delivery".into())
        .spawn(move || {
            let transport = loop {
                match authenticated_transport(&helper) {
                    Ok(transport) => break transport,
                    Err(reason) => eprintln!("Rustrak credential lookup will retry: {reason}"),
                }
                std::thread::sleep(Duration::from_secs(60));
            };
            for command in rx {
                match command {
                    Delivery::Envelope(envelope) => transport.send_envelope(envelope),
                    Delivery::Flush(deadline, reply) => {
                        let _ = reply.send(
                            transport.flush(deadline.saturating_duration_since(Instant::now())),
                        );
                    }
                }
            }
        });
    if worker.is_err() {
        eprintln!("Could not start Rustrak delivery thread");
    }
    Arc::new(RustrakTransport(tx))
}

fn rustrak_client(helper: PathBuf) -> Result<sentry::ClientOptions, &'static str> {
    if !helper.is_absolute() {
        return Err("credential helper must have an absolute path");
    }
    // A DSN enables SDK capture. Only the authenticated transport opens a connection,
    // using the actual project DSN supplied by the credential helper.
    let mut options = sentry::ClientOptions::from("https://capture@rustrak.invalid/1");
    options.transport = Some(Arc::new(
        move |_: &sentry::ClientOptions| -> Arc<dyn sentry::Transport> {
            start_delivery(helper.clone())
        },
    ));
    Ok(options)
}

pub fn init_once(source: SentrySource) {
    let helper = std::env::var_os("VK_RUSTRAK_CREDENTIAL_HELPER");
    let mut options = if let (SentrySource::Backend, Some(helper)) = (source, helper) {
        match rustrak_client(helper.into()) {
            Ok(options) => options,
            Err(reason) => {
                eprintln!("Rustrak error reporting unavailable: {reason}");
                return;
            }
        }
    } else {
        let Some(dsn) = source.dsn() else { return };
        sentry::ClientOptions::from(dsn)
    };
    options.release = sentry::release_name!();
    options.environment = Some(environment().into());
    INIT_GUARD.get_or_init(|| sentry::init(options));

    sentry::configure_scope(|scope| {
        scope.set_tag("source", source.tag());
    });
}

pub fn configure_user_scope(user_id: &str, username: Option<&str>, email: Option<&str>) {
    let mut sentry_user = sentry::User {
        id: Some(user_id.to_string()),
        ..Default::default()
    };

    if let Some(username) = username {
        sentry_user.username = Some(username.to_string());
    }

    if let Some(email) = email {
        sentry_user.email = Some(email.to_string());
    }

    sentry::configure_scope(|scope| {
        scope.set_user(Some(sentry_user));
    });
}

pub fn sentry_layer<S>() -> SentryLayer<S>
where
    S: tracing::Subscriber,
    S: for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    SentryLayer::default()
        .span_filter(|meta| {
            matches!(
                *meta.level(),
                Level::DEBUG | Level::INFO | Level::WARN | Level::ERROR
            )
        })
        .event_filter(|meta| match *meta.level() {
            Level::ERROR => EventFilter::Event,
            Level::DEBUG | Level::INFO | Level::WARN => EventFilter::Breadcrumb,
            Level::TRACE => EventFilter::Ignore,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_require_complete_configuration_and_trusted_origin() {
        assert!(rustrak_transport("").is_err());
        assert!(rustrak_transport("https://test@errors.vasandani.dev/1\nid").is_err());
        assert!(rustrak_transport("https://test@errors.vasandani.dev/1\nid\nsecret\n").is_ok());
        for invalid in [
            "http://test@errors.vasandani.dev/1",
            "https://test@example.org/1",
            "https://test@errors.vasandani.dev:8443/1",
        ] {
            assert!(rustrak_transport(&format!("{invalid}\nid\nsecret")).is_err());
        }
    }
}
