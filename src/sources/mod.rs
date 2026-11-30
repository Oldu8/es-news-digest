//! News sources. Every source implements [`Source`]; the pipeline holds them as
//! `Vec<Box<dyn Source>>` and fetches all of them concurrently, so one broken
//! site never stops the others.

mod rss_feed;
mod sitemap;
mod spanified;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use thiserror::Error;
use tracing::warn;

pub use rss_feed::{RssSource, parse_rss};
pub use sitemap::{SitemapSource, parse_sitemap};
pub use spanified::{SpanifiedSource, find_issue_url, parse_issue};

use crate::article::Article;
use crate::config::SourceConfig;

/// Errors a single source can produce. Each source returns its own `Result`,
/// so the pipeline can log a failure and keep going with the rest.
#[derive(Debug, Error)]
pub enum SourceError {
    #[error("HTTP request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{url} answered HTTP {status}")]
    Status { url: String, status: u16 },
    #[error("cannot parse {what}: {detail}")]
    Parse { what: String, detail: String },
}

pub type SourceResult<T> = Result<T, SourceError>;

/// A news source.
///
/// `fetch` returns a boxed future instead of being an `async fn`: trait objects
/// (`dyn Source`) need a concrete, nameable return type, and `BoxFuture` is the
/// usual way to give them one without extra macros.
pub trait Source: Send + Sync {
    fn name(&self) -> &str;
    /// Fetch articles published at or after `since`.
    fn fetch<'a>(
        &'a self,
        http: &'a reqwest::Client,
        since: DateTime<Utc>,
    ) -> BoxFuture<'a, SourceResult<Vec<Article>>>;
}

/// Build source objects from the config entries.
pub fn from_config(cfgs: &[SourceConfig]) -> Vec<Box<dyn Source>> {
    cfgs.iter()
        .map(|c| -> Box<dyn Source> {
            let direct: Box<dyn Source> = match c {
                SourceConfig::Spanified { name, url, .. } => Box::new(SpanifiedSource {
                    name: name.clone(),
                    url: url.clone(),
                }),
                SourceConfig::Rss { name, urls, .. } => Box::new(RssSource {
                    name: name.clone(),
                    urls: urls.clone(),
                }),
                SourceConfig::Sitemap {
                    name,
                    url,
                    sections,
                    ..
                } => Box::new(SitemapSource {
                    name: name.clone(),
                    url: url.clone(),
                    sections: sections.clone(),
                }),
            };
            match c.fallback_site() {
                Some(site) => Box::new(WithFallback {
                    direct,
                    backup: Box::new(RssSource {
                        name: c.name().to_string(),
                        urls: vec![google_news_url(site)],
                    }),
                }),
                None => direct,
            }
        })
        .collect()
}

/// Google News search feed for the last day of one site, in Spanish.
pub fn google_news_url(site: &str) -> String {
    format!("https://news.google.com/rss/search?q=site:{site}+when:1d&hl=es&gl=ES&ceid=ES:es")
}

/// A direct source with a backup: the backup is read only when the direct
/// source fails or brings no articles.
struct WithFallback {
    direct: Box<dyn Source>,
    backup: Box<dyn Source>,
}

impl Source for WithFallback {
    fn name(&self) -> &str {
        self.direct.name()
    }

    fn fetch<'a>(
        &'a self,
        http: &'a reqwest::Client,
        since: DateTime<Utc>,
    ) -> BoxFuture<'a, SourceResult<Vec<Article>>> {
        Box::pin(async move {
            let why = match self.direct.fetch(http, since).await {
                Ok(items) if !items.is_empty() => return Ok(items),
                Ok(_) => "no articles".to_string(),
                Err(e) => e.to_string(),
            };
            warn!(source = %self.name(), reason = %why, "direct source unusable, using Google News");
            self.backup.fetch(http, since).await
        })
    }
}

/// GET a URL and return the body as text, mapping errors to [`SourceError`].
pub(crate) async fn get_text(http: &reqwest::Client, url: &str) -> SourceResult<String> {
    let http_err = |source| SourceError::Http {
        url: url.to_string(),
        source,
    };
    let resp = http.get(url).send().await.map_err(http_err)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(SourceError::Status {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    resp.text().await.map_err(http_err)
}

/// First path segment of a URL: `https://www.lne.es/oviedo/2026/…` → `oviedo`.
pub(crate) fn section_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next()?;
    (!seg.is_empty()).then(|| seg.to_string())
}

/// Publication date encoded in an article URL, if any. Feeds sometimes bump
/// `pubDate` when an old article is edited; the URL keeps the real date.
/// Recognizes `/2026/11/21/`, `/2026-11-21/` and El Comercio's
/// `-20261121192406-` (14-digit timestamp).
pub fn url_date(url: &str) -> Option<chrono::NaiveDate> {
    use chrono::NaiveDate;
    let path = url::Url::parse(url).ok()?.path().to_string();
    let segs: Vec<&str> = path.split('/').collect();

    for w in segs.windows(3) {
        if w[0].len() == 4
            && w[1].len() == 2
            && w[2].len() == 2
            && let Ok(d) = NaiveDate::parse_from_str(&w.join("-"), "%Y-%m-%d")
        {
            return Some(d);
        }
    }
    for seg in &segs {
        if let Ok(d) = NaiveDate::parse_from_str(seg, "%Y-%m-%d") {
            return Some(d);
        }
    }
    for run in path.split(|c: char| !c.is_ascii_digit()) {
        if run.len() == 14
            && let Ok(d) = NaiveDate::parse_from_str(&run[..8], "%Y%m%d")
        {
            return Some(d);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    /// A source that answers without the network.
    struct Fake(&'static str, Option<usize>);

    impl Source for Fake {
        fn name(&self) -> &str {
            self.0
        }
        fn fetch<'a>(
            &'a self,
            _: &'a reqwest::Client,
            _: DateTime<Utc>,
        ) -> BoxFuture<'a, SourceResult<Vec<Article>>> {
            let res = match self.1 {
                None => Err(SourceError::Status {
                    url: "https://x".into(),
                    status: 406,
                }),
                Some(n) => Ok((0..n)
                    .map(|i| Article {
                        source: self.0.into(),
                        title: format!("{} {i}", self.0),
                        summary: None,
                        url: format!("https://{}/{i}", self.0),
                        published: Utc::now(),
                        section: None,
                    })
                    .collect()),
            };
            Box::pin(async move { res })
        }
    }

    async fn run(direct: Option<usize>) -> Vec<Article> {
        let s = WithFallback {
            direct: Box::new(Fake("direct", direct)),
            backup: Box::new(Fake("backup", Some(1))),
        };
        s.fetch(&reqwest::Client::new(), Utc::now()).await.unwrap()
    }

    #[tokio::test]
    async fn backup_only_when_direct_fails_or_is_empty() {
        assert_eq!(run(Some(2)).await.len(), 2);
        assert_eq!(run(None).await[0].source, "backup");
        assert_eq!(run(Some(0)).await[0].source, "backup");
    }

    #[test]
    fn google_news_url_for_site() {
        assert_eq!(
            google_news_url("lne.es"),
            "https://news.google.com/rss/search?q=site:lne.es+when:1d&hl=es&gl=ES&ceid=ES:es"
        );
    }

    fn d(y: i32, m: u32, day: u32) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(y, m, day)
    }

    #[test]
    fn dates_from_urls() {
        assert_eq!(
            url_date(
                "https://www.elcomercio.es/asturias/torre-control-asturias-santiago-20261002130129-nt.html"
            ),
            d(2026, 10, 2)
        );
        assert_eq!(
            url_date("https://www.lne.es/oviedo/2026/11/21/arzobispo-136698009.html"),
            d(2026, 11, 21)
        );
        assert_eq!(
            url_date("https://elpais.com/economia/2026-11-20/transportes.html"),
            d(2026, 11, 20)
        );
        // eldiario / 20minutos ids are not dates
        assert_eq!(
            url_date("https://www.eldiario.es/economia/sanchez_1_13682337.html"),
            None
        );
        assert_eq!(
            url_date("https://www.20minutos.es/a/ayuda-600-euros_7060753_0.html"),
            None
        );
    }
}
