use std::sync::OnceLock;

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

#[cfg(unix)]
fn coordinator_options(socket: std::ffi::OsString) -> Option<sentry::ClientOptions> {
    let client = reqwest_sentry::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest_sentry::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;
    // The socket only accepts this local envelope endpoint. Its service owns
    // the real project DSN and replaces the SDK's local authentication header.
    let mut options = sentry::ClientOptions::from("http://local@localhost/1");
    options.transport = Some(std::sync::Arc::new(
        move |opts: &sentry::ClientOptions| -> std::sync::Arc<dyn sentry::Transport> {
            std::sync::Arc::new(sentry::transports::ReqwestHttpTransport::with_client(
                opts,
                client.clone(),
            ))
        },
    ));
    Some(options)
}

pub fn init_once(source: SentrySource) {
    let options = || source.dsn().map(sentry::ClientOptions::from);
    #[cfg(unix)]
    let options = || match (source, std::env::var_os("VK_RUSTRAK_SOCKET")) {
        (SentrySource::Backend, Some(socket)) => coordinator_options(socket),
        _ => options(),
    };
    let Some(mut options) = options() else { return };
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
