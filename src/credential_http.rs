use crate::remote_diagnostics::{network_error, Request};
use reqwest::blocking::{Client, ClientBuilder, RequestBuilder, Response};
use std::{
    collections::HashSet,
    net::{SocketAddr, ToSocketAddrs},
    sync::mpsc,
    time::{Duration, Instant},
};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(15);

fn builder() -> ClientBuilder {
    let client = Client::builder();
    #[cfg(windows)]
    let client = if crate::platform::windows::is_win_10_or_greater() {
        client
    } else {
        client.use_rustls_tls()
    };
    client
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(TIMEOUT)
}

fn select_client(url: &Url, deadline: Instant) -> Result<Client, &'static str> {
    let Some(domain) = url.domain() else {
        return builder().build().map_err(|_| "init");
    };
    if ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return builder().build().map_err(|_| "init");
    }
    let mut health = url.clone();
    health.set_path("/credentials/healthz");
    health.set_query(None);
    let host = domain.to_owned();
    let port = url.port_or_known_default().ok_or("configuration")?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let addresses = (host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect::<HashSet<SocketAddr>>());
            let _ = tx.send(addresses);
        })
        .map_err(|_| "resolver_thread")?;
    let addresses = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "dns_timeout")?
        .map_err(|_| "dns")?;
    if addresses.is_empty() {
        return Err("dns");
    }
    if addresses.len() == 1 {
        return builder()
            .resolve_to_addrs(domain, &addresses.into_iter().collect::<Vec<_>>())
            .build()
            .map_err(|_| "init");
    }

    // Only the winning client receives credentials. The original host remains the TLS name.
    let (tx, rx) = mpsc::channel();
    for addr in addresses {
        let tx = tx.clone();
        let probe = health.clone();
        let host = domain.to_owned();
        std::thread::Builder::new()
            .spawn(move || {
                let result = (|| {
                    let client = builder().resolve(&host, addr).build().map_err(|_| "init")?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("timeout");
                    }
                    client
                        .head(probe)
                        .timeout(remaining.min(Duration::from_secs(5)))
                        .send()
                        .map_err(|err| network_error(&err))?;
                    Ok(client)
                })();
                let _ = tx.send(result);
            })
            .map_err(|_| "probe_thread")?;
    }
    drop(tx);
    let mut error = "connect";
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(reason)) => error = reason,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err("timeout"),
        }
    }
}

pub fn send(
    url: Url,
    request: &mut Request,
    build: impl FnOnce(Client, Url) -> RequestBuilder,
) -> Result<Response, &'static str> {
    let deadline = Instant::now() + TIMEOUT;
    let client = select_client(&url, deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("timeout");
    }
    let response = build(client, url)
        .header("X-Request-ID", &request.id)
        .timeout(remaining)
        .send()
        .map_err(|err| network_error(&err))?;
    request.server = response.remote_addr();
    request.status = response.status().as_u16();
    Ok(response)
}

#[test]
fn refused_enrollment_connection_is_distinct_from_tls_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let error = builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("https://{addr}/credentials/healthz"))
        .send()
        .unwrap_err();
    assert_eq!(network_error(&error), "connection_refused");
}
