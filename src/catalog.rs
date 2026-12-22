//! Microsoft Store catalogue: product details, by id or by installed package family.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::net::{get_json, quote};
use crate::paths::{CACHE_DIR, read_json, write_atomic};
use crate::win::now_f;

const DISPLAYCATALOG: &str = "https://displaycatalog.mp.microsoft.com/v7.0";
const CACHE_TTL: f64 = 6.0 * 3600.0;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Product {
    pub product_id: String,
    pub title: String,
    pub publisher: String,
    pub wu_category: Option<String>,
    pub pfn: Option<String>,
    pub icon_url: Option<String>,
    pub tile_color: Option<String>,
    pub description: String,
    pub short_description: String,
    pub rating: Option<f64>,
    pub rating_count: u64,
    pub price: f64,
    pub currency: String,
    pub category: String,
    pub size: u64,
    pub screenshots: Vec<String>,
    /// width and height of each, as published
    pub shot_sizes: Vec<(u32, u32)>,
    pub hero_url: Option<String>,
    pub is_framework: bool,
    /// package identity -> [(platform, min Windows version)]
    pub platforms: HashMap<String, Vec<(String, u64)>>,
}

impl Product {
    pub fn is_free(&self) -> bool {
        self.price == 0.0
    }
}

// ---- forgiving readers: Microsoft's answers mix numbers with numbers-as-text, and leave things out

pub fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

pub fn opt(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn float(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

pub fn int(v: &Value) -> u64 {
    v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()).or_else(|| float(v).map(|f| f.max(0.0) as u64)).unwrap_or(0)
}

pub fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// Pictures come as "//host/path"; only ever fetched over https.
pub fn image_url(v: &Value) -> Option<String> {
    let u = v.as_str()?;
    if let Some(rest) = u.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    u.strip_prefix("http://").map(|r| format!("https://{r}")).or_else(|| u.starts_with("https://").then(|| u.to_string()))
}

/// Screenshots and their sizes, those of the PC version first.
pub fn shots(images: &Value, purpose: &str, url: &str) -> (Vec<String>, Vec<(u32, u32)>) {
    let mut all: Vec<&Value> =
        list(images).filter(|i| i[purpose].as_str().is_some_and(|t| t.eq_ignore_ascii_case("screenshot"))).collect();
    all.sort_by_key(|i| i["ImagePositionInfo"].as_str().is_some_and(|p| !p.is_empty() && !p.starts_with("Desktop")));
    let px = |v: &Value| u32::try_from(int(v)).unwrap_or(0);
    all.into_iter().filter_map(|i| Some((image_url(&i[url])?, (px(&i["Width"]), px(&i["Height"]))))).take(10).unzip()
}

fn parse(p: &Value) -> Product {
    let lp = &p["LocalizedProperties"][0];
    let (screenshots, shot_sizes) = shots(&lp["Images"], "ImagePurpose", "Uri");
    let pick = |purpose: &str, prefer: i64| {
        list(&lp["Images"])
            .filter(|i| i["ImagePurpose"] == purpose)
            .min_by_key(|i| (i["Width"].as_i64().unwrap_or(0) - prefer).abs())
    };
    let icon = pick("Tile", 150).or_else(|| pick("Logo", 100)).or_else(|| pick("BoxArt", 300)).unwrap_or(&Value::Null);
    let hero = pick("SuperHeroArt", 1920).or_else(|| pick("Hero", 1920)).or_else(|| pick("TitledHeroArt", 1920));
    let sku = &p["DisplaySkuAvailabilities"][0];
    let props = &sku["Sku"]["Properties"];
    // sometimes an object, sometimes that object as text
    let fd = match &props["FulfillmentData"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        v => v.clone(),
    };
    let price = list(&sku["Availabilities"])
        .map(|a| &a["OrderManagementData"]["Price"])
        .find(|p| p.as_object().is_some_and(|o| !o.is_empty()))
        .unwrap_or(&Value::Null);
    let usage = &p["MarketProperties"][0]["UsageData"];
    let usage = list(usage).find(|u| u["AggregateTimeSpan"] == "AllTime").unwrap_or(&usage[0]);
    let id = text(&p["ProductId"]);
    Product {
        title: opt(&lp["ProductTitle"]).unwrap_or_else(|| id.clone()),
        product_id: id,
        publisher: text(&lp["PublisherName"]),
        wu_category: opt(&fd["WuCategoryId"]),
        pfn: opt(&fd["PackageFamilyName"]).or_else(|| {
            list(&p["AlternateIds"]).find(|a| a["IdType"] == "PackageFamilyName").and_then(|a| opt(&a["Value"]))
        }),
        icon_url: image_url(&icon["Uri"]),
        tile_color: opt(&icon["BackgroundColor"]),
        description: text(&lp["ProductDescription"]),
        short_description: text(&lp["ShortDescription"]),
        rating: float(&usage["AverageRating"]),
        rating_count: int(&usage["RatingCount"]),
        price: float(&price["ListPrice"]).unwrap_or(0.0),
        currency: text(&price["CurrencyCode"]),
        category: opt(&p["Properties"]["Categories"][0]).unwrap_or_else(|| text(&p["Properties"]["Category"])),
        size: list(&props["Packages"]).map(|x| int(&x["MaxDownloadSizeInBytes"])).max().unwrap_or(0),
        screenshots,
        shot_sizes,
        hero_url: hero.and_then(|h| image_url(&h["Uri"])),
        is_framework: p["ProductKind"].as_str().is_some_and(|k| k.eq_ignore_ascii_case("framework")),
        platforms: list(&props["Packages"])
            .map(|x| {
                let deps = list(&x["PlatformDependencies"]).map(|d| (text(&d["PlatformName"]), int(&d["MinVersion"])));
                (text(&x["PackageFullName"]), deps.collect())
            })
            .collect(),
    }
}

/// None = Microsoft said "not a Store product" (remembered too).
type Entry = (f64, Option<Product>);

/// Keeps only the fields the app uses, so it stays small in memory and on disk (the Python version keeps Microsoft's
/// whole answers in catalog.json; this one has its own file next to it).
pub struct Catalog {
    pub market: String,
    language: String,
    cache: Mutex<HashMap<String, Entry>>,
}

fn cache_file() -> std::path::PathBuf {
    CACHE_DIR.join("products.json")
}

impl Catalog {
    pub fn new(market: &str) -> Self {
        let mut cache: HashMap<String, Entry> = read_json(&cache_file()).unwrap_or_default();
        let now = now_f();
        cache.retain(|_, (t, _)| now - *t < CACHE_TTL);
        Catalog { market: market.into(), language: crate::win::windows_region().1, cache: Mutex::new(cache) }
    }

    fn query(&self) -> String {
        format!("market={}&languages={},en,neutral&fieldsTemplate=details", self.market, self.language)
    }

    fn cached(&self, key: &str) -> Option<Option<Product>> {
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.get(key).filter(|(t, _)| now_f() - t < CACHE_TTL).map(|(_, p)| p.clone())
    }

    fn store(&self, key: String, p: Option<Product>) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (now_f(), p));
    }

    pub fn save(&self) -> Result<()> {
        let b = serde_json::to_vec(&*self.cache.lock().unwrap_or_else(|e| e.into_inner()))?;
        Ok(write_atomic(&cache_file(), &b)?)
    }

    pub fn product(&self, id: &str, fresh: bool) -> Result<Product> {
        let key = format!("p:{id}");
        if !fresh && let Some(Some(p)) = self.cached(&key) {
            return Ok(p);
        }
        let r = get_json(&format!("{DISPLAYCATALOG}/products/{}?{}", quote(id), self.query()))?;
        if r["Product"].is_null() {
            return Err(Error::msg(format!("the Store has no details for {id}")));
        }
        let p = parse(&r["Product"]);
        self.store(key, Some(p.clone()));
        Ok(p)
    }

    /// Product for an installed package family; None if it is not a Store product.
    pub fn by_family(&self, pfn: &str) -> Result<Option<Product>> {
        let key = format!("f:{pfn}");
        if let Some(hit) = self.cached(&key) {
            return Ok(hit);
        }
        let url = format!(
            "{DISPLAYCATALOG}/products/lookup?alternateId=PackageFamilyName&value={}&{}",
            quote(pfn),
            self.query()
        );
        let p = match get_json(&url) {
            Err(Error::Http(404)) => None,
            Err(e) => return Err(e),
            Ok(d) => [&d["Products"][0], &d["Product"]].into_iter().find(|p| p.is_object()).map(parse),
        };
        self.store(key, p.clone());
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn product_answer_is_read() {
        let p = parse(&json!({
            "ProductId": "9ABC", "ProductKind": "Application",
            "LocalizedProperties": [{"ProductTitle": "Foo", "PublisherName": "Bar", "Images": [
                {"ImagePurpose": "Tile", "Width": 300, "Uri": "//img/300"},
                {"ImagePurpose": "Tile", "Width": 142, "Uri": "//img/142", "BackgroundColor": "#112233"},
                {"ImagePurpose": "Screenshot", "Uri": "http://img/s1"}, {"ImagePurpose": "Screenshot", "Uri": "file://evil"}]}],
            "MarketProperties": [{"UsageData": [{"AggregateTimeSpan": "7Days", "AverageRating": 1.0},
                {"AggregateTimeSpan": "AllTime", "AverageRating": 4.5, "RatingCount": 12}]}],
            "DisplaySkuAvailabilities": [{
                "Availabilities": [{"OrderManagementData": {}}, {"OrderManagementData": {"Price": {"ListPrice": 2.5, "CurrencyCode": "GBP"}}}],
                "Sku": {"Properties": {"FulfillmentData": "{\"WuCategoryId\": \"cat\", \"PackageFamilyName\": \"Foo_x\"}",
                    "Packages": [{"PackageFullName": "Foo_1", "MaxDownloadSizeInBytes": 77,
                        "PlatformDependencies": [{"PlatformName": "Windows.Desktop", "MinVersion": 2814750438195200u64}]}]}}}],
            "Properties": {"Category": "Games"}}));
        assert_eq!((p.title.as_str(), p.publisher.as_str(), p.category.as_str()), ("Foo", "Bar", "Games"));
        assert_eq!(p.icon_url.as_deref(), Some("https://img/142"));
        assert_eq!((p.rating, p.rating_count, p.price, p.size), (Some(4.5), 12, 2.5, 77));
        assert_eq!((p.wu_category.as_deref(), p.pfn.as_deref()), (Some("cat"), Some("Foo_x")));
        assert_eq!((p.screenshots, p.shot_sizes), (vec!["https://img/s1".to_string()], vec![(0, 0)]));
        assert_eq!(p.platforms["Foo_1"], [("Windows.Desktop".to_string(), 2814750438195200)]);
    }

    #[test]
    fn screenshots_of_the_pc_version_come_first() {
        let i = |n: &str, at: &str, w: u32| json!({"ImagePurpose": "Screenshot", "Uri": format!("//i/{n}"), "ImagePositionInfo": at, "Width": w, "Height": 9});
        let (urls, sizes) = shots(&json!([i("phone", "Mobile/0", 5), i("a", "Desktop/0", 16), i("b", "Desktop/1", 17)]), "ImagePurpose", "Uri");
        assert_eq!((urls, sizes), (["a", "b", "phone"].map(|n| format!("https://i/{n}")).to_vec(), vec![(16, 9), (17, 9), (5, 9)]));
        // files kept by older versions have no sizes
        let old: Product = serde_json::from_value(json!({"title": "x", "screenshots": ["https://i/a"]})).unwrap();
        assert!(old.screenshots.len() == 1 && old.shot_sizes.is_empty());
    }

    #[test]
    fn empty_answer_is_not_a_crash() {
        assert_eq!(parse(&json!({})), Product::default());
    }
}
