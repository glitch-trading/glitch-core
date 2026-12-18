use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use reqwest::{
    Client, StatusCode,
    dns::{Addrs, Name, Resolve, Resolving},
};
use serde::Deserialize;
use serde_json::Value;
use tokio::{net::lookup_host, runtime::Runtime};
use url::{Host, Url};

use super::{Failure, Read, RpcResult, address, quantity, swaps};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_SPACING: Duration = Duration::from_millis(250);
const MAX_RESPONSE: usize = 1024 * 1024;
static RUNTIME: OnceLock<RpcResult<Runtime>> = OnceLock::new();
static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);

// Deliberately omit Debug and Serialize. The endpoint can contain a provider token.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    chain_id: u64,
    endpoint: String,
    contracts: Vec<String>,
}

pub(super) struct Transport {
    pub(super) chain_id: u64,
    endpoint: Url,
    contracts: HashSet<String>,
    client: Client,
    stopped: bool,
}

impl Transport {
    pub(super) fn parse(text: &str) -> RpcResult<Self> {
        let config: Settings = toml::from_str(text).map_err(|_| Failure::InvalidConfiguration)?;
        Self::new(
            config.chain_id,
            &config.endpoint,
            config.contracts.iter().map(String::as_str),
        )
    }

    pub(super) fn new<'a>(
        chain_id: u64,
        endpoint_url: &str,
        allowed: impl IntoIterator<Item = &'a str>,
    ) -> RpcResult<Self> {
        let endpoint = endpoint(endpoint_url)?;
        let mut contracts = HashSet::new();
        for contract in allowed {
            if address(contract).is_none() || !contracts.insert(contract.to_ascii_lowercase()) {
                return Err(Failure::InvalidConfiguration);
            }
        }
        if chain_id == 0 || contracts.is_empty() || contracts.len() > 64 {
            return Err(Failure::InvalidConfiguration);
        }
        let client = client_builder()
            .https_only(true)
            .dns_resolver(Arc::new(PublicDns))
            .build()
            .map_err(|_| Failure::Transport)?;
        Ok(Self {
            chain_id,
            endpoint,
            contracts,
            client,
            stopped: false,
        })
    }

    pub(super) fn allows_contract(&self, contract: &str) -> bool {
        self.contracts.contains(&contract.to_ascii_lowercase())
    }

    pub(super) fn request(&mut self, request: Value) -> RpcResult<Value> {
        if self.stopped {
            return Err(Failure::RateLimited);
        }
        if !allowed_request(&request, &self.contracts) {
            return Err(Failure::InvalidConfiguration);
        }

        let mut last_request = LAST_REQUEST.lock().map_err(|_| Failure::Transport)?;
        if let Some(last) = *last_request {
            thread::sleep(REQUEST_SPACING.saturating_sub(last.elapsed()));
        }
        *last_request = Some(Instant::now());
        let runtime = RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(4)
                    .build()
                    .map_err(|_| Failure::Transport)
            })
            .as_ref()
            .map_err(|reason| *reason)?;
        let reply = runtime.block_on(self.exchange(request));
        self.stopped = reply == Err(Failure::RateLimited);
        reply
    }

    async fn exchange(&self, request: Value) -> RpcResult<Value> {
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(request.to_string())
            .send()
            .await
            .map_err(|_| Failure::Transport)?;
        match response.status() {
            StatusCode::TOO_MANY_REQUESTS => return Err(Failure::RateLimited),
            StatusCode::OK => {}
            _ => return Err(Failure::Transport),
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE as u64)
        {
            return Err(Failure::InvalidResponse);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transport)? {
            if chunk.len() > MAX_RESPONSE - body.len() {
                return Err(Failure::InvalidResponse);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| Failure::InvalidResponse)
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(REQUEST_TIMEOUT)
}

fn canonical_block_hash(block: &Value) -> bool {
    block.as_object().is_some_and(|obj| {
        obj.len() == 2
            && obj.get("requireCanonical").and_then(Value::as_bool) == Some(true)
            && obj
                .get("blockHash")
                .and_then(Value::as_str)
                .is_some_and(swaps::valid_hash)
    })
}

fn allowed_request(request: &Value, contracts: &HashSet<String>) -> bool {
    let Some(params) = request
        .get("params")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return false;
    };
    if request.as_object().is_none_or(|obj| obj.len() != 4)
        || request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || request.get("id").and_then(Value::as_u64) != Some(1)
    {
        return false;
    }
    let method = request.get("method").and_then(Value::as_str);
    let allowed_contract = |obj: &Value, key| {
        obj.get(key).and_then(Value::as_str).is_some_and(|target| {
            address(target).is_some() && contracts.contains(&target.to_ascii_lowercase())
        })
    };
    match params {
        [] => method == Some(Read::ChainId.method()) || method == Some(Read::BlockNumber.method()),
        [block, txs] if method == Some(Read::Block.method()) => {
            quantity(Some(block)).is_ok() && txs.as_bool() == Some(false)
        }
        [call, block] if method == Some(Read::Call.method()) => {
            (quantity(Some(block)).is_ok() || canonical_block_hash(block))
                && call.as_object().is_some_and(|obj| obj.len() == 2)
                && allowed_contract(call, "to")
                && call
                    .get("data")
                    .and_then(Value::as_str)
                    .and_then(|data| data.strip_prefix("0x"))
                    .is_some_and(|hex| {
                        hex.len() <= 8192
                            && hex.len().is_multiple_of(2)
                            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
        }
        [filter] if method == Some(Read::Logs.method()) => {
            filter.as_object().is_some_and(|obj| obj.len() == 3)
                && allowed_contract(filter, "address")
                && filter
                    .get("blockHash")
                    .and_then(Value::as_str)
                    .is_some_and(swaps::valid_hash)
                && matches!(filter.get("topics").and_then(Value::as_array).map(Vec::as_slice),
                    Some([topic]) if topic.as_str().is_some_and(swaps::valid_hash))
        }
        _ => false,
    }
}

pub(super) fn valid_endpoint(raw: &str) -> bool {
    endpoint(raw).is_ok()
}

pub(crate) fn public_client(timeout: Duration) -> reqwest::Result<Client> {
    client_builder()
        .timeout(timeout)
        .https_only(true)
        .dns_resolver(Arc::new(PublicDns))
        .build()
}

pub(crate) fn public_host(host: Host<&str>) -> bool {
    match host {
        Host::Ipv4(ip) => public_ip(ip.into()),
        Host::Ipv6(ip) => public_ip(ip.into()),
        Host::Domain(host) => public_hostname(host),
    }
}

pub(crate) async fn resolve_public(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    if !public_hostname(host) {
        return Err(std::io::Error::other("DNS name denied"));
    }
    public_dns_addresses(lookup_host((host, port)).await?.collect())
}

fn endpoint(raw: &str) -> RpcResult<Url> {
    let url = Url::parse(raw).map_err(|_| Failure::InvalidConfiguration)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Failure::InvalidConfiguration);
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if public_ip(ip.into()) => Ok(url),
        Some(Host::Ipv6(ip)) if public_ip(ip.into()) => Ok(url),
        Some(Host::Domain(host)) if public_hostname(host) => Ok(url),
        _ => Err(Failure::InvalidConfiguration),
    }
}

fn public_hostname(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.contains('.')
        && ![".localhost", ".local", ".internal", ".ts.net", ".home.arpa"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            if !public_hostname(name.as_str()) {
                return Err(std::io::Error::other("RPC DNS name denied").into());
            }
            // These are the addresses handed directly to the connector. A second
            // lookup after validation would permit DNS rebinding.
            let addresses: Vec<_> = lookup_host((name.as_str(), 0)).await?.collect();
            Ok(Box::new(public_dns_addresses(addresses)?.into_iter()) as Addrs)
        })
    }
}

fn public_dns_addresses(addresses: Vec<SocketAddr>) -> std::io::Result<Vec<SocketAddr>> {
    if addresses.is_empty() || addresses.iter().any(|addr| !public_ip(addr.ip())) {
        return Err(std::io::Error::other("RPC DNS address denied"));
    }
    Ok(addresses)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => glitch_collect::public_ipv4(ip),
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            matches!(a, 0x2000..=0x3fff)
                && !matches!((a, b), (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _))
        }
    }
}

#[cfg(test)]
mod tests;
