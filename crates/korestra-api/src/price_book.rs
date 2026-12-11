// SPDX-License-Identifier: Apache-2.0
//! LiteLLM's model price list, fetched when Korestra starts.
//!
//! `korestra serve` and `korestra worker` download the list once at start and again
//! every 24 hours, keep it in memory and in `<data dir>/model-prices.json`, so
//! a restart without a network still prices models from the last list. A
//! model's cost is then the owner's own prices, else the provider's model list,
//! else this list (`LlmSettings::prices`). The download is a plain GET of a
//! public file: no credential, and nothing about the project or the person.
//!
//! `KORESTRA_PRICE_LIST`: unset = LiteLLM's list on GitHub; `off` = never fetch
//! (the cached copy, if any, is still read); any other value = another URL or
//! a file path (a mirror, or no network at all).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use korestra_model::litellm::PriceBook;
pub use korestra_model::litellm::{PriceHint, PriceMatch};

pub const DEFAULT_URL: &str = "https://raw.githubusercontent.com/BerriAI/litellm/refs/heads/main/model_prices_and_context_window.json";
/// How often a running process downloads the list again.
pub const REFRESH_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// The list is about 3 MB; anything near this is not a price list.
const MAX_BYTES: usize = 32 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const CACHE_FILE: &str = "model-prices.json";

/// Where the list came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Downloaded now, from this address.
    Downloaded(String),
    /// The copy saved by an earlier download.
    Saved,
}

#[derive(Debug, Clone)]
struct Loaded {
    book: Arc<PriceBook>,
    origin: Origin,
    at: chrono::DateTime<chrono::Utc>,
}

/// What `korestra models` and the logs say about the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub models: usize,
    pub origin: Origin,
    pub at: chrono::DateTime<chrono::Utc>,
}

/// The list in memory. One per process (`store()`); tests make their own.
#[derive(Debug, Default)]
pub struct PriceStore {
    loaded: RwLock<Option<Loaded>>,
}

impl PriceStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The prices of `model` as an endpoint of kind `hint` calls it.
    pub fn lookup(&self, model: &str, hint: PriceHint) -> Option<PriceMatch> {
        let loaded = self.loaded.read().unwrap_or_else(|e| e.into_inner());
        loaded.as_ref()?.book.lookup(model, hint)
    }

    /// The prices of an embedding model (`mode == "embedding"`).
    pub fn lookup_embedding(&self, model: &str, hint: PriceHint) -> Option<PriceMatch> {
        let loaded = self.loaded.read().unwrap_or_else(|e| e.into_inner());
        loaded.as_ref()?.book.lookup_embedding(model, hint)
    }

    pub fn status(&self) -> Option<Status> {
        let loaded = self.loaded.read().unwrap_or_else(|e| e.into_inner());
        loaded.as_ref().map(|l| Status {
            models: l.book.len(),
            origin: l.origin.clone(),
            at: l.at,
        })
    }

    fn set(&self, book: PriceBook, origin: Origin, at: chrono::DateTime<chrono::Utc>) -> usize {
        let models = book.len();
        *self.loaded.write().unwrap_or_else(|e| e.into_inner()) = Some(Loaded {
            book: Arc::new(book),
            origin,
            at,
        });
        models
    }

    /// Read the copy a download saved. Returns how many models it prices.
    pub fn load_saved(&self, cache: &Path) -> Result<usize, String> {
        let text =
            std::fs::read_to_string(cache).map_err(|e| format!("{}: {e}", cache.display()))?;
        let book = PriceBook::parse(&text).map_err(|e| format!("{}: {e}", cache.display()))?;
        let at = std::fs::metadata(cache)
            .and_then(|m| m.modified())
            .map(chrono::DateTime::<chrono::Utc>::from)
            .unwrap_or_else(|_| chrono::Utc::now());
        Ok(self.set(book, Origin::Saved, at))
    }

    /// Download the list from `source` (a URL, or a file path), keep it, and
    /// save it to `cache`. A list that cannot be read changes nothing: the
    /// one in memory stays.
    pub async fn refresh(&self, source: &str, cache: &Path) -> Result<usize, String> {
        let text = if source.starts_with("http://") || source.starts_with("https://") {
            download(source).await?
        } else {
            std::fs::read_to_string(source).map_err(|e| format!("{source}: {e}"))?
        };
        let book = PriceBook::parse(&text).map_err(|e| format!("{source}: {e}"))?;
        // Saved before it is used, through a rename: never half a file.
        if let Err(e) = save(cache, &text) {
            tracing::warn!(error = %e, "model price list not saved");
        }
        Ok(self.set(
            book,
            Origin::Downloaded(source.to_string()),
            chrono::Utc::now(),
        ))
    }
}

fn save(cache: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = cache.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, cache)
}

async fn download(url: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!(
            concat!(korestra_domain::product!(), "-price-list/"),
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let mut response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json,text/plain;q=0.9")
        .send()
        .await
        .map_err(|e| format!("{url}: {}", e.without_url()))?;
    if !response.status().is_success() {
        return Err(format!("{url}: answered {}", response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("{url}: {}", e.without_url()))?
    {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BYTES {
            return Err(format!(
                "{url}: more than {MAX_BYTES} bytes — not a price list"
            ));
        }
    }
    String::from_utf8(body).map_err(|_| format!("{url}: not text"))
}

// ---------------------------------------------------------------------------
// The process's list
// ---------------------------------------------------------------------------

pub fn store() -> &'static PriceStore {
    static STORE: OnceLock<PriceStore> = OnceLock::new();
    STORE.get_or_init(PriceStore::new)
}

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Where the saved copy lives: the data directory `serve`/`worker` started
/// with, else `KORESTRA_DATA`, else `.korestra-data`.
pub fn cache_path() -> PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .or_else(|| {
            korestra_domain::environment::var("KORESTRA_DATA")
                .ok()
                .map(PathBuf::from)
        })
        .unwrap_or_else(korestra_domain::environment::default_data_dir)
        .join(CACHE_FILE)
}

/// What `KORESTRA_PRICE_LIST` asks for: `None` when fetching is off.
pub fn source() -> Option<String> {
    match korestra_domain::environment::var("KORESTRA_PRICE_LIST") {
        Ok(v) if v.trim().eq_ignore_ascii_case("off") => None,
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => Some(DEFAULT_URL.to_string()),
    }
}

/// The price of `model` from the list, when one is loaded and has it.
pub fn lookup(model: &str, hint: PriceHint) -> Option<PriceMatch> {
    store().lookup(model, hint)
}

/// The price of an embedding model from the list, when one is loaded and has it.
pub fn lookup_embedding(model: &str, hint: PriceHint) -> Option<PriceMatch> {
    store().lookup_embedding(model, hint)
}

/// Download now (and keep and save the list). Used at start and every 24
/// hours; an error is the reason, the earlier list stays.
pub async fn refresh_now() -> Result<usize, String> {
    let source = source().ok_or("KORESTRA_PRICE_LIST=off")?;
    store().refresh(&source, &cache_path()).await
}

static ALLOWED: AtomicBool = AtomicBool::new(false);
static LAST_TRY: Mutex<Option<Instant>> = Mutex::new(None);
/// A command that finds no list tries a download again after this long.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// The running product — `korestra serve`, `korestra worker`, any `korestra` command — lets
/// `ensure_loaded` read the saved list and download one. Code that merely
/// uses the library (tests) never touches the disk or the network for prices.
pub fn allow_downloads() {
    ALLOWED.store(true, Ordering::SeqCst);
}

/// A try is due: none yet, or the last one was long enough ago. Marks it.
fn try_due() -> bool {
    let mut last = LAST_TRY.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < RETRY_AFTER) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// A list in memory when there is none: the saved copy if it is under a day
/// old, else a download (the saved copy, however old, if that fails). For a
/// command that prices a model once (`korestra models`, `korestra agent run`) rather than
/// running for days. Never fails the caller, never waits long, and does not
/// retry a failure for ten minutes: without a list, a model whose price nothing
/// else knows is priced `unknown`, as before.
pub async fn ensure_loaded() {
    let store = store();
    if !ALLOWED.load(Ordering::SeqCst) || store.status().is_some() || !try_due() {
        return;
    }
    let cache = cache_path();
    let fresh_enough = std::fs::metadata(&cache)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < REFRESH_EVERY);
    if (fresh_enough || source().is_none()) && store.load_saved(&cache).is_ok() {
        return;
    }
    if source().is_some() {
        let download = tokio::time::timeout(Duration::from_secs(15), refresh_now()).await;
        if !matches!(download, Ok(Ok(_))) {
            let _ = store.load_saved(&cache);
        }
    }
}

/// Start of `korestra serve` / `korestra worker`: the saved copy at once (so prices
/// work before the download ends), then the latest from the source, then
/// again every 24 hours. Runs on the caller's Tokio runtime.
/// Keep the saved copy in `data_dir` (a command that names one), once.
pub fn use_data_dir(data_dir: &Path) {
    let _ = DATA_DIR.set(data_dir.to_path_buf());
}

pub fn start(data_dir: &Path) -> tokio::task::JoinHandle<()> {
    let _ = DATA_DIR.set(data_dir.to_path_buf());
    allow_downloads();
    try_due();
    let cache = cache_path();
    if let Ok(n) = store().load_saved(&cache) {
        eprintln!(
            "model prices: {n} models from the saved list ({})",
            cache.display()
        );
    }
    crate::settings::spawn(async move {
        loop {
            match source() {
                None => {
                    eprintln!("model prices: KORESTRA_PRICE_LIST=off — not downloaded");
                    return;
                }
                Some(source) => match store().refresh(&source, &cache_path()).await {
                    Ok(n) => eprintln!("model prices: {n} models downloaded from {source}"),
                    Err(e) => eprintln!(
                        "model prices: could not download ({e}); {}",
                        match store().status() {
                            Some(s) =>
                                format!("keeping the list of {} models already loaded", s.models),
                            None => "model costs fall back to the provider's own prices".into(),
                        }
                    ),
                },
            }
            tokio::time::sleep(REFRESH_EVERY).await;
        }
    })
}
