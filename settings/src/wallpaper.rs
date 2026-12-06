//! Wallpaper chooser: picks an image with zenity and applies it through the
//! OS `theme-bg-set` helper, which persists the choice across theme changes.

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

/// Ask for an image and apply it. Returns false when cancelled or on failure.
pub fn choose_and_apply() -> bool {
    let start = format!("--filename={}", pictures_dir());
    let Some(path) = run(&[
        "zenity",
        "--file-selection",
        "--title=Choose wallpaper",
        &start,
        "--file-filter=Images | *.jpg *.jpeg *.png *.webp *.JPG *.JPEG *.PNG *.WEBP",
    ]) else {
        return false;
    };
    !path.is_empty() && run(&["theme-bg-set", &path]).is_some()
}

pub fn clear() -> bool {
    run(&["theme-bg-set", "--clear"]).is_some()
}
