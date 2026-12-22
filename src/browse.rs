//! Browsing the Microsoft Store: charts, categories, full search, app pages, reviews, desktop-installer manifests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::catalog::{Product, float, image_url, int, list, opt, text};
use crate::error::{Error, Result};
use crate::net::{get_json, quote};

const EDGE: &str = "https://storeedgefd.dsx.mp.microsoft.com/v9.0";
const TTL: Duration = Duration::from_secs(30 * 60);
const MAX_CACHED: usize = 48;

/// (key, collection, media type, title)
pub const CHARTS: [(&str, &str, &str, &str); 5] = [
    ("top_free_apps", "TopFree", "apps", "Top free apps"),
    ("top_free_games", "TopFree", "games", "Top free games"),
    ("trending_apps", "TopGrossing", "apps", "Trending apps"),
    ("best_games", "Bestselling", "games", "Best-selling games"),
    ("top_paid_apps", "TopPaid", "apps", "Top paid apps"),
];
pub const CATEGORIES: [&str; 23] = [
    "Productivity", "Social", "Photo & video", "Music", "Entertainment", "Utilities & tools", "Business", "Education",
    "Developer tools", "Health & fitness", "Lifestyle", "News & weather", "Personal finance", "Security",
    "Books & reference", "Navigation & maps", "Multimedia design", "Personalization", "Food & dining", "Kids & family",
    "Shopping", "Sports", "Travel",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub product_id: String,
    pub title: String,
    pub publisher: String,
    pub icon_url: Option<String>,
    pub tile_color: Option<String>,
    pub price_text: String,
    pub price: f64,
    pub rating: Option<f64>,
    /// already formatted by the Store, e.g. "56K"
    pub rating_count: String,
    pub category: String,
    /// "WindowsUpdate" (MSIX via Microsoft's delivery service) or "WPM" (desktop installer)
    pub installer: String,
    pub families: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Details {
    pub updated: Option<u64>,
    pub released: Option<u64>,
    pub size: u64,
    /// (Minimum/Recommended, name, value)
    pub requirements: Vec<(String, String, String)>,
    pub age: String,
    pub website: String,
    pub privacy: String,
    pub support: String,
    pub installer: String,
    pub permissions: Vec<String>,
    pub languages: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Review {
    pub rating: u64,
    pub title: String,
    pub text: String,
    pub date: String,
    pub helpful: u64,
}

fn icon(images: &Value) -> &Value {
    list(images)
        .filter(|i| {
            let t = i["ImageType"].as_str().unwrap_or("").to_lowercase();
            ["logo", "tile", "boxart", "poster"].contains(&t.as_str())
        })
        .min_by_key(|i| (i["Width"].as_i64().unwrap_or(0) - 150).abs())
        .unwrap_or(&Value::Null)
}

fn loose(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn card(c: &Value) -> Card {
    let im = icon(&c["Images"]);
    Card {
        product_id: text(&c["ProductId"]),
        title: text(&c["Title"]),
        publisher: text(&c["PublisherName"]),
        icon_url: image_url(&im["Url"]),
        tile_color: opt(&im["BackgroundColor"]),
        price_text: text(&c["DisplayPrice"]),
        price: float(&c["Price"]).unwrap_or(0.0),
        rating: float(&c["AverageRating"]),
        rating_count: [&c["RatingsCount"], &c["RatingCount"]].map(loose).into_iter().find(|s| !s.is_empty() && s != "0").unwrap_or_default(),
        category: text(&c["Categories"][0]),
        installer: text(&c["Installer"]["Type"]),
        families: list(&c["PackageFamilyNames"]).filter_map(opt).collect(),
    }
}

/// Only web pages: these addresses come from app publishers.
fn web(v: &Value) -> String {
    v.as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://")).unwrap_or("").to_string()
}

type Cached = HashMap<String, (Instant, Arc<Value>)>;
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

fn fetch(url: &str, ttl: Duration) -> Result<Arc<Value>> {
    {
        let c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, v)) = c.as_ref().and_then(|c| c.get(url))
            && t.elapsed() < ttl
        {
            return Ok(v.clone());
        }
    }
    let v = Arc::new(get_json(url)?);
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = g.get_or_insert_default();
    c.retain(|_, (t, _)| t.elapsed() < TTL);
    if c.len() >= MAX_CACHED
        && let Some(old) = c.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone())
    {
        c.remove(&old);
    }
    c.insert(url.into(), (Instant::now(), v.clone()));
    Ok(v)
}

#[derive(Clone)]
pub struct Browse {
    pub market: String,
    locale: String,
}

impl Browse {
    pub fn new(market: &str) -> Self {
        Browse { market: market.into(), locale: crate::win::windows_region().1 }
    }

    fn get(&self, path: &str, ttl: Duration) -> Result<Arc<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        fetch(&format!("{EDGE}/{path}{sep}market={}&locale={}&deviceFamily=Windows.Desktop", self.market, self.locale), ttl)
    }

    pub fn chart(&self, key: &str, category: Option<&str>, size: usize) -> Result<(String, Vec<Card>)> {
        let (_, coll, media, title) =
            CHARTS.iter().find(|c| c.0 == key).ok_or_else(|| Error::msg(format!("no such chart: {key}")))?;
        let mut q = format!("recommendations/collections/{coll}?mediaType={media}&pageSize={size}");
        let mut title = title.to_string();
        if let Some(c) = category {
            q += &format!("&category={}", quote(c));
            title = format!("{} in {c}", title.replace(" apps", "").replace(" games", ""));
        }
        Ok((title, list(&self.get(&q, TTL)?["Payload"]["Cards"]).map(card).collect()))
    }

    /// One page of results + the cursor for the next page (None when there are no more).
    pub fn search(&self, query: &str, media: &str, price: &str, cursor: Option<&str>) -> Result<(Vec<Card>, Option<String>)> {
        let data = match cursor {
            // NextUri already carries market/locale/cursor - fetch it exactly as given, but only from the Store itself
            Some(c) => fetch(&format!("{EDGE}/{}", c.split_once("/v9.0/").map_or(c, |x| x.1)), TTL)?,
            None => {
                let mut q = format!("search?query={}&mediaType={media}", quote(query));
                if price != "all" {
                    q += &format!("&priceType={price}");
                }
                self.get(&q, TTL)?
            }
        };
        let p = &data["Payload"];
        let mut seen = HashSet::new();
        let cards = list(&p["HighlightedResults"])
            .chain(list(&p["SearchResults"]))
            .map(card)
            .filter(|c| seen.insert(c.product_id.clone()))
            .filter(|c| match price {
                "Free" => c.price == 0.0,
                "Paid" => c.price != 0.0,
                _ => true,
            })
            .collect();
        Ok((cards, opt(&p["NextUri"])))
    }

    /// The Store's product record. pages/pdp covers Store packages; desktop-installer apps ("XP..." ids) are only
    /// served by products/{id}, which has the same fields.
    fn payload(&self, id: &str) -> Result<Value> {
        match self.get(&format!("pages/pdp?productId={}", quote(id)), TTL) {
            Ok(pages) => {
                if let Some(p) = list(&pages).map(|i| &i["Payload"]).find(|p| p["ProductId"].is_string()) {
                    return Ok(p.clone());
                }
            }
            Err(Error::Http(_)) => {}
            Err(e) => return Err(e),
        }
        Ok(self.get(&format!("products/{}", quote(id)), TTL)?["Payload"].clone())
    }

    /// A catalogue-style Product for apps Microsoft's catalogue doesn't list (desktop installers).
    pub fn as_product(&self, id: &str) -> Result<Product> {
        let p = self.payload(id)?;
        let im = icon(&p["Images"]);
        Ok(Product {
            product_id: id.into(),
            title: opt(&p["Title"]).unwrap_or_else(|| id.into()),
            publisher: text(&p["PublisherName"]),
            icon_url: image_url(&im["Url"]),
            tile_color: opt(&im["BackgroundColor"]),
            description: text(&p["Description"]),
            short_description: text(&p["ShortDescription"]),
            rating: float(&p["AverageRating"]).filter(|r| *r != 0.0),
            rating_count: int(&p["RatingCount"]),
            price: float(&p["Price"]).unwrap_or(0.0),
            category: text(&p["Categories"][0]),
            screenshots: list(&p["Images"])
                .filter(|i| i["ImageType"].as_str().is_some_and(|t| t.eq_ignore_ascii_case("screenshot")))
                .take(8)
                .filter_map(|i| image_url(&i["Url"]))
                .collect(),
            ..Default::default()
        })
    }

    /// Extra app-page info: requirements, size, updated date, age rating, links, install type.
    pub fn details(&self, id: &str) -> Result<Details> {
        let p = self.payload(id)?;
        let mut requirements = vec![];
        for level in ["Minimum", "Recommended"] {
            for i in list(&p["SystemRequirements"][level]["Items"]) {
                let name = opt(&i["Name"]).or_else(|| opt(&i["Title"]));
                let value = opt(&i["Description"]).or_else(|| opt(&i["Value"]));
                if let (Some(n), Some(v)) = (name, value) {
                    requirements.push((level.to_string(), n, v));
                }
            }
        }
        let date = |v: &Value| v.as_str().and_then(crate::win::parse_iso);
        let rating = &p["ProductRatings"][0];
        Ok(Details {
            updated: date(&p["LastUpdateDateUtc"]),
            released: date(&p["ReleaseDateUtc"]),
            size: Some(int(&p["ApproximateSizeInBytes"])).filter(|n| *n > 0).unwrap_or_else(|| int(&p["MaxInstallSizeInBytes"])),
            requirements,
            age: opt(&rating["LongName"]).unwrap_or_else(|| text(&rating["RatingValue"])),
            website: web(&p["AppWebsiteUrl"]),
            privacy: web(&p["PrivacyUrl"]),
            support: list(&p["SupportUris"]).map(|u| web(&u["Url"])).find(|u| !u.is_empty()).unwrap_or_default(),
            installer: text(&p["Installer"]["Type"]),
            permissions: list(&p["PermissionsRequired"])
                .filter_map(|c| opt(&c["Title"]).or_else(|| opt(&c["Name"])))
                .collect(),
            languages: list(&p["SupportedLanguages"]).filter_map(opt).collect(),
        })
    }

    pub fn reviews(&self, id: &str, token: Option<&str>) -> Result<(Vec<Review>, Option<String>)> {
        let mut q = format!("ratings/product/{}?pageSize=25", quote(id));
        if let Some(t) = token {
            q += &format!("&continuationToken={}", quote(t));
        }
        let data = self.get(&q, TTL)?;
        let p = &data["Payload"];
        let out = list(&p["Reviews"])
            .map(|r| Review {
                rating: int(&r["Rating"]),
                title: text(&r["Title"]),
                text: opt(&r["ReviewText"]).unwrap_or_else(|| text(&r["Text"])),
                date: r["SubmittedDateTimeUtc"].as_str().unwrap_or("").chars().take(10).collect(),
                helpful: int(&r["HelpfulPositive"]),
            })
            .collect();
        Ok((out, opt(&p["ContinuationToken"])))
    }

    /// The Store's install recipe for desktop-installer apps (Discord, Teams...).
    pub fn manifest(&self, id: &str) -> Result<Value> {
        Ok(self.get(&format!("packageManifests/{}", quote(id)), Duration::from_secs(600))?["Data"].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn card_is_read() {
        let c = card(&json!({"ProductId": "9A", "Title": "T", "Price": 0, "DisplayPrice": "Free", "RatingsCount": "56K",
            "AverageRating": 4.4, "Installer": {"Type": "WPM"}, "PackageFamilyNames": ["A_b"],
            "Images": [{"ImageType": "Hero", "Width": 150, "Url": "//no"}, {"ImageType": "logo", "Width": 100, "Url": "//yes"}]}));
        assert_eq!((c.icon_url.as_deref(), c.rating_count.as_str(), c.installer.as_str()), (Some("https://yes"), "56K", "WPM"));
        assert_eq!(c.families, ["A_b"]);
        assert_eq!(card(&json!({"RatingCount": 12})).rating_count, "12");
    }

    #[test]
    fn publisher_links_must_be_web_pages() {
        assert_eq!(web(&json!("file:///C:/evil.exe")), "");
        assert_eq!(web(&json!("ms-settings:x")), "");
        assert_eq!(web(&json!("https://ok.example")), "https://ok.example");
    }
}
