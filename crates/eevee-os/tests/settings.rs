//! `settings::Settings`: values set from JSON keep what the file says around them, and a save
//! makes its changes to the file as it is then, under its folder's lock, wherever the path
//! leads.

use std::fs;
use std::path::Path;

use eevee_os::settings::Settings;
use serde_json::{Value, json};
use tempfile::tempdir;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// The names in `folder`, sorted.
fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Saves `settings` to `path` with no check of its own.
fn save(settings: &mut Settings, path: &Path) -> std::io::Result<()> {
    settings.save(path, |_| Ok(()))
}

/// `text` with `change` made to it, as saving writes it.
fn edited(text: &str, change: impl FnOnce(&mut Settings)) -> String {
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, text).unwrap();
    let mut settings = Settings::read(&path).unwrap();
    change(&mut settings);
    save(&mut settings, &path).unwrap();
    read(&path)
}

const HAND_EDITED: &str = r#"# Edited by hand.
interval_minutes = 30   # how often
tags = [
    "a",  # the first
    "b",
]

[review]
# How many at once.
parallel = 2
model = "small"
"#;

#[test]
fn the_files_values_read_as_json() {
    let text = "n = 1\nf = 1.5\nyes = true\nwhen = 1979-05-27\nlist = [1, \"x\"]\n\
                inline = { a = 1 }\n[table]\nk = \"v\"\n[[many]]\ni = 1\n";
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, text).unwrap();
    assert_eq!(
        Settings::read(&path).unwrap().json(),
        json!({"n": 1, "f": 1.5, "yes": true, "when": "1979-05-27", "list": [1, "x"],
               "inline": {"a": 1}, "table": {"k": "v"}, "many": [{"i": 1}]})
    );
}

#[test]
fn setting_values_keeps_comments_and_the_keys_it_doesnt_set() {
    let text = edited(HAND_EDITED, |settings| {
        settings.set(&["interval_minutes"], &json!(15)).unwrap();
        settings.set(&["review", "parallel"], &json!(4)).unwrap();
        settings.set(&["review", "new"], &json!(false)).unwrap();
    });
    assert_eq!(
        text,
        HAND_EDITED.replace("= 30   #", "= 15   #").replace(
            "parallel = 2\nmodel = \"small\"\n",
            "parallel = 4\nmodel = \"small\"\nnew = false\n"
        )
    );
}

#[test]
fn an_object_merges_into_its_table_and_null_removes_a_key() {
    let text = edited(HAND_EDITED, |settings| {
        settings
            .set(
                &[],
                &json!({"review": {"parallel": null, "limits": {"cpus": 2}}, "new": [1, 2]}),
            )
            .unwrap();
    });
    assert_eq!(
        text,
        "# Edited by hand.\ninterval_minutes = 30   # how often\n\
         tags = [\n    \"a\",  # the first\n    \"b\",\n]\nnew = [1, 2]\n\n\
         [review]\n# How many at once.\nmodel = \"small\"\n\n[review.limits]\ncpus = 2\n"
    );
}

#[test]
fn a_value_set_unchanged_keeps_its_line_and_one_of_another_type_doesnt() {
    // A list rewritten would lose the comment inside it.
    let same = edited(HAND_EDITED, |settings| {
        settings.set(&["tags"], &json!(["a", "b"])).unwrap();
    });
    assert_eq!(same, HAND_EDITED);
    let text = "rate = 15.0\n";
    assert_eq!(
        edited(text, |settings| settings
            .set(&["rate"], &json!(15))
            .unwrap()),
        "rate = 15\n"
    );
}

#[test]
fn tables_on_the_way_are_made_and_a_value_there_is_replaced() {
    assert_eq!(
        edited("a = 1\n", |settings| {
            settings
                .set(&["providers", "x", "command"], &json!("p"))
                .unwrap();
            settings.set(&["a", "b"], &json!("c")).unwrap();
        }),
        "[providers.x]\ncommand = \"p\"\n\n[a]\nb = \"c\"\n"
    );
    // In an inline table, what is made is inline too.
    assert_eq!(
        edited("p = { q = 1 }\n", |settings| {
            settings.set(&["p", "r", "s"], &json!(2)).unwrap();
        }),
        "p = { q = 1 , r = { s = 2 } }\n"
    );
}

#[test]
fn what_toml_cant_hold_is_refused_and_changes_nothing() {
    let mut settings = Settings::default();
    for (key, value) in [
        (&["a"][..], json!([1, null])),
        (&["a"][..], json!(u64::MAX)),
        (&["a"][..], json!([{"b": null}])),
        (&[][..], json!(1)),
    ] {
        settings.set(key, &value).unwrap_err();
    }
    assert_eq!(settings.to_string(), "");
    assert_eq!(settings.json(), json!({}));
}

#[test]
fn a_save_keeps_what_another_saved_since_it_was_read() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, HAND_EDITED).unwrap();
    let mut form = Settings::read(&path).unwrap();
    let mut terminal = Settings::read(&path).unwrap();
    form.set(&["review", "model"], &json!("large")).unwrap();
    terminal.set(&["interval_minutes"], &json!(5)).unwrap();
    save(&mut terminal, &path).unwrap();
    // And a change made by hand meanwhile.
    fs::write(&path, "by_hand = true\n".to_string() + &read(&path)).unwrap();
    // The check sees the file as it would be written, both changes in.
    let mut seen = Value::Null;
    form.save(&path, |values| {
        seen = values.clone();
        Ok(())
    })
    .unwrap();
    assert_eq!(seen["interval_minutes"], 5);
    assert_eq!(seen["review"]["model"], "large");
    assert_eq!(seen["by_hand"], true);
    assert_eq!(Settings::read(&path).unwrap().json(), seen);
    assert_eq!(form.json(), seen, "the settings hold what was written");
    assert!(read(&path).contains("# How many at once."));
    assert_eq!(names(folder.path()), ["settings.toml"]);
}

#[test]
fn what_the_check_refuses_is_not_written() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, HAND_EDITED).unwrap();
    let mut settings = Settings::read(&path).unwrap();
    settings.set(&["interval_minutes"], &json!(1)).unwrap();
    let error = settings
        .save(&path, |values| match values["interval_minutes"].as_i64() {
            Some(minutes) if minutes < 5 => Err(format!("interval_minutes: {minutes} is below 5")),
            _ => Ok(()),
        })
        .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("is below 5") && message.contains("nothing was written"),
        "{message}"
    );
    assert_eq!(read(&path), HAND_EDITED);
    assert_eq!(names(folder.path()), ["settings.toml"]);
}

#[test]
fn saves_at_once_all_succeed_and_keep_every_change() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, "a = 1\n").unwrap();
    let threads = 8;
    let rounds = 40;
    let barrier = std::sync::Barrier::new(threads);
    std::thread::scope(|scope| {
        for thread in 0..threads {
            let (path, barrier) = (&path, &barrier);
            scope.spawn(move || {
                for round in 0..rounds {
                    let mut settings = Settings::read(path).unwrap();
                    let key = format!("k{thread}-{round}");
                    settings.set(&["golem", &key], &json!("v")).unwrap();
                    if round == 0 {
                        barrier.wait();
                    }
                    save(&mut settings, path).unwrap();
                }
            });
        }
    });
    let values = Settings::read(&path).unwrap().json();
    for thread in 0..threads {
        for round in 0..rounds {
            assert_eq!(
                values["golem"][format!("k{thread}-{round}")],
                "v",
                "k{thread}-{round} was lost"
            );
        }
    }
    assert_eq!(names(folder.path()), ["settings.toml"]);
}

#[test]
fn saving_through_a_link_writes_the_file_it_points_to() {
    let folder = tempdir().unwrap();
    let target = folder.path().join("settings.toml");
    fs::write(&target, "[p]\nfoo = 1\n").unwrap();
    let link = folder.path().join("link.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut settings = Settings::read(&link).unwrap();
    settings.set(&["p", "review"], &json!("x")).unwrap();
    save(&mut settings, &link).unwrap();
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(read(&target), "[p]\nfoo = 1\nreview = \"x\"\n");
}

#[test]
fn saving_through_a_dangling_link_is_refused_and_keeps_the_link() {
    let folder = tempdir().unwrap();
    let link = folder.path().join("link.toml");
    std::os::unix::fs::symlink(folder.path().join("missing.toml"), &link).unwrap();
    assert!(Settings::read(&link).is_err());
    let mut settings = Settings::default();
    settings.set(&["a"], &json!("b")).unwrap();
    let error = save(&mut settings, &link).unwrap_err();
    assert!(error.to_string().contains("doesn't exist"), "{error}");
    assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(names(folder.path()), ["link.toml"]);
}

#[test]
fn settings_saved_where_no_file_is_write_their_whole_text_there() {
    // Moving a file: settings read from one path are written whole where no file is, and save
    // their later changes to it.
    let folder = tempdir().unwrap();
    let old = folder.path().join("settings.toml");
    fs::write(&old, HAND_EDITED).unwrap();
    let new = folder.path().join("moved/settings.toml");
    let mut settings = Settings::read(&old).unwrap();
    settings.set(&["interval_minutes"], &json!(15)).unwrap();
    save(&mut settings, &new).unwrap();
    assert_eq!(read(&new), HAND_EDITED.replace("= 30   #", "= 15   #"));
    assert_eq!(read(&old), HAND_EDITED);
    // Now `new` is their file: a change saved there meanwhile stays.
    let mut other = Settings::read(&new).unwrap();
    other.set(&["other"], &json!("w")).unwrap();
    save(&mut other, &new).unwrap();
    settings.set(&["interval_minutes"], &json!(20)).unwrap();
    save(&mut settings, &new).unwrap();
    let values = Settings::read(&new).unwrap().json();
    assert_eq!(
        (&values["other"], &values["interval_minutes"]),
        (&json!("w"), &json!(20))
    );
}

#[test]
fn settings_not_read_from_a_file_there_never_replace_it() {
    let folder = tempdir().unwrap();
    let old = folder.path().join("settings.toml");
    fs::write(&old, HAND_EDITED).unwrap();
    let over = folder.path().join("over.toml");
    let there = "# theirs\ninterval_minutes = 1\n[other]\nk = \"v\"\n";
    fs::write(&over, there).unwrap();
    let mut settings = Settings::read(&old).unwrap();
    settings.set(&["interval_minutes"], &json!(15)).unwrap();
    save(&mut settings, &over).unwrap();
    assert_eq!(read(&over), there.replace("= 1\n", "= 15\n"));
    assert_eq!(read(&old), HAND_EDITED);
    assert_eq!(settings.to_string(), read(&over));
    // Settings no file was read into keep what the file holds too.
    let mut fresh = Settings::default();
    fresh.set(&["golem", "image"], &json!("i")).unwrap();
    save(&mut fresh, &over).unwrap();
    let values = Settings::read(&over).unwrap().json();
    assert_eq!(
        (&values["other"]["k"], &values["golem"]["image"]),
        (&json!("v"), &json!("i"))
    );
    // Where no file is, they write what they hold.
    let new = folder.path().join("new.toml");
    let mut fresh = Settings::default();
    fresh.set(&["a"], &json!("b")).unwrap();
    save(&mut fresh, &new).unwrap();
    assert_eq!(read(&new), "a = \"b\"\n");
}

#[test]
fn settings_read_before_their_folder_existed_merge_under_another_spelling() {
    // Read through a link before the file's folder existed, then saved through the real path
    // after another program created the file there: both changes stay.
    let folder = tempdir().unwrap();
    fs::create_dir(folder.path().join("real")).unwrap();
    std::os::unix::fs::symlink(folder.path().join("real"), folder.path().join("link")).unwrap();
    let via_link = folder.path().join("link/app/settings.toml");
    let direct = folder.path().join("real/app/settings.toml");
    let mut late = Settings::read(&via_link).unwrap();
    late.set(&["mine"], &json!("v")).unwrap();
    let mut other = Settings::read(&direct).unwrap();
    other.set(&["theirs"], &json!("v")).unwrap();
    save(&mut other, &direct).unwrap();
    save(&mut late, &direct).unwrap();
    // And the other way: saved first, its folder made, then saved through the link.
    other.set(&["again"], &json!("v")).unwrap();
    save(&mut other, &via_link).unwrap();
    late.set(&["later"], &json!("v")).unwrap();
    save(&mut late, &direct).unwrap();
    let values = Settings::read(&direct).unwrap().json();
    for key in ["mine", "theirs", "again", "later"] {
        assert_eq!(values[key], "v", "{key} lost: {}", read(&direct));
    }
}

#[test]
fn a_save_never_touches_what_is_at_a_temporary_looking_name() {
    // Whatever sits beside the file under a temporary-looking name, such as a folder, a file
    // another tool left, or a link, is left alone.
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    fs::write(&path, "a = \"x\"\n").unwrap();
    fs::create_dir(folder.path().join(".settings.toml.tmp")).unwrap();
    fs::write(folder.path().join(".settings.toml.tmp/inside"), "keep").unwrap();
    fs::write(folder.path().join(".settings.toml.aaaaaa"), "half").unwrap();
    let elsewhere = folder.path().join("elsewhere");
    fs::write(&elsewhere, "keep").unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.path().join(".settings.toml.link")).unwrap();
    let before = names(folder.path());
    for round in 0..4 {
        let mut settings = Settings::read(&path).unwrap();
        settings.set(&["a"], &json!(format!("p{round}"))).unwrap();
        save(&mut settings, &path).unwrap();
        assert_eq!(read(&path), format!("a = \"p{round}\"\n"));
    }
    assert_eq!(read(&elsewhere), "keep");
    assert_eq!(
        read(&folder.path().join(".settings.toml.tmp/inside")),
        "keep"
    );
    assert_eq!(read(&folder.path().join(".settings.toml.aaaaaa")), "half");
    assert_eq!(names(folder.path()), before);
}

#[test]
fn saving_over_a_file_that_cant_be_parsed_writes_nothing_and_says_so() {
    // A save makes its changes to the file there, so it can't save over a file it can't parse;
    // it leaves the file as it is rather than replace what the user wrote.
    let folder = tempdir().unwrap();
    let path = folder.path().join("settings.toml");
    let broken = "a = \"unterminated\n# mine\n";
    fs::write(&path, broken).unwrap();
    let error = Settings::read(&path).unwrap_err();
    assert!(error.to_string().contains("can't parse"), "{error}");
    let mut settings = Settings::default();
    settings.set(&["a"], &json!("b")).unwrap();
    let error = save(&mut settings, &path).unwrap_err().to_string();
    assert!(
        error.contains("can't parse") && error.contains("nothing was written"),
        "{error}"
    );
    assert_eq!(read(&path), broken);
    assert_eq!(names(folder.path()), ["settings.toml"]);
}

#[test]
fn a_save_through_dot_dot_reads_back_through_the_same_path() {
    // The folder before a `..` is made, as the operating system needs it to read the path.
    let folder = tempdir().unwrap();
    fs::write(folder.path().join("settings.toml"), "# mine\n").unwrap();
    let target = folder.path().join("missing/../settings.toml");
    let mut settings = Settings::default();
    settings.set(&["a"], &json!("b")).unwrap();
    save(&mut settings, &target).unwrap();
    assert_eq!(Settings::read(&target).unwrap().json(), json!({"a": "b"}));
    assert_eq!(
        read(&folder.path().join("settings.toml")),
        "a = \"b\"\n# mine\n"
    );
}

#[test]
fn a_save_through_a_dangling_link_then_dot_dot_is_refused() {
    // `link/..` names the folder above where the link points, which doesn't exist, so the save
    // is refused rather than written where the same path can't read it.
    let folder = tempdir().unwrap();
    std::os::unix::fs::symlink(
        folder.path().join("other/not/yet"),
        folder.path().join("link"),
    )
    .unwrap();
    let target = folder.path().join("link/../settings.toml");
    let mut settings = Settings::default();
    settings.set(&["a"], &json!("b")).unwrap();
    assert!(save(&mut settings, &target).is_err());
    assert_eq!(names(folder.path()), ["link"]);
}

#[test]
fn saving_over_a_fifo_is_refused_without_opening_it() {
    // Opening a FIFO waits for a writer, so a save that read one would hang, holding the
    // folder's lock against every other save there.
    use std::os::unix::fs::FileTypeExt;

    let folder = tempdir().unwrap();
    let fifo = folder.path().join("settings.toml");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a valid C string for the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sent, received) = std::sync::mpsc::channel();
    let target = fifo.clone();
    std::thread::spawn(move || {
        let mut settings = Settings::default();
        settings.set(&["a"], &json!("b")).unwrap();
        sent.send(save(&mut settings, &target)).unwrap();
    });
    let saved = received.recv_timeout(std::time::Duration::from_secs(5));
    if saved.is_err() {
        // Free the hung save before failing.
        drop(fs::OpenOptions::new().write(true).open(&fifo));
    }
    let error = saved.expect("the save hung on the FIFO").unwrap_err();
    assert!(
        error.to_string().contains("isn't a regular file"),
        "{error}"
    );
    assert!(fifo.symlink_metadata().unwrap().file_type().is_fifo());
    let mut other = Settings::default();
    other.set(&["a"], &json!("b")).unwrap();
    save(&mut other, &folder.path().join("other.toml")).unwrap();
}

#[test]
fn a_file_name_as_long_as_the_system_takes_still_saves() {
    // The temporary file's name holds the file's, cut to fit.
    let folder = tempdir().unwrap();
    let path = folder.path().join("c".repeat(250) + ".toml");
    fs::write(&path, "x = 1\n").unwrap();
    let mut settings = Settings::default();
    settings.set(&["a"], &json!("b")).unwrap();
    save(&mut settings, &path).unwrap();
    assert_eq!(read(&path), "x = 1\na = \"b\"\n");
    assert_eq!(names(folder.path()).len(), 1, "no temporary file is left");
}
