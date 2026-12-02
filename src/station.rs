//! A station is a broadcast, substations are stations under it (`ibomb/jazz`). Each station's
//! info track lists every station below it, so listeners don't need announcements.

use std::{collections::HashSet, path::Path, sync::Arc};

use serde::Serialize;

use crate::songs::{DirSongProvider, SongProvider};

pub const INFO_TRACK: &str = "info";

pub struct StationConfig {
    /// Broadcast path
    pub path: String,
    pub name: String,
    pub songs: Arc<dyn SongProvider>,
}

/// Sent on the "info" track
#[derive(Debug, Clone, Serialize)]
pub struct StationInfo {
    pub name: String,
    /// Every station below this one, parents first
    pub substations: Vec<Substation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Substation {
    pub path: String,
    pub name: String,
}

/// A station at `path` playing all of `songs`, plus a substation per folder if `substations`
pub fn from_dir(
    path: &str,
    songs: DirSongProvider,
    root: &Path,
    substations: bool,
) -> Vec<StationConfig> {
    let mut stations = Vec::new();
    if substations {
        let mut taken = HashSet::new();
        for dir in songs.dirs(root) {
            let Ok(rel) = dir.strip_prefix(root) else {
                continue;
            };
            let segments: Option<Vec<_>> = rel
                .iter()
                .map(|segment| slug(&segment.to_string_lossy()))
                .collect();
            let Some(segments) = segments else {
                tracing::warn!(
                    "no station for {}, can't make a path from it",
                    dir.display()
                );
                continue;
            };
            let sub_path = format!("{path}/{}", segments.join("/"));
            if !taken.insert(sub_path.clone()) {
                tracing::warn!("no station for {}, {sub_path} is taken", dir.display());
                continue;
            }
            let Some(sub_songs) = songs.subset(&dir) else {
                continue;
            };
            stations.push(StationConfig {
                path: sub_path,
                name: dir
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                songs: Arc::new(sub_songs),
            });
        }
        // parents first, then by name
        stations.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
    }
    stations.insert(
        0,
        StationConfig {
            path: path.to_owned(),
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            songs: Arc::new(songs),
        },
    );
    stations
}

/// Indices of every station below `stations[i]`
pub fn below(stations: &[StationConfig], i: usize) -> Vec<usize> {
    let prefix = format!("{}/", stations[i].path);
    (0..stations.len())
        .filter(|&j| stations[j].path.starts_with(&prefix))
        .collect()
}

/// Info for `stations[i]`
pub fn info(stations: &[StationConfig], i: usize) -> StationInfo {
    StationInfo {
        name: stations[i].name.clone(),
        substations: below(stations, i)
            .into_iter()
            .map(|j| &stations[j])
            .map(|s| Substation {
                path: s.path.clone(),
                name: s.name.clone(),
            })
            .collect(),
    }
}

/// Folder name as a path segment, `None` if nothing's left
fn slug(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    (!out.is_empty()).then(|| out.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Late Night Jazz!").as_deref(), Some("late-night-jazz"));
        assert_eq!(slug("  .lo-fi  "), Some("lo-fi".into()));
        assert_eq!(slug("!!!"), None);
    }

    #[test]
    fn info_lists_everything_below() {
        let songs: Arc<dyn SongProvider> = Arc::new(DirSongProvider::empty());
        let station = |path: &str| StationConfig {
            path: path.into(),
            name: path.into(),
            songs: songs.clone(),
        };
        let stations = [
            station("a"),
            station("a/b"),
            station("a/b/c"),
            station("a/bc"),
        ];
        let paths = |i| -> Vec<_> {
            info(&stations, i)
                .substations
                .into_iter()
                .map(|s| s.path)
                .collect()
        };
        assert_eq!(paths(0), ["a/b", "a/b/c", "a/bc"]);
        assert_eq!(paths(1), ["a/b/c"]);
        assert!(paths(3).is_empty());
    }
}
