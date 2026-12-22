use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tauri::State;
use yomitan_api::{Client, DictionaryInfo, Error};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const DICTIONARIES_MAX_AGE: Duration = Duration::from_secs(30);

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
});

struct Dictionaries {
    url: String,
    fetched: Instant,
    list: Arc<[DictionaryInfo]>,
}

#[derive(Default)]
pub struct Yomitan {
    client: Mutex<Option<Result<Client, String>>>,
    dictionaries: Mutex<Option<Dictionaries>>,
}

impl Yomitan {
    pub(crate) fn enabled(&self) -> bool {
        self.client.lock().unwrap().is_some()
    }

    pub(crate) fn client(&self) -> Result<Client, String> {
        let client = self.client.lock().unwrap();
        client
            .clone()
            .unwrap_or(Err("Yomitan is turned off".into()))
    }

    pub(crate) async fn fetch_dictionaries(
        &self,
        client: &Client,
    ) -> Result<Arc<[DictionaryInfo]>, Error> {
        let list: Arc<[_]> = client.dictionary_info().await?.items.into();
        *self.dictionaries.lock().unwrap() = Some(Dictionaries {
            url: client.base_url().to_string(),
            fetched: Instant::now(),
            list: list.clone(),
        });
        Ok(list)
    }

    // Lookups work without this, so an error only costs the dictionary styles.
    pub(crate) async fn dictionaries(&self, client: &Client) -> Arc<[DictionaryInfo]> {
        let mut known = Arc::default();
        if let Some(cached) = self.dictionaries.lock().unwrap().as_ref()
            && cached.url == client.base_url()
        {
            known = cached.list.clone();
            if cached.fetched.elapsed() < DICTIONARIES_MAX_AGE {
                return known;
            }
        }
        self.fetch_dictionaries(client).await.unwrap_or(known)
    }

    pub(crate) async fn media(&self, dictionary: &str, path: &str) -> Option<Vec<u8>> {
        let client = self.client().ok()?;
        let dictionaries = self.dictionaries(&client).await;
        let title = dictionaries
            .iter()
            .find(|info| dictionary_name(info) == dictionary)
            .map_or(dictionary, |info| &info.title);
        client.media(title, path).await.ok()??.bytes().ok()
    }

    pub(crate) fn term_dictionaries(&self) -> Vec<String> {
        let dictionaries = self.dictionaries.lock().unwrap();
        dictionaries
            .iter()
            .flat_map(|cached| cached.list.iter())
            .filter(|info| info.counts.terms.total > 0)
            .map(|info| dictionary_name(info).to_string())
            .collect()
    }
}

// Entries refer to a dictionary by its alias, media by its title.
pub(crate) fn dictionary_name(info: &DictionaryInfo) -> &str {
    info.options
        .as_ref()
        .map(|options| options.alias.as_str())
        .filter(|alias| !alias.is_empty())
        .unwrap_or(&info.title)
}

pub(crate) fn error_message(error: Error) -> String {
    match error {
        Error::Request { source, .. } if source.is_timeout() => {
            "Yomitan took too long to respond.".into()
        }
        Error::Request { .. } => {
            "Could not reach Yomitan. Make sure your browser is open and the Yomitan API is enabled."
                .into()
        }
        error => format!("Yomitan lookup failed: {error}"),
    }
}

fn client(url: &str) -> Result<Client, String> {
    let url = reqwest::Url::parse(url.trim()).map_err(|_| "Invalid Yomitan API URL")?;
    let host = url.host_str().unwrap_or_default();
    let is_local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if !is_local {
        return Err("The Yomitan API URL must be on this device".into());
    }
    let client = Client::new(url).map_err(|error| error.to_string())?;
    Ok(client
        .with_http_client(HTTP.clone())
        .with_max_response_bytes(MAX_RESPONSE_BYTES))
}

#[tauri::command]
pub fn set_yomitan(state: State<Yomitan>, use_yomitan_api: bool, yomitan_api_url: String) {
    *state.client.lock().unwrap() = use_yomitan_api.then(|| client(&yomitan_api_url));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_connects_to_this_device() {
        for url in [
            "http://127.0.0.1:19633/",
            "http://[::1]:19633",
            "http://localhost:1",
        ] {
            assert!(client(url).is_ok(), "{url}");
        }
        for url in [
            "",
            "https://example.com",
            "http://127.0.0.1.example.com",
            "http://127.0.0.1@example.com",
            "http://0.0.0.0:19633",
            "file://localhost/etc/passwd",
        ] {
            assert!(client(url).is_err(), "{url}");
        }
    }
}
