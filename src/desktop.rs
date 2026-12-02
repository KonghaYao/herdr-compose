use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use tokio::time::timeout;

use crate::tunnel::{ensure_supervisor, look_path_in, state_dir, write_atomic, SupervisorTick};
use crate::types::{UpdateTitles, View};

const TITLE_FILE: &str = "pending-titles.json";
const APP_TIMEOUT: Duration = Duration::from_secs(10);
static TITLE_MUTEX: Mutex<()> = Mutex::new(());

fn title_file_in(dir: &Path) -> PathBuf {
    dir.join(TITLE_FILE)
}

pub fn title_file() -> Result<PathBuf> {
    Ok(title_file_in(&state_dir()?))
}

fn ensure_title_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create title state directory {}", dir.display()))?;
    Ok(())
}

fn save_titles_in(dir: &Path, entries: &BTreeMap<String, View>) -> Result<()> {
    let ordered = ordered_titles(entries);
    let data = serde_json::to_vec(&ordered)?;
    write_atomic(&title_file_in(dir), &data)
}

fn ordered_titles(entries: &BTreeMap<String, View>) -> Vec<View> {
    let mut ordered: Vec<View> = entries.values().cloned().collect();
    ordered.sort_by(|left, right| left.title.cmp(&right.title));
    ordered
}

fn change_title_queue_in<F>(dir: &Path, update: Option<F>) -> Result<BTreeMap<String, View>>
where
    F: FnOnce(&mut BTreeMap<String, View>) -> bool,
{
    let _guard = TITLE_MUTEX
        .lock()
        .map_err(|_| anyhow!("title queue lock poisoned"))?;
    ensure_title_dir(dir)?;
    let path = title_file_in(dir);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(format!("{}.lock", path.display()))
        .with_context(|| format!("open {}.lock", path.display()))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!(
            "lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    let old: Vec<View> = match fs::read(&path) {
        Ok(data) => {
            serde_json::from_slice(&data).with_context(|| format!("read {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let mut entries: BTreeMap<String, View> = old
        .into_iter()
        .map(|view| (view.tab_id.clone(), view))
        .collect();
    if let Some(update) = update {
        if update(&mut entries) {
            save_titles_in(dir, &entries)?;
        }
    }
    Ok(entries)
}

/// Changes only the desired desktop names. An empty title cancels an
/// outstanding rename; this path never contacts the desktop app.
pub fn queue_titles(views: &[View]) -> Result<()> {
    if views.is_empty() {
        return Ok(());
    }
    let dir = state_dir()?;
    queue_titles_in(&dir, views)
}

pub(crate) fn queue_titles_in(dir: &Path, views: &[View]) -> Result<()> {
    if views.is_empty() {
        return Ok(());
    }
    change_title_queue_in(
        dir,
        Some(|entries: &mut BTreeMap<String, View>| {
            let mut changed = false;
            for view in views {
                let previous = entries.get(&view.tab_id);
                if view.title.is_empty() {
                    if previous.is_some() {
                        entries.remove(&view.tab_id);
                        changed = true;
                    }
                } else if previous != Some(view) {
                    entries.insert(view.tab_id.clone(), view.clone());
                    changed = true;
                }
            }
            changed
        }),
    )?;
    Ok(())
}

pub fn find_desktop_app() -> Result<PathBuf> {
    let path_var = env::var_os("PATH");
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    find_desktop_app_in(path_var.as_deref(), home.as_deref())
}

pub(crate) fn find_desktop_app_in(
    path_var: Option<&OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(executable) = look_path_in(path_var, "herdr-app") {
        return Ok(executable);
    }
    let home = home.ok_or_else(|| anyhow!("HOME is not set"))?;
    let candidates = [
        home.join(".local").join("bin").join("herdr-app"),
        home.join("Applications")
            .join("Herdr.app")
            .join("Contents")
            .join("MacOS")
            .join("herdr-app"),
        PathBuf::from("/Applications/Herdr.app/Contents/MacOS/herdr-app"),
    ];
    for candidate in candidates {
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    bail!("herdr-app not found")
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

async fn app_call(executable: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = timeout(
        APP_TIMEOUT,
        tokio::process::Command::new(executable)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow!("herdr-app command timed out"))??;
    if !output.status.success() {
        bail!("herdr-app exited with {}", output.status);
    }
    Ok(output.stdout)
}

async fn rename(executable: &Path, command: &str, id: &str, name: &str) -> bool {
    let payload = serde_json::json!({"id": id, "name": name}).to_string();
    app_call(executable, &["do", command, &payload])
        .await
        .is_ok()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Listing {
    spaces: Vec<ListingSpace>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListingSpace {
    id: String,
    name: String,
    tabs: Vec<ListingTab>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ListingTab {
    id: String,
    name: String,
}

struct TabLocation {
    space: String,
    title: String,
}

fn space_matches(space: &str, wanted: &str) -> bool {
    space == wanted || space.ends_with(&format!("/{wanted}"))
}

fn find_tab<'a>(
    tabs: &'a BTreeMap<String, TabLocation>,
    wanted: &str,
) -> Option<(&'a str, &'a TabLocation)> {
    if let Some((id, tab)) = tabs.get_key_value(wanted) {
        return Some((id.as_str(), tab));
    }
    let suffix = format!("/{wanted}");
    let mut matches = tabs
        .iter()
        .filter(|(id, _)| id.ends_with(&suffix))
        .map(|(id, tab)| (id.as_str(), tab));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

pub async fn retry_titles() -> Result<()> {
    let dir = state_dir()?;
    retry_titles_in(&dir, None).await
}

pub(crate) async fn retry_titles_in(dir: &Path, app_override: Option<&Path>) -> Result<()> {
    let path = title_file_in(dir);
    match fs::metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
        Ok(metadata) => {
            if metadata.len() <= 2 {
                return Ok(());
            }
        }
    }
    let snapshot = change_title_queue_in(dir, Some(|_: &mut BTreeMap<String, View>| false))?;
    if snapshot.is_empty() {
        return Ok(());
    }
    let executable = match app_override {
        Some(executable) => executable.to_path_buf(),
        None => match find_desktop_app() {
            Ok(executable) => executable,
            Err(_) => return Ok(()),
        },
    };
    let data = match app_call(&executable, &["ls"]).await {
        Ok(data) => data,
        Err(_) => return Ok(()),
    };
    let listing: Listing = match serde_json::from_slice(&data) {
        Ok(listing) => listing,
        Err(_) => return Ok(()),
    };

    let mut spaces: BTreeMap<String, String> = BTreeMap::new();
    let mut tabs: BTreeMap<String, TabLocation> = BTreeMap::new();
    for space in listing.spaces {
        spaces.insert(space.id.clone(), space.name);
        for tab in space.tabs {
            tabs.insert(
                tab.id,
                TabLocation {
                    space: space.id.clone(),
                    title: tab.name,
                },
            );
        }
    }

    let mut finished = Vec::new();
    let mut tried_space: BTreeMap<String, bool> = BTreeMap::new();
    for view in ordered_titles(&snapshot) {
        let Some((tab_id, tab)) = find_tab(&tabs, &view.tab_id) else {
            continue;
        };
        if !space_matches(&tab.space, &view.space_id) {
            continue;
        }
        if spaces.get(&tab.space).map(String::as_str) != Some("herdr-compose")
            && !tried_space.get(&tab.space).copied().unwrap_or(false)
        {
            tried_space.insert(tab.space.clone(), true);
            if rename(&executable, "space.rename", &tab.space, "herdr-compose").await {
                spaces.insert(tab.space.clone(), "herdr-compose".to_string());
            }
        }
        let tab_ok =
            tab.title == view.title || rename(&executable, "tab.rename", tab_id, &view.title).await;
        if tab_ok && spaces.get(&tab.space).map(String::as_str) == Some("herdr-compose") {
            finished.push(view);
        }
    }
    if finished.is_empty() {
        return Ok(());
    }
    change_title_queue_in(
        dir,
        Some(|entries: &mut BTreeMap<String, View>| {
            let mut changed = false;
            for view in &finished {
                if entries.get(&view.tab_id) == Some(view) {
                    entries.remove(&view.tab_id);
                    changed = true;
                }
            }
            changed
        }),
    )?;
    Ok(())
}

pub struct TitleTick;

#[async_trait]
impl SupervisorTick for TitleTick {
    async fn tick(&self, dir: &Path) {
        let _ = retry_titles_in(dir, None).await;
    }
}

pub struct TitleQueue;

#[async_trait]
impl UpdateTitles for TitleQueue {
    async fn update(&self, views: &[View]) -> Result<()> {
        queue_titles(views)?;
        if views.iter().any(|view| !view.title.is_empty()) {
            ensure_supervisor().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn view(tab: &str, title: &str) -> View {
        View {
            space_id: "s".to_string(),
            tab_id: tab.to_string(),
            title: title.to_string(),
        }
    }

    #[tokio::test]
    async fn headless_titles_persist() {
        let dir = TempDir::new().unwrap();
        let wanted = view("t", "01 node");
        queue_titles_in(dir.path(), std::slice::from_ref(&wanted)).unwrap();
        retry_titles_in(dir.path(), Some(Path::new("/nonexistent/herdr-app")))
            .await
            .unwrap();

        let data = fs::read(title_file_in(dir.path())).unwrap();
        let text = String::from_utf8(data.clone()).unwrap();
        assert!(text.contains("\"SpaceID\""));
        assert!(text.contains("\"TabID\""));
        assert!(text.contains("\"Title\""));
        let pending: Vec<View> = serde_json::from_slice(&data).unwrap();
        assert_eq!(pending, vec![wanted]);
    }

    #[tokio::test]
    async fn titles_apply_only_listed_tab() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("argv");
        let app = dir.path().join("herdr-app");
        write_script(
            &app,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = ls ]; then printf '%s' '{{\"spaces\":[{{\"id\":\"s\",\"tabs\":[{{\"id\":\"t\"}}]}}]}}'; exit; fi\nprintf '%s\\n' \"$@\" >> '{}'\n",
                log.display()
            ),
        );
        queue_titles_in(
            dir.path(),
            &[view("t", "01 node"), view("missing", "02 node")],
        )
        .unwrap();
        retry_titles_in(dir.path(), Some(&app)).await.unwrap();

        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("space.rename"), "{calls}");
        assert!(calls.contains(r#"{"id":"t","name":"01 node"}"#), "{calls}");
        let pending: Vec<View> =
            serde_json::from_slice(&fs::read(title_file_in(dir.path())).unwrap()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].tab_id, "missing");

        queue_titles_in(dir.path(), &[view("missing", "")]).unwrap();
        assert_eq!(fs::read_to_string(title_file_in(dir.path())).unwrap(), "[]");
    }

    #[tokio::test]
    async fn space_already_named_is_not_renamed() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("calls");
        let app = dir.path().join("herdr-app");
        write_script(
            &app,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \"$1:$2\" in\n  ls:) printf '%s' '{{\"spaces\":[{{\"id\":\"s\",\"name\":\"herdr-compose\",\"tabs\":[{{\"id\":\"t\",\"name\":\"1\"}}]}}]}}' ;;\n  do:space.rename) exit 1 ;;\n  do:tab.rename) exit 0 ;;\nesac\n",
                log.display()
            ),
        );
        queue_titles_in(dir.path(), &[view("t", "01 node")]).unwrap();
        retry_titles_in(dir.path(), Some(&app)).await.unwrap();

        let calls = fs::read_to_string(&log).unwrap();
        assert!(!calls.contains("space.rename"), "{calls}");
        assert!(calls.contains("01 node"), "{calls}");
        assert_eq!(fs::read_to_string(title_file_in(dir.path())).unwrap(), "[]");
    }

    #[test]
    fn finds_mac_bundle() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let want = home
            .join("Applications")
            .join("Herdr.app")
            .join("Contents")
            .join("MacOS")
            .join("herdr-app");
        fs::create_dir_all(want.parent().unwrap()).unwrap();
        write_script(&want, "#!/bin/sh\nexit 0\n");
        let found =
            find_desktop_app_in(Some(std::ffi::OsStr::new("")), Some(home.as_path())).unwrap();
        assert_eq!(found, want);
    }

    #[test]
    fn finds_desktop_app_on_path() {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let want = bin.join("herdr-app");
        write_script(&want, "#!/bin/sh\nexit 0\n");
        let found = find_desktop_app_in(Some(bin.as_os_str()), Some(dir.path())).unwrap();
        assert_eq!(found, want);
    }

    #[tokio::test]
    async fn titles_apply_remote_machine_ids() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("calls");
        let app = dir.path().join("herdr-app");
        write_script(
            &app,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nif [ \"$1\" = ls ]; then printf '%s' '{{\"spaces\":[{{\"id\":\"pclab2/sp\",\"name\":\"root\",\"tabs\":[{{\"id\":\"pclab2/tb\",\"name\":\"1\"}}]}}]}}'; exit; fi\n",
                log.display()
            ),
        );
        queue_titles_in(
            dir.path(),
            &[View {
                space_id: "sp".to_string(),
                tab_id: "tb".to_string(),
                title: "02 pclab2".to_string(),
            }],
        )
        .unwrap();
        retry_titles_in(dir.path(), Some(&app)).await.unwrap();

        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains(r#"{"id":"pclab2/sp","name":"herdr-compose"}"#),
            "{calls}"
        );
        assert!(
            calls.contains(r#"{"id":"pclab2/tb","name":"02 pclab2"}"#),
            "{calls}"
        );
        assert_eq!(fs::read_to_string(title_file_in(dir.path())).unwrap(), "[]");
    }

    #[tokio::test]
    async fn invalid_listing_keeps_queue() {
        let dir = TempDir::new().unwrap();
        let app = dir.path().join("herdr-app");
        write_script(&app, "#!/bin/sh\nprintf 'not-json'\n");
        queue_titles_in(dir.path(), &[view("t", "01 node")]).unwrap();
        retry_titles_in(dir.path(), Some(&app)).await.unwrap();
        let pending: Vec<View> =
            serde_json::from_slice(&fs::read(title_file_in(dir.path())).unwrap()).unwrap();
        assert_eq!(pending.len(), 1);
    }
}
