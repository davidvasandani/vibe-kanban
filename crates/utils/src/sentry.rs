use std::{
    fs,
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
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

fn rustrak_options(directory: &Path) -> Result<sentry::ClientOptions, &'static str> {
    if !directory.is_absolute() {
        return Err("credential directory must be absolute");
    }
    if !directory.join("ready").is_file() {
        return Err("credential preparation incomplete");
    }
    let read = |name: &'static str| fs::read_to_string(directory.join(name)).map_err(|_| name);
    let dsn: sentry::types::Dsn = read("dsn")?.trim().parse().map_err(|_| "invalid DSN")?;
    let endpoint = dsn.envelope_api_url();
    if endpoint.origin().ascii_serialization() != "https://errors.vasandani.dev" {
        return Err("unexpected DSN origin");
    }
    let mut headers = reqwest_sentry::header::HeaderMap::new();
    for (header, file) in [
        ("cf-access-client-id", "client_id"),
        ("cf-access-client-secret", "client_secret"),
    ] {
        let value = read(file)?;
        if value.trim().is_empty() {
            return Err(file);
        }
        let mut value =
            reqwest_sentry::header::HeaderValue::from_str(value.trim()).map_err(|_| file)?;
        value.set_sensitive(true);
        headers.insert(header, value);
    }
    let client = reqwest_sentry::Client::builder()
        .default_headers(headers)
        .redirect(reqwest_sentry::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "HTTP client initialization failed")?;
    Ok(sentry::ClientOptions {
        dsn: Some(dsn),
        transport: Some(Arc::new(
            move |options: &sentry::ClientOptions| -> Arc<dyn sentry::Transport> {
                Arc::new(sentry::transports::ReqwestHttpTransport::with_client(
                    options,
                    client.clone(),
                ))
            },
        )),
        ..Default::default()
    })
}

pub fn init_once(source: SentrySource) {
    let directory = std::env::var_os("VK_RUSTRAK_CREDENTIALS_DIRECTORY");
    let mut options = if let (SentrySource::Backend, Some(directory)) = (source, directory) {
        let directory = Path::new(&directory);
        if directory != Path::new("/run/vk-rustrak/credentials") {
            eprintln!(
                "Rustrak error reporting unavailable: unexpected coordinator credential directory"
            );
            return;
        }
        let options = rustrak_options(directory);
        // The coordinator consumes these one-shot files before launching agents.
        for name in ["ready", "dsn", "client_id", "client_secret"] {
            if let Err(error) = fs::remove_file(directory.join(name))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("Could not clear a Rustrak runtime credential");
            }
        }
        match options {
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
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for (name, value) in [
            ("dsn", "https://test@errors.vasandani.dev/1"),
            ("client_id", "test"),
            ("client_secret", "example"),
        ] {
            fs::write(dir.join(name), value).unwrap();
        }
        assert!(rustrak_options(dir).is_err());
        fs::write(dir.join("ready"), "").unwrap();
        assert!(rustrak_options(dir).is_ok());
        for invalid in [
            "http://test@errors.vasandani.dev/1",
            "https://test@example.org/1",
            "https://test@errors.vasandani.dev:8443/1",
        ] {
            fs::write(dir.join("dsn"), invalid).unwrap();
            assert!(rustrak_options(dir).is_err());
        }
    }
}
