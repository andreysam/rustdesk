use sentry::{protocol::SpanStatus, Client, ClientOptions, Hub, Level, TransactionContext};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const ROLE: &str = "novodoc-remote";
const DSN: &str = "https://8420f4948be5956f57f70fb10c009a56@sentry.novodoc.ru/13";

fn client() -> Option<Arc<Client>> {
    static CLIENT: OnceLock<Option<Arc<Client>>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let dsn = std::env::var("SENTRY_DSN").unwrap_or_else(|_| DSN.into());
            if dsn.is_empty() || cfg!(test) {
                return None;
            }
            // Diagnostics must also work on Windows installations with older Schannel.
            let transport = reqwest::Client::builder().use_rustls_tls().build().ok()?;
            let options = ClientOptions {
                transport: Some(Arc::new(
                    move |options: &ClientOptions| -> Arc<dyn sentry::Transport> {
                        Arc::new(sentry::transports::ReqwestHttpTransport::with_client(
                            options,
                            transport.clone(),
                        ))
                    },
                )),
                dsn: Some(dsn.parse().ok()?),
                release: Some(format!("{}@{}", ROLE, env!("CARGO_PKG_VERSION")).into()),
                attach_stacktrace: true,
                traces_sample_rate: 0.1,
                ..Default::default()
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                Arc::new(Client::from(sentry::apply_defaults(options)))
            }))
            .ok()
        })
        .clone()
}

pub(crate) struct Request {
    pub id: String,
    pub status: u16,
    pub step: &'static str,
    pub server: Option<std::net::SocketAddr>,
    started: Instant,
    hub: Hub,
    transaction: sentry::Transaction,
}

impl Request {
    pub fn new(stage: &'static str) -> Self {
        let hub = Hub::new(client(), Default::default());
        hub.configure_scope(|scope| scope.set_tag("operation", stage));
        let transaction = hub.start_transaction(TransactionContext::new(stage, "credentials"));
        Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            started: Instant::now(),
            server: None,
            status: 0,
            step: stage,
            hub,
            transaction,
        }
    }

    pub fn finish(self, result: &'static str) {
        let duration = self.started.elapsed().as_millis() as u64;
        let failed = result != "ok";
        let fields = [
            ("role", ROLE),
            ("stage", self.step),
            ("result", result),
            ("request_id", self.id.as_str()),
            ("http.status_code", &self.status.to_string()),
            (
                "process",
                if std::env::args_os().any(|a| a == "--service") {
                    "service"
                } else if std::env::args_os().any(|a| a == "--server") {
                    "server"
                } else {
                    "desktop"
                },
            ),
        ];
        if let Some(server) = self.server {
            self.transaction.set_tag("server", server);
            self.hub
                .configure_scope(|scope| scope.set_tag("server", server.to_string()));
        }
        for (key, value) in fields {
            self.transaction.set_tag(key, value);
        }
        self.transaction.set_data("duration_ms", duration.into());
        self.transaction.set_status(if failed {
            SpanStatus::InternalError
        } else {
            SpanStatus::Ok
        });
        if due(self.step, result, self.status) {
            hbb_common::log::info!(
                "credentials stage={} request_id={} status={} duration_ms={} result={}",
                self.step,
                self.id,
                self.status,
                duration,
                result
            );
            if failed {
                self.hub.configure_scope(|scope| {
                    for (key, value) in fields {
                        scope.set_tag(key, value);
                    }
                    scope.set_extra("duration_ms", duration.into());
                    scope.set_span(Some(self.transaction.clone().into()));
                });
                self.hub.capture_message(
                    &format!("credentials {} {}", self.step, result),
                    Level::Error,
                );
            }
        }
        self.transaction.finish();
    }
}

pub fn route_failure(stage: &'static str, port: Option<u16>) {
    let request = Request::new(stage);
    if let Some(port) = port {
        request
            .hub
            .configure_scope(|scope| scope.set_tag("port", port.to_string()));
        request.transaction.set_tag("port", port);
    }
    request.finish("unavailable");
}

fn due(stage: &'static str, result: &'static str, status: u16) -> bool {
    static LAST: OnceLock<Mutex<HashMap<(&'static str, &'static str, u16), Instant>>> =
        OnceLock::new();
    let mut last = LAST.get_or_init(Default::default).lock().unwrap();
    let key = (stage, result, status);
    if last
        .get(&key)
        .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
    {
        return false;
    }
    last.insert(key, Instant::now());
    true
}

pub fn network_error(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "timeout";
    }
    use std::error::Error;
    let mut source = error.source();
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind;
            match io.kind() {
                ErrorKind::ConnectionRefused => return "connection_refused",
                ErrorKind::ConnectionReset => return "connection_reset",
                ErrorKind::TimedOut => return "timeout",
                ErrorKind::PermissionDenied => return "permission_denied",
                _ => {}
            }
        }
        let cause = err.to_string().to_ascii_lowercase();
        if cause.contains("certificate") || cause.contains("tls") || cause.contains("ssl") {
            return "tls";
        }
        if cause.contains("dns") || cause.contains("lookup") {
            return "dns";
        }
        source = err.source();
    }
    if error.is_connect() {
        "connect"
    } else {
        "transport"
    }
}
