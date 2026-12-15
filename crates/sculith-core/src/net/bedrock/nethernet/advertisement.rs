use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Once},
    time::Duration,
};

use sculith_config::networking::bedrock::{NetherNetConfig, PublicHost};
use tokio::{net::lookup_host, sync::watch, time};
use tracing::{info, warn};

/// The public endpoint is shared by HTTP joins. LAN discovery uses the local socket.
#[derive(Clone)]
pub(super) struct Advertisement {
    address: Address,
    pub(super) port: u16,
    pub(super) forwarded: bool,
}

#[derive(Clone)]
enum Address {
    Automatic(Arc<Once>),
    Static(IpAddr),
    Dns(watch::Receiver<Option<Ipv4Addr>>),
}

impl Advertisement {
    pub(super) async fn new(config: &NetherNetConfig, bound: SocketAddr) -> Self {
        let mapping = config.udp_ports.as_ref();
        let port = mapping.map_or(bound.port(), |ports| ports.public.get());
        let address = match config.public_host.as_ref() {
            Some(PublicHost::Dns(host)) => Address::Dns(watch_dns(host.clone()).await),
            Some(PublicHost::Address(ip)) => Address::Static((*ip).into()),
            None => config.external_ip.map_or_else(
                || Address::Automatic(Arc::default()),
                |ip| Address::Static(ip.to_canonical()),
            ),
        };
        let forwarded = port != bound.port() || !matches!(address, Address::Automatic(_));
        Self {
            address,
            port,
            forwarded,
        }
    }

    /// Only the administrator's configured DNS name may cause a lookup. A client
    /// can put any name in Host, including names private to the server network.
    pub(super) fn for_join(
        &self,
        numeric_host: Option<IpAddr>,
        local_ip: Option<IpAddr>,
    ) -> Result<Option<IpAddr>, &'static str> {
        match &self.address {
            Address::Static(ip) => Ok(Some(*ip)),
            Address::Dns(rx) => rx
                .borrow()
                .map(|ip| Some(ip.into()))
                .ok_or("Bedrock public hostname has no usable IPv4 address"),
            Address::Automatic(notice) => {
                if numeric_host.is_none()
                    && let Some(IpAddr::V4(ip)) = local_ip
                    && ip.is_private()
                {
                    notice.call_once(|| {
                        warn!(
                            "Bedrock is advertising a private UDP address. For Internet joins behind NAT, set server-public-ip to your public IPv4 address or DNS name in server.properties"
                        );
                    });
                }
                Ok(numeric_host.or(local_ip))
            }
        }
    }
}

fn unique_address(addresses: impl Iterator<Item = SocketAddr>) -> io::Result<Ipv4Addr> {
    let mut ips = addresses.filter_map(|addr| match addr.ip().to_canonical() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() => {
            Some(ip)
        }
        _ => None,
    });
    let ip = ips
        .next()
        .ok_or_else(|| io::Error::other("no unicast IPv4 record"))?;
    if ips.any(|other| other != ip) {
        return Err(io::Error::other(
            "multiple IPv4 records, configure a single UDP destination",
        ));
    }
    Ok(ip)
}

async fn resolve(host: &str) -> io::Result<Ipv4Addr> {
    let addresses = time::timeout(Duration::from_secs(3), lookup_host((host, 0)))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "DNS lookup timed out"))??;
    unique_address(addresses)
}

async fn watch_dns(host: String) -> watch::Receiver<Option<Ipv4Addr>> {
    let (tx, rx) = watch::channel(None);
    update_dns(&host, &tx, resolve(&host).await, true);
    tokio::spawn(async move {
        loop {
            let delay = if tx.borrow().is_some() { 60 } else { 15 };
            tokio::select! {
                () = tx.closed() => return,
                answer = async {
                    time::sleep(Duration::from_secs(delay)).await;
                    resolve(&host).await
                } => update_dns(&host, &tx, answer, false),
            }
        }
    });
    rx
}

fn update_dns(
    host: &str,
    tx: &watch::Sender<Option<Ipv4Addr>>,
    result: io::Result<Ipv4Addr>,
    initial: bool,
) {
    let previous = *tx.borrow();
    match result {
        Ok(ip) if previous != Some(ip) => {
            info!(%host, %ip, "Resolved Bedrock public UDP address");
            tx.send_replace(Some(ip));
        }
        Err(error) if initial || previous.is_some() => {
            warn!(%host, %error, "Cannot resolve Bedrock public UDP address. Check the A record or set an IPv4 address in server-public-ip");
            tx.send_replace(None);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_requires_one_distinct_unicast_ipv4() -> io::Result<()> {
        let a = Ipv4Addr::new(198, 51, 100, 74);
        let b = Ipv4Addr::new(198, 51, 100, 75);
        let v6 = SocketAddr::from(([0u16; 8], 0));
        let single = [v6, (a, 0).into(), (a.to_ipv6_mapped(), 0).into()];
        assert_eq!(unique_address(single.into_iter())?, a);
        assert!(unique_address([(a, 0).into(), (b, 0).into()].into_iter()).is_err());
        assert!(
            unique_address([v6, ([0, 0, 0, 0], 0).into(), ([239, 1, 2, 3], 0).into()].into_iter())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn configured_dns_never_advertises_the_client_header_or_private_fallback()
    -> Result<(), &'static str> {
        let (tx, rx) = watch::channel(None);
        let public = Advertisement {
            address: Address::Dns(rx),
            port: 29132,
            forwarded: true,
        };
        let join = || public.for_join(Some([192, 0, 2, 7].into()), Some([10, 0, 0, 8].into()));
        assert!(join().is_err());
        for last in [74, 75] {
            let ip = Ipv4Addr::new(198, 51, 100, last);
            update_dns("play.example.org", &tx, Ok(ip), false);
            assert_eq!(join()?, Some(ip.into()));
        }
        update_dns(
            "play.example.org",
            &tx,
            Err(io::Error::other("removed")),
            false,
        );
        assert!(join().is_err());
        Ok(())
    }
}
