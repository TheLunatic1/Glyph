use crate::models::{AuthMethod, ServerConfigInput};
use crate::updater::ensure_rustls_ring_provider;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::net::Ipv6Addr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudProvider {
    DigitalOcean,
    Hetzner,
    Tailscale,
}

impl CloudProvider {
    pub const ALL: [Self; 3] = [Self::DigitalOcean, Self::Hetzner, Self::Tailscale];

    fn api_origin(self) -> &'static str {
        match self {
            Self::DigitalOcean => "https://api.digitalocean.com",
            Self::Hetzner => "https://api.hetzner.cloud",
            Self::Tailscale => "https://api.tailscale.com",
        }
    }
}

impl std::fmt::Display for CloudProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DigitalOcean => write!(f, "DigitalOcean"),
            Self::Hetzner => write!(f, "Hetzner Cloud"),
            Self::Tailscale => write!(f, "Tailscale"),
        }
    }
}

/// Upper bound on pages fetched from one account. Reaching it is reported as an error, never
/// returned as if the list were complete.
const MAX_PAGES: u32 = 500;
const DIGITALOCEAN_PAGE_SIZE: u32 = 200;
const HETZNER_PAGE_SIZE: u32 = 50;

// ── Response shapes ─────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct DoResp {
    #[serde(default)]
    droplets: Vec<DoDroplet>,
    #[serde(default)]
    links: Option<DoLinks>,
}
#[derive(Deserialize)]
struct DoLinks {
    #[serde(default)]
    pages: Option<DoPages>,
}
#[derive(Deserialize)]
struct DoPages {
    #[serde(default)]
    next: Option<String>,
}
#[derive(Deserialize)]
struct DoDroplet {
    name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    networks: DoNetworks,
}
#[derive(Deserialize, Default)]
struct DoNetworks {
    #[serde(default)]
    v4: Option<Vec<DoAddr>>,
    #[serde(default)]
    v6: Option<Vec<DoAddr>>,
}
#[derive(Deserialize)]
struct DoAddr {
    ip_address: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct HzResp {
    #[serde(default)]
    servers: Vec<HzServer>,
    #[serde(default)]
    meta: Option<HzMeta>,
}
#[derive(Deserialize)]
struct HzMeta {
    #[serde(default)]
    pagination: Option<HzPagination>,
}
#[derive(Deserialize)]
struct HzPagination {
    #[serde(default)]
    next_page: Option<u32>,
}
#[derive(Deserialize)]
struct HzServer {
    name: String,
    #[serde(default)]
    public_net: HzPubNet,
}
#[derive(Deserialize, Default)]
struct HzPubNet {
    #[serde(default)]
    ipv4: Option<HzIp>,
    #[serde(default)]
    ipv6: Option<HzIp>,
}
#[derive(Deserialize)]
struct HzIp {
    ip: String,
}

#[derive(Deserialize)]
struct TsResp {
    #[serde(default)]
    devices: Vec<TsDevice>,
}
#[derive(Deserialize)]
struct TsDevice {
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    os: Option<String>,
}

// ── Pure parsing (covered by fixtures) ──────────────────────────────────────────────────────

fn cloud_host(name: String, host: String, tags: Vec<String>) -> ServerConfigInput {
    ServerConfigInput {
        name,
        host,
        username: "root".to_string(),
        port: 22,
        auth_method: AuthMethod::Agent,
        tags,
        ..Default::default()
    }
}

/// Hosts on one DigitalOcean page, whether the API says another page follows, and how many
/// droplets the page held before droplets without an address were dropped.
fn parse_digitalocean_page(body: &str) -> Result<(Vec<ServerConfigInput>, bool, usize)> {
    let resp: DoResp =
        serde_json::from_str(body).context("DigitalOcean returned an unexpected response")?;
    let has_next = resp
        .links
        .and_then(|l| l.pages)
        .and_then(|p| p.next)
        .is_some_and(|n| !n.trim().is_empty());
    let raw_count = resp.droplets.len();
    let hosts = resp
        .droplets
        .into_iter()
        .filter_map(|d| {
            let v4 = d.networks.v4.unwrap_or_default();
            let v6 = d.networks.v6.unwrap_or_default();
            let public = |list: &[DoAddr]| {
                list.iter()
                    .find(|n| n.kind == "public")
                    .map(|n| n.ip_address.clone())
            };
            // Public IPv4, then public IPv6 (IPv6-only droplets), then whatever is there.
            let (ip, is_v6) = if let Some(ip) = public(&v4) {
                (ip, false)
            } else if let Some(ip) = public(&v6) {
                (ip, true)
            } else if let Some(first) = v4.first() {
                (first.ip_address.clone(), false)
            } else {
                (v6.first()?.ip_address.clone(), true)
            };
            let mut tags = d.tags.unwrap_or_default();
            tags.push("digitalocean".to_string());
            if is_v6 {
                tags.push("ipv6".to_string());
            }
            Some(cloud_host(d.name, ip, tags))
        })
        .collect();
    Ok((hosts, has_next, raw_count))
}

/// Hetzner reports a server's IPv6 as its routed `/64` network (`2a01:db8:1:2::/64`); the
/// server itself conventionally answers on the first address of it.
fn hetzner_ipv6_host(network: &str) -> Option<String> {
    let addr_part = network.split('/').next()?.trim();
    let addr: Ipv6Addr = addr_part.parse().ok()?;
    let mut segments = addr.segments();
    if segments[4..].iter().all(|s| *s == 0) {
        segments[7] = 1;
    }
    Some(Ipv6Addr::from(segments).to_string())
}

/// Hosts on one Hetzner page, and the number of the next page if there is one.
fn parse_hetzner_page(body: &str) -> Result<(Vec<ServerConfigInput>, Option<u32>)> {
    let resp: HzResp =
        serde_json::from_str(body).context("Hetzner Cloud returned an unexpected response")?;
    let next_page = resp
        .meta
        .and_then(|m| m.pagination)
        .and_then(|p| p.next_page);
    let hosts = resp
        .servers
        .into_iter()
        .filter_map(|s| {
            let mut tags = vec!["hetzner".to_string()];
            let host = match s.public_net.ipv4.map(|v| v.ip).filter(|ip| !ip.is_empty()) {
                Some(ip) => ip,
                None => {
                    // IPv6-only server (IPv4 is a paid extra).
                    let ip = hetzner_ipv6_host(&s.public_net.ipv6?.ip)?;
                    tags.push("ipv6".to_string());
                    ip
                }
            };
            Some(cloud_host(s.name, host, tags))
        })
        .collect();
    Ok((hosts, next_page))
}

fn parse_tailscale_devices(body: &str) -> Result<Vec<ServerConfigInput>> {
    let resp: TsResp =
        serde_json::from_str(body).context("Tailscale returned an unexpected response")?;
    Ok(resp
        .devices
        .into_iter()
        .filter_map(|d| {
            let ip = d
                .addresses
                .iter()
                .find(|a| !a.contains(':'))
                .or_else(|| d.addresses.first())?
                .clone();
            let label = d
                .hostname
                .filter(|s| !s.is_empty())
                .or(d.name)
                .unwrap_or_else(|| ip.clone());
            let mut tags = vec!["tailscale".to_string()];
            if let Some(os) = d.os.filter(|s| !s.is_empty()) {
                tags.push(os);
            }
            Some(cloud_host(label, ip, tags))
        })
        .collect())
}

/// Percent-encodes one URL path segment (RFC 3986 unreserved characters pass through).
fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Turns an HTTP status into a message that tells a bad token from a rate limit from an outage.
fn status_error(provider: CloudProvider, status: reqwest::StatusCode) -> anyhow::Error {
    let code = status.as_u16();
    match code {
        401 | 403 => anyhow!(
            "{provider} rejected the API token (HTTP {code}). Check that it is valid and allowed to read this account."
        ),
        404 if provider == CloudProvider::Tailscale => anyhow!(
            "Tailscale did not find that tailnet (HTTP 404). Check the tailnet name, or leave it empty for the token's own tailnet."
        ),
        404 => anyhow!("{provider} API endpoint was not found (HTTP 404)."),
        429 => anyhow!(
            "{provider} rate limit reached (HTTP 429). Wait a minute and try again."
        ),
        500..=599 => anyhow!("{provider} API is having problems (HTTP {code}). Try again later."),
        _ => anyhow!("{provider} API returned HTTP {code}."),
    }
}

async fn get_text(
    client: &reqwest::Client,
    provider: CloudProvider,
    url: &str,
    token: &str,
) -> Result<String> {
    let resp = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| anyhow!("{provider} request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(status_error(provider, resp.status()));
    }
    resp.text()
        .await
        .map_err(|e| anyhow!("{provider} response could not be read: {e}"))
}

pub async fn fetch_cloud_hosts(
    provider: CloudProvider,
    api_token: &str,
    tailnet: Option<&str>,
) -> Result<Vec<ServerConfigInput>> {
    fetch_cloud_hosts_from(provider, api_token, tailnet, provider.api_origin()).await
}

/// Like [`fetch_cloud_hosts`], against an explicit API origin (`scheme://host[:port]`). The
/// token is only ever sent to `api_origin`: pagination uses page numbers, not the `next` URLs a
/// response supplies.
pub async fn fetch_cloud_hosts_from(
    provider: CloudProvider,
    api_token: &str,
    tailnet: Option<&str>,
    api_origin: &str,
) -> Result<Vec<ServerConfigInput>> {
    ensure_rustls_ring_provider();
    let token = api_token.trim();
    if token.is_empty() {
        return Err(anyhow!("API token is required"));
    }
    let origin = api_origin.trim_end_matches('/');

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Glyph-Desktop-v3")
        .build()?;

    match provider {
        CloudProvider::DigitalOcean => {
            let mut all = Vec::new();
            for page in 1..=MAX_PAGES {
                let url =
                    format!("{origin}/v2/droplets?page={page}&per_page={DIGITALOCEAN_PAGE_SIZE}");
                let body = get_text(&client, provider, &url, token).await?;
                let (hosts, has_next, raw_count) = parse_digitalocean_page(&body)?;
                all.extend(hosts);
                // Stop on an empty page, not on a page whose droplets all lack an address yet.
                if !has_next || raw_count == 0 {
                    return Ok(all);
                }
            }
            bail!(
                "DigitalOcean returned more than {MAX_PAGES} pages of droplets; stopped without importing a partial list."
            )
        }
        CloudProvider::Hetzner => {
            let mut all = Vec::new();
            let mut page = 1u32;
            for _ in 0..MAX_PAGES {
                let url = format!("{origin}/v1/servers?page={page}&per_page={HETZNER_PAGE_SIZE}");
                let body = get_text(&client, provider, &url, token).await?;
                let (hosts, next_page) = parse_hetzner_page(&body)?;
                all.extend(hosts);
                match next_page {
                    // Only ever move forward, whatever the response claims.
                    Some(next) if next > page => page = next,
                    _ => return Ok(all),
                }
            }
            bail!(
                "Hetzner Cloud returned more than {MAX_PAGES} pages of servers; stopped without importing a partial list."
            )
        }
        CloudProvider::Tailscale => {
            let net = tailnet
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            let url = format!(
                "{origin}/api/v2/tailnet/{}/devices",
                encode_path_segment(net)
            );
            // The devices endpoint returns the whole tailnet in one response.
            let body = get_text(&client, provider, &url, token).await?;
            parse_tailscale_devices(&body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Fixtures follow the providers' published response formats, trimmed to a few resources
    // and with documentation addresses. They were written from the API references, not
    // captured from a live account.

    const DO_PAGE_1: &str = r#"{
      "droplets": [
        {
          "id": 3164444, "name": "web-01", "memory": 1024, "vcpus": 1, "disk": 25,
          "status": "active", "tags": ["env:prod", "web"],
          "networks": {
            "v4": [
              {"ip_address": "10.128.192.124", "netmask": "255.255.0.0", "gateway": "nil", "type": "private"},
              {"ip_address": "192.0.2.10", "netmask": "255.255.240.0", "gateway": "192.0.2.1", "type": "public"}
            ],
            "v6": [
              {"ip_address": "2001:db8:400:d0::1af4:1", "netmask": 64, "gateway": "2001:db8:400:d0::1", "type": "public"}
            ]
          },
          "region": {"slug": "nyc3", "name": "New York 3"}
        },
        {
          "id": 3164445, "name": "v6-only", "status": "active", "tags": [],
          "networks": {
            "v4": [],
            "v6": [
              {"ip_address": "2001:db8:400:d0::2b00:1", "netmask": 64, "gateway": "2001:db8:400:d0::1", "type": "public"}
            ]
          }
        }
      ],
      "links": {"pages": {"last": "https://api.digitalocean.com/v2/droplets?page=2&per_page=2", "next": "https://api.digitalocean.com/v2/droplets?page=2&per_page=2"}},
      "meta": {"total": 4}
    }"#;

    const DO_PAGE_2: &str = r#"{
      "droplets": [
        {
          "id": 3164446, "name": "internal-only", "status": "active", "tags": null,
          "networks": {"v4": [{"ip_address": "10.128.0.9", "netmask": "255.255.0.0", "gateway": "nil", "type": "private"}], "v6": []}
        },
        {"id": 3164447, "name": "no-network-yet", "status": "new", "networks": {"v4": [], "v6": []}}
      ],
      "links": {"pages": {"first": "https://api.digitalocean.com/v2/droplets?page=1&per_page=2", "prev": "https://api.digitalocean.com/v2/droplets?page=1&per_page=2"}},
      "meta": {"total": 4}
    }"#;

    const HZ_PAGE_1: &str = r#"{
      "servers": [
        {
          "id": 42, "name": "app-1", "status": "running",
          "public_net": {
            "ipv4": {"ip": "198.51.100.7", "blocked": false, "dns_ptr": "static.7.100.51.198.example.com"},
            "ipv6": {"ip": "2001:db8:c2c:1234::/64", "blocked": false, "dns_ptr": []},
            "floating_ips": [], "firewalls": []
          },
          "private_net": [], "labels": {}
        },
        {
          "id": 43, "name": "v6-only", "status": "running",
          "public_net": {
            "ipv4": null,
            "ipv6": {"ip": "2001:db8:c2c:5678::/64", "blocked": false, "dns_ptr": []},
            "floating_ips": [], "firewalls": []
          },
          "private_net": [], "labels": {}
        }
      ],
      "meta": {"pagination": {"page": 1, "per_page": 2, "previous_page": null, "next_page": 2, "last_page": 2, "total_entries": 4}}
    }"#;

    const HZ_PAGE_2: &str = r#"{
      "servers": [
        {
          "id": 44, "name": "app-2", "status": "running",
          "public_net": {"ipv4": {"ip": "198.51.100.8", "blocked": false, "dns_ptr": "x"}, "ipv6": null, "floating_ips": [], "firewalls": []}
        },
        {
          "id": 45, "name": "private-only", "status": "running",
          "public_net": {"ipv4": null, "ipv6": null, "floating_ips": [], "firewalls": []},
          "private_net": [{"network": 4711, "ip": "10.0.0.2", "alias_ips": [], "mac_address": "86:00:ff:2a:7d:e1"}]
        }
      ],
      "meta": {"pagination": {"page": 2, "per_page": 2, "previous_page": 1, "next_page": null, "last_page": 2, "total_entries": 4}}
    }"#;

    const TS_DEVICES: &str = r#"{
      "devices": [
        {
          "addresses": ["100.64.0.11", "fd7a:115c:a1e0::b"],
          "id": "92960230385", "nodeId": "nPKyyg3CNTRL", "user": "amelie@example.com",
          "name": "pangolin.tailfe8c.ts.net", "hostname": "pangolin",
          "clientVersion": "1.66.4", "os": "linux", "authorized": true
        },
        {
          "addresses": ["fd7a:115c:a1e0::c"],
          "id": "92960230386", "name": "v6box.tailfe8c.ts.net", "hostname": "", "os": ""
        },
        {"addresses": [], "id": "92960230387", "name": "ghost.tailfe8c.ts.net", "hostname": "ghost", "os": "windows"}
      ]
    }"#;

    #[test]
    fn digitalocean_fixture_keeps_ipv6_only_droplets_and_reports_next_page() {
        let (hosts, has_next, raw) = parse_digitalocean_page(DO_PAGE_1).unwrap();
        assert!(has_next);
        assert_eq!(raw, 2);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "web-01");
        assert_eq!(hosts[0].host, "192.0.2.10", "public IPv4 is preferred");
        assert_eq!(hosts[0].tags, vec!["env:prod", "web", "digitalocean"]);
        assert_eq!(hosts[0].username, "root");
        assert_eq!(hosts[0].auth_method, AuthMethod::Agent);
        assert_eq!(hosts[1].name, "v6-only");
        assert_eq!(hosts[1].host, "2001:db8:400:d0::2b00:1");
        assert_eq!(hosts[1].tags, vec!["digitalocean", "ipv6"]);

        let (hosts, has_next, raw) = parse_digitalocean_page(DO_PAGE_2).unwrap();
        assert!(!has_next);
        assert_eq!(raw, 2);
        assert_eq!(
            hosts.len(),
            1,
            "a droplet with no address at all is skipped"
        );
        assert_eq!(hosts[0].host, "10.128.0.9");
        assert!(parse_digitalocean_page("<html>bad gateway</html>").is_err());
    }

    #[test]
    fn hetzner_fixture_keeps_ipv6_only_servers_and_reports_next_page() {
        let (hosts, next) = parse_hetzner_page(HZ_PAGE_1).unwrap();
        assert_eq!(next, Some(2));
        assert_eq!(hosts.len(), 2);
        assert_eq!(
            (hosts[0].name.as_str(), hosts[0].host.as_str()),
            ("app-1", "198.51.100.7")
        );
        assert_eq!(hosts[0].tags, vec!["hetzner"]);
        assert_eq!(hosts[1].name, "v6-only");
        assert_eq!(hosts[1].host, "2001:db8:c2c:5678::1");
        assert_eq!(hosts[1].tags, vec!["hetzner", "ipv6"]);

        let (hosts, next) = parse_hetzner_page(HZ_PAGE_2).unwrap();
        assert_eq!(next, None);
        assert_eq!(hosts.len(), 1, "a server with no public address is skipped");
        assert_eq!(hosts[0].name, "app-2");

        assert_eq!(
            hetzner_ipv6_host("2001:db8::/64").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            hetzner_ipv6_host("2001:db8::5").as_deref(),
            Some("2001:db8::5")
        );
        assert_eq!(hetzner_ipv6_host("not-an-address"), None);
    }

    #[test]
    fn tailscale_fixture_prefers_ipv4_and_falls_back_to_ipv6_and_name() {
        let hosts = parse_tailscale_devices(TS_DEVICES).unwrap();
        assert_eq!(hosts.len(), 2, "a device without addresses is skipped");
        assert_eq!(
            (hosts[0].name.as_str(), hosts[0].host.as_str()),
            ("pangolin", "100.64.0.11")
        );
        assert_eq!(hosts[0].tags, vec!["tailscale", "linux"]);
        assert_eq!(hosts[1].name, "v6box.tailfe8c.ts.net");
        assert_eq!(hosts[1].host, "fd7a:115c:a1e0::c");
        assert_eq!(hosts[1].tags, vec!["tailscale"]);
    }

    #[test]
    fn tailnet_names_are_percent_encoded() {
        assert_eq!(encode_path_segment("example.com"), "example.com");
        assert_eq!(encode_path_segment("-"), "-");
        assert_eq!(encode_path_segment("me@example.com"), "me%40example.com");
        assert_eq!(
            encode_path_segment("a/../b c?x#y"),
            "a%2F..%2Fb%20c%3Fx%23y"
        );
    }

    /// Serves canned bodies on loopback, keyed by the request target, and records each request
    /// line plus whether the bearer token was present.
    async fn spawn_mock_api(
        routes: Vec<(&'static str, u16, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let authed = req
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-token");
                seen_c
                    .lock()
                    .unwrap()
                    .push(format!("{target} auth={authed}"));
                let (status, body) = routes
                    .iter()
                    .find(|(path, _, _)| *path == target)
                    .map(|(_, status, body)| (*status, *body))
                    .unwrap_or((404, "{}"));
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
            }
        });
        (origin, seen)
    }

    #[tokio::test]
    async fn pagination_is_followed_to_the_last_page_for_both_providers() {
        let (origin, seen) = spawn_mock_api(vec![
            ("/v1/servers?page=1&per_page=50", 200, HZ_PAGE_1),
            ("/v1/servers?page=2&per_page=50", 200, HZ_PAGE_2),
            ("/v2/droplets?page=1&per_page=200", 200, DO_PAGE_1),
            ("/v2/droplets?page=2&per_page=200", 200, DO_PAGE_2),
        ])
        .await;

        let hz = fetch_cloud_hosts_from(CloudProvider::Hetzner, " test-token ", None, &origin)
            .await
            .unwrap();
        let names: Vec<&str> = hz.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["app-1", "v6-only", "app-2"]);

        let droplets =
            fetch_cloud_hosts_from(CloudProvider::DigitalOcean, "test-token", None, &origin)
                .await
                .unwrap();
        let names: Vec<&str> = droplets.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["web-01", "v6-only", "internal-only"]);

        let log = seen.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                "/v1/servers?page=1&per_page=50 auth=true",
                "/v1/servers?page=2&per_page=50 auth=true",
                "/v2/droplets?page=1&per_page=200 auth=true",
                "/v2/droplets?page=2&per_page=200 auth=true",
            ]
        );
    }

    /// A non-last page whose droplets have no address yet (status "new").
    const DO_PAGE_NO_ADDRESSES: &str = r#"{
      "droplets": [
        {"id": 3164450, "name": "booting-1", "status": "new", "networks": {"v4": [], "v6": []}},
        {"id": 3164451, "name": "booting-2", "status": "new", "networks": {"v4": [], "v6": []}}
      ],
      "links": {"pages": {"next": "https://api.digitalocean.com/v2/droplets?page=2&per_page=2"}},
      "meta": {"total": 4}
    }"#;

    #[tokio::test]
    async fn digitalocean_pagination_continues_past_a_page_without_importable_droplets() {
        let (origin, seen) = spawn_mock_api(vec![
            (
                "/v2/droplets?page=1&per_page=200",
                200,
                DO_PAGE_NO_ADDRESSES,
            ),
            ("/v2/droplets?page=2&per_page=200", 200, DO_PAGE_2),
        ])
        .await;
        let droplets =
            fetch_cloud_hosts_from(CloudProvider::DigitalOcean, "test-token", None, &origin)
                .await
                .unwrap();
        let names: Vec<&str> = droplets.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["internal-only"]);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn http_errors_say_what_went_wrong_and_tailnet_is_encoded_in_the_url() {
        let (origin, seen) = spawn_mock_api(vec![
            ("/v1/servers?page=1&per_page=50", 429, "{}"),
            ("/v2/droplets?page=1&per_page=200", 401, "{}"),
            ("/api/v2/tailnet/me%40example.com/devices", 200, TS_DEVICES),
        ])
        .await;

        let err = fetch_cloud_hosts_from(CloudProvider::Hetzner, "test-token", None, &origin)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("rate limit") && err.contains("429"), "{err}");

        let err = fetch_cloud_hosts_from(CloudProvider::DigitalOcean, "test-token", None, &origin)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("rejected the API token") && err.contains("401"),
            "{err}"
        );

        let devices = fetch_cloud_hosts_from(
            CloudProvider::Tailscale,
            "test-token",
            Some("me@example.com"),
            &origin,
        )
        .await
        .unwrap();
        assert_eq!(devices.len(), 2);

        // An unknown tailnet is a 404 from the mock, reported as such.
        let err = fetch_cloud_hosts_from(
            CloudProvider::Tailscale,
            "test-token",
            Some("nope"),
            &origin,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("did not find that tailnet"), "{err}");
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .all(|l| l.ends_with("auth=true")));

        assert!(
            fetch_cloud_hosts_from(CloudProvider::Hetzner, "  ", None, &origin)
                .await
                .is_err()
        );
    }
}
