use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use base64::Engine as _;
use hoshidicts::{Deinflector, LookupFrequencyOrder, LookupOptions, OwnedLookup, Query};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::http::{Request, Response, header::CONTENT_TYPE};
use tauri::{AppHandle, Emitter, Manager, State};
use yomitan_api::{Pronunciation, TermDictionaryEntry, TermHeadword};

use crate::hachidori::Hachidori;
use crate::library::{read_json, write_json};
use crate::yomitan::{self, Yomitan};

const DICTIONARIES_DIR: &str = "Dictionaries";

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

fn source_file(app: &AppHandle, name: &str) -> PathBuf {
    let source = if app.state::<Yomitan>().enabled() {
        "-yomitan"
    } else if app.state::<Hachidori>().use_hachidori() {
        "-hachidori"
    } else {
        ""
    };
    dictionaries_dir(app).join(format!("{name}{source}.json"))
}

#[tauri::command]
pub fn load_collapsed_dictionaries(app: AppHandle) -> Vec<String> {
    read_json::<Vec<String>>(&source_file(&app, "collapsed")).unwrap_or_default()
}

#[tauri::command]
pub fn save_collapsed_dictionaries(app: AppHandle, titles: Vec<String>) {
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
    write_json(&source_file(&app, "collapsed"), &collapsed).ok();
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

#[derive(Serialize, PartialEq)]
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
    }
}

fn yomitan_dictionary(alias: &str, dictionary: &str) -> String {
    if alias.is_empty() { dictionary } else { alias }.to_string()
}

fn yomitan_tags(tags: &[yomitan_api::Tag]) -> String {
    let names: Vec<&str> = tags.iter().map(|tag| tag.name.as_str()).collect();
    names.join(" ")
}

fn yomitan_pitches(group: &yomitan_api::TermPronunciationGroup) -> PitchGroup {
    let mut pitches = Vec::new();
    let mut transcriptions = Vec::new();
    for pronunciation in &group.pronunciations {
        match pronunciation {
            Pronunciation::PitchAccent {
                positions,
                nasal_positions,
                devoice_positions,
                ..
            } => {
                let (pattern, position) = match positions {
                    yomitan_api::PitchPosition::Pattern(pattern) => (pattern.as_str(), 0),
                    yomitan_api::PitchPosition::Downstep(position) => ("", *position),
                };
                pitches.push((
                    pattern,
                    position,
                    nasal_positions.as_slice(),
                    devoice_positions.as_slice(),
                ));
            }
            Pronunciation::PhoneticTranscription { ipa, .. } => transcriptions.push(ipa.as_str()),
            _ => {}
        }
    }
    let dictionary = yomitan_dictionary(&group.dictionary_alias, &group.dictionary);
    pitch_group(&dictionary, pitches, transcriptions)
}

// Yomitan can merge related words into one entry, Hoshi shows each word that matches the text on its own.
fn yomitan_entries(entry: TermDictionaryEntry) -> Vec<Entry> {
    let deinflection_trace = || {
        let candidate = entry.inflection_rule_chain_candidates.first();
        candidate
            .iter()
            .flat_map(|candidate| &candidate.inflection_rules)
            .map(|rule| Trace {
                name: rule.name.clone(),
                description: rule.description.clone(),
            })
            .collect()
    };
    let to_entry = |(index, headword): (usize, &TermHeadword)| {
        let index = index as u64;
        let source = headword.sources.iter().find(|source| source.is_primary)?;
        let term_tags = yomitan_tags(&headword.tags);

        let mut frequencies: Vec<FreqGroup> = Vec::new();
        for frequency in &entry.frequencies {
            if frequency.headword_index != index {
                continue;
            }
            let dictionary = yomitan_dictionary(&frequency.dictionary_alias, &frequency.dictionary);
            let freq = Freq {
                value: frequency.frequency.unwrap_or_default() as i32,
                display_value: frequency.display_value.clone().unwrap_or_default(),
            };
            match frequencies
                .iter_mut()
                .find(|group| group.dictionary == dictionary)
            {
                Some(group) => group.frequencies.push(freq),
                None => frequencies.push(FreqGroup {
                    dictionary,
                    frequencies: vec![freq],
                }),
            }
        }

        Some(Entry {
            expression: headword.term.clone(),
            reading: headword.reading.clone(),
            matched: source.original_text.clone(),
            deinflection_trace: deinflection_trace(),
            glossaries: entry
                .definitions
                .iter()
                .filter(|definition| definition.headword_indices.contains(&index))
                .map(|definition| Glossary {
                    dictionary: yomitan_dictionary(
                        &definition.dictionary_alias,
                        &definition.dictionary,
                    ),
                    content: definition.entries.as_str().to_string(),
                    definition_tags: yomitan_tags(&definition.tags),
                    term_tags: term_tags.clone(),
                })
                .collect(),
            frequencies,
            pitches: entry
                .pronunciations
                .iter()
                .filter(|group| group.headword_index == index)
                .map(yomitan_pitches)
                .collect(),
            rules: headword.word_classes.clone(),
        })
    };
    entry
        .headwords
        .iter()
        .enumerate()
        .filter_map(to_entry)
        .collect()
}

async fn lookup_yomitan(
    yomitan: &Yomitan,
    text: &str,
    max_results: i32,
    scan_length: usize,
) -> Result<LookupResponse, String> {
    let client = yomitan.client()?;
    let text: String = text.chars().take(scan_length).collect();
    let (response, dictionaries) =
        tokio::join!(client.term_entries(&text), yomitan.dictionaries(&client));
    Ok(LookupResponse {
        entries: response
            .map_err(yomitan::error_message)?
            .dictionary_entries
            .into_iter()
            .flat_map(yomitan_entries)
            .take(max_results.max(0) as usize)
            .collect(),
        styles: dictionaries
            .iter()
            .map(|info| {
                (
                    yomitan::dictionary_name(info).to_string(),
                    info.styles.clone(),
                )
            })
            .collect(),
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
    yomitan: State<'_, Yomitan>,
    text: String,
    max_results: i32,
    scan_length: usize,
    frequency_sort_order: FrequencySortOrder,
    frequency_sort_dictionary: String,
) -> Result<LookupResponse, String> {
    if yomitan.enabled() {
        return lookup_yomitan(&yomitan, &text, max_results, scan_length).await;
    }
    let hachidori: State<Hachidori> = app.state();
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
            return LookupResponse { entries, styles };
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
        LookupResponse { entries, styles }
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

#[tauri::command]
pub async fn lookup_kanji(
    app: AppHandle,
    state: State<'_, LookupState>,
    hachidori: State<'_, Hachidori>,
    yomitan: State<'_, Yomitan>,
    character: String,
) -> Result<Option<KanjiResponse>, String> {
    if yomitan.enabled() {
        let entries: Vec<KanjiEntry> = yomitan
            .client()?
            .kanji_entries(&character)
            .await
            .map_err(yomitan::error_message)?
            .into_iter()
            .map(|entry| KanjiEntry {
                dict_name: yomitan_dictionary(&entry.dictionary_alias, &entry.dictionary),
                onyomi: entry.onyomi.join(" "),
                kunyomi: entry.kunyomi.join(" "),
                meanings: entry.definitions,
            })
            .collect();
        return Ok((!entries.is_empty()).then_some(KanjiResponse { character, entries }));
    }
    if hachidori.use_hachidori() {
        let request =
            json!({ "target": "hoshidicts-offscreen", "type": "hd_kanji", "character": character });
        return Ok(hachidori
            .fetch::<Option<KanjiResponse>>(request, "kanji")
            .flatten()
            .filter(|kanji| !kanji.entries.is_empty()));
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

fn source_categories(app: &AppHandle) -> HashMap<String, DictionaryCategory> {
    read_json(&source_file(app, "categories")).unwrap_or_default()
}

pub(crate) fn term_dict_categories(app: &AppHandle) -> Vec<(String, DictionaryCategory)> {
    let yomitan = app.state::<Yomitan>();
    if yomitan.enabled() {
        let categories = source_categories(app);
        return yomitan
            .term_dictionaries()
            .into_iter()
            .map(|title| {
                let category = categories.get(&title).copied().unwrap_or_default();
                (title, category)
            })
            .collect();
    }
    let hachidori = app.state::<Hachidori>();
    if hachidori.use_hachidori() {
        let categories = source_categories(app);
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

pub(crate) async fn media_file(app: &AppHandle, dictionary: &str, path: &str) -> Vec<u8> {
    let yomitan: State<Yomitan> = app.state();
    if yomitan.enabled() {
        return yomitan.media(dictionary, path).await.unwrap_or_default();
    }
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

pub async fn image_protocol(app: &AppHandle, request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let query = request.uri().query().unwrap_or("");
    let param = |key: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .and_then(|value| urlencoding::decode(value).ok())
            .map(|value| value.into_owned())
            .unwrap_or_default()
    };
    let path = param("path");
    let bytes = media_file(app, &param("dictionary"), &path).await;
    if bytes.is_empty() {
        return Response::builder().status(404).body(Vec::new()).unwrap();
    }
    Response::builder()
        .header(CONTENT_TYPE, media_mime(&path))
        .header("Access-Control-Allow-Origin", "*")
        .body(bytes)
        .unwrap()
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
    let path = dictionaries_dir(app).join("collapsed.json");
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
    let path = dictionaries_dir(app).join("collapsed.json");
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
    let categories = source_categories(&app);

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
pub async fn list_yomitan_dictionaries(
    app: AppHandle,
    yomitan: State<'_, Yomitan>,
) -> Result<DictionaryLists, String> {
    let dictionaries = yomitan
        .fetch_dictionaries(&yomitan.client()?)
        .await
        .map_err(yomitan::error_message)?;
    let categories = source_categories(&app);

    let list = |has_entries: fn(&yomitan_api::DictionaryCounts) -> bool| {
        dictionaries
            .iter()
            .filter(|info| has_entries(&info.counts))
            .enumerate()
            .map(|(order, info)| {
                let title = yomitan::dictionary_name(info).to_string();
                DictionaryInfo {
                    revision: info.revision.clone(),
                    file_name: info.title.clone(),
                    is_enabled: info.options.as_ref().is_some_and(|options| options.enabled),
                    order: order as i64,
                    category: categories.get(&title).copied().unwrap_or_default(),
                    is_updatable: false,
                    title,
                }
            })
            .collect()
    };
    Ok(DictionaryLists {
        term: list(|counts| counts.terms.total > 0),
        frequency: list(|counts| counts.term_meta.freq > 0),
        pitch: list(|counts| counts.term_meta.total > counts.term_meta.freq),
        kanji: list(|counts| counts.kanji.total > 0),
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
    if app.state::<Hachidori>().use_hachidori() || app.state::<Yomitan>().enabled() {
        let mut categories = source_categories(&app);
        if category == DictionaryCategory::None {
            categories.remove(&title);
        } else {
            categories.insert(title, category);
        }
        let root = dictionaries_dir(&app);
        fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        return write_json(&source_file(&app, "categories"), &categories);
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
mod tests {
    use super::*;

    #[test]
    fn converts_the_matching_yomitan_headwords() {
        let entries = yomitan_entries(
            serde_json::from_value(json!({
                "headwords": [
                    { "term": "喰べる", "sources": [{ "isPrimary": false, "originalText": "x" }] },
                    { "term": "食べる", "reading": "たべる", "wordClasses": ["v1"],
                      "sources": [{ "isPrimary": true, "originalText": "食べられた" }] }
                ],
                "definitions": [
                    { "headwordIndices": [0], "dictionary": "Other" },
                    { "headwordIndices": [0, 1], "dictionary": "Title", "dictionaryAlias": "Alias", "entries": ["to eat"] }
                ],
                "frequencies": [
                    { "headwordIndex": 0, "dictionary": "F", "frequency": 1 },
                    { "headwordIndex": 1, "dictionary": "F", "frequency": 2 },
                    { "headwordIndex": 1, "dictionary": "F", "frequency": 3, "displayValue": "3㋕" }
                ],
                "pronunciations": [{ "headwordIndex": 1, "dictionary": "P", "pronunciations": [
                    { "type": "pitch-accent", "positions": 2 },
                    { "type": "pitch-accent", "positions": "LHL" },
                    { "type": "phonetic-transcription", "ipa": "ta" }
                ] }],
                "inflectionRuleChainCandidates": [{ "inflectionRules": [{ "name": "passive" }, { "name": "-た" }] }]
            }))
            .unwrap(),
        );
        assert_eq!(
            serde_json::to_value(entries).unwrap(),
            json!([{
                "expression": "食べる", "reading": "たべる", "matched": "食べられた", "rules": ["v1"],
                "deinflectionTrace": [{ "name": "passive", "description": "" }, { "name": "-た", "description": "" }],
                "glossaries": [{ "dictionary": "Alias", "content": "[\"to eat\"]", "definitionTags": "", "termTags": "" }],
                "frequencies": [{ "dictionary": "F", "frequencies": [
                    { "value": 2, "displayValue": "" }, { "value": 3, "displayValue": "3㋕" }
                ] }],
                "pitches": [{ "dictionary": "P", "transcriptions": ["ta"], "pitches": [
                    { "position": 2, "nasal": [], "devoice": [] }, { "position": "LHL", "nasal": [], "devoice": [] }
                ] }]
            }])
        );
    }
}
