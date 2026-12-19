use std::{
    io::{self, Read},
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{
    Url,
    blocking::Client,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{
        AUTHORIZATION, CONTENT_TYPE, ETAG, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH,
        LAST_MODIFIED, RETRY_AFTER,
    },
};

use crate::{BudgetScope, Error, pacing::Pacer};

const MAX_BYTES: u64 = 512 * 1024;

#[derive(Default)]
pub struct FeedValidators {
    etag: Option<HeaderValue>,
    last_modified: Option<HeaderValue>,
}

pub enum FeedReply {
    Updated(Vec<u8>, FeedValidators),
    NotModified,
}

pub struct FeedClient {
    http: Client,
    pacer: Pacer,
    halt: Option<Halt>,
}

enum Halt {
    RateLimited,
    GeoBlocked,
}

pub fn valid_feed_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.domain().is_some_and(|host| {
            host.trim_end_matches('.').contains('.')
                && !host.trim_end_matches('.').ends_with(".localhost")
        })
}

pub fn public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !matches!(
        (a, b, c),
        (0 | 10 | 127 | 224..=255, _, _)
            | (100, 64..=127, _)
            | (169, 254, _)
            | (172, 16..=31, _)
            | (192, 0, 0 | 2)
            | (192, 88, 99)
            | (192, 168, _)
            | (198, 18 | 19, _)
            | (198, 51, 100)
            | (203, 0, 113)
    )
}

struct PublisherDns;

impl Resolve for PublisherDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let answers = tokio::net::lookup_host((name.as_str(), 443)).await?;
            // Only public IPv4 addresses can be returned. No second lookup is
            // performed by the client, even if the publisher changes its DNS.
            let addresses: Vec<_> = answers
                .filter(|address| matches!(address.ip(), IpAddr::V4(ip) if public_ipv4(ip)))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("publisher DNS has no permitted address").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

impl FeedClient {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            http: Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(8))
                .dns_resolver(Arc::new(PublisherDns))
                .user_agent("glitch research feed reader")
                .build()?,
            pacer: Pacer::shared_file("publisher-feed-rate-limit.json")?,
            halt: None,
        })
    }

    pub fn get(
        &mut self,
        url: &Url,
        validators: &FeedValidators,
        scope: &mut BudgetScope<'_>,
    ) -> Result<FeedReply, Error> {
        self.request(url, validators, scope, None, None)
    }

    pub fn post_json(
        &mut self,
        url: &Url,
        body: Vec<u8>,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Vec<u8>, Error> {
        match self.request(url, &FeedValidators::default(), scope, None, Some(body))? {
            FeedReply::Updated(bytes, _) => Ok(bytes),
            FeedReply::NotModified => Err(Error::HttpStatus(304)),
        }
    }

    pub fn get_authorized(
        &mut self,
        url: &Url,
        scope: &mut BudgetScope<'_>,
        authorization: HeaderValue,
    ) -> Result<FeedReply, Error> {
        self.request(
            url,
            &FeedValidators::default(),
            scope,
            Some(authorization),
            None,
        )
    }

    fn request(
        &mut self,
        url: &Url,
        validators: &FeedValidators,
        scope: &mut BudgetScope<'_>,
        authorization: Option<HeaderValue>,
        body: Option<Vec<u8>>,
    ) -> Result<FeedReply, Error> {
        match self.halt {
            Some(Halt::RateLimited) => return Err(Error::RateLimited),
            Some(Halt::GeoBlocked) => return Err(Error::GeoBlocked),
            None => {}
        }
        if !valid_feed_url(url) {
            return Err(Error::InvalidFeedUrl);
        }
        self.pacer
            .admit_before(1, scope, Some(Instant::now() + Duration::from_secs(2)))?;
        let mut request = match body {
            Some(body) => self
                .http
                .post(url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(body),
            None => self.http.get(url.clone()),
        };
        if let Some(mut value) = authorization {
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        if let Some(value) = &validators.etag {
            request = request.header(IF_NONE_MATCH, value.clone());
        }
        if let Some(value) = &validators.last_modified {
            request = request.header(IF_MODIFIED_SINCE, value.clone());
        }
        let response = request.send()?;
        let status = response.status().as_u16();
        if status == 304 {
            return Ok(FeedReply::NotModified);
        }
        self.check_status(status, response.headers().get(RETRY_AFTER))?;
        let headers = response.headers();
        let validator = |name| {
            headers
                .get(name)
                .filter(|value| value.len() <= 512)
                .cloned()
        };
        let validators = FeedValidators {
            etag: validator(ETAG),
            last_modified: validator(LAST_MODIFIED),
        };
        let mut bytes = Vec::new();
        response
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(Error::ResponseRead)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::ResponseTooLarge);
        }
        Ok(FeedReply::Updated(bytes, validators))
    }

    fn check_status(
        &mut self,
        status: u16,
        retry_after: Option<&HeaderValue>,
    ) -> Result<(), Error> {
        match status {
            200 => Ok(()),
            429 => {
                self.halt = Some(Halt::RateLimited);
                self.pacer
                    .cooldown(retry_after.map(|value| value.to_str().unwrap_or("")))?;
                Err(Error::RateLimited)
            }
            451 => {
                self.halt = Some(Halt::GeoBlocked);
                Err(Error::GeoBlocked)
            }
            status => Err(Error::HttpStatus(status)),
        }
    }

    pub fn halted(&self) -> bool {
        self.halt.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geographic_block_stops_public_and_authorized_requests() -> Result<(), Error> {
        let directory = tempfile::tempdir()?;
        let cache = directory.path().join("pacing.json");
        let mut client = FeedClient {
            http: Client::builder().no_proxy().build()?,
            pacer: Pacer::at(cache.clone()),
            halt: None,
        };
        assert!(matches!(
            client.check_status(451, None),
            Err(Error::GeoBlocked)
        ));
        assert!(client.halted());

        let other = Url::parse("http://example.net").map_err(|_| Error::InvalidFeedUrl)?;
        let mut budget = crate::RequestBudget::new(1)?;
        let mut scope = budget.scope();
        assert!(matches!(
            client.get(&other, &FeedValidators::default(), &mut scope),
            Err(Error::GeoBlocked)
        ));
        assert!(matches!(
            client.get_authorized(
                &other,
                &mut scope,
                HeaderValue::from_static("Bearer example")
            ),
            Err(Error::GeoBlocked)
        ));
        assert!(!cache.exists());
        Ok(())
    }

    #[test]
    fn json_posts_use_the_same_url_guard() -> Result<(), Error> {
        let directory = tempfile::tempdir()?;
        let mut client = FeedClient {
            http: Client::builder().no_proxy().build()?,
            pacer: Pacer::at(directory.path().join("pacing.json")),
            halt: None,
        };
        let mut budget = crate::RequestBudget::new(1)?;
        for url in [
            "http://example.com/v3",
            "https://127.0.0.1/v3",
            "https://user@example.com/v3",
        ] {
            let url = Url::parse(url).map_err(|_| Error::InvalidFeedUrl)?;
            assert!(matches!(
                client.post_json(&url, b"{}".to_vec(), &mut budget.scope()),
                Err(Error::InvalidFeedUrl)
            ));
        }
        assert!(!directory.path().join("pacing.json").exists());
        Ok(())
    }

    #[test]
    fn publisher_urls_and_dns_allow_only_public_https() -> Result<(), Box<dyn std::error::Error>> {
        for url in [
            "http://example.com",
            "https://127.0.0.1",
            "https://[::1]",
            "https://user@example.com",
            "https://example.com:8443",
            "https://localhost",
        ] {
            assert!(!valid_feed_url(&Url::parse(url)?));
        }
        assert!(valid_feed_url(&Url::parse("https://example.com/news.xml")?));
        for ip in [
            "10.0.0.1",
            "100.64.0.1",
            "127.1.0.1",
            "169.254.169.254",
            "192.168.9.9",
            "198.19.0.1",
            "224.1.0.1",
        ] {
            assert!(!public_ipv4(ip.parse()?));
        }
        assert!(public_ipv4("93.184.215.14".parse()?));
        Ok(())
    }
}
