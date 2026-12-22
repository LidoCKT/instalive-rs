use crate::log_warn;
use crate::manifest::Representation;
use crate::util::atomic_replace;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StateFile {
    version: u32,
    source_id: String,
    representations: BTreeMap<String, RepresentationState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RepresentationState {
    kind: String,
    timescale: i64,
    #[serde(default)]
    seen: BTreeMap<String, i64>,
    #[serde(default, deserialize_with = "deserialize_completed")]
    completed: BTreeMap<String, bool>,
    #[serde(default)]
    failed: BTreeMap<String, String>,
}

fn deserialize_completed<'de, D>(deserializer: D) -> std::result::Result<BTreeMap<String, bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    let mut map = BTreeMap::new();
    match val {
        Value::Object(obj) => {
            for (k, v) in obj {
                map.insert(k, v.as_bool().unwrap_or(true));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    map.insert(s.to_string(), true);
                } else {
                    map.insert(item.to_string(), true);
                }
            }
        }
        _ => {}
    }
    Ok(map)
}

struct StateInner {
    data: StateFile,
    dirty_completions: usize,
}

pub struct StateStore {
    path: PathBuf,
    inner: Mutex<StateInner>,
}

impl StateStore {
    pub fn open(path: PathBuf, source_id: String) -> Result<Self> {
        let mut data = StateFile {
            version: 1,
            source_id: source_id.clone(),
            representations: BTreeMap::new(),
        };
        if path.exists() {
            match fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|text| serde_json::from_str::<StateFile>(&text).map_err(anyhow::Error::from))
            {
                Ok(loaded) => {
                    if loaded.version == 1 && loaded.source_id == source_id {
                        data = loaded;
                    } else if loaded.source_id != source_id {
                        let parent = path
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .display();
                        bail!(
                            "{parent} contains state from a different live; choose another --dir or move the old download first"
                        );
                    }
                }
                Err(exc) => {
                    log_warn!("Ignoring unreadable state file {}: {}", path.display(), exc);
                }
            }
        }
        Ok(Self {
            path,
            inner: Mutex::new(StateInner {
                data,
                dirty_completions: 0,
            }),
        })
    }

    fn representation_mut<'a>(
        data: &'a mut StateFile,
        representation: &Representation,
    ) -> &'a mut RepresentationState {
        data.representations
            .entry(representation.id.clone())
            .or_insert_with(|| RepresentationState {
                kind: representation.kind.clone(),
                timescale: representation.timescale,
                seen: BTreeMap::new(),
                completed: BTreeMap::new(),
                failed: BTreeMap::new(),
            })
    }

    pub fn record_manifest(&self, representations: &[&Representation]) -> Result<usize> {
        let mut guard = self.inner.lock().unwrap();
        let mut added = 0;
        for rep in representations {
            let state = Self::representation_mut(&mut guard.data, rep);
            for segment in &rep.segments {
                let key = segment.timestamp.to_string();
                if !state.seen.contains_key(&key) {
                    added += 1;
                }
                state.seen.insert(key, segment.duration);
            }
        }
        self.save_locked(&mut guard)?;
        Ok(added)
    }

    pub fn record_completed(&self, representation: &Representation, key: &str) {
        let mut guard = self.inner.lock().unwrap();
        let state = Self::representation_mut(&mut guard.data, representation);
        let mut changed = state.failed.remove(key).is_some();
        if !state.completed.contains_key(key) {
            state.completed.insert(key.to_string(), true);
            changed = true;
        }
        if changed {
            guard.dirty_completions += 1;
            if guard.dirty_completions >= 20 {
                let _ = self.save_locked(&mut guard);
            }
        }
    }

    pub fn record_failed(&self, representation: &Representation, key: &str, detail: &str) {
        let mut guard = self.inner.lock().unwrap();
        let state = Self::representation_mut(&mut guard.data, representation);
        if state.failed.get(key).map(String::as_str) != Some(detail) {
            state.failed.insert(key.to_string(), detail.to_string());
            guard.dirty_completions += 1;
            if guard.dirty_completions >= 20 {
                let _ = self.save_locked(&mut guard);
            }
        }
    }

    pub fn failed(&self, representation: &Representation) -> HashMap<String, String> {
        let mut guard = self.inner.lock().unwrap();
        let state = Self::representation_mut(&mut guard.data, representation);
        state
            .failed
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn clear_failed(&self, representation: &Representation, key: &str) {
        let mut guard = self.inner.lock().unwrap();
        let state = Self::representation_mut(&mut guard.data, representation);
        if state.failed.remove(key).is_some() {
            guard.dirty_completions += 1;
            if guard.dirty_completions >= 20 {
                let _ = self.save_locked(&mut guard);
            }
        }
    }

    pub fn flush(&self) {
        let mut guard = self.inner.lock().unwrap();
        if guard.dirty_completions > 0 {
            let _ = self.save_locked(&mut guard);
        }
    }

    pub fn seen(&self, representation: &Representation) -> HashMap<i64, i64> {
        let mut guard = self.inner.lock().unwrap();
        let state = Self::representation_mut(&mut guard.data, representation);
        state
            .seen
            .iter()
            .filter_map(|(k, v)| k.parse::<i64>().ok().map(|ts| (ts, *v)))
            .collect()
    }

    fn save_locked(&self, guard: &mut StateInner) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp_name = self.path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let temporary = PathBuf::from(tmp_name);
        let serialized = serde_json::to_string_pretty(&guard.data)?;
        fs::write(&temporary, serialized)?;
        atomic_replace(&temporary, &self.path)?;
        guard.dirty_completions = 0;
        Ok(())
    }
}
