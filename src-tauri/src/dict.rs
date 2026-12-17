use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use hoshidicts::{Deinflector, LookupFrequencyOrder, LookupOptions, OwnedLookup, Query};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::http::{Response, header::CONTENT_TYPE};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::hachidori::Hachidori;
use crate::library::{read_json, write_json};

const DICTIONARIES_DIR: &str = "Dictionaries";
const HACHIDORI_CATEGORIES_FILE: &str = "categories-hachidori.json";
const COLLAPSED_FILE: &str = "collapsed.json";
const HACHIDORI_COLLAPSED_FILE: &str = "collapsed-hachidori.json";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum DictionaryCategory {
    #[default]
    None,
    Monolingual,
    Bilingual,
    Exclude,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct DictConfigEntry {
    file_name: String,
    #[serde(default = "default_enabled")]
    is_enabled: bool,
    #[serde(default)]
    order: i64,
    #[serde(default)]
    category: DictionaryCategory,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DictConfig {
    term_dictionaries: Vec<DictConfigEntry>,
    frequency_dictionaries: Vec<DictConfigEntry>,
    pitch_dictionaries: Vec<DictConfigEntry>,
    kanji_dictionaries: Vec<DictConfigEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DictionaryIndex {
    title: String,
    revision: String,
    is_updatable: Option<bool>,
    index_url: Option<String>,
    download_url: Option<String>,
}

impl DictionaryIndex {
    fn update_urls(&self) -> Option<(&str, &str)> {
        let index_url = self.index_url.as_deref().unwrap_or_default();
        let download_url = self.download_url.as_deref().unwrap_or_default();
        if self.is_updatable == Some(true) && !index_url.is_empty() && !download_url.is_empty() {
            Some((index_url, download_url))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DictionaryType {
    Term,
    Frequency,
    Pitch,
    Kanji,
}

impl DictionaryType {
    fn all() -> [Self; 4] {
        [Self::Term, Self::Frequency, Self::Pitch, Self::Kanji]
    }

    fn directory(self) -> &'static str {
        match self {
            Self::Term => "Term",
            Self::Frequency => "Frequency",
            Self::Pitch => "Pitch",
            Self::Kanji => "Kanji",
        }
    }
}

fn default_enabled() -> bool {
    true
}

pub(crate) fn dictionaries_dir(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().unwrap().join(DICTIONARIES_DIR)
}

pub(crate) fn initialize(app: &AppHandle) {
    let root = dictionaries_dir(app);
    fs::create_dir_all(&root).ok();
}

pub(crate) fn load_engine(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<LookupState>().with_engine(&app, |_| ());
    });
}

fn load_config(app: &AppHandle) -> DictConfig {
    let root = dictionaries_dir(app);
    let mut config = read_json(&root.join("config.json")).unwrap_or_default();
    append_unconfigured(&root, &mut config);
    update_orders(&mut config);
    config
}

fn append_unconfigured(root: &Path, config: &mut DictConfig) {
    for kind in DictionaryType::all() {
        let stored: Vec<String> = fs::read_dir(root.join(kind.directory()))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir() && path.join("index.json").is_file())
            .filter_map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
            })
            .collect();
        let entries = entries_for_mut(config, kind);
        let configured: HashSet<String> = entries
            .iter()
            .map(|entry| entry.file_name.clone())
            .collect();
        let mut order = next_order(entries);
        for file_name in stored {
            if configured.contains(&file_name) {
                continue;
            }
            entries.push(DictConfigEntry {
                file_name,
                is_enabled: true,
                order,
                category: DictionaryCategory::None,
            });
            order += 1;
        }
    }
}

fn config_modified(app: &AppHandle) -> Option<SystemTime> {
    fs::metadata(dictionaries_dir(app).join("config.json"))
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn save_config(app: &AppHandle, config: &DictConfig) -> Result<(), String> {
    let root = dictionaries_dir(app);
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    write_json(&root.join("config.json"), config)
}

fn collapsed_file(hachidori: &Hachidori) -> &'static str {
    if hachidori.use_hachidori() {
        HACHIDORI_COLLAPSED_FILE
    } else {
        COLLAPSED_FILE
    }
}

#[tauri::command]
pub fn load_collapsed_dictionaries(app: AppHandle, hachidori: State<Hachidori>) -> Vec<String> {
    read_json::<Vec<String>>(&dictionaries_dir(&app).join(collapsed_file(&hachidori)))
        .unwrap_or_default()
}

#[tauri::command]
pub fn save_collapsed_dictionaries(
    app: AppHandle,
    hachidori: State<Hachidori>,
    titles: Vec<String>,
) {
    let mut collapsed = Vec::new();
    for title in titles {
        if !collapsed.contains(&title) {
            collapsed.push(title);
        }
    }
    let root = dictionaries_dir(&app);
    if fs::create_dir_all(&root).is_err() {
        return;
    }
    let path = root.join(collapsed_file(&hachidori));
    write_json(&path, &collapsed).ok();
}

fn update_orders(config: &mut DictConfig) {
    for kind in DictionaryType::all() {
        update_order(entries_for_mut(config, kind));
    }
}

fn update_order(entries: &mut [DictConfigEntry]) {
    entries.sort_by_key(|entry| entry.order);
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.order = index as i64;
    }
}

fn entries_for(config: &DictConfig, kind: DictionaryType) -> &[DictConfigEntry] {
    match kind {
        DictionaryType::Term => &config.term_dictionaries,
        DictionaryType::Frequency => &config.frequency_dictionaries,
        DictionaryType::Pitch => &config.pitch_dictionaries,
        DictionaryType::Kanji => &config.kanji_dictionaries,
    }
}

fn entries_for_mut(config: &mut DictConfig, kind: DictionaryType) -> &mut Vec<DictConfigEntry> {
    match kind {
        DictionaryType::Term => &mut config.term_dictionaries,
        DictionaryType::Frequency => &mut config.frequency_dictionaries,
        DictionaryType::Pitch => &mut config.pitch_dictionaries,
        DictionaryType::Kanji => &mut config.kanji_dictionaries,
    }
}

fn read_index(path: &Path) -> DictionaryIndex {
    read_json(&path.join("index.json")).unwrap_or_default()
}

fn dictionary_path(app: &AppHandle, kind: DictionaryType, file_name: &str) -> PathBuf {
    dictionaries_dir(app).join(kind.directory()).join(file_name)
}

fn title_for_entry(app: &AppHandle, kind: DictionaryType, entry: &DictConfigEntry) -> String {
    let index = read_index(&dictionary_path(app, kind, &entry.file_name));
    if index.title.is_empty() {
        entry.file_name.clone()
    } else {
        index.title
    }
}

fn copy_directory(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let entries = fs::read_dir(source).map_err(|error| error.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_directory(&source_path, &destination_path)?;
        } else {
            fs::copy(&source_path, &destination_path).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

struct Engine {
    lookup: OwnedLookup,
    styles: HashMap<String, String>,
    config_modified: Option<SystemTime>,
}

impl Engine {
    fn build(app: &AppHandle, config: &DictConfig, config_modified: Option<SystemTime>) -> Self {
        let mut query = Query::new();
        for kind in DictionaryType::all() {
            for entry in entries_for(config, kind) {
                if !entry.is_enabled {
                    continue;
                }
                let path = dictionary_path(app, kind, &entry.file_name);
                match kind {
                    DictionaryType::Term => {
                        let _ = query.add_term_dict(path);
                    }
                    DictionaryType::Frequency => {
                        let _ = query.add_freq_dict(path);
                    }
                    DictionaryType::Pitch => {
                        let _ = query.add_pitch_dict(path);
                    }
                    DictionaryType::Kanji => {
                        let _ = query.add_kanji_dict(path);
                    }
                }
            }
        }
        let styles = query
            .styles()
            .ok()
            .map(|styles| {
                styles
                    .styles()
                    .iter()
                    .map(|style| (style.dict_name().to_string(), style.styles().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            lookup: OwnedLookup::new(query, Deinflector::new()),
            styles,
            config_modified,
        }
    }
}

#[derive(Default)]
pub struct LookupState(Mutex<Option<Engine>>);

impl LookupState {
    pub(crate) fn lock_for_update(&self) -> impl Drop + '_ {
        let mut guard = self.0.lock().unwrap();
        *guard = None;
        guard
    }

    fn with_engine<T>(&self, app: &AppHandle, use_engine: impl FnOnce(&Engine) -> T) -> T {
        let mut guard = self.0.lock().unwrap();
        let config_modified = config_modified(app);
        if guard
            .as_ref()
            .is_some_and(|engine| engine.config_modified != config_modified)
        {
            *guard = None;
        }
        use_engine(
            guard.get_or_insert_with(|| Engine::build(app, &load_config(app), config_modified)),
        )
    }
}

pub(crate) fn invalidate(state: &State<LookupState>) {
    *state.0.lock().unwrap() = None;
}

pub(crate) fn sentence_furigana(
    app: &AppHandle,
    prefix: &str,
    body: &str,
    suffix: &str,
    expression: &str,
    reading: &str,
) -> crate::furigana::Rendered {
    app.state::<LookupState>().with_engine(app, |engine| {
        crate::furigana::sentence(prefix, body, suffix, expression, reading, |text| {
            let results = engine.lookup.run(text, 1, 16).ok()?;
            let result = results.results().first()?;
            Some(crate::furigana::Term {
                expression: result.term().expression().to_string(),
                reading: result.term().reading().to_string(),
                source: result.matched().to_string(),
            })
        })
    })
}

pub(crate) async fn sentence_furigana_yomitan(
    server_url: &str,
    prefix: &str,
    body: &str,
    suffix: &str,
    expression: &str,
    reading: &str,
) -> Result<crate::furigana::Rendered, String> {
    let mut queries = Vec::new();
    let mut seen = HashSet::new();
    for text in [prefix, suffix] {
        for (index, _) in text.char_indices().take(256) {
            let query = &text[index..];
            if seen.insert(query.to_string()) {
                queries.push(query.to_string());
            }
        }
    }
    let mut terms = HashMap::new();
    for batch in queries.chunks(64) {
        let response =
            yomitan_post(server_url, "termEntries", Some(json!({ "term": batch }))).await?;
        if let Some(results) = response.as_array() {
            for result in results {
                let Some(index) = result["index"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                else {
                    continue;
                };
                let Some(query) = batch.get(index) else {
                    continue;
                };
                let Some(term) = result["dictionaryEntries"]
                    .as_array()
                    .and_then(|entries| entries.first())
                    .and_then(|entry| yomitan_furigana_term(entry, query))
                else {
                    continue;
                };
                terms.insert(query.clone(), term);
            }
        }
    }
    Ok(crate::furigana::sentence(
        prefix,
        body,
        suffix,
        expression,
        reading,
        |text| terms.get(text).cloned(),
    ))
}

fn yomitan_furigana_term(entry: &serde_json::Value, query: &str) -> Option<crate::furigana::Term> {
    let headwords = entry["headwords"].as_array()?;
    let headword = headwords
        .iter()
        .find(|headword| {
            headword["sources"].as_array().is_some_and(|sources| {
                sources
                    .iter()
                    .any(|source| source["isPrimary"].as_bool() == Some(true))
            })
        })
        .or_else(|| headwords.first())?;
    let sources = headword["sources"].as_array()?;
    let source = sources
        .iter()
        .find(|source| source["isPrimary"].as_bool() == Some(true))
        .or_else(|| sources.first())?;
    let matched = source["originalText"]
        .as_str()
        .or_else(|| source["transformedText"].as_str())?;
    if matched.is_empty() || !query.starts_with(matched) {
        return None;
    }
    Some(crate::furigana::Term {
        expression: headword["term"].as_str()?.to_string(),
        reading: headword["reading"].as_str()?.to_string(),
        source: matched.to_string(),
    })
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trace {
    name: String,
    description: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Glossary {
    dictionary: String,
    #[serde(rename(deserialize = "glossary"))]
    content: String,
    definition_tags: String,
    term_tags: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Freq {
    value: i32,
    display_value: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FreqGroup {
    dictionary: String,
    frequencies: Vec<Freq>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
enum PitchPosition {
    Pattern(String),
    Downstep(i32),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PitchAccent {
    position: PitchPosition,
    nasal: Vec<i32>,
    devoice: Vec<i32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PitchGroup {
    dictionary: String,
    pitches: Vec<PitchAccent>,
    transcriptions: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    expression: String,
    reading: String,
    matched: String,
    deinflection_trace: Vec<Trace>,
    glossaries: Vec<Glossary>,
    frequencies: Vec<FreqGroup>,
    pitches: Vec<PitchGroup>,
    rules: Vec<String>,
}

#[derive(Serialize)]
pub struct LookupResponse {
    entries: Vec<Entry>,
    styles: HashMap<String, String>,
    source: LookupSource,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LookupSource {
    Local,
    Hachidori,
    Yomitan,
}

fn pitch_group<'a>(
    dictionary: &str,
    pitches: impl IntoIterator<Item = (&'a str, i32, &'a [i32], &'a [i32])>,
    transcriptions: impl IntoIterator<Item = &'a str>,
) -> PitchGroup {
    let mut accents: Vec<PitchAccent> = Vec::new();
    for (pattern, position, nasal, devoice) in pitches {
        let position = if pattern.is_empty() {
            PitchPosition::Downstep(position)
        } else {
            PitchPosition::Pattern(pattern.to_string())
        };
        if accents.iter().any(|accent| accent.position == position) {
            continue;
        }
        accents.push(PitchAccent {
            position,
            nasal: nasal.to_vec(),
            devoice: devoice.to_vec(),
        });
    }

    let mut unique: Vec<String> = Vec::new();
    for transcription in transcriptions {
        if !unique.iter().any(|t| t == transcription) {
            unique.push(transcription.to_string());
        }
    }

    PitchGroup {
        dictionary: dictionary.to_string(),
        pitches: accents,
        transcriptions: unique,
    }
}

fn build_term(
    term: &hoshidicts::Term,
) -> (Vec<Glossary>, Vec<FreqGroup>, Vec<PitchGroup>, Vec<String>) {
    let glossaries = term
        .glossaries()
        .iter()
        .map(|glossary| Glossary {
            dictionary: glossary.dict_name().to_string(),
            content: glossary.glossary().to_string(),
            definition_tags: glossary.definition_tags().to_string(),
            term_tags: glossary.term_tags().to_string(),
        })
        .collect();

    let frequencies = term
        .frequencies()
        .iter()
        .map(|group| FreqGroup {
            dictionary: group.dict_name().to_string(),
            frequencies: group
                .frequencies()
                .iter()
                .map(|frequency| Freq {
                    value: frequency.value(),
                    display_value: frequency.display_value().to_string(),
                })
                .collect(),
        })
        .collect();

    let pitches = term
        .pitches()
        .iter()
        .map(|group| {
            pitch_group(
                group.dict_name(),
                group.pitches().iter().map(|pitch| {
                    (
                        pitch.pattern(),
                        pitch.position(),
                        pitch.nasal(),
                        pitch.devoice(),
                    )
                }),
                group.transcriptions(),
            )
        })
        .collect();

    let rules = term
        .rules()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    (glossaries, frequencies, pitches, rules)
}

#[derive(Deserialize)]
struct HachidoriPitch {
    position: i32,
    pattern: String,
    nasal: Vec<i32>,
    devoice: Vec<i32>,
}

#[derive(Deserialize)]
struct HachidoriPitchGroup {
    dictionary: String,
    pitches: Vec<HachidoriPitch>,
    transcriptions: Vec<String>,
}

#[derive(Deserialize)]
struct HachidoriTerm {
    expression: String,
    reading: String,
    rules: String,
    glossaries: Vec<Glossary>,
    frequencies: Vec<FreqGroup>,
    pitches: Vec<HachidoriPitchGroup>,
}

#[derive(Deserialize)]
struct HachidoriResult {
    matched: String,
    trace: Vec<Trace>,
    term: HachidoriTerm,
}

impl From<HachidoriResult> for Entry {
    fn from(result: HachidoriResult) -> Self {
        let term = result.term;
        let pitches = term
            .pitches
            .iter()
            .map(|group| {
                pitch_group(
                    &group.dictionary,
                    group.pitches.iter().map(|pitch| {
                        (
                            pitch.pattern.as_str(),
                            pitch.position,
                            pitch.nasal.as_slice(),
                            pitch.devoice.as_slice(),
                        )
                    }),
                    group.transcriptions.iter().map(String::as_str),
                )
            })
            .collect();
        let mut deinflection_trace = result.trace;
        deinflection_trace.reverse();

        Entry {
            expression: term.expression,
            reading: term.reading,
            matched: result.matched,
            deinflection_trace,
            glossaries: term.glossaries,
            frequencies: term.frequencies,
            pitches,
            rules: term.rules.split_whitespace().map(str::to_string).collect(),
        }
    }
}

fn lookup_hachidori(
    hachidori: &Hachidori,
    text: &str,
    max_results: i32,
    scan_length: usize,
    frequency_sort_order: FrequencySortOrder,
    frequency_sort_dictionary: &str,
) -> LookupResponse {
    let (frequency_order, frequency_dictionary) = match frequency_sort_order {
        FrequencySortOrder::Auto => ("auto", ""),
        FrequencySortOrder::Ascending => ("ascending", frequency_sort_dictionary),
        FrequencySortOrder::Descending => ("descending", frequency_sort_dictionary),
        FrequencySortOrder::Disabled => ("disabled", ""),
    };
    let request = json!({
        "target": "hoshidicts-offscreen",
        "type": "hd_lookup",
        "text": text,
        "maxResults": max_results,
        "scanLength": scan_length,
        "options": {
            "frequencyOrder": frequency_order,
            "frequencyDictionary": frequency_dictionary,
        },
    });
    let results: Vec<HachidoriResult> = hachidori.fetch(request, "results").unwrap_or_default();

    LookupResponse {
        entries: results.into_iter().map(Entry::from).collect(),
        styles: hachidori.styles(),
        source: LookupSource::Hachidori,
    }
}

#[derive(Clone, Default)]
struct YomitanDictionaryInfo {
    styles: HashMap<String, String>,
    titles: HashMap<String, String>,
}

static YOMITAN_CLIENT: OnceLock<Client> = OnceLock::new();
static YOMITAN_INFO_CACHE: OnceLock<Mutex<HashMap<String, (Instant, YomitanDictionaryInfo)>>> =
    OnceLock::new();

fn yomitan_client() -> &'static Client {
    YOMITAN_CLIENT.get_or_init(|| {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("Yomitan API HTTP client")
    })
}

fn yomitan_base_url(raw: &str) -> Result<String, String> {
    let mut url = Url::parse(raw.trim()).map_err(|_| "Invalid Yomitan API URL".to_string())?;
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
        .ok_or_else(|| "Yomitan API URL needs a local host".to_string())?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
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

async fn yomitan_post(
    server_url: &str,
    endpoint: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let base = yomitan_base_url(server_url)?;
    let mut request = yomitan_client().post(format!("{base}/{endpoint}"));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Could not connect to Yomitan at {base}: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Yomitan API returned HTTP {status}"));
    }
    response
        .json()
        .await
        .map_err(|error| format!("Yomitan API returned invalid JSON: {error}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YomitanApiStatus {
    api_version: Option<u32>,
    host: String,
    host_version: String,
}

#[tauri::command]
pub async fn test_yomitan_api(server_url: String) -> Result<YomitanApiStatus, String> {
    let response = yomitan_post(&server_url, "serverVersion", None).await?;
    Ok(YomitanApiStatus {
        api_version: response["version"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok()),
        host: response["host"].as_str().unwrap_or_default().to_string(),
        host_version: response["hostVersion"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    })
}

async fn yomitan_dictionary_info(server_url: &str) -> Option<YomitanDictionaryInfo> {
    let base = yomitan_base_url(server_url).ok()?;
    if let Some((updated, info)) = YOMITAN_INFO_CACHE
        .get_or_init(Default::default)
        .lock()
        .ok()?
        .get(&base)
        .filter(|(updated, _)| updated.elapsed() < Duration::from_secs(30))
    {
        let _ = updated;
        return Some(info.clone());
    }
    let response = yomitan_post(&base, "dictionaryInfo", None).await.ok()?;
    let mut info = YomitanDictionaryInfo::default();
    for dictionary in response.as_array()? {
        let Some(title) = dictionary["title"].as_str() else {
            continue;
        };
        let alias = dictionary["options"]["alias"]
            .as_str()
            .filter(|alias| !alias.is_empty())
            .unwrap_or(title);
        info.titles.insert(alias.to_string(), title.to_string());
        info.titles.insert(title.to_string(), title.to_string());
        if let Some(styles) = dictionary["styles"]
            .as_str()
            .filter(|styles| !styles.is_empty())
        {
            info.styles.insert(alias.to_string(), styles.to_string());
        }
    }
    if let Ok(mut cache) = YOMITAN_INFO_CACHE.get_or_init(Default::default).lock() {
        cache.insert(base, (Instant::now(), info.clone()));
    }
    Some(info)
}

fn string_value(value: &serde_json::Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn tag_names(value: Option<&serde_json::Value>) -> String {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tag| tag["name"].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn value_i32(value: &serde_json::Value) -> i32 {
    value
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value as i32)
        })
        .unwrap_or_default()
}

fn yomitan_pitch_groups(pronunciations: &[serde_json::Value]) -> Vec<PitchGroup> {
    let mut groups = Vec::new();
    for group in pronunciations {
        let dictionary = group["dictionaryAlias"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| group["dictionary"].as_str())
            .unwrap_or_default()
            .to_string();
        let mut pitches = Vec::new();
        let mut transcriptions = Vec::new();
        for pronunciation in group["pronunciations"].as_array().into_iter().flatten() {
            match pronunciation["type"].as_str() {
                Some("pitch-accent") => {
                    let position = if let Some(pattern) = pronunciation["positions"].as_str() {
                        PitchPosition::Pattern(pattern.to_string())
                    } else {
                        let Some(position) = pronunciation["positions"].as_i64() else {
                            continue;
                        };
                        let Ok(position) = i32::try_from(position) else {
                            continue;
                        };
                        PitchPosition::Downstep(position)
                    };
                    pitches.push(PitchAccent {
                        position,
                        nasal: pronunciation["nasalPositions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|value| value.as_i64())
                            .filter_map(|value| i32::try_from(value).ok())
                            .collect(),
                        devoice: pronunciation["devoicePositions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|value| value.as_i64())
                            .filter_map(|value| i32::try_from(value).ok())
                            .collect(),
                    });
                }
                Some("phonetic-transcription") => {
                    if let Some(ipa) = pronunciation["ipa"].as_str() {
                        transcriptions.push(ipa.to_string());
                    }
                }
                _ => {}
            }
        }
        if !pitches.is_empty() || !transcriptions.is_empty() {
            groups.push(PitchGroup {
                dictionary,
                pitches,
                transcriptions,
            });
        }
    }
    groups
}

fn yomitan_entry(value: &serde_json::Value) -> Option<Entry> {
    let headwords = value["headwords"].as_array()?;
    let headword_index = headwords
        .iter()
        .position(|headword| {
            headword["sources"].as_array().is_some_and(|sources| {
                sources
                    .iter()
                    .any(|source| source["isPrimary"].as_bool() == Some(true))
            })
        })
        .unwrap_or(0);
    let headword = headwords.get(headword_index)?;
    let sources = headword["sources"].as_array();
    let source = sources
        .into_iter()
        .flatten()
        .find(|source| source["isPrimary"].as_bool() == Some(true))
        .or_else(|| sources.and_then(|sources| sources.first()));
    let matched = source
        .map(|source| {
            source["originalText"]
                .as_str()
                .or_else(|| source["transformedText"].as_str())
                .unwrap_or_default()
        })
        .filter(|matched| !matched.is_empty())
        .unwrap_or_else(|| string_value(&headword["term"]));
    if matched.is_empty() {
        return None;
    }
    let definitions = value["definitions"].as_array().cloned().unwrap_or_default();
    let glossaries = definitions
        .iter()
        .filter(|definition| {
            definition["headwordIndices"]
                .as_array()
                .is_none_or(|indices| {
                    indices
                        .iter()
                        .any(|index| index.as_u64() == Some(headword_index as u64))
                })
        })
        .filter_map(|definition| {
            let content = definition.get("entries")?;
            let dictionary = definition["dictionaryAlias"]
                .as_str()
                .filter(|name| !name.is_empty())
                .or_else(|| definition["dictionary"].as_str())
                .unwrap_or_default()
                .to_string();
            Some(Glossary {
                dictionary,
                content: serde_json::to_string(content).unwrap_or_default(),
                definition_tags: tag_names(definition.get("tags")),
                term_tags: tag_names(headword.get("tags")),
            })
        })
        .collect();
    let mut frequencies: Vec<FreqGroup> = Vec::new();
    for frequency in value["frequencies"].as_array().into_iter().flatten() {
        if frequency["headwordIndex"]
            .as_u64()
            .is_some_and(|index| index != headword_index as u64)
        {
            continue;
        }
        let dictionary = frequency["dictionaryAlias"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| frequency["dictionary"].as_str())
            .unwrap_or_default()
            .to_string();
        let index = frequencies
            .iter()
            .position(|group| group.dictionary == dictionary)
            .unwrap_or_else(|| {
                frequencies.push(FreqGroup {
                    dictionary: dictionary.clone(),
                    frequencies: Vec::new(),
                });
                frequencies.len() - 1
            });
        frequencies[index].frequencies.push(Freq {
            value: value_i32(&frequency["frequency"]),
            display_value: frequency["displayValue"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_default(),
        });
    }
    let mut deinflection_trace: Vec<Trace> = value["inflectionRuleChainCandidates"]
        .as_array()
        .and_then(|candidates| candidates.first())
        .and_then(|candidate| candidate["inflectionRules"].as_array())
        .into_iter()
        .flatten()
        .map(|rule| Trace {
            name: string_value(&rule["name"]).to_string(),
            description: string_value(&rule["description"]).to_string(),
        })
        .collect();
    deinflection_trace.reverse();
    let rules = headword["wordClasses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|class| class.as_str().map(str::to_string))
        .collect();
    Some(Entry {
        expression: string_value(&headword["term"]).to_string(),
        reading: string_value(&headword["reading"]).to_string(),
        matched: matched.to_string(),
        deinflection_trace,
        glossaries,
        frequencies,
        pitches: yomitan_pitch_groups(
            value["pronunciations"]
                .as_array()
                .map_or(&[], Vec::as_slice),
        ),
        rules,
    })
}

async fn lookup_yomitan(
    server_url: &str,
    text: &str,
    max_results: i32,
    scan_length: usize,
) -> Result<LookupResponse, String> {
    let term: String = text.chars().take(scan_length.max(1)).collect();
    let response = yomitan_post(server_url, "termEntries", Some(json!({ "term": term }))).await?;
    let entries = response["dictionaryEntries"]
        .as_array()
        .into_iter()
        .flatten()
        .take(max_results.max(1) as usize)
        .filter_map(yomitan_entry)
        .collect();
    let styles = yomitan_dictionary_info(server_url)
        .await
        .map(|info| info.styles)
        .unwrap_or_default();
    Ok(LookupResponse {
        entries,
        styles,
        source: LookupSource::Yomitan,
    })
}

#[derive(Deserialize)]
pub enum FrequencySortOrder {
    Auto,
    Ascending,
    Descending,
    Disabled,
}

#[tauri::command]
pub async fn lookup(
    app: AppHandle,
    state: State<'_, LookupState>,
    hachidori: State<'_, Hachidori>,
    text: String,
    max_results: i32,
    scan_length: usize,
    frequency_sort_order: FrequencySortOrder,
    frequency_sort_dictionary: String,
    use_yomitan_api: bool,
    yomitan_api_url: String,
) -> Result<LookupResponse, String> {
    if hachidori.use_hachidori() {
        return Ok(lookup_hachidori(
            &hachidori,
            &text,
            max_results,
            scan_length,
            frequency_sort_order,
            &frequency_sort_dictionary,
        ));
    }
    if use_yomitan_api {
        return lookup_yomitan(&yomitan_api_url, &text, max_results, scan_length).await;
    }

    Ok(state.with_engine(&app, |engine| {
        let styles = engine.styles.clone();
        let mut entries = Vec::new();
        let frequency_order = match frequency_sort_order {
            FrequencySortOrder::Auto => LookupFrequencyOrder::Auto,
            FrequencySortOrder::Ascending => LookupFrequencyOrder::Ascending,
            FrequencySortOrder::Descending => LookupFrequencyOrder::Descending,
            FrequencySortOrder::Disabled => LookupFrequencyOrder::Disabled,
        };
        let frequency_dictionary = (matches!(
            frequency_order,
            LookupFrequencyOrder::Ascending | LookupFrequencyOrder::Descending
        ) && !frequency_sort_dictionary.is_empty())
        .then_some(frequency_sort_dictionary.as_str());
        let options = LookupOptions {
            frequency_order,
            frequency_dictionary,
            ..Default::default()
        };
        let Ok(results) = engine
            .lookup
            .run_with_options(&text, max_results, scan_length, &options)
        else {
            return LookupResponse {
                entries,
                styles,
                source: LookupSource::Local,
            };
        };
        for result in results.results() {
            let term = result.term();
            let (glossaries, frequencies, pitches, rules) = build_term(term);
            let mut deinflection_trace: Vec<Trace> = result
                .trace()
                .iter()
                .map(|trace| Trace {
                    name: trace.name().to_string(),
                    description: trace.description().to_string(),
                })
                .collect();
            deinflection_trace.reverse();
            entries.push(Entry {
                expression: term.expression().to_string(),
                reading: term.reading().to_string(),
                matched: result.matched().to_string(),
                deinflection_trace,
                glossaries,
                frequencies,
                pitches,
                rules,
            });
        }
        LookupResponse {
            entries,
            styles,
            source: LookupSource::Local,
        }
    }))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KanjiEntry {
    #[serde(rename(deserialize = "dictionary"))]
    dict_name: String,
    onyomi: String,
    kunyomi: String,
    #[serde(rename(deserialize = "definitions"))]
    meanings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KanjiResponse {
    character: String,
    entries: Vec<KanjiEntry>,
}

fn yomitan_kanji_response(character: &str, response: &serde_json::Value) -> Option<KanjiResponse> {
    let entries: Vec<KanjiEntry> = response
        .as_array()?
        .iter()
        .map(|entry| KanjiEntry {
            dict_name: entry["dictionaryAlias"]
                .as_str()
                .filter(|name| !name.is_empty())
                .or_else(|| entry["dictionary"].as_str())
                .unwrap_or_default()
                .to_string(),
            onyomi: entry["onyomi"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
                .collect::<Vec<_>>()
                .join("、"),
            kunyomi: entry["kunyomi"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
                .collect::<Vec<_>>()
                .join("、"),
            meanings: entry["definitions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
        })
        .collect();
    (!entries.is_empty()).then(|| KanjiResponse {
        character: character.to_string(),
        entries,
    })
}

#[tauri::command]
pub async fn lookup_kanji(
    app: AppHandle,
    state: State<'_, LookupState>,
    hachidori: State<'_, Hachidori>,
    character: String,
    use_yomitan_api: bool,
    yomitan_api_url: String,
) -> Result<Option<KanjiResponse>, String> {
    if hachidori.use_hachidori() {
        let request =
            json!({ "target": "hoshidicts-offscreen", "type": "hd_kanji", "character": character });
        return Ok(hachidori
            .fetch::<Option<KanjiResponse>>(request, "kanji")
            .flatten()
            .filter(|kanji| !kanji.entries.is_empty()));
    }
    if use_yomitan_api {
        let response = yomitan_post(
            &yomitan_api_url,
            "kanjiEntries",
            Some(json!({ "character": character })),
        )
        .await?;
        return Ok(yomitan_kanji_response(&character, &response));
    }

    Ok(state.with_engine(&app, |engine| {
        let results = engine.lookup.query().run_kanji(&character).ok()?;
        let entries: Vec<KanjiEntry> = results
            .entries()
            .iter()
            .map(|entry| KanjiEntry {
                dict_name: entry.dict_name().to_string(),
                onyomi: entry.onyomi().to_string(),
                kunyomi: entry.kunyomi().to_string(),
                meanings: entry.definitions().map(str::to_string).collect(),
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        Some(KanjiResponse { character, entries })
    }))
}

fn hachidori_categories(app: &AppHandle) -> HashMap<String, DictionaryCategory> {
    read_json(&dictionaries_dir(app).join(HACHIDORI_CATEGORIES_FILE)).unwrap_or_default()
}

pub(crate) fn term_dict_categories(app: &AppHandle) -> Vec<(String, DictionaryCategory)> {
    let hachidori = app.state::<Hachidori>();
    if hachidori.use_hachidori() {
        let categories = hachidori_categories(app);
        let Some(state) = hachidori.dictionaries() else {
            return Vec::new();
        };
        return state
            .dictionaries
            .iter()
            .filter(|dict| dict.term_count > 0)
            .map(|dict| {
                (
                    dict.title.clone(),
                    categories.get(&dict.title).copied().unwrap_or_default(),
                )
            })
            .collect();
    }
    let config = load_config(app);
    entries_for(&config, DictionaryType::Term)
        .iter()
        .map(|entry| {
            (
                title_for_entry(app, DictionaryType::Term, entry),
                entry.category,
            )
        })
        .collect()
}

fn hachidori_media(hachidori: &Hachidori, dictionary: &str, path: &str) -> Option<Vec<u8>> {
    let generation = hachidori.generation()?;
    let request = json!({
        "target": "hoshidicts-offscreen",
        "type": "hd_media",
        "dictionary": dictionary,
        "path": path,
        "generation": generation,
    });
    let data_url: String = hachidori.fetch(request, "dataUrl")?;
    let (_, data) = data_url.split_once(',')?;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

pub(crate) fn media_file(app: &AppHandle, dictionary: &str, path: &str) -> Vec<u8> {
    let hachidori: State<Hachidori> = app.state();
    if hachidori.use_hachidori() {
        return hachidori_media(&hachidori, dictionary, path).unwrap_or_default();
    }

    let state: State<LookupState> = app.state();
    state.with_engine(app, |engine| {
        engine
            .lookup
            .query()
            .media_file(dictionary, path)
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    })
}

fn media_mime(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("heic") => "image/heic",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

pub async fn image_protocol(app: &AppHandle, uri: &str) -> Response<Vec<u8>> {
    let query = uri.split_once('?').map_or("", |(_, query)| query);
    let param = |key: &str| {
        query
            .split('&')
            .find_map(|pair| {
                let (name, value) = pair.split_once('=')?;
                (name == key).then(|| urlencoding::decode(value).ok())?
            })
            .map(|value| value.into_owned())
            .unwrap_or_default()
    };
    let path = param("path");
    let dictionary = param("dictionary");
    let remote = param("source") == "yomitan";
    let (bytes, content_type) = if remote {
        match yomitan_media(&param("apiUrl"), &dictionary, &path).await {
            Some((bytes, media_type)) => (bytes, media_type),
            None => (Vec::new(), media_mime(&path).to_string()),
        }
    } else {
        (
            media_file(app, &dictionary, &path),
            media_mime(&path).to_string(),
        )
    };
    if bytes.is_empty() {
        return Response::builder().status(404).body(Vec::new()).unwrap();
    }
    Response::builder()
        .header(CONTENT_TYPE, content_type)
        .header("Access-Control-Allow-Origin", "*")
        .body(bytes)
        .unwrap()
}

async fn yomitan_media(
    server_url: &str,
    dictionary: &str,
    path: &str,
) -> Option<(Vec<u8>, String)> {
    let info = yomitan_dictionary_info(server_url).await?;
    let title = info
        .titles
        .get(dictionary)
        .map(String::as_str)
        .unwrap_or(dictionary);
    let response = yomitan_post(
        server_url,
        "dictionaryMedia",
        Some(json!({
            "targets": [{ "dictionary": title, "path": path }]
        })),
    )
    .await
    .ok()?;
    let media = response.as_array()?.first()?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(media["content"].as_str()?)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let media_type = media["mediaType"]
        .as_str()
        .filter(|value| value.starts_with("image/"))
        .unwrap_or_else(|| media_mime(path))
        .to_string();
    Some((bytes, media_type))
}

#[derive(Serialize, Default)]
pub struct ImportSummary {
    imported: Vec<String>,
    failed: Vec<String>,
}

fn has_kind(result: &hoshidicts::Import, kind: DictionaryType) -> bool {
    match kind {
        DictionaryType::Term => result.terms > 0,
        DictionaryType::Frequency => result.freq > 0,
        DictionaryType::Pitch => result.pitch > 0,
        DictionaryType::Kanji => result.kanji > 0,
    }
}

fn remove_entries_for_title(
    app: &AppHandle,
    config: &mut DictConfig,
    title: &str,
) -> Vec<(DictionaryType, DictConfigEntry)> {
    let mut matches = Vec::new();
    for kind in DictionaryType::all() {
        entries_for_mut(config, kind).retain(|entry| {
            let keep = title_for_entry(app, kind, entry) != title;
            if !keep {
                matches.push((kind, entry.clone()));
            }
            keep
        });
    }
    matches
}

fn next_order(entries: &[DictConfigEntry]) -> i64 {
    entries.iter().map(|entry| entry.order).max().unwrap_or(-1) + 1
}

fn add_import_entry(
    config: &mut DictConfig,
    kind: DictionaryType,
    file_name: String,
    previous: Option<&DictConfigEntry>,
) {
    let entries = entries_for_mut(config, kind);
    let (is_enabled, order, category) = previous
        .map(|entry| (entry.is_enabled, entry.order, entry.category))
        .unwrap_or((true, next_order(entries), DictionaryCategory::None));
    entries.push(DictConfigEntry {
        file_name,
        is_enabled,
        order,
        category,
    });
}

fn replace_directory(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        fs::remove_dir_all(destination).map_err(|error| error.to_string())?;
    }
    copy_directory(source, destination)
}

#[tauri::command(async)]
pub fn import_dictionaries(
    app: AppHandle,
    state: State<LookupState>,
    paths: Vec<String>,
) -> ImportSummary {
    let root = dictionaries_dir(&app);
    fs::create_dir_all(&root).unwrap();
    for kind in DictionaryType::all() {
        fs::create_dir_all(root.join(kind.directory())).unwrap();
    }
    let mut summary = ImportSummary::default();

    for path in paths {
        let file_name = Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let temporary = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let imported = hoshidicts::import(Path::new(&path), &temporary, false);
        let result = match imported {
            Ok(result) => result,
            Err(error) => {
                summary.failed.push(format!("{file_name}: {error}"));
                fs::remove_dir_all(&temporary).ok();
                continue;
            }
        };
        let title = result.title.clone();
        let imported_dir = temporary.join(&title);
        let _engine = state.lock_for_update();
        let mut config = load_config(&app);
        let previous = remove_entries_for_title(&app, &mut config, &title);
        let folder = previous
            .first()
            .map_or(title.as_str(), |(_, entry)| entry.file_name.as_str());
        let mut import_ok = true;
        let mut kinds = Vec::new();
        for kind in DictionaryType::all() {
            if !has_kind(&result, kind) {
                continue;
            }
            let destination = root.join(kind.directory()).join(folder);
            if replace_directory(&imported_dir, &destination).is_err() {
                import_ok = false;
                break;
            }
            kinds.push(kind);
        }
        fs::remove_dir_all(&temporary).ok();
        if !import_ok || kinds.is_empty() {
            summary
                .failed
                .push(format!("{file_name}: could not store imported dictionary"));
            continue;
        }

        for kind in &kinds {
            let old = previous.iter().find(|(old_kind, _)| old_kind == kind);
            add_import_entry(
                &mut config,
                *kind,
                folder.to_string(),
                old.map(|(_, entry)| entry),
            );
        }
        update_orders(&mut config);
        if let Err(error) = save_config(&app, &config) {
            summary.failed.push(format!("{file_name}: {error}"));
            continue;
        }
        summary.imported.push(title);
    }

    summary
}

struct UpdatableDictionary {
    title: String,
    revision: String,
    index_url: String,
    folders: Vec<(DictionaryType, String)>,
}

fn updatable_dictionaries(app: &AppHandle, config: &DictConfig) -> Vec<UpdatableDictionary> {
    let mut dictionaries: Vec<UpdatableDictionary> = Vec::new();
    for kind in DictionaryType::all() {
        for entry in entries_for(config, kind) {
            let index = read_index(&dictionary_path(app, kind, &entry.file_name));
            let Some((index_url, _)) = index.update_urls() else {
                continue;
            };
            let title = if index.title.is_empty() {
                entry.file_name.clone()
            } else {
                index.title.clone()
            };
            match dictionaries.iter_mut().find(|item| item.title == title) {
                Some(existing) => existing.folders.push((kind, entry.file_name.clone())),
                None => dictionaries.push(UpdatableDictionary {
                    title,
                    revision: index.revision.clone(),
                    index_url: index_url.to_string(),
                    folders: vec![(kind, entry.file_name.clone())],
                }),
            }
        }
    }
    dictionaries
}

fn rename_collapsed_dictionary(app: &AppHandle, old: &str, new: &str) {
    let path = dictionaries_dir(app).join(COLLAPSED_FILE);
    let Some(mut titles) = read_json::<Vec<String>>(&path) else {
        return;
    };
    let Some(index) = titles.iter().position(|title| title == old) else {
        return;
    };
    titles[index] = new.to_string();
    write_json(&path, &titles).ok();
}

fn remove_collapsed_dictionary(app: &AppHandle, title: &str) {
    let path = dictionaries_dir(app).join(COLLAPSED_FILE);
    let Some(mut titles) = read_json::<Vec<String>>(&path) else {
        return;
    };
    titles.retain(|collapsed| collapsed != title);
    write_json(&path, &titles).ok();
}

fn install_updated_dictionary(
    app: &AppHandle,
    imported: &Path,
    folders: &[(DictionaryType, String)],
    new: &str,
) -> Result<(), String> {
    let root = dictionaries_dir(app);
    for (kind, folder) in folders {
        if folder != new && root.join(kind.directory()).join(new).exists() {
            return Err(format!(
                "cannot rename to {new}, a dictionary with that title already exists"
            ));
        }
    }
    let mut written: Vec<PathBuf> = Vec::new();
    for (kind, folder) in folders {
        let destination = root.join(kind.directory()).join(new);
        if let Err(error) = replace_directory(imported, &destination) {
            for path in &written {
                fs::remove_dir_all(path).ok();
            }
            return Err(error);
        }
        if folder != new {
            written.push(destination);
        }
    }
    for (kind, folder) in folders {
        if folder != new {
            fs::remove_dir_all(root.join(kind.directory()).join(folder)).ok();
        }
    }
    Ok(())
}

fn rename_dictionary_entries(
    config: &mut DictConfig,
    folders: &[(DictionaryType, String)],
    new: &str,
) {
    for (kind, folder) in folders {
        if let Some(entry) = entries_for_mut(config, *kind)
            .iter_mut()
            .find(|entry| &entry.file_name == folder)
        {
            entry.file_name = new.to_string();
        }
    }
    update_orders(config);
}

async fn fetch_remote_index(
    client: &reqwest::Client,
    url: &str,
) -> Result<DictionaryIndex, String> {
    client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.to_string())?
        .json::<DictionaryIndex>()
        .await
        .map_err(|error| error.to_string())
}

async fn download_archive(client: &reqwest::Client, url: &str) -> Result<PathBuf, String> {
    let bytes = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.to_string())?
        .bytes()
        .await
        .map_err(|error| error.to_string())?;
    let path = std::env::temp_dir().join(format!("{}.zip", uuid::Uuid::new_v4()));
    fs::write(&path, &bytes).map_err(|error| error.to_string())?;
    Ok(path)
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSummary {
    updated: Vec<String>,
    failed: Vec<String>,
    renamed: Vec<(String, String)>,
}

#[tauri::command]
pub async fn update_dictionaries(
    app: AppHandle,
    state: State<'_, LookupState>,
    low_ram: bool,
) -> Result<UpdateSummary, String> {
    let dictionaries = updatable_dictionaries(&app, &load_config(&app));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|error| error.to_string())?;
    let mut summary = UpdateSummary::default();

    for dictionary in &dictionaries {
        let progress = |status: String| {
            app.emit("dictionary-update-progress", json!({ "status": status }))
                .ok();
        };
        progress(format!("Checking {}", dictionary.title));

        let remote = match fetch_remote_index(&client, &dictionary.index_url).await {
            Ok(remote) => remote,
            Err(error) => {
                summary
                    .failed
                    .push(format!("{}: {error}", dictionary.title));
                continue;
            }
        };
        if remote.revision == dictionary.revision {
            continue;
        }
        let remote_title = if remote.title.is_empty() {
            dictionary.title.clone()
        } else {
            remote.title.clone()
        };

        progress(format!("Downloading {remote_title}"));
        let download_url = remote.download_url.as_deref().unwrap_or_default();
        let archive = match download_archive(&client, download_url).await {
            Ok(archive) => archive,
            Err(error) => {
                summary
                    .failed
                    .push(format!("{}: {error}", dictionary.title));
                continue;
            }
        };

        progress(format!("Importing {remote_title}"));
        let output = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let imported = hoshidicts::import(&archive, &output, low_ram);
        fs::remove_file(&archive).ok();
        let result = match imported {
            Ok(result) => result,
            Err(error) => {
                summary
                    .failed
                    .push(format!("{}: {error}", dictionary.title));
                fs::remove_dir_all(&output).ok();
                continue;
            }
        };
        let new = result.title.clone();
        let imported_dir = output.join(&new);
        let _engine = state.lock_for_update();
        let mut config = load_config(&app);
        let installed = install_updated_dictionary(&app, &imported_dir, &dictionary.folders, &new);
        fs::remove_dir_all(&output).ok();
        if let Err(error) = installed {
            summary
                .failed
                .push(format!("{}: {error}", dictionary.title));
            continue;
        }

        if new != dictionary.title {
            rename_dictionary_entries(&mut config, &dictionary.folders, &new);
            if let Err(error) = save_config(&app, &config) {
                summary
                    .failed
                    .push(format!("{}: {error}", dictionary.title));
                continue;
            }
            rename_collapsed_dictionary(&app, &dictionary.title, &new);
            crate::anki::update_handlebar(&app, &dictionary.title, &new);
            summary
                .renamed
                .push((dictionary.title.clone(), new.clone()));
        }
        summary.updated.push(new);
    }

    Ok(summary)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DictionaryInfo {
    title: String,
    revision: String,
    file_name: String,
    is_enabled: bool,
    order: i64,
    category: DictionaryCategory,
    is_updatable: bool,
}

#[derive(Serialize, Default)]
pub struct DictionaryLists {
    term: Vec<DictionaryInfo>,
    frequency: Vec<DictionaryInfo>,
    pitch: Vec<DictionaryInfo>,
    kanji: Vec<DictionaryInfo>,
}

#[tauri::command(async)]
pub fn list_dictionaries(app: AppHandle) -> DictionaryLists {
    let config = load_config(&app);
    let list = |kind: DictionaryType| {
        entries_for(&config, kind)
            .iter()
            .map(|entry| {
                let index = read_index(&dictionary_path(&app, kind, &entry.file_name));
                DictionaryInfo {
                    title: if index.title.is_empty() {
                        entry.file_name.clone()
                    } else {
                        index.title.clone()
                    },
                    is_updatable: index.update_urls().is_some(),
                    revision: index.revision,
                    file_name: entry.file_name.clone(),
                    is_enabled: entry.is_enabled,
                    order: entry.order,
                    category: entry.category,
                }
            })
            .collect()
    };
    DictionaryLists {
        term: list(DictionaryType::Term),
        frequency: list(DictionaryType::Frequency),
        pitch: list(DictionaryType::Pitch),
        kanji: list(DictionaryType::Kanji),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HachidoriDictionary {
    id: String,
    title: String,
    revision: String,
    enabled: bool,
    term_count: u64,
    frequency_count: u64,
    pitch_count: u64,
    kanji_count: u64,
}

#[derive(Deserialize)]
pub(crate) struct HachidoriState {
    dictionaries: Vec<HachidoriDictionary>,
}

#[tauri::command(async)]
pub fn list_hachidori_dictionaries(
    app: AppHandle,
    hachidori: State<Hachidori>,
) -> Option<DictionaryLists> {
    let state = hachidori.dictionaries()?;
    let categories = hachidori_categories(&app);

    let list = |count: fn(&HachidoriDictionary) -> u64| {
        state
            .dictionaries
            .iter()
            .filter(|dictionary| count(dictionary) > 0)
            .enumerate()
            .map(|(order, dictionary)| DictionaryInfo {
                title: dictionary.title.clone(),
                revision: dictionary.revision.clone(),
                file_name: dictionary.id.clone(),
                is_enabled: dictionary.enabled,
                order: order as i64,
                category: categories
                    .get(&dictionary.title)
                    .copied()
                    .unwrap_or_default(),
                is_updatable: false,
            })
            .collect()
    };
    Some(DictionaryLists {
        term: list(|dictionary| dictionary.term_count),
        frequency: list(|dictionary| dictionary.frequency_count),
        pitch: list(|dictionary| dictionary.pitch_count),
        kanji: list(|dictionary| dictionary.kanji_count),
    })
}

#[tauri::command]
pub fn reorder_dictionaries(
    app: AppHandle,
    state: State<LookupState>,
    kind: DictionaryType,
    file_names: Vec<String>,
) {
    let mut config = load_config(&app);
    let entries = entries_for_mut(&mut config, kind);
    for (index, name) in file_names.iter().enumerate() {
        if let Some(entry) = entries.iter_mut().find(|entry| &entry.file_name == name) {
            entry.order = index as i64;
        }
    }
    update_orders(&mut config);
    save_config(&app, &config).unwrap();
    invalidate(&state);
}

#[tauri::command]
pub fn set_dictionary_category(
    app: AppHandle,
    file_name: String,
    title: String,
    category: DictionaryCategory,
) -> Result<(), String> {
    if app.state::<Hachidori>().use_hachidori() {
        let mut categories = hachidori_categories(&app);
        if category == DictionaryCategory::None {
            categories.remove(&title);
        } else {
            categories.insert(title, category);
        }
        let root = dictionaries_dir(&app);
        fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        return write_json(&root.join(HACHIDORI_CATEGORIES_FILE), &categories);
    }
    let mut config = load_config(&app);
    if let Some(entry) = config
        .term_dictionaries
        .iter_mut()
        .find(|entry| entry.file_name == file_name)
    {
        entry.category = category;
    }
    save_config(&app, &config)
}

#[tauri::command]
pub fn set_dictionary_enabled(
    app: AppHandle,
    state: State<LookupState>,
    kind: DictionaryType,
    file_name: String,
    enabled: bool,
) {
    let mut config = load_config(&app);
    if let Some(entry) = entries_for_mut(&mut config, kind)
        .iter_mut()
        .find(|entry| entry.file_name == file_name)
    {
        entry.is_enabled = enabled;
    }
    save_config(&app, &config).unwrap();
    invalidate(&state);
}

#[tauri::command]
pub fn delete_dictionary(
    app: AppHandle,
    state: State<LookupState>,
    kind: DictionaryType,
    file_name: String,
) {
    let _engine = state.lock_for_update();
    let mut config = load_config(&app);
    if matches!(kind, DictionaryType::Term)
        && let Some(entry) = entries_for(&config, kind)
            .iter()
            .find(|entry| entry.file_name == file_name)
    {
        remove_collapsed_dictionary(&app, &title_for_entry(&app, kind, entry));
    }
    entries_for_mut(&mut config, kind).retain(|entry| entry.file_name != file_name);
    update_orders(&mut config);
    save_config(&app, &config).unwrap();
    for candidate_kind in DictionaryType::all() {
        if !entries_for(&config, candidate_kind)
            .iter()
            .any(|entry| entry.file_name == file_name)
        {
            let path = dictionary_path(&app, candidate_kind, &file_name);
            fs::remove_dir_all(path).ok();
        }
    }
}

#[cfg(test)]
mod yomitan_tests {
    use super::*;

    #[test]
    fn converts_yomitan_term_entries_and_pitch_pronunciations() {
        let value = json!({
            "headwords": [
                {
                    "headwordIndex": 0,
                    "term": "別の語",
                    "reading": "べつのご",
                    "sources": [],
                    "tags": [],
                    "wordClasses": []
                },
                {
                    "headwordIndex": 1,
                    "term": "食べる",
                    "reading": "たべる",
                    "sources": [{
                        "isPrimary": true,
                        "originalText": "食べました",
                        "transformedText": "食べました"
                    }],
                    "tags": [{"name": "common"}],
                    "wordClasses": ["v1"]
                }
            ],
            "definitions": [{
                "headwordIndices": [1],
                "dictionaryAlias": "Example",
                "tags": [{"name": "v1"}],
                "entries": [{
                    "type": "structured-content",
                    "content": [{"tag": "div", "content": "to eat"}]
                }]
            }],
            "frequencies": [{
                "headwordIndex": 1,
                "dictionaryAlias": "Frequency",
                "frequency": 42,
                "displayValue": "42"
            }],
            "pronunciations": [{
                "dictionaryAlias": "Pitch",
                "pronunciations": [
                    {
                        "type": "pitch-accent",
                        "positions": 2,
                        "nasalPositions": [1],
                        "devoicePositions": [3]
                    },
                    {
                        "type": "phonetic-transcription",
                        "ipa": "tabeɾɯ"
                    }
                ]
            }],
            "inflectionRuleChainCandidates": [{
                "inflectionRules": [{"name": "-た", "description": "Past tense"}]
            }]
        });

        let entry = yomitan_entry(&value).unwrap();
        assert_eq!(entry.expression, "食べる");
        assert_eq!(entry.reading, "たべる");
        assert_eq!(entry.matched, "食べました");
        assert_eq!(entry.glossaries.len(), 1);
        assert_eq!(entry.glossaries[0].dictionary, "Example");
        assert_eq!(entry.glossaries[0].term_tags, "common");
        assert_eq!(entry.frequencies[0].frequencies[0].value, 42);
        assert_eq!(entry.pitches.len(), 1);
        assert_eq!(entry.pitches[0].dictionary, "Pitch");
        assert_eq!(
            entry.pitches[0].pitches[0].position,
            PitchPosition::Downstep(2)
        );
        assert_eq!(entry.pitches[0].pitches[0].nasal, [1]);
        assert_eq!(entry.pitches[0].transcriptions, ["tabeɾɯ"]);
        assert_eq!(entry.deinflection_trace[0].name, "-た");
        assert_eq!(entry.rules, ["v1"]);
    }

    #[test]
    fn only_connects_to_loopback_yomitan_urls() {
        assert_eq!(
            yomitan_base_url("http://127.0.0.1:19633/").unwrap(),
            "http://127.0.0.1:19633"
        );
        assert_eq!(
            yomitan_base_url("http://[::1]:19633").unwrap(),
            "http://[::1]:19633"
        );
        assert!(yomitan_base_url("https://example.com").is_err());
        assert!(yomitan_base_url("http://127.0.0.1:19633/api").is_err());
    }

    #[test]
    #[ignore = "requires a running local Yomitan API"]
    fn queries_a_live_yomitan_api() {
        let server_url = std::env::var("HOSHI_YOMITAN_TEST_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:19633".to_string());
        let response =
            tauri::async_runtime::block_on(lookup_yomitan(&server_url, "食べました", 16, 16))
                .unwrap();
        assert_eq!(response.source, LookupSource::Yomitan);
        assert!(!response.entries.is_empty());
        assert!(
            response
                .entries
                .iter()
                .any(|entry| entry.expression == "食べる")
        );
        assert!(!response.styles.is_empty());

        let kanji_data = tauri::async_runtime::block_on(yomitan_post(
            &server_url,
            "kanjiEntries",
            Some(json!({ "character": "猫" })),
        ))
        .unwrap();
        let kanji = yomitan_kanji_response("猫", &kanji_data).unwrap();
        assert!(kanji.entries.iter().any(|entry| {
            entry.meanings.iter().any(|meaning| meaning == "cat") && entry.kunyomi.contains("ねこ")
        }));

        let sentence = tauri::async_runtime::block_on(sentence_furigana_yomitan(
            &server_url,
            "私が",
            "食べました",
            "。",
            "食べる",
            "たべる",
        ))
        .unwrap();
        assert!(
            sentence
                .html
                .contains("<ruby><rb>私</rb><rt>わたし</rt></ruby>")
        );
        assert!(sentence.html.contains("<b>"));
    }
}
