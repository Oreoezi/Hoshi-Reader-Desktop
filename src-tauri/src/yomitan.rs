use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use reqwest::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tauri::State;

use crate::dict::{
    Entry, Freq, FreqGroup, Glossary, KanjiEntry, KanjiResponse, LookupResponse, LookupSource,
    PitchGroup, Trace, media_mime, pitch_group,
};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
// Base64 expands bytes by 4/3, so this is the largest media payload an 8 MiB response can hold.
const MAX_MEDIA_BYTES: usize = MAX_RESPONSE_BYTES / 4 * 3;
const MAX_RESULTS: i32 = 64;
const INFO_TTL: Duration = Duration::from_secs(30);

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
});

static INFO_CACHE: LazyLock<Mutex<HashMap<String, (Instant, Arc<YomitanDictionaryInfo>)>>> =
    LazyLock::new(Default::default);

#[derive(Default)]
pub struct Yomitan {
    enabled: AtomicBool,
    api_url: Mutex<String>,
}

impl Yomitan {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn api_url(&self) -> String {
        self.api_url.lock().unwrap().clone()
    }
}

#[tauri::command(async)]
pub fn set_yomitan(state: State<Yomitan>, use_yomitan_api: bool, yomitan_api_url: String) {
    state.enabled.store(use_yomitan_api, Ordering::Relaxed);
    *state.api_url.lock().unwrap() = yomitan_api_url;
}

#[derive(Deserialize)]
struct ServerVersion {
    version: u32,
}

#[tauri::command]
pub async fn test_yomitan_api(server_url: String) -> Result<u32, String> {
    let base = base_url(&server_url)?;
    request::<ServerVersion>(&base, "serverVersion", None)
        .await
        .map(|version| version.version)
}

fn base_url(raw: &str) -> Result<String, String> {
    let mut url =
        reqwest::Url::parse(raw.trim()).map_err(|_| "Invalid Yomitan API URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err("Use a local Yomitan API URL such as http://127.0.0.1:19633".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Yomitan API URL needs a local host".to_string())?
        .trim_matches(['[', ']']);
    let is_loopback = host
        .parse::<IpAddr>()
        .map(|address| address.is_loopback())
        .unwrap_or_else(|_| host.eq_ignore_ascii_case("localhost"));
    if !is_loopback {
        return Err("For privacy, Hoshi only connects to a Yomitan API on this device".into());
    }
    url.set_path("");
    Ok(url.as_str().trim_end_matches('/').to_string())
}

async fn response_bytes(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err("Yomitan API response is too large".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("Could not read Yomitan API response: {error}"))?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("Yomitan API response is too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn request<T: DeserializeOwned>(
    base: &str,
    endpoint: &str,
    body: Option<Value>,
) -> Result<T, String> {
    let mut request = CLIENT.post(format!("{base}/{endpoint}"));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Yomitan API request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Yomitan API returned HTTP {status}"));
    }
    let bytes = response_bytes(response).await?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("Yomitan API returned invalid JSON: {error}"))
}

fn parse_entries<T: DeserializeOwned>(values: impl IntoIterator<Item = Value>) -> Vec<T> {
    values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect()
}

#[derive(Clone, Default)]
struct YomitanDictionaryInfo {
    styles: HashMap<String, String>,
    titles: HashMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Dictionary {
    title: String,
    styles: Option<String>,
    options: Option<DictionaryOptions>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DictionaryOptions {
    alias: String,
}

impl From<Vec<Dictionary>> for YomitanDictionaryInfo {
    fn from(dictionaries: Vec<Dictionary>) -> Self {
        let mut info = Self::default();
        for Dictionary {
            title,
            styles,
            options,
        } in dictionaries
        {
            let alias = options
                .map(|options| options.alias)
                .filter(|alias| !alias.is_empty())
                .unwrap_or_else(|| title.clone());
            info.titles.insert(alias.clone(), title.clone());
            info.titles.insert(title.clone(), title);
            if let Some(styles) = styles.filter(|styles| !styles.is_empty()) {
                info.styles.insert(alias, styles);
            }
        }
        info
    }
}

async fn dictionary_info(base: &str) -> Option<Arc<YomitanDictionaryInfo>> {
    if let Some(info) = INFO_CACHE.lock().ok().and_then(|cache| {
        cache
            .get(base)
            .filter(|(updated, _)| updated.elapsed() < INFO_TTL)
            .map(|(_, info)| Arc::clone(info))
    }) {
        return Some(info);
    }
    let dictionaries: Vec<Value> = request(base, "dictionaryInfo", None).await.ok()?;
    let info = Arc::new(YomitanDictionaryInfo::from(parse_entries::<Dictionary>(
        dictionaries,
    )));
    if let Ok(mut cache) = INFO_CACHE.lock() {
        cache.insert(base.to_string(), (Instant::now(), Arc::clone(&info)));
    }
    Some(info)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TermEntries {
    dictionary_entries: Vec<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TermEntry {
    headwords: Vec<Headword>,
    definitions: Vec<Definition>,
    frequencies: Vec<Frequency>,
    pronunciations: Vec<PronunciationGroup>,
    inflection_rule_chain_candidates: Vec<InflectionCandidate>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Headword {
    term: String,
    reading: String,
    sources: Vec<Source>,
    tags: Vec<Tag>,
    word_classes: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Source {
    is_primary: bool,
    original_text: Option<String>,
    transformed_text: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Tag {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Definition {
    headword_indices: Option<Vec<u64>>,
    dictionary_alias: Option<String>,
    dictionary: String,
    tags: Vec<Tag>,
    entries: Option<Value>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Frequency {
    headword_index: Option<u64>,
    dictionary_alias: Option<String>,
    dictionary: String,
    frequency: Option<f64>,
    display_value: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PronunciationGroup {
    dictionary_alias: Option<String>,
    dictionary: String,
    pronunciations: Vec<Pronunciation>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Pronunciation {
    #[serde(rename = "type")]
    kind: String,
    positions: Option<Positions>,
    nasal_positions: Vec<i32>,
    devoice_positions: Vec<i32>,
    ipa: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Positions {
    Pattern(String),
    Downstep(i32),
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct InflectionCandidate {
    inflection_rules: Vec<InflectionRule>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct InflectionRule {
    name: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Kanji {
    dictionary_alias: Option<String>,
    dictionary: String,
    onyomi: Vec<String>,
    kunyomi: Vec<String>,
    definitions: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Media {
    content: String,
    media_type: String,
}

fn dictionary_name<'a>(alias: Option<&'a str>, dictionary: &'a str) -> &'a str {
    alias.filter(|name| !name.is_empty()).unwrap_or(dictionary)
}

fn tag_names(tags: &[Tag]) -> String {
    tags.iter()
        .map(|tag| tag.name.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn pitch_groups(groups: Vec<PronunciationGroup>) -> Vec<PitchGroup> {
    groups
        .into_iter()
        .filter_map(|group| {
            let dictionary =
                dictionary_name(group.dictionary_alias.as_deref(), &group.dictionary).to_string();
            let mut accents = Vec::new();
            let mut transcriptions = Vec::new();
            for pronunciation in group.pronunciations {
                match pronunciation.kind.as_str() {
                    "pitch-accent" => {
                        let Some(position) = pronunciation.positions else {
                            continue;
                        };
                        let (pattern, downstep) = match position {
                            Positions::Pattern(pattern) => (pattern, 0),
                            Positions::Downstep(downstep) => (String::new(), downstep),
                        };
                        accents.push((
                            pattern,
                            downstep,
                            pronunciation.nasal_positions,
                            pronunciation.devoice_positions,
                        ));
                    }
                    "phonetic-transcription" => {
                        if let Some(ipa) = pronunciation.ipa {
                            transcriptions.push(ipa);
                        }
                    }
                    _ => {}
                }
            }
            if accents.is_empty() && transcriptions.is_empty() {
                return None;
            }
            Some(pitch_group(
                &dictionary,
                accents.iter().map(|(pattern, position, nasal, devoice)| {
                    (
                        pattern.as_str(),
                        *position,
                        nasal.as_slice(),
                        devoice.as_slice(),
                    )
                }),
                transcriptions.iter().map(String::as_str),
            ))
        })
        .collect()
}

fn term_entry(entry: TermEntry) -> Option<Entry> {
    let TermEntry {
        headwords,
        definitions,
        frequencies,
        pronunciations,
        inflection_rule_chain_candidates,
    } = entry;
    let headword_index = headwords
        .iter()
        .position(|headword| headword.sources.iter().any(|source| source.is_primary))
        .unwrap_or(0);
    let headword = headwords.get(headword_index)?;
    let source = headword
        .sources
        .iter()
        .find(|source| source.is_primary)
        .or_else(|| headword.sources.first());
    let matched = source
        .and_then(|source| {
            source
                .original_text
                .as_deref()
                .or(source.transformed_text.as_deref())
        })
        .filter(|matched| !matched.is_empty())
        .unwrap_or(&headword.term);
    if matched.is_empty() {
        return None;
    }
    let term_tags = tag_names(&headword.tags);
    let glossaries = definitions
        .into_iter()
        .filter(|definition| {
            definition
                .headword_indices
                .as_ref()
                .is_none_or(|indices| indices.contains(&(headword_index as u64)))
        })
        .filter_map(|definition| {
            let content = definition.entries?;
            Some(Glossary {
                dictionary: dictionary_name(
                    definition.dictionary_alias.as_deref(),
                    &definition.dictionary,
                )
                .to_string(),
                content: serde_json::to_string(&content).unwrap_or_default(),
                definition_tags: tag_names(&definition.tags),
                term_tags: term_tags.clone(),
            })
        })
        .collect();
    let mut groups: Vec<FreqGroup> = Vec::new();
    for frequency in frequencies {
        if frequency
            .headword_index
            .is_some_and(|index| index != headword_index as u64)
        {
            continue;
        }
        let dictionary =
            dictionary_name(frequency.dictionary_alias.as_deref(), &frequency.dictionary)
                .to_string();
        let value = frequency
            .frequency
            .filter(|value| value.is_finite())
            .map(|value| value as i32)
            .unwrap_or_default();
        let freq = Freq {
            value,
            display_value: frequency.display_value.unwrap_or_default(),
        };
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.dictionary == dictionary)
        {
            group.frequencies.push(freq);
        } else {
            groups.push(FreqGroup {
                dictionary,
                frequencies: vec![freq],
            });
        }
    }
    let mut deinflection_trace: Vec<Trace> = inflection_rule_chain_candidates
        .into_iter()
        .next()
        .map(|candidate| {
            candidate
                .inflection_rules
                .into_iter()
                .map(|rule| Trace {
                    name: rule.name.unwrap_or_default(),
                    description: rule.description.unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    deinflection_trace.reverse();
    Some(Entry {
        expression: headword.term.clone(),
        reading: headword.reading.clone(),
        matched: matched.to_string(),
        deinflection_trace,
        glossaries,
        frequencies: groups,
        pitches: pitch_groups(pronunciations),
        rules: headword.word_classes.clone(),
    })
}

pub(crate) async fn lookup(
    state: &Yomitan,
    text: &str,
    max_results: i32,
    scan_length: usize,
) -> LookupResponse {
    let empty = || LookupResponse {
        entries: Vec::new(),
        styles: HashMap::new(),
        source: LookupSource::Yomitan,
    };
    let Ok(base) = base_url(&state.api_url()) else {
        return empty();
    };
    let term: String = text.chars().take(scan_length.max(1)).collect();
    let response: TermEntries =
        match request(&base, "termEntries", Some(json!({ "term": term }))).await {
            Ok(response) => response,
            Err(_) => return empty(),
        };
    let entries = parse_entries::<TermEntry>(
        response
            .dictionary_entries
            .into_iter()
            .take(max_results.clamp(1, MAX_RESULTS) as usize),
    )
    .into_iter()
    .filter_map(term_entry)
    .collect();
    let styles = dictionary_info(&base)
        .await
        .map(|info| info.styles.clone())
        .unwrap_or_default();
    LookupResponse {
        entries,
        styles,
        source: LookupSource::Yomitan,
    }
}

pub(crate) async fn lookup_kanji(state: &Yomitan, character: &str) -> Option<KanjiResponse> {
    let base = base_url(&state.api_url()).ok()?;
    let response: Vec<Value> = request(
        &base,
        "kanjiEntries",
        Some(json!({ "character": character })),
    )
    .await
    .ok()?;
    let entries: Vec<KanjiEntry> = parse_entries::<Kanji>(response)
        .into_iter()
        .map(|entry| KanjiEntry {
            dict_name: dictionary_name(entry.dictionary_alias.as_deref(), &entry.dictionary)
                .to_string(),
            onyomi: entry.onyomi.join("、"),
            kunyomi: entry.kunyomi.join("、"),
            meanings: entry.definitions,
        })
        .collect();
    (!entries.is_empty()).then(|| KanjiResponse {
        character: character.to_string(),
        entries,
    })
}

fn allowed_image_mime(media_type: &str) -> Option<&'static str> {
    match media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/avif" => Some("image/avif"),
        "image/heic" => Some("image/heic"),
        "image/svg+xml" => Some("image/svg+xml"),
        _ => None,
    }
}

fn media_content_type(media_type: &str, path: &str) -> Option<&'static str> {
    if !media_type.trim().is_empty() {
        return allowed_image_mime(media_type);
    }
    let fallback = media_mime(path);
    fallback.starts_with("image/").then_some(fallback)
}

pub(crate) async fn media(
    state: &Yomitan,
    dictionary: &str,
    path: &str,
) -> Option<(Vec<u8>, &'static str)> {
    if !state.enabled() {
        return None;
    }
    let base = base_url(&state.api_url()).ok()?;
    let info = dictionary_info(&base).await?;
    let title = info
        .titles
        .get(dictionary)
        .map(String::as_str)
        .unwrap_or(dictionary);
    let response: Vec<Media> = request(
        &base,
        "dictionaryMedia",
        Some(json!({ "targets": [{ "dictionary": title, "path": path }] })),
    )
    .await
    .ok()?;
    let media = response.into_iter().next()?;
    let content_type = media_content_type(&media.media_type, path)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&media.content)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_MEDIA_BYTES {
        return None;
    }
    Some((bytes, content_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_connects_to_loopback_urls() {
        assert_eq!(
            base_url("http://127.0.0.1:19633/").unwrap(),
            "http://127.0.0.1:19633"
        );
        assert_eq!(
            base_url("http://[::1]:19633").unwrap(),
            "http://[::1]:19633"
        );
        assert!(base_url("https://example.com").is_err());
        assert!(base_url("http://127.0.0.1:19633/api").is_err());
    }

    #[test]
    fn converts_term_entry() {
        let entry: TermEntry = serde_json::from_value(json!({
            "headwords": [{
                "term": "分かる",
                "reading": "わかる",
                "sources": [{ "isPrimary": true, "originalText": "わかる" }],
                "tags": [{ "name": "common" }],
                "wordClasses": ["v5r"]
            }],
            "definitions": [{
                "headwordIndices": [0],
                "dictionary": "Test",
                "dictionaryAlias": "Alias",
                "tags": [{ "name": "v5" }],
                "entries": [{ "type": "structured-content", "content": "to understand" }]
            }],
            "frequencies": [{
                "headwordIndex": 0,
                "dictionary": "Freq",
                "frequency": 100.0,
                "displayValue": "100"
            }],
            "pronunciations": [{
                "dictionary": "Pitch",
                "pronunciations": [
                    { "type": "pitch-accent", "positions": 2, "nasalPositions": [1] },
                    { "type": "pitch-accent", "positions": "LH" },
                    { "type": "phonetic-transcription", "ipa": "ka" }
                ]
            }],
            "inflectionRuleChainCandidates": [{
                "inflectionRules": [
                    { "name": "base", "description": "base" },
                    { "name": "v5r", "description": "godan" }
                ]
            }]
        }))
        .unwrap();

        let entry = term_entry(entry).unwrap();
        assert_eq!(entry.expression, "分かる");
        assert_eq!(entry.matched, "わかる");
        assert_eq!(entry.glossaries[0].dictionary, "Alias");
        assert_eq!(entry.glossaries[0].definition_tags, "v5");
        assert_eq!(entry.frequencies[0].frequencies[0].value, 100);
        let pitches = serde_json::to_value(&entry.pitches[0]).unwrap();
        assert_eq!(pitches["dictionary"], "Pitch");
        assert_eq!(pitches["pitches"][0]["position"], 2);
        assert_eq!(pitches["pitches"][0]["nasal"], json!([1]));
        assert_eq!(pitches["pitches"][1]["position"], "LH");
        assert_eq!(pitches["transcriptions"], json!(["ka"]));
        assert_eq!(entry.deinflection_trace[0].name, "v5r");
    }

    #[test]
    fn restricts_media_to_images() {
        assert_eq!(
            media_content_type("image/png; charset=binary", "a.bin"),
            Some("image/png")
        );
        assert_eq!(media_content_type("", "a.svg"), Some("image/svg+xml"));
        assert_eq!(media_content_type("text/html", "a.png"), None);
        assert_eq!(media_content_type("", "a.html"), None);
    }
}
