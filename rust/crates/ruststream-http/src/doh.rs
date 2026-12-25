use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use hickory_resolver::config::{
    LookupIpStrategy, NameServerConfig, NameServerConfigGroup, Protocol, ResolverConfig,
    ResolverOpts,
};
use hickory_resolver::TokioAsyncResolver;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use ruststream_core::error::RustStreamError;
use serde::{Deserialize, Serialize};

/// DNS-over-HTTPS provider options matching CloudStream's network settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DohProvider {
    #[default]
    None,
    Cloudflare,
    Google,
    Quad9,
    AdGuard,
    DnsSb,
    CanadianShield,
}

fn over_https(ips: [&str; 2], name: &str) -> ResolverConfig {
    let mut group = NameServerConfigGroup::new();
    for ip in ips {
        if let Ok(addr) = format!("{ip}:443").parse::<SocketAddr>() {
            let mut ns = NameServerConfig::new(addr, Protocol::Https);
            ns.tls_dns_name = Some(name.to_string());
            group.push(ns);
        }
    }
    ResolverConfig::from_parts(None, vec![], group)
}

impl DohProvider {
    pub fn endpoint(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Cloudflare => Some("https://cloudflare-dns.com/dns-query"),
            Self::Google => Some("https://dns.google/dns-query"),
            Self::Quad9 => Some("https://dns.quad9.net/dns-query"),
            Self::AdGuard => Some("https://dns.adguard-dns.com/dns-query"),
            Self::DnsSb => Some("https://doh.dns.sb/dns-query"),
            Self::CanadianShield => Some("https://private.canadianshield.cira.ca/dns-query"),
        }
    }

    pub(crate) fn into_resolver(self) -> Option<Arc<DohDnsResolver>> {
        let base_config = match self {
            Self::None => return None,
            Self::Cloudflare => ResolverConfig::cloudflare_https(),
            Self::Google => ResolverConfig::google_https(),
            Self::Quad9 => ResolverConfig::quad9_https(),
            Self::AdGuard => over_https(["94.140.14.14", "94.140.15.15"], "dns.adguard-dns.com"),
            Self::DnsSb => over_https(["185.222.222.222", "45.11.45.11"], "doh.dns.sb"),
            Self::CanadianShield => {
                over_https(["149.112.121.10", "149.112.122.10"], "private.canadianshield.cira.ca")
            }
        };
        // Prefer IPv4 DoH nameservers when present so IPv4-only networks don't fail with
        // ENETUNREACH/WSAENETUNREACH (os error 10051) trying IPv6 DoH endpoints first.
        let ipv4_servers: Vec<NameServerConfig> = base_config
            .name_servers()
            .iter()
            .filter(|ns| ns.socket_addr.is_ipv4())
            .cloned()
            .collect();
        let config = if ipv4_servers.is_empty() {
            base_config
        } else {
            let mut group = NameServerConfigGroup::new();
            for ns in ipv4_servers {
                group.push(ns);
            }
            ResolverConfig::from_parts(None, vec![], group)
        };
        let mut opts = ResolverOpts::default();
        opts.ip_strategy = LookupIpStrategy::Ipv4thenIpv6;
        let resolver = TokioAsyncResolver::tokio(config, opts);
        Some(Arc::new(DohDnsResolver { resolver }))
    }
}

pub(crate) struct DohDnsResolver {
    resolver: TokioAsyncResolver,
}

impl Resolve for DohDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = self.resolver.clone();
        Box::pin(async move {
            let mut ips: Vec<SocketAddr> = match resolver.lookup_ip(name.as_str()).await {
                Ok(lookup) => lookup.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect(),
                Err(doh_err) => {
                    // Fall back to system DNS if DoH is unreachable or blocked on this network.
                    match tokio::net::lookup_host((name.as_str(), 0)).await {
                        Ok(addrs) => addrs.collect(),
                        Err(_) => {
                            return Err(Box::new(doh_err) as Box<dyn std::error::Error + Send + Sync>);
                        }
                    }
                }
            };
            // Put IPv4 addresses first so connect() succeeds immediately on IPv4-only networks.
            ips.sort_by_key(|addr| !addr.is_ipv4());
            let addrs: Addrs = Box::new(ips.into_iter());
            Ok(addrs)
        })
    }
}

/// Resolve `host:port` via system DNS, falling back to Cloudflare/Google DoH on failure.
pub async fn resolve_with_doh_fallback(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, RustStreamError> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
        let collected: Vec<SocketAddr> = addrs.collect();
        if !collected.is_empty() {
            return Ok(collected);
        }
    }

    let mut last_err = None;
    for provider in [DohProvider::Cloudflare, DohProvider::Google] {
        if let Some(doh) = provider.into_resolver() {
            match doh.resolver.lookup_ip(host).await {
                Ok(lookup) => {
                    let addrs: Vec<SocketAddr> =
                        lookup.into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
                    if !addrs.is_empty() {
                        return Ok(addrs);
                    }
                }
                Err(e) => last_err = Some(e.to_string()),
            }
        }
    }

    Err(RustStreamError::Network(format!(
        "dns lookup `{host}`: {}",
        last_err.unwrap_or_else(|| "no addresses found".into())
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolve_with_doh_fallback_accepts_ip_literals() {
        let addrs = resolve_with_doh_fallback("127.0.0.1", 8080).await.unwrap();
        assert_eq!(addrs, vec!["127.0.0.1:8080".parse().unwrap()]);
    }
}
