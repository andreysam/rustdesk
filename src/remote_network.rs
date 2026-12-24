use hbb_common::{
    anyhow::{anyhow, Context},
    config::Config,
    futures::future::select_ok,
    protobuf::Message,
    rendezvous_proto::{rendezvous_message, RendezvousMessage, SoftwareUpdate},
    socket_client,
    tokio::{
        net::{lookup_host, TcpStream},
        time::timeout,
    },
    udp::FramedSocket,
    websocket::{check_ws, is_ws_endpoint},
    ResultType, Stream, TargetAddr,
};
use std::{collections::HashSet, net::SocketAddr, time::Duration};

pub(crate) fn direct_domain(host: &str) -> bool {
    !host.contains("://")
        && host.parse::<SocketAddr>().is_err()
        && !Config::is_proxy()
        && !is_ws_endpoint(&check_ws(host))
}

async fn addresses(host: &str) -> ResultType<Vec<SocketAddr>> {
    let mut seen = HashSet::new();
    let addresses: Vec<_> = lookup_host(host)
        .await?
        .filter(|a| seen.insert(*a))
        .collect();
    if addresses.is_empty() {
        return Err(anyhow!("Server name resolved to no addresses"));
    }
    Ok(addresses)
}

pub(crate) async fn connect_tcp(host: impl AsRef<str>, ms: u64) -> ResultType<Stream> {
    let host = host.as_ref();
    if !direct_domain(host) {
        return socket_client::connect_tcp(host, ms).await;
    }
    let result = timeout(Duration::from_millis(ms), async {
        connect_addresses(addresses(host).await?, ms).await
    })
    .await
    .context("Server connection timed out")
    .and_then(|result| result);
    if result.is_err() {
        let port = host
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse::<u16>().ok());
        crate::remote_diagnostics::route_failure("tcp_connect", port);
    }
    result
}

async fn connect_addresses(addrs: Vec<SocketAddr>, ms: u64) -> ResultType<Stream> {
    let attempts = addrs
        .into_iter()
        .map(|addr| Box::pin(socket_client::connect_tcp_local(addr, None, ms)));
    let (stream, _) = select_ok(attempts).await?;
    Ok(stream)
}

type RegistrationSocket = (FramedSocket, TargetAddr<'static>);

async fn probe(addr: SocketAddr) -> ResultType<RegistrationSocket> {
    let mut socket = FramedSocket::new(Config::get_any_listen_addr(addr.is_ipv4())).await?;
    // hbbs answers this read-only request only when it has a software URL configured.
    let mut request = RendezvousMessage::new();
    request.set_software_update(SoftwareUpdate::default());
    socket.send(&request, addr).await?;
    let (bytes, sender) = socket.next().await.context("UDP probe closed")??;
    if matches!(sender, TargetAddr::Ip(peer) if peer == addr)
        && matches!(
            RendezvousMessage::parse_from_bytes(&bytes)?.union,
            Some(rendezvous_message::Union::SoftwareUpdate(_))
        )
    {
        return Ok((socket, TargetAddr::Ip(addr)));
    }
    Err(anyhow!("Unexpected UDP probe reply"))
}

pub(crate) async fn registration(
    host: &str,
    ms: u64,
    previous: Option<&TargetAddr<'_>>,
) -> ResultType<RegistrationSocket> {
    if !direct_domain(host) {
        return socket_client::new_udp_for(host, ms).await;
    }
    timeout(Duration::from_millis(ms), async {
        registration_address(addresses(host).await?, previous).await
    })
    .await
    .context("Registration address lookup timed out")?
}

async fn registration_address(
    mut addrs: Vec<SocketAddr>,
    previous: Option<&TargetAddr<'_>>,
) -> ResultType<RegistrationSocket> {
    if addrs.len() > 1 {
        if let Some(TargetAddr::Ip(old)) = previous {
            if let Some(index) = addrs.iter().position(|addr| addr == old) {
                addrs.rotate_left(index + 1);
                addrs.pop();
            }
        }
        if addrs.len() > 1 {
            let attempts = addrs.iter().map(|addr| Box::pin(probe(*addr)));
            if let Ok(Ok((result, _))) =
                timeout(Duration::from_millis(750), select_ok(attempts)).await
            {
                return Ok(result);
            }
            // With version replies disabled, TCP can prioritize a candidate, never confirm it.
            let hints = addrs.iter().copied().enumerate().map(|(index, addr)| {
                Box::pin(async move { TcpStream::connect(addr).await.map(|_| index) })
            });
            if let Ok(Ok((index, _))) = timeout(Duration::from_millis(500), select_ok(hints)).await
            {
                addrs.swap(0, index);
            }
        }
    }
    // Only RegisterPeer / RegisterPk responses mark the device online.
    let mut last = anyhow!("No UDP route to registration server");
    for addr in addrs {
        match FramedSocket::new(Config::get_any_listen_addr(addr.is_ipv4())).await {
            Ok(socket) => return Ok((socket, TargetAddr::Ip(addr))),
            Err(err) => last = err,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::{
        self,
        net::{TcpListener, UdpSocket},
    };

    #[tokio::test]
    async fn tcp_uses_live_endpoint_in_either_order_and_after_failure() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = first.local_addr().unwrap();
        let b = other.local_addr().unwrap();
        assert!(connect_addresses(vec![a, b], 500).await.is_ok());
        drop(first);
        for pair in [vec![a, b], vec![b, a], vec![b]] {
            assert!(connect_addresses(pair, 500).await.is_ok());
        }
        drop(other);
        assert!(connect_addresses(vec![a, b], 500).await.is_err());
    }

    #[tokio::test]
    async fn silent_udp_address_does_not_delay_responding_server() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let live = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = live.local_addr().unwrap();
        let responder = tokio::spawn(async move {
            let mut buf = [0; 128];
            let (len, peer) = live.recv_from(&mut buf).await.unwrap();
            live.send_to(&buf[..len], peer).await.unwrap();
        });
        let silent = silent.local_addr().unwrap();
        let (_, winner) = registration_address(vec![silent, addr], None)
            .await
            .unwrap();
        assert!(matches!(winner, TargetAddr::Ip(peer) if peer == addr));
        responder.await.unwrap();
        let (_, next) = registration_address(vec![addr, silent], Some(&winner))
            .await
            .unwrap();
        assert!(matches!(next, TargetAddr::Ip(peer) if peer == silent));
    }
}
