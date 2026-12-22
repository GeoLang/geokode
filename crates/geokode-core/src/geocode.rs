use crate::address::{
    FeatureKind, GeoResult, MatchType, directional_mask, drop_directionals, normalize_name,
    other_directional_spelling, partial_suffix_keys, postcode_key,
};
use crate::details::{Details, display_name};
use crate::index::{
    ADDRESS_POINTS_FILE, CONTEXT_FILE, Chain, ContextFile, Coverage, DETAILS_FILE, FORMAT_VERSION,
    META_FILE, Meta, NAMES_FILE, POSTINGS_FILE, ROW_BYTES, ROWS_FILE, Row, SETTLEMENT_POINTS_FILE,
    key_importance, posting_offset,
};
use crate::rank::{
    DirectionalFit, LOWEST_SETTLEMENT_IMPORTANCE, QueryFit, area_score, feature_word,
    fits_feature_word, score,
};
use crate::spatial::{KdTree, distance_km, to_degrees};
use fst::{Automaton, IntoStreamer, Streamer};
use memmap2::Mmap;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

const PREFIX_KEYS_SCANNED: usize = 50_000;
const PREFIX_KEYS_KEPT: usize = 64;
const CANDIDATES_PER_PREFIX_KEY: usize = 64;
const FUZZY_KEYS: usize = 64;
const CANDIDATES_PER_FUZZY_KEY: usize = 32;
const FUZZY_MIN_CHARS: usize = 4;
const FUZZY_ONE_EDIT_MAX_CHARS: usize = 5;
const FUZZY_MIN_SCORE: f64 = 0.6;
const IGNORED_QUALIFIER_CONFIDENCE: f64 = 0.6;
const TRAILING_QUALIFIER_MAX_WORDS: usize = 3;
const DUTCH_POSTCODE_DIGITS: usize = 4;
const DUTCH_POSTCODE_LETTERS: usize = 2;
const REVERSE_ADDRESS_MAX_KM: f64 = 1.0;
const REVERSE_SETTLEMENT_MAX_KM: f64 = 25.0;
const REVERSE_CONFIDENCE_PER_KM: f64 = 0.09;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub lon: f64,
    pub lat: f64,
}

#[derive(Debug, Error)]
pub enum OpenError {
    #[error("no geokode index at {0}: meta.json is missing, build one with `geokode build`")]
    Missing(PathBuf),
    #[error(
        "the index at {path} has format version {found}, this geokode reads version {expected}. Rebuild it with `geokode build`"
    )]
    Version {
        path: PathBuf,
        found: u32,
        expected: u32,
    },
    #[error("cannot read the index at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("the index at {path} is damaged: {message}")]
    Damaged { path: PathBuf, message: String },
}

// index files are never written while served
fn map_file(path: &Path) -> io::Result<Mmap> {
    let file = File::open(path)?;
    unsafe { Mmap::map(&file) }
}

pub struct Geocoder {
    rows: Mmap,
    details: Mmap,
    names: fst::Map<Mmap>,
    postings: Mmap,
    areas_by_name: HashMap<String, Vec<u32>>,
    chains: Vec<Chain>,
    area_levels: Vec<u8>,
    labels: Vec<String>,
    addresses: KdTree<Mmap>,
    settlements: KdTree<Mmap>,
    address_coverage: Vec<Coverage>,
}

struct Qualifier {
    readings: Vec<QualifierReading>,
}

struct QualifierReading {
    // None when the qualifier is only a postcode
    areas: Option<Vec<NamedArea>>,
    postcode: Option<String>,
}

struct NamedArea {
    id: u32,
    score: f64,
}

struct QualifierFit {
    // nothing in the record could confirm or contradict a qualifier
    ignored: bool,
    area_score: f64,
}

struct Query {
    key: String,
    qualifiers: Vec<Qualifier>,
    directionals: u8,
    numbered: bool,
    bias: Option<Point>,
    feature_word: Option<usize>,
}

#[derive(Clone, Copy)]
struct Candidate {
    id: u32,
    match_type: MatchType,
    fuzzy_score: f64,
    // false when the query lost its directionals to match a street key
    directionals_in_key: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fallbacks {
    // forward also tries typos and a trailing area without a comma
    Forward,
    Autocomplete,
}

impl QualifierFit {
    fn better_first(&self, other: &Self) -> Ordering {
        self.ignored
            .cmp(&other.ignored)
            .then(other.area_score.total_cmp(&self.area_score))
    }
}

impl Geocoder {
    pub fn open(directory: &Path) -> Result<Self, OpenError> {
        let io_error = |source| OpenError::Io {
            path: directory.to_path_buf(),
            source,
        };
        let damaged = |message: String| OpenError::Damaged {
            path: directory.to_path_buf(),
            message,
        };
        let meta_path = directory.join(META_FILE);
        if !meta_path.exists() {
            return Err(OpenError::Missing(directory.to_path_buf()));
        }
        let meta: Meta = serde_json::from_slice(&std::fs::read(&meta_path).map_err(io_error)?)
            .map_err(|e| damaged(e.to_string()))?;
        if meta.format_version != FORMAT_VERSION {
            return Err(OpenError::Version {
                path: directory.to_path_buf(),
                found: meta.format_version,
                expected: FORMAT_VERSION,
            });
        }
        let map = |name: &str| map_file(&directory.join(name)).map_err(io_error);
        let rows = map(ROWS_FILE)?;
        if rows.len() as u64 != meta.records * ROW_BYTES as u64 {
            return Err(damaged(format!(
                "{ROWS_FILE} holds {} bytes, meta.json promises {} records",
                rows.len(),
                meta.records
            )));
        }
        let names = fst::Map::new(map(NAMES_FILE)?).map_err(|e| damaged(e.to_string()))?;
        let context: ContextFile =
            serde_json::from_slice(&std::fs::read(directory.join(CONTEXT_FILE)).map_err(io_error)?)
                .map_err(|e| damaged(e.to_string()))?;
        let mut areas_by_name: HashMap<String, Vec<u32>> = HashMap::new();
        for (id, names) in context.area_names.into_iter().enumerate() {
            for name in names {
                areas_by_name.entry(name).or_default().push(id as u32);
            }
        }
        Ok(Geocoder {
            rows,
            details: map(DETAILS_FILE)?,
            names,
            postings: map(POSTINGS_FILE)?,
            areas_by_name,
            chains: context.chains,
            area_levels: context.area_levels,
            labels: context.labels,
            addresses: KdTree::new(map(ADDRESS_POINTS_FILE)?),
            settlements: KdTree::new(map(SETTLEMENT_POINTS_FILE)?),
            address_coverage: meta.address_coverage,
        })
    }

    pub fn len(&self) -> usize {
        self.rows.len() / ROW_BYTES
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn record(&self, id: u32) -> Option<GeoResult> {
        (id < self.len() as u32).then(|| self.result(&self.row(id), 1.0, MatchType::Exact))
    }

    pub fn address_coverage(&self) -> &[Coverage] {
        &self.address_coverage
    }

    fn row(&self, id: u32) -> Row {
        let start = id as usize * ROW_BYTES;
        Row::decode(&self.rows[start..start + ROW_BYTES])
    }

    fn details(&self, row: &Row) -> Details {
        let start = row.detail_offset as usize;
        let bytes = &self.details[start..start + row.detail_len as usize];
        Details::decode(bytes, &self.labels).expect("details were written by IndexWriter")
    }

    fn posting(&self, value: u64) -> impl Iterator<Item = u32> + '_ {
        let start = posting_offset(value) as usize;
        let word = |at: usize| {
            let bytes = &self.postings[at..at + 4];
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        };
        let count = word(start) as usize;
        (0..count).map(move |i| word(start + 4 + i * 4))
    }

    pub fn forward(&self, query: &str, limit: usize, bias: Option<Point>) -> Vec<GeoResult> {
        self.search(query, limit, bias, Fallbacks::Forward)
    }

    pub fn autocomplete(&self, query: &str, limit: usize, bias: Option<Point>) -> Vec<GeoResult> {
        self.search(query, limit, bias, Fallbacks::Autocomplete)
    }

    fn search(
        &self,
        text: &str,
        limit: usize,
        bias: Option<Point>,
        fallbacks: Fallbacks,
    ) -> Vec<GeoResult> {
        let mut parts = text.split(',').map(str::trim).filter(|p| !p.is_empty());
        let head = parts.next().unwrap_or_default();
        let qualifiers: Vec<Qualifier> = parts.map(|part| self.qualifier(part)).collect();
        let mut query = Query {
            key: normalize_name(head),
            qualifiers,
            directionals: directional_mask(head),
            numbered: head.starts_with(|c: char| c.is_ascii_digit()),
            bias,
            feature_word: None,
        };
        if query.key.is_empty() {
            return Vec::new();
        }
        let mut candidates = self.key_candidates(&query.key, &query.qualifiers);
        let exact = candidates.iter().any(|c| c.match_type == MatchType::Exact);
        // "mount kilimanjaro" also finds the massif tagged plain "Kilimanjaro"
        if !exact
            && let Some((word, rest)) = query.key.split_once(' ')
            && let Some(word) = feature_word(word)
        {
            query.feature_word = Some(word);
            candidates.extend(
                self.key_candidates(rest, &query.qualifiers)
                    .into_iter()
                    .filter(|c| fits_feature_word(word, self.row(c.id).feature)),
            );
        }
        if fallbacks == Fallbacks::Forward && !exact {
            candidates.extend(self.fuzzy_candidates(&query.key, true, &query.qualifiers));
            if let Some(street_key) = street_key(&query.key) {
                candidates.extend(self.fuzzy_candidates(&street_key, false, &query.qualifiers));
            }
        }
        let results = self.rank(&query, candidates, limit);
        if !results.is_empty() || fallbacks == Fallbacks::Autocomplete {
            return results;
        }
        if query.qualifiers.is_empty()
            && let Some(results) = self.search_with_trailing_qualifier(&query, limit)
        {
            return results;
        }
        // a house number on another street is a wrong address
        if query.numbered {
            return results;
        }
        let candidates = self.missing_word_candidates(&query.key, &query.qualifiers);
        self.rank(&query, candidates, limit)
    }

    fn qualifier(&self, text: &str) -> Qualifier {
        let (postcode, area): (Vec<&str>, Vec<&str>) = text
            .split_whitespace()
            .partition(|word| word.contains(|c: char| c.is_ascii_digit()));
        let areas = self.areas_named(&normalize_name(text));
        let mut readings = Vec::new();
        if postcode.is_empty() || !areas.is_empty() {
            readings.push(QualifierReading {
                areas: Some(areas),
                postcode: None,
            });
        }
        let mut read_postcode = |postcode: &[&str], area: &[&str]| {
            readings.push(QualifierReading {
                areas: (!area.is_empty())
                    .then(|| self.areas_named(&normalize_name(&area.join(" ")))),
                postcode: Some(postcode_key(&postcode.join(" "))),
            });
        };
        if !postcode.is_empty() {
            read_postcode(&postcode, &area);
        }
        // dutch postcodes end in two letters: "1012 AB Amsterdam"
        if let ([digits], [letters, city @ ..]) = (postcode.as_slice(), area.as_slice())
            && text.starts_with(*digits)
            && digits.len() == DUTCH_POSTCODE_DIGITS
            && letters.len() == DUTCH_POSTCODE_LETTERS
        {
            read_postcode(&[*digits, *letters], city);
        }
        Qualifier { readings }
    }

    fn areas_named(&self, key: &str) -> Vec<NamedArea> {
        std::iter::once(key.to_string())
            .chain(other_directional_spelling(key))
            .filter_map(|name| Some((self.areas_by_name.get(&name)?, name)))
            .flat_map(|(areas, name)| {
                let settlements = self.settlements_named(&name);
                areas.iter().map(move |&id| {
                    let level = self.area_levels.get(id as usize).copied().unwrap_or(0);
                    // postings list the most important record first
                    let importance = settlements
                        .iter()
                        .find(|row| self.chains[row.chain as usize].areas.contains(&id))
                        .map(|row| row.importance);
                    NamedArea {
                        id,
                        score: area_score(level, importance),
                    }
                })
            })
            .collect()
    }

    fn settlements_named(&self, key: &str) -> Vec<Row> {
        let Some(value) = self.names.get(key) else {
            return Vec::new();
        };
        self.posting(value)
            .map(|id| self.row(id))
            .take_while(|row| row.importance >= LOWEST_SETTLEMENT_IMPORTANCE)
            .filter(|row| matches!(row.kind, FeatureKind::Place | FeatureKind::Boundary))
            .collect()
    }

    // retries "springfield illinois" as "springfield, illinois"
    fn search_with_trailing_qualifier(
        &self,
        query: &Query,
        limit: usize,
    ) -> Option<Vec<GeoResult>> {
        let words: Vec<&str> = query.key.split(' ').collect();
        let most_tail_words = TRAILING_QUALIFIER_MAX_WORDS.min(words.len().saturating_sub(1));
        // "huntington west virginia" also ends in the area "virginia"
        for tail_words in (1..=most_tail_words).rev() {
            let (head, tail) = words.split_at(words.len() - tail_words);
            let areas = self.areas_named(&tail.join(" "));
            if areas.is_empty() {
                continue;
            }
            let key = head.join(" ");
            let retry = Query {
                directionals: directional_mask(&key),
                key,
                qualifiers: vec![Qualifier {
                    readings: vec![QualifierReading {
                        areas: Some(areas),
                        postcode: None,
                    }],
                }],
                numbered: query.numbered,
                bias: query.bias,
                feature_word: None,
            };
            let candidates = self.key_candidates(&retry.key, &retry.qualifiers);
            let results = self.rank(&retry, candidates, limit);
            if !results.is_empty() {
                return Some(results);
            }
        }
        None
    }

    fn key_candidates(&self, key: &str, qualifiers: &[Qualifier]) -> Vec<Candidate> {
        let mut candidates = self.name_candidates(key, true, qualifiers);
        if let Some(other) = other_directional_spelling(key) {
            candidates.extend(self.name_candidates(&other, true, qualifiers));
        }
        if let Some(street_key) = street_key(key) {
            candidates.extend(self.name_candidates(&street_key, false, qualifiers));
        }
        candidates
    }

    fn best_fitting(&self, value: u64, qualifiers: &[Qualifier], limit: usize) -> Vec<u32> {
        if qualifiers.is_empty() {
            return self.posting(value).take(limit).collect();
        }
        let mut fitting: Vec<(QualifierFit, u32)> = self
            .posting(value)
            .filter_map(|id| {
                let row = self.row(id);
                let chain = self.chains.get(row.chain as usize)?;
                Some((self.qualifier_fit(&row, chain, qualifiers)?, id))
            })
            .collect();
        fitting.sort_by(|(a, _), (b, _)| a.better_first(b));
        fitting.truncate(limit);
        fitting.into_iter().map(|(_, id)| id).collect()
    }

    fn name_candidates(
        &self,
        key: &str,
        directionals_in_key: bool,
        qualifiers: &[Qualifier],
    ) -> Vec<Candidate> {
        let partial_keys = partial_suffix_keys(key);
        let mut candidates = Vec::new();
        let candidate = |id, match_type| Candidate {
            id,
            match_type,
            fuzzy_score: 1.0,
            directionals_in_key,
        };
        if let Some(value) = self.names.get(key) {
            candidates.extend(
                self.posting(value)
                    .map(|id| candidate(id, MatchType::Exact)),
            );
        }
        let mut best_keys = BinaryHeap::new();
        for prefix in std::iter::once(key).chain(partial_keys.iter().map(String::as_str)) {
            let mut stream = self
                .names
                .search(fst::automaton::Str::new(prefix).starts_with())
                .into_stream();
            let mut scanned = 0;
            while let Some((found, value)) = stream.next() {
                scanned += 1;
                if scanned > PREFIX_KEYS_SCANNED {
                    break;
                }
                if found == key.as_bytes() {
                    continue;
                }
                best_keys.push(Reverse((key_importance(value), value)));
                if best_keys.len() > PREFIX_KEYS_KEPT {
                    best_keys.pop();
                }
            }
        }
        for Reverse((_, value)) in best_keys {
            candidates.extend(
                self.best_fitting(value, qualifiers, CANDIDATES_PER_PREFIX_KEY)
                    .into_iter()
                    .map(|id| candidate(id, MatchType::Prefix)),
            );
        }
        candidates
    }

    fn fuzzy_candidates(
        &self,
        key: &str,
        directionals_in_key: bool,
        qualifiers: &[Qualifier],
    ) -> Vec<Candidate> {
        let chars = key.chars().count();
        if chars < FUZZY_MIN_CHARS {
            return Vec::new();
        }
        let distance = if chars <= FUZZY_ONE_EDIT_MAX_CHARS {
            1
        } else {
            2
        };
        let Ok(automaton) = fst::automaton::Levenshtein::new(key, distance) else {
            return Vec::new();
        };
        let directionals = directional_mask(key);
        let mut matches = Vec::new();
        let mut stream = self.names.search(automaton).into_stream();
        while let Some((found, value)) = stream.next() {
            let found = String::from_utf8_lossy(found);
            // "north" and "south" are two edits apart
            if directionals != 0 && directional_mask(&found) & directionals == 0 {
                continue;
            }
            let longest = chars.max(found.chars().count()) as f64;
            let similarity = 1.0 - levenshtein(key, &found) as f64 / longest;
            if similarity >= FUZZY_MIN_SCORE {
                matches.push((similarity, value));
            }
        }
        self.similar_key_candidates(matches, directionals_in_key, qualifiers)
    }

    // "toronto pearson airport" finds "toronto pearson international airport"
    fn missing_word_candidates(&self, key: &str, qualifiers: &[Qualifier]) -> Vec<Candidate> {
        let words: Vec<&str> = key.split(' ').collect();
        let mut matches = Vec::new();
        for words_before_gap in 1..words.len() {
            let (before, after) = words.split_at(words_before_gap);
            let before = format!("{} ", before.join(" "));
            let after = format!(" {}", after.join(" "));
            let mut stream = self
                .names
                .search(fst::automaton::Str::new(&before).starts_with())
                .into_stream();
            let mut scanned = 0;
            while let Some((found, value)) = stream.next() {
                scanned += 1;
                if scanned > PREFIX_KEYS_SCANNED {
                    break;
                }
                let Some(missing) = found[before.len()..].strip_suffix(after.as_bytes()) else {
                    continue;
                };
                let missing_words = missing.split(|byte| *byte == b' ').count();
                let similarity = words.len() as f64 / (words.len() + missing_words) as f64;
                if similarity >= FUZZY_MIN_SCORE {
                    matches.push((similarity, value));
                }
            }
        }
        matches.sort_by_key(|(_, value)| Reverse(key_importance(*value)));
        self.similar_key_candidates(matches, true, qualifiers)
    }

    fn similar_key_candidates(
        &self,
        mut matches: Vec<(f64, u64)>,
        directionals_in_key: bool,
        qualifiers: &[Qualifier],
    ) -> Vec<Candidate> {
        matches.sort_by(|a, b| b.0.total_cmp(&a.0));
        matches.truncate(FUZZY_KEYS);
        matches
            .into_iter()
            .flat_map(|(similarity, value)| {
                self.best_fitting(value, qualifiers, CANDIDATES_PER_FUZZY_KEY)
                    .into_iter()
                    .map(move |id| Candidate {
                        id,
                        match_type: MatchType::Fuzzy,
                        fuzzy_score: similarity,
                        directionals_in_key,
                    })
            })
            .collect()
    }

    // None drops the candidate
    fn qualifier_fit(
        &self,
        row: &Row,
        chain: &Chain,
        qualifiers: &[Qualifier],
    ) -> Option<QualifierFit> {
        let mut fit = QualifierFit {
            ignored: false,
            area_score: 0.0,
        };
        for qualifier in qualifiers {
            let best = qualifier
                .readings
                .iter()
                .filter_map(|reading| self.reading_fit(row, chain, reading))
                .min_by(QualifierFit::better_first)?;
            fit.ignored |= best.ignored;
            fit.area_score += best.area_score;
        }
        Some(fit)
    }

    fn reading_fit(
        &self,
        row: &Row,
        chain: &Chain,
        reading: &QualifierReading,
    ) -> Option<QualifierFit> {
        let mut fit = QualifierFit {
            ignored: false,
            area_score: 0.0,
        };
        if let Some(areas) = &reading.areas {
            let matched = areas
                .iter()
                .filter(|area| chain.areas.contains(&area.id))
                .map(|area| area.score)
                .max_by(f64::total_cmp);
            match matched {
                Some(score) => fit.area_score = score,
                None if chain.anchored => return None,
                None => fit.ignored = true,
            }
        }
        if let Some(asked) = &reading.postcode {
            let tagged = self.details(row).address.postcode.unwrap_or_default();
            let known = postcode_key(&tagged);
            if known.is_empty() {
                fit.ignored = true;
            } else if !known.starts_with(asked.as_str()) && !asked.starts_with(known.as_str()) {
                return None;
            }
        }
        Some(fit)
    }

    fn rank(&self, query: &Query, candidates: Vec<Candidate>, limit: usize) -> Vec<GeoResult> {
        let mut best: HashMap<u32, Candidate> = HashMap::new();
        for candidate in candidates {
            best.entry(candidate.id)
                .and_modify(|seen| {
                    let order =
                        |c: &Candidate| (!c.directionals_in_key, c.match_type, -c.fuzzy_score);
                    if order(&candidate) < order(seen) {
                        *seen = candidate;
                    }
                })
                .or_insert(candidate);
        }
        let mut scored: Vec<(f64, Candidate, Row, bool)> = best
            .into_values()
            .filter_map(|candidate| {
                let row = self.row(candidate.id);
                let chain = self.chains.get(row.chain as usize)?;
                let qualifier = self.qualifier_fit(&row, chain, &query.qualifiers)?;
                let fit = QueryFit {
                    match_type: candidate.match_type,
                    numbered_query: query.numbered,
                    directional: directional_fit(query, &candidate, &row),
                    distance_km: query.bias.map(|bias| {
                        distance_km(bias.lon, bias.lat, to_degrees(row.lon), to_degrees(row.lat))
                    }),
                    ignored_qualifier: qualifier.ignored,
                    area_score: qualifier.area_score,
                    feature_word: query.feature_word,
                };
                let value = score(row.importance, row.kind, row.feature, &fit);
                Some((value, candidate, row, qualifier.ignored))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
        scored.truncate(limit);
        scored
            .into_iter()
            .map(|(_, candidate, row, ignored_qualifier)| {
                let mut confidence = candidate.fuzzy_score;
                if ignored_qualifier {
                    confidence = confidence.min(IGNORED_QUALIFIER_CONFIDENCE);
                }
                self.result(&row, confidence, candidate.match_type)
            })
            .collect()
    }

    fn result(&self, row: &Row, confidence: f64, match_type: MatchType) -> GeoResult {
        let details = self.details(row);
        GeoResult {
            display_name: display_name(details.lead(), &details.address),
            name: details.name,
            address: details.address,
            country_code: details.country_code,
            lat: to_degrees(row.lat),
            lon: to_degrees(row.lon),
            bbox: row.bbox_degrees(),
            kind: row.kind,
            osm_type: details.osm.map(|(osm_type, _)| osm_type),
            osm_id: details.osm.map(|(_, id)| id),
            osm_key: details.osm_key,
            osm_value: details.osm_value,
            admin_level: details.admin_level,
            population: details.population,
            confidence,
            match_type,
        }
    }

    pub fn reverse(&self, lon: f64, lat: f64, limit: usize) -> Vec<GeoResult> {
        let covered = self.address_coverage.iter().any(|c| c.contains(lon, lat));
        let mut neighbours = if covered {
            self.addresses
                .nearest(lon, lat, limit, REVERSE_ADDRESS_MAX_KM)
        } else {
            Vec::new()
        };
        if neighbours.is_empty() {
            neighbours = self
                .settlements
                .nearest(lon, lat, limit, REVERSE_SETTLEMENT_MAX_KM);
        }
        neighbours
            .into_iter()
            .map(|neighbour| {
                let confidence =
                    (1.0 - neighbour.distance_km * REVERSE_CONFIDENCE_PER_KM).clamp(0.0, 1.0);
                self.result(&self.row(neighbour.id), confidence, MatchType::Exact)
            })
            .collect()
    }
}

fn street_key(key: &str) -> Option<String> {
    let street_key = drop_directionals(key);
    (!street_key.is_empty() && street_key != key).then_some(street_key)
}

fn directional_fit(query: &Query, candidate: &Candidate, row: &Row) -> Option<DirectionalFit> {
    if query.directionals == 0 {
        let found_by_street =
            row.kind == FeatureKind::Street || (row.kind == FeatureKind::Address && query.numbered);
        return (found_by_street && row.directionals != 0).then_some(DirectionalFit::Unasked);
    }
    Some(
        if candidate.directionals_in_key || row.directionals & query.directionals != 0 {
            DirectionalFit::Same
        } else if row.directionals == 0 {
            DirectionalFit::Absent
        } else {
            DirectionalFit::Different
        },
    )
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, a_char) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, b_char) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(a_char != b_char);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}
