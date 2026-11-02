//! Revision-bound navigation over an in-memory text index. Files are read only
//! when their metadata changes; subsequent pages reuse the same bounded result.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SEARCH_HITS: usize = 100_000;
const MAX_SEARCHES: usize = 4;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPageInput {
    pub query: String,
    #[serde(default = "text_mode")]
    pub search_mode: String,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default = "page_limit")]
    pub limit: usize,
    #[serde(default = "case_sensitive")]
    pub case_sensitive: bool,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub offset: usize,
}
fn text_mode() -> String {
    "text".into()
}
fn page_limit() -> usize {
    12
}
fn case_sensitive() -> bool {
    true
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchPageMatch {
    #[serde(flatten)]
    pub location: GraphLocateMatch,
    pub content_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub cursor_after: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct SearchPage {
    pub query: String,
    pub revision: String,
    pub matches: Vec<SearchPageMatch>,
    pub total: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    revision: String,
    key: String,
    offset: usize,
}

struct TextFile {
    stamp: String,
    text: String,
    hash: String,
}
pub(super) struct NavigationIndex {
    files: BTreeMap<String, TextFile>,
    instance: String,
    generation: u64,
    searches: VecDeque<(String, Vec<GraphLocateMatch>, bool)>,
}
impl Default for NavigationIndex {
    fn default() -> Self {
        Self {
            files: BTreeMap::new(),
            instance: format!(
                "{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
            generation: 0,
            searches: VecDeque::new(),
        }
    }
}
fn stamp(metadata: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!(
            "{}:{:?}:{:?}",
            metadata.len(),
            metadata.modified(),
            metadata.created()
        )
    }
}
fn text_column(text: &str, byte_offset: usize, sensitive: bool) -> usize {
    let mut bytes = 0;
    let mut column = 1;
    for ch in text.chars() {
        let width = if sensitive {
            ch.len_utf8()
        } else {
            ch.to_lowercase().map(char::len_utf8).sum()
        };
        if bytes + width > byte_offset {
            break;
        }
        bytes += width;
        column += 1;
    }
    column
}
fn cursor(revision: &str, key: &str, offset: usize) -> String {
    hex::encode(
        serde_json::to_vec(&Cursor {
            revision: revision.into(),
            key: key.into(),
            offset,
        })
        .expect("cursor serialization"),
    )
}
fn prefix(value: Option<&str>) -> Result<String> {
    let raw = value.unwrap_or("");
    if Path::new(raw).is_absolute() || raw.contains('\0') || raw.contains(':') {
        return Err(anyhow!("prefix must be project-relative"));
    }
    let clean = raw.replace('\\', "/").trim_matches('/').to_string();
    if clean.split('/').any(|part| part == ".." || part == ".") {
        return Err(anyhow!("invalid project prefix"));
    }
    Ok(clean)
}
fn in_prefix(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}
fn walk_entry(entry: &ignore::DirEntry) -> bool {
    !entry.file_type().is_some_and(|kind| kind.is_dir())
        || !matches!(
            entry.file_name().to_str(),
            Some(
                ".git"
                    | "node_modules"
                    | "dist"
                    | "target"
                    | "vendor"
                    | "build"
                    | "coverage"
                    | ".next"
                    | ".turbo"
                    | ".cuppet"
                    | ".claude"
                    | ".aws"
                    | ".ssh"
                    | ".gnupg"
                    | ".azure"
            )
        )
}
impl CodeGraph {
    /// Reconcile external editor/Git changes before returning a revision. This
    /// scans metadata, not source contents, and has no 5,000-file ceiling.
    pub fn sync_navigation(&mut self) -> Result<Vec<(String, String)>> {
        self.gitignores = load_gitignores(&self.root);
        let mut seen = BTreeSet::new();
        let mut changed = Vec::new();
        for entry in WalkBuilder::new(&self.root)
            .hidden(false)
            .follow_links(false)
            .filter_entry(walk_entry)
            .build()
        {
            let entry = entry?;
            if !entry.file_type().is_some_and(|kind| kind.is_file()) || !self.should_navigate(entry.path()) {
                continue;
            }
            let path = entry
                .path()
                .strip_prefix(&self.root)?
                .to_string_lossy()
                .replace('\\', "/");
            seen.insert(path.clone());
            let metadata = fs::symlink_metadata(entry.path())?;
            let current_stamp = stamp(&metadata);
            if self
                .navigation
                .files
                .get(&path)
                .is_some_and(|old| old.stamp == current_stamp)
            {
                continue;
            }
            let raw = match fs::read(entry.path()) {
                Ok(raw) => raw,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let text = if raw.contains(&0) {
                None
            } else {
                String::from_utf8(raw).ok()
            };
            let Some(text) = text else {
                if self.navigation.files.remove(&path).is_some() {
                    self.navigation.generation = self.navigation.generation.wrapping_add(1);
                    self.navigation.searches.clear();
                    changed.push((path.clone(), String::new()));
                }
                continue;
            };
            let hash = sha256(text.as_bytes());
            if self.should_index(entry.path()) && self.content_hash(&path) != Some(hash.as_str()) {
                self.index_file(entry.path())?;
            }
            self.navigation.generation = self.navigation.generation.wrapping_add(1);
            self.navigation.searches.clear();
            changed.push((path.clone(), hash.clone()));
            self.navigation.files.insert(
                path,
                TextFile {
                    stamp: current_stamp,
                    text,
                    hash,
                },
            );
        }
        let removed: Vec<String> = self
            .navigation
            .files
            .keys()
            .filter(|path| !seen.contains(*path))
            .cloned()
            .collect();
        for path in removed {
            self.remove_file(Path::new(&path))?;
            self.navigation.files.remove(&path);
            self.navigation.generation = self.navigation.generation.wrapping_add(1);
            self.navigation.searches.clear();
            changed.push((path, String::new()));
        }
        Ok(changed)
    }
    pub fn navigation_revision(&self) -> String {
        format!("{}:{}", self.navigation.instance, self.navigation.generation)
    }
    pub fn search_page(&mut self, input: SearchPageInput) -> Result<SearchPage> {
        if input.query.is_empty() || input.query.chars().count() > 512 || input.query.contains(['\n', '\r']) {
            return Err(anyhow!(
                "query must be a non-empty single-line literal of at most 512 characters"
            ));
        }
        if !matches!(input.search_mode.as_str(), "text" | "exact_symbol") {
            return Err(anyhow!("search_mode must be text or exact_symbol"));
        }
        let prefix = prefix(input.prefix.as_deref())?;
        let sensitive = input.case_sensitive || input.search_mode == "exact_symbol";
        let key = sha256(&serde_json::to_vec(&(
            &input.query,
            &input.search_mode,
            &prefix,
            sensitive,
        ))?);
        let revision = self.navigation_revision();
        let offset = if let Some(encoded) = &input.cursor {
            if encoded.len() > 4096 {
                return Err(anyhow!("invalid search cursor"));
            }
            let decoded: Cursor =
                serde_json::from_slice(&hex::decode(encoded).map_err(|_| anyhow!("invalid search cursor"))?)
                    .map_err(|_| anyhow!("invalid search cursor"))?;
            if decoded.revision != revision {
                return Err(anyhow!(
                    "stale search cursor; restart the query after workspace changes"
                ));
            }
            if decoded.key != key {
                return Err(anyhow!("search cursor belongs to a different query"));
            }
            if input.offset != 0 && input.offset != decoded.offset {
                return Err(anyhow!("offset does not match search cursor"));
            }
            decoded.offset
        } else {
            if input.offset != 0 {
                return Err(anyhow!("native pagination requires the previous next_cursor"));
            }
            0
        };
        if !self.navigation.searches.iter().any(|entry| entry.0 == key) {
            let mut hits = Vec::new();
            let mut truncated = false;
            if input.search_mode == "exact_symbol" {
                for node in self.nodes.values() {
                    if node.kind != GraphNodeKind::Symbol
                        || node.name != input.query
                        || !in_prefix(&node.path, &prefix)
                        || !self.navigation.files.contains_key(&node.path)
                    {
                        continue;
                    }
                    hits.push(GraphLocateMatch {
                        path: node.path.clone(),
                        symbol: node.name.clone(),
                        kind: node.symbol_kind.clone(),
                        line: node.span.start_row + 1,
                        column: node.span.start_column + 1,
                    });
                }
                hits.sort_by(|a, b| {
                    (&a.path, a.line, a.column, &a.kind).cmp(&(&b.path, b.line, b.column, &b.kind))
                });
                truncated = hits.len() > MAX_SEARCH_HITS;
                hits.truncate(MAX_SEARCH_HITS);
            } else {
                let needle = if sensitive {
                    input.query.clone()
                } else {
                    input.query.to_lowercase()
                };
                'files: for (path, file) in &self.navigation.files {
                    if !in_prefix(path, &prefix) {
                        continue;
                    }
                    for (line, text) in file.text.lines().enumerate() {
                        let searched = if sensitive {
                            text.to_string()
                        } else {
                            text.to_lowercase()
                        };
                        if let Some(column) = searched.find(&needle) {
                            if hits.len() == MAX_SEARCH_HITS {
                                truncated = true;
                                break 'files;
                            }
                            hits.push(GraphLocateMatch {
                                path: path.clone(),
                                symbol: input.query.clone(),
                                kind: "text".into(),
                                line: line + 1,
                                column: text_column(text, column, sensitive),
                            });
                        }
                    }
                }
            }
            self.navigation.searches.push_back((key.clone(), hits, truncated));
            while self.navigation.searches.len() > MAX_SEARCHES {
                self.navigation.searches.pop_front();
            }
        }
        let (_, hits, truncated) = self
            .navigation
            .searches
            .iter()
            .find(|entry| entry.0 == key)
            .expect("cached search");
        if offset > hits.len() {
            return Err(anyhow!("cursor offset exceeds search results"));
        }
        let end = offset.saturating_add(input.limit.clamp(1, 512)).min(hits.len());
        let matches = hits[offset..end]
            .iter()
            .enumerate()
            .map(|(index, location)| {
                let file = &self.navigation.files[&location.path];
                SearchPageMatch {
                    location: location.clone(),
                    content_hash: file.hash.clone(),
                    text: if input.search_mode == "text" {
                        file.text
                            .lines()
                            .nth(location.line - 1)
                            .map(|line| line.chars().take(500).collect())
                    } else {
                        None
                    },
                    cursor_after: cursor(&revision, &key, offset + index + 1),
                }
            })
            .collect();
        let next_offset = (end < hits.len()).then_some(end);
        Ok(SearchPage {
            query: input.query,
            revision: revision.clone(),
            matches,
            total: hits.len(),
            offset,
            next_offset,
            next_cursor: next_offset.map(|offset| cursor(&revision, &key, offset)),
            truncated: *truncated,
        })
    }
}
