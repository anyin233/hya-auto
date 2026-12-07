//! Per-user files in `$XDG_STATE_HOME/hya-auto/` (default `~/.local/state/hya-auto/`): the
//! poller lock and, for each GitHub trigger, the event ids it has handled. Both live outside
//! hya's database so that whichever hya process holds the lock resumes from the same place.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// Issue events within GitHub's 300-event window; older ids cannot be listed again.
const KEPT_IDS: usize = 1000;

pub fn dir() -> Result<PathBuf, String> {
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or("neither XDG_STATE_HOME nor HOME is set")?
        .join("hya-auto");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// The poller lock, or `None` while another process holds it.
pub fn poller_lock() -> Result<Option<File>, String> {
    let path = dir()?.join("poller.lock");
    let file = File::create(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
    Ok(file.try_lock().is_ok().then_some(file))
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Seen {
    pub repo: String,
    pub ids: BTreeSet<u64>,
}

impl Seen {
    fn path(trigger: &str) -> Result<PathBuf, String> {
        Ok(dir()?.join(format!("seen-{trigger}.json")))
    }

    pub fn load(trigger: &str) -> Result<Option<Self>, String> {
        let path = Self::path(trigger)?;
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    pub fn save(&mut self, trigger: &str) -> Result<(), String> {
        while self.ids.len() > KEPT_IDS {
            self.ids.pop_first();
        }
        let path = Self::path(trigger)?;
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
}
