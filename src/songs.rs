use std::{
    collections::{BTreeSet, VecDeque}, num::NonZeroUsize, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Instant,
};

use async_trait::async_trait;
use lru::LruCache;
use symphonia::core::io::{FromTokio, MediaSource};
use tokio::{sync::Semaphore, task::JoinSet};

use crate::demuxer::{Demuxer, Metadata};

#[async_trait]
pub trait Song: Send + Sync {
    fn id(&self) -> String;
    fn metadata(&self) -> Option<&Metadata>;
    async fn as_media_source(
        &self,
    ) -> eyre::Result<Box<dyn MediaSource<Error = symphonia::core::io::Error> + Sync + 'static>>;
}

#[async_trait]
pub trait SongProvider: Send + Sync {
    async fn next(&self) -> Option<Arc<dyn Song>>;
}

pub struct DirSongProvider {
    songs: Vec<DirSong>,
    /// Tracks last `len(songs) / 2` songs so that we never return the same songs
    /// too often. `None` with one song
    recent_songs: Mutex<Option<LruCache<PathBuf, ()>>>,
}

#[derive(Debug, Clone)]
struct DirSong {
    path: PathBuf,
    metadata: Metadata,
}

impl DirSongProvider {
    pub async fn new(dir: &Path) -> eyre::Result<Self> {
        let start = Instant::now();
        let dir = dir.to_path_buf();
        let (send_file, mut recv_file) = tokio::sync::mpsc::channel(1);

        let walk_task = tokio::task::spawn_blocking(move || {
            let mut dirs_to_read = VecDeque::new();
            dirs_to_read.push_back(dir.clone());

            while let Some(dir_to_read) = dirs_to_read.pop_front() {
                for entry in std::fs::read_dir(&dir_to_read)? {
                    let entry = entry?;
                    let path = entry.path();

                    if is_hidden(&path) {
                        continue;
                    }

                    let file = std::fs::File::open(&path)?;
                    let meta = file.metadata()?;

                    if meta.is_dir() {
                        dirs_to_read.push_back(path.clone());
                    } else if meta.is_file() {
                        let _ = send_file.blocking_send((path, file));
                    } else {
                        tracing::debug!(
                            "skipping strange file (not dir or file): {}",
                            path.display()
                        );
                    }
                }
            }

            Ok::<_, eyre::Report>(())
        });

        let meta_task = tokio::task::spawn(async move {
            const MAX_CONCURRENCY: usize = 16;
            let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENCY));
            let mut join_set = JoinSet::new();

            loop {
                tokio::select! {
                    file = recv_file.recv() => {
                        let Some((path, file)) = file else {
                            // channel closed
                            break;
                        };

                        let semaphore = semaphore.clone();
                        join_set.spawn(async move {
                            let _permit = semaphore.acquire_owned().await;
                            Ok::<_, eyre::Report>((path, Self::demux_file(tokio::fs::File::from_std(file)).await?))
                        });
                    },
                };
            }

            // now just wait for all tasks to end
            let mut songs = Vec::new();
            while let Some(res) = join_set.join_next().await {
                match res? {
                    Ok((path, metadata)) => {
                        songs.push(DirSong { path, metadata });
                    }
                    Err(err) => tracing::warn!("Error demuxing a file: {err:?}"),
                }
            }

            Ok::<_, eyre::Report>(songs)
        });

        let (walk_res, meta_res) = tokio::join!(walk_task, meta_task);

        walk_res??;
        let songs = meta_res??;
        tracing::debug!(
            "Took {}ms to read {} songs",
            (Instant::now() - start).as_millis(),
            songs.len()
        );
        Ok(Self::from_songs(songs))
    }

    #[cfg(test)]
    pub fn empty() -> Self {
        Self::from_songs(Vec::new())
    }

    fn from_songs(songs: Vec<DirSong>) -> Self {
        let recent_songs = Mutex::new(NonZeroUsize::new(songs.len() / 2).map(LruCache::new));
        Self {
            songs,
            recent_songs,
        }
    }

    /// Just the songs under `dir`, `None` if there aren't any
    pub fn subset(&self, dir: &Path) -> Option<Self> {
        let songs: Vec<_> = self
            .songs
            .iter()
            .filter(|song| song.path.starts_with(dir))
            .cloned()
            .collect();
        (!songs.is_empty()).then(|| Self::from_songs(songs))
    }

    /// Folders below `root` with songs somewhere under them, parents first
    pub fn dirs(&self, root: &Path) -> BTreeSet<PathBuf> {
        let mut dirs = BTreeSet::new();
        for song in &self.songs {
            for dir in song.path.ancestors().skip(1) {
                if dir == root || !dir.starts_with(root) {
                    break;
                }
                dirs.insert(dir.to_path_buf());
            }
        }
        dirs
    }

    async fn demux_file(file: tokio::fs::File) -> eyre::Result<Metadata> {
        let mut demuxer = Demuxer::from_file(file).await?;
        demuxer.metadata().await
    }
}

#[async_trait]
impl Song for DirSong {
    fn id(&self) -> String {
        self.path.display().to_string()
    }

    fn metadata(&self) -> Option<&Metadata> {
        Some(&self.metadata)
    }

    async fn as_media_source(
        &self,
    ) -> eyre::Result<Box<dyn MediaSource<Error = symphonia::core::io::Error> + Sync + 'static>>
    {
        Ok(Box::new(FromTokio::new(
            tokio::fs::File::open(&self.path).await?,
        )))
    }
}

#[async_trait]
impl SongProvider for DirSongProvider {
    async fn next(&self) -> Option<Arc<dyn Song>> {
        loop {
            let i = getrandom::u32().unwrap() as usize % self.songs.len();
            let song = &self.songs[i];
            tracing::debug!("[DirSongProvider] returning {}", song.path.display());

            if let Some(recent_songs) = self.recent_songs.lock().unwrap().as_mut() {
                if recent_songs.contains(&song.path) {
                    continue;
                }
                recent_songs.put(song.path.clone(), ());
            }
            return Some(Arc::new(song.clone()));
        }
    }
}

fn is_hidden(path: &Path) -> bool {
    // Check for leading dot (Unix convention)
    let has_leading_dot = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with('.'))
        .unwrap_or(false);

    if has_leading_dot {
        return true;
    }

    // Check Windows file attributes
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x00000002;
        if let Ok(metadata) = path.metadata() {
            return (metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0;
        }
    }

    false
}
