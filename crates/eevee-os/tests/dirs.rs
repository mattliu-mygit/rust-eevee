//! `dirs::state_dir` and `dirs::cache_dir`, each case in a child test process whose whole
//! environment is the case's, since both read the process's variables.

mod support;

use std::io::ErrorKind;
use std::path::Path;

use eevee_os::dirs::{cache_dir, state_dir};
use support::in_child;

/// The override variable the cases pass, as eevee passes `EEVEE_STATE`.
const OVERRIDE: &str = "EXAMPLE_STATE";

#[test]
fn the_override_comes_first() {
    let vars = [
        (OVERRIDE, "/srv/example-state"),
        ("XDG_STATE_HOME", "/home/user/xdg-state"),
        ("HOME", "/home/user"),
    ];
    if !in_child("the_override_comes_first", &vars) {
        return;
    }
    let found = state_dir("example", Some(OVERRIDE)).unwrap();
    assert_eq!(found, Path::new("/srv/example-state"));
}

#[test]
fn an_empty_override_is_unset() {
    let vars = [(OVERRIDE, ""), ("HOME", "/home/user")];
    if !in_child("an_empty_override_is_unset", &vars) {
        return;
    }
    let found = state_dir("example", Some(OVERRIDE)).unwrap();
    assert_eq!(found, Path::new("/home/user/.local/state/example"));
}

#[test]
fn an_absolute_xdg_state_home_is_used() {
    let vars = [
        ("XDG_STATE_HOME", "/home/user/xdg-state"),
        ("HOME", "/home/user"),
    ];
    if !in_child("an_absolute_xdg_state_home_is_used", &vars) {
        return;
    }
    let found = state_dir("example", Some(OVERRIDE)).unwrap();
    assert_eq!(found, Path::new("/home/user/xdg-state/example"));
}

#[test]
fn a_relative_xdg_state_home_is_ignored() {
    let vars = [("XDG_STATE_HOME", "xdg-state"), ("HOME", "/home/user")];
    if !in_child("a_relative_xdg_state_home_is_ignored", &vars) {
        return;
    }
    let found = state_dir("example", None).unwrap();
    assert_eq!(found, Path::new("/home/user/.local/state/example"));
}

#[test]
fn an_unset_home_is_refused() {
    let vars = [("XDG_STATE_HOME", "/home/user/xdg-state")];
    if !in_child("an_unset_home_is_refused", &vars) {
        return;
    }
    let refused = state_dir("example", Some(OVERRIDE)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::NotFound);
    assert_eq!(
        refused.to_string(),
        "HOME is not set, so example's state folder can't be found; set EXAMPLE_STATE"
    );
    let refused = state_dir("example", None).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "HOME is not set, so example's state folder can't be found"
    );
}

#[test]
fn an_empty_home_is_refused() {
    let vars = [("HOME", "")];
    if !in_child("an_empty_home_is_refused", &vars) {
        return;
    }
    let refused = state_dir("example", Some(OVERRIDE)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::NotFound);
}

#[test]
fn an_unset_home_with_an_override_is_the_override() {
    let vars = [(OVERRIDE, "/srv/example-state")];
    if !in_child("an_unset_home_with_an_override_is_the_override", &vars) {
        return;
    }
    let found = state_dir("example", Some(OVERRIDE)).unwrap();
    assert_eq!(found, Path::new("/srv/example-state"));
}

#[test]
fn an_absolute_xdg_cache_home_is_used() {
    let vars = [
        ("XDG_CACHE_HOME", "/home/user/xdg-cache"),
        ("HOME", "/home/user"),
    ];
    if !in_child("an_absolute_xdg_cache_home_is_used", &vars) {
        return;
    }
    let found = cache_dir("example").unwrap();
    assert_eq!(found, Path::new("/home/user/xdg-cache/example"));
}

#[test]
fn a_relative_xdg_cache_home_is_ignored() {
    let vars = [("XDG_CACHE_HOME", "xdg-cache"), ("HOME", "/home/user")];
    if !in_child("a_relative_xdg_cache_home_is_ignored", &vars) {
        return;
    }
    let found = cache_dir("example").unwrap();
    assert_eq!(found, Path::new("/home/user/.cache/example"));
}

#[test]
fn an_empty_xdg_cache_home_is_ignored() {
    let vars = [("XDG_CACHE_HOME", ""), ("HOME", "/home/user")];
    if !in_child("an_empty_xdg_cache_home_is_ignored", &vars) {
        return;
    }
    let found = cache_dir("example").unwrap();
    assert_eq!(found, Path::new("/home/user/.cache/example"));
}

#[test]
fn a_cache_folder_without_home_is_refused() {
    let vars = [("XDG_CACHE_HOME", "/home/user/xdg-cache")];
    if !in_child("a_cache_folder_without_home_is_refused", &vars) {
        return;
    }
    let refused = cache_dir("example").unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::NotFound);
    assert_eq!(
        refused.to_string(),
        "HOME is not set, so example's cache folder can't be found"
    );
}

#[test]
fn a_cache_folder_with_an_empty_home_is_refused() {
    let vars = [("HOME", "")];
    if !in_child("a_cache_folder_with_an_empty_home_is_refused", &vars) {
        return;
    }
    let refused = cache_dir("example").unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::NotFound);
}
