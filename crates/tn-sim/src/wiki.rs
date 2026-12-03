//! Reference wikis for the referee (design §8.3): `wiki_search` and
//! `wiki_page`, restricted to the MediaWiki sites a world declares. Responses
//! are cached in the store by request URL, so a page is fetched once.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tn_store::Store;
use tn_world::WikiDef;

/// Most characters of a page shown to the referee.
const PAGE_CHARS: usize = 6000;

/// Fetches a MediaWiki API response.
#[async_trait]
pub trait Fetch: Send + Sync {
    /// The URL `api` with `params` makes, for caching.
    fn url(&self, api: &str, params: &[(&str, &str)]) -> Result<String, String>;
    async fn get(&self, url: &str) -> Result<String, String>;
}

/// Fetches over HTTPS.
pub struct Http {
    client: reqwest::Client,
}

impl Default for Http {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent("torment-nexus story engine")
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .expect("an HTTP client"),
        }
    }
}

#[async_trait]
impl Fetch for Http {
    fn url(&self, api: &str, params: &[(&str, &str)]) -> Result<String, String> {
        let req = self
            .client
            .get(api)
            .query(params)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(req.url().to_string())
    }

    async fn get(&self, url: &str) -> Result<String, String> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("fetch failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("the wiki answered {}", resp.status()));
        }
        resp.text().await.map_err(|e| e.to_string())
    }
}

/// The wikis a world allows, with a fetcher and an optional cache.
pub struct Wikis {
    sites: Vec<WikiDef>,
    fetch: Arc<dyn Fetch>,
    cache: Option<Store>,
}

impl Wikis {
    pub fn new(sites: Vec<WikiDef>, fetch: Arc<dyn Fetch>) -> Self {
        Self {
            sites,
            fetch,
            cache: None,
        }
    }

    pub fn with_cache(mut self, store: Store) -> Self {
        self.cache = Some(store);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    /// One line per site, for the referee.
    pub fn listing(&self) -> String {
        self.sites
            .iter()
            .map(|w| {
                if w.about.trim().is_empty() {
                    format!("{} [{}]", w.name, w.id)
                } else {
                    format!("{} [{}]: {}", w.name, w.id, w.about.trim())
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn site(&self, id: &str) -> Result<&WikiDef, String> {
        self.sites
            .iter()
            .find(|w| w.id == id.trim())
            .or_else(|| (self.sites.len() == 1 && id.trim().is_empty()).then(|| &self.sites[0]))
            .ok_or_else(|| {
                format!(
                    "no wiki {id:?}; allowed: {}",
                    self.sites
                        .iter()
                        .map(|w| w.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }

    async fn json(&self, site: &WikiDef, params: &[(&str, &str)]) -> Result<Value, String> {
        let url = self.fetch.url(&site.api, params)?;
        if let Some(store) = &self.cache
            && let Ok(Some(body)) = store.cached_wiki(&url).await
            && let Ok(v) = serde_json::from_str(&body)
        {
            return Ok(v);
        }
        let body = self.fetch.get(&url).await?;
        let v: Value =
            serde_json::from_str(&body).map_err(|_| "the wiki sent something unreadable")?;
        if let Some(e) = v.get("error") {
            return Err(format!(
                "the wiki said: {}",
                e.get("info").and_then(Value::as_str).unwrap_or("error")
            ));
        }
        if let Some(store) = &self.cache
            && let Err(e) = store.put_wiki(&url, &body).await
        {
            tracing::warn!(error = %e, "couldn't cache a wiki page");
        }
        Ok(v)
    }

    /// Titles and snippets of the pages best matching `query`.
    pub async fn search(&self, wiki: &str, query: &str) -> Result<String, String> {
        let site = self.site(wiki)?;
        let v = self
            .json(
                site,
                &[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", query.trim()),
                    ("srlimit", "6"),
                    ("format", "json"),
                ],
            )
            .await?;
        let hits: Vec<String> = v
            .pointer("/query/search")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|h| {
                        let title = h.get("title")?.as_str()?;
                        let snippet =
                            strip_tags(h.get("snippet").and_then(Value::as_str).unwrap_or(""));
                        Some(format!("- {title}: {}", snippet.trim()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(if hits.is_empty() {
            "No pages found.".into()
        } else {
            hits.join("\n")
        })
    }

    /// The text of page `title`, cleaned of markup and cut to a readable length.
    pub async fn page(&self, wiki: &str, title: &str) -> Result<String, String> {
        let site = self.site(wiki)?;
        let v = self
            .json(
                site,
                &[
                    ("action", "parse"),
                    ("page", title.trim()),
                    ("prop", "wikitext"),
                    ("redirects", "1"),
                    ("format", "json"),
                ],
            )
            .await?;
        let text = v
            .pointer("/parse/wikitext/*")
            .and_then(Value::as_str)
            .ok_or("no such page")?;
        let clean = clean_wikitext(text);
        let mut out: String = clean.chars().take(PAGE_CHARS).collect();
        if clean.chars().count() > PAGE_CHARS {
            out.push_str("\n[... cut; search for a more specific page if you need more]");
        }
        Ok(out)
    }
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&amp;", "&")
}

/// Readable text from wikitext: templates, references, files and comments
/// dropped, links as their text, bold and italics unmarked.
pub fn clean_wikitext(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let at = |i: usize, p: &str| {
        p.chars()
            .enumerate()
            .all(|(k, c)| chars.get(i + k) == Some(&c))
    };
    while i < chars.len() {
        if at(i, "{{") || at(i, "{|") {
            // Skip a template or table, nested.
            let mut depth = 0;
            while i < chars.len() {
                if at(i, "{{") || at(i, "{|") {
                    depth += 1;
                    i += 2;
                } else if at(i, "}}") || at(i, "|}") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if at(i, "<!--") {
            while i < chars.len() && !at(i, "-->") {
                i += 1;
            }
            i += 3;
        } else if at(i, "<ref") {
            // <ref ... /> or <ref ...>...</ref>
            let start = i;
            while i < chars.len() && chars[i] != '>' {
                i += 1;
            }
            if i > start && chars.get(i - 1) != Some(&'/') {
                while i < chars.len() && !at(i, "</ref>") {
                    i += 1;
                }
                i += 6;
            } else {
                i += 1;
            }
        } else if at(i, "[[") {
            let mut j = i + 2;
            let mut depth = 1;
            while j < chars.len() && depth > 0 {
                if at(j, "[[") {
                    depth += 1;
                    j += 2;
                } else if at(j, "]]") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            let inner: String = chars[i + 2..j.saturating_sub(2).max(i + 2)]
                .iter()
                .collect();
            let lower = inner.to_lowercase();
            if !(lower.starts_with("file:")
                || lower.starts_with("image:")
                || lower.starts_with("category:"))
            {
                out.push_str(inner.rsplit('|').next().unwrap_or(&inner));
            }
            i = j;
        } else if at(i, "'''") {
            i += 3;
        } else if at(i, "''") {
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    let mut lines: Vec<&str> = Vec::new();
    for l in out.lines().map(str::trim_end) {
        if l.is_empty() && lines.last().is_some_and(|p| p.is_empty()) {
            continue;
        }
        lines.push(l);
    }
    strip_tags(lines.join("\n").trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wikitext_becomes_readable() {
        let w = "{{Infobox|name=Steel {{nested}}}}\n'''Steel''' is a [[Metal|metal]] used in [[Allomancy]].<ref name=a>Source</ref>\n\n\n[[File:Steel.png|thumb]]Pushing on metals.<!-- note --> See [[Category:Metals]].";
        assert_eq!(
            clean_wikitext(w),
            "Steel is a metal used in Allomancy.\n\nPushing on metals. See ."
        );
    }

    struct Counting(std::sync::Mutex<usize>);
    #[async_trait]
    impl Fetch for Counting {
        fn url(&self, api: &str, params: &[(&str, &str)]) -> Result<String, String> {
            Ok(format!("{api}?{params:?}"))
        }
        async fn get(&self, _url: &str) -> Result<String, String> {
            *self.0.lock().unwrap() += 1;
            Ok(r#"{"parse": {"wikitext": {"*": "Tin sharpens the senses."}}}"#.into())
        }
    }

    #[tokio::test]
    async fn only_declared_wikis_and_pages_are_cached() {
        let store = Store::open_in_memory().await.unwrap();
        let fetch = Arc::new(Counting(std::sync::Mutex::new(0)));
        let w = Wikis::new(
            vec![WikiDef {
                id: "cm".into(),
                name: "Coppermind".into(),
                api: "https://cm.example/api.php".into(),
                about: String::new(),
            }],
            fetch.clone(),
        )
        .with_cache(store);
        assert_eq!(
            w.page("cm", "Tin").await.unwrap(),
            "Tin sharpens the senses."
        );
        assert_eq!(
            w.page("cm", "Tin").await.unwrap(),
            "Tin sharpens the senses."
        );
        assert_eq!(*fetch.0.lock().unwrap(), 1, "the second read is cached");
        let err = w.page("wikipedia", "Tin").await.unwrap_err();
        assert!(err.contains("allowed: cm"), "{err}");
    }
}
