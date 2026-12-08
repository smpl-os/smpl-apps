//! Wallpaper library, auto-rotation and theme chooser. Images are picked with
//! zenity and applied through the OS `theme-bg-set` / `theme-bg-auto` /
//! `theme-set` helpers, which own persistence and the actual desktop changes.

use std::process::Command;

fn run(args: &[&str]) -> Option<String> {
    let out = Command::new(args[0]).args(&args[1..]).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// File name of the user's chosen wallpaper; empty when the theme default is used.
pub fn current_name() -> String {
    run(&["theme-bg-set", "--status"])
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

fn pictures_dir() -> String {
    dirs::picture_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
        .map(|p| format!("{}/", p.display()))
        .unwrap_or_default()
}

/// Ask for one or more images and add them to the library. Returns false when cancelled.
pub fn choose_and_add() -> bool {
    let start = format!("--filename={}", pictures_dir());
    let Some(paths) = run(&[
        "zenity",
        "--file-selection",
        "--multiple",
        "--separator=\n",
        "--title=Add wallpapers",
        &start,
        "--file-filter=Images | *.jpg *.jpeg *.png *.webp *.JPG *.JPEG *.PNG *.WEBP",
    ]) else {
        return false;
    };
    let mut added = false;
    for p in paths.lines().filter(|p| !p.is_empty()) {
        added |= run(&["theme-bg-set", "--add", p]).is_some();
    }
    added
}

pub struct Item {
    pub path: String,
    pub name: String,
    pub active: bool,
}

pub fn library() -> Vec<Item> {
    let current = run(&["theme-bg-set", "--status"]).unwrap_or_default();
    run(&["theme-bg-set", "--list"])
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|p| Item {
            path: p.to_string(),
            name: std::path::Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            active: p == current,
        })
        .collect()
}

pub fn use_image(path: &str) -> bool {
    run(&["theme-bg-set", path]).is_some()
}

pub fn remove(name: &str) -> bool {
    run(&["theme-bg-set", "--remove", name]).is_some()
}

/// `(minutes, shuffle)`; 0 minutes means auto-change is off.
pub fn auto_status() -> (i32, bool) {
    let out = run(&["theme-bg-auto", "status"]).unwrap_or_default();
    let get = |k: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .unwrap_or("")
            .to_string()
    };
    (get("interval").parse().unwrap_or(0), get("order") != "sequence")
}

pub fn auto_set(minutes: i32, shuffle: bool) -> bool {
    let order = if shuffle { "shuffle" } else { "sequence" };
    run(&["theme-bg-auto", "set", &minutes.max(0).to_string(), order]).is_some()
}

pub struct ThemeItem {
    pub id: String,
    pub label: String,
    pub active: bool,
}

fn pretty(id: &str) -> String {
    id.split('-')
        .map(|w| match w {
            "hud" => "HUD".to_string(),
            _ => {
                let mut c = w.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn themes() -> Vec<ThemeItem> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let current = std::fs::read_to_string(home.join(".config/smplos/current/theme.name"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut ids = std::collections::BTreeSet::new();
    for dir in [
        home.join(".config/smplos/themes"),
        home.join(".local/share/smplos/themes"),
    ] {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with('_') && e.path().is_dir() {
                ids.insert(name);
            }
        }
    }
    ids.into_iter()
        .map(|id| ThemeItem {
            label: pretty(&id),
            active: id == current,
            id,
        })
        .collect()
}

pub fn apply_theme(id: &str) -> bool {
    run(&["theme-set", id]).is_some()
}

#[cfg(test)]
mod tests {
    #[test]
    fn pretty_names() {
        assert_eq!(super::pretty("catppuccin-latte"), "Catppuccin Latte");
        assert_eq!(super::pretty("amber-hud"), "Amber HUD");
    }
}

pub fn clear() -> bool {
    run(&["theme-bg-set", "--clear"]).is_some()
}
