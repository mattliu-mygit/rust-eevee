//! A settings file in TOML that a program reads as JSON and changes key by key, keeping what a
//! person wrote in it: its comments, blank lines, the order of its keys, and every key the
//! program doesn't know. A product's settings form and eevee's config are both such files.
//!
//! Several programs may change one file at once, such as a settings form and a terminal: a
//! [`Settings`] keeps the changes made to it since it was read or last saved, and
//! [`Settings::save`] makes them again to the file as it is then, under a lock on the file's folder, so what another
//! program saved meanwhile stays. Of two changes to one key, the one saved last wins. What a
//! program allows in its file, such as a schema, stays with the program: `save` takes its check.

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::Value as Json;
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

/// A settings file's text, and the changes made to it since it was read or last saved. Its text,
/// as [`Settings::save`] would write it, is its `Display`.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    document: DocumentMut,
    /// Each change since the file was read or last saved, in order: a key and its value.
    edits: Vec<(Vec<String>, Json)>,
    /// The file it was read from or last saved to: the path as given, and as [`same_file_path`]
    /// resolves it.
    origin: Option<(PathBuf, PathBuf)>,
}

impl Settings {
    /// Reads the settings file at `path`. A missing file is empty settings, which saving creates,
    /// with its folders; a link there to a file that is missing is an error. The error says
    /// what couldn't be read or parsed, naming `path`.
    pub fn read(path: &Path) -> io::Result<Settings> {
        let origin = Some((path.to_path_buf(), same_file_path(path)));
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() =>
            {
                return Ok(Settings {
                    origin,
                    ..Settings::default()
                });
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("can't read {}: {error}", path.display()),
                ));
            }
        };
        let document = text.parse().map_err(|error: toml_edit::TomlError| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "can't parse {}: {}",
                    path.display(),
                    error.to_string().trim_end()
                ),
            )
        })?;
        Ok(Settings {
            document,
            edits: Vec::new(),
            origin,
        })
    }

    /// The settings as one JSON object, unsaved changes included: a table is an object, and a
    /// date or time is its TOML text.
    pub fn json(&self) -> Json {
        json(self.document.as_item())
    }

    /// Sets `key`, the names of the tables down to it and then its own, to `value`:
    ///
    /// - `null` removes the key, keeping the comment lines above it: they move to the next key in
    ///   its table, or, after the table's last key, before the next table the file writes, or to
    ///   the file's end. A table that removing empties goes too, unless it or the key had a
    ///   comment.
    /// - An object is merged into the table at `key` member by member, each as `set` would, so a
    ///   form's changes, such as `{"schedule": {"minutes": 30}}`, can be set at once at the empty
    ///   key, the file's top.
    /// - Anything else replaces the value there, keeping the comment beside it; a value equal to
    ///   the one there, of the same type, leaves its line as written. An array of objects is an
    ///   array of inline tables.
    ///
    /// Missing tables on the way are added at the end of the file, and a key on the way that
    /// isn't a table is replaced by one. A value TOML can't hold, such as `null` in an array or an
    /// integer above `i64::MAX`, is refused, and the settings are left as they were.
    pub fn set(&mut self, key: &[&str], value: &Json) -> Result<(), String> {
        let key: Vec<String> = key.iter().map(|part| part.to_string()).collect();
        if key.is_empty() && !value.is_object() {
            return Err("only an object can be set at the top of the settings".to_string());
        }
        check(value, true)?;
        apply(&mut self.document, &key, value);
        self.edits.push((key, value.clone()));
        Ok(())
    }

    /// Writes the settings to `path`, once `check` accepts them as JSON ([`Settings::json`]).
    ///
    /// When `path` is the file they were read from or last saved to, or any file that is there,
    /// it makes the changes since they were read or last saved to the file as it is now, checks
    /// that, and writes it; so a save never replaces a file with what another file, or none,
    /// held. Only where no file is, such as when moving a file, does it write its whole text.
    /// Paths are told apart resolved through every link, the folder's included even before the
    /// folder exists, so two spellings of one file are one file. A lock on the folder, held from
    /// the read to the write, keeps another save, by this program or another, from writing in
    /// between; it is the operating system's, so a program that crashed mid-save holds none. The
    /// file is written whole ([`crate::fs::write_atomic`]), keeping its mode, or its owner's alone
    /// (`0o600`) when it is new. The settings then
    /// hold what was written, and `path` becomes the file they save their changes to.
    ///
    /// The folders `path` names are made as it names them, so a path through a `..` reads back
    /// what was saved; one through a link to nowhere, then `..`, is refused. A link at `path` is
    /// followed, so the file it points to changes and the link stays; a link to a file that
    /// doesn't exist is refused rather than replaced. A file at `path` that can't be read or
    /// parsed is refused, as is what `check` refuses, saying that nothing was written; anything
    /// there that isn't a regular file, or a link to one, such as a folder or a FIFO, is refused
    /// without being opened.
    pub fn save(
        &mut self,
        path: &Path,
        check: impl FnOnce(&Json) -> Result<(), String>,
    ) -> io::Result<()> {
        let given = path.to_path_buf();
        if fs::canonicalize(path).is_err()
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "can't write {}: it is a link to {}, which doesn't exist",
                    path.display(),
                    fs::read_link(path)
                        .map(|target| target.display().to_string())
                        .unwrap_or_else(|_| "nothing".into())
                ),
            ));
        }
        let failed = |what: &str, error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("can't {what} {}: {error}", given.display()),
            )
        };
        // The folders as the path names them, so that a `..` after one that wasn't there reads
        // back through the same path, which the operating system resolves only once it is.
        if let Some(folder) = given
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            fs::create_dir_all(folder).map_err(|error| failed("create the folder of", error))?;
        }
        let path = same_file_path(path);
        let own = self
            .origin
            .as_ref()
            .is_some_and(|(raw, at)| *raw == given || *at == path);
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        // Unlocked when it closes, on every path.
        let lock = File::open(folder).map_err(|error| failed("lock the folder of", error))?;
        lock.lock()
            .map_err(|error| failed("lock the folder of", error))?;
        let refused = |why: String| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("nothing was written: {why}"),
            )
        };
        // Checked without opening it: reading a FIFO would wait for a writer, holding the lock.
        if fs::metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "can't write {}: it isn't a regular file, so nothing was written",
                    given.display()
                ),
            ));
        }
        let mut current = if own || path.symlink_metadata().is_ok() {
            let mut current = Settings::read(&path).map_err(|error| refused(error.to_string()))?;
            for (key, value) in &self.edits {
                apply(&mut current.document, key, value);
            }
            current
        } else {
            Settings {
                document: self.document.clone(),
                ..Settings::default()
            }
        };
        check(&current.json()).map_err(refused)?;
        let mode = std::fs::metadata(&path).map_or(0o600, |old| {
            std::os::unix::fs::PermissionsExt::mode(&old.permissions()) & 0o777
        });
        crate::fs::write_atomic(&path, current.document.to_string().as_bytes(), mode)
            .map_err(|error| failed("write", error))?;
        // Resolved now that the file is there, so it matches however it is named next.
        current.origin = Some((given.clone(), same_file_path(&given)));
        drop(lock);
        *self = current;
        Ok(())
    }
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.document.fmt(f)
    }
}

/// Refuses `value` where TOML can't hold it: a `null` or an object, at `top`, may be set, since
/// `null` removes a key and an object merges into a table, but not inside an array or an inline
/// table, and no integer above `i64::MAX`.
fn check(value: &Json, top: bool) -> Result<(), String> {
    match value {
        Json::Null if !top => Err("TOML has no null, so an array can't hold one".to_string()),
        Json::Number(number) if number.as_i64().is_none() && number.as_u64().is_some() => {
            Err(format!(
                "{number} is above the largest integer TOML holds, {}",
                i64::MAX
            ))
        }
        Json::Array(items) => items.iter().try_for_each(|item| check(item, false)),
        Json::Object(members) => members.values().try_for_each(|member| check(member, top)),
        _ => Ok(()),
    }
}

/// Makes the change [`Settings::set`] describes, already checked, to `document`.
fn apply(document: &mut DocumentMut, key: &[String], value: &Json) {
    if let Json::Object(members) = value {
        for (name, member) in members {
            let mut inner = key.to_vec();
            inner.push(name.clone());
            apply(document, &inner, member);
        }
        return;
    }
    let Some((last, tables)) = key.split_last() else {
        return;
    };
    if value.is_null() {
        remove(document, tables, last);
        return;
    }
    let mut parent = document.as_item_mut();
    for (at, name) in tables.iter().enumerate() {
        // A table on the way holds only the next one, so it needs no header of its own.
        parent = child(parent, name, at + 1 < tables.len());
    }
    let table = parent.as_table_like_mut().expect("child gives a table");
    put(table, last, value);
}

/// The table `key` in the table `parent`, added when missing or not a table: an inline table in
/// an inline table, else a table whose header is left out when `implicit` and it holds nothing
/// but tables.
fn child<'a>(parent: &'a mut Item, key: &str, implicit: bool) -> &'a mut Item {
    let inline = parent.is_inline_table();
    let parent = parent.as_table_like_mut().expect("child is given a table");
    if !parent.get(key).is_some_and(Item::is_table_like) {
        // Put in afresh, not over what was there, whose key's spacing would go into a header.
        parent.remove(key);
        let table = if inline {
            Item::Value(Value::InlineTable(InlineTable::new()))
        } else {
            let mut table = Table::new();
            table.set_implicit(implicit);
            Item::Table(table)
        };
        parent.insert(key, table);
    }
    parent.get_mut(key).expect("the table was just put here")
}

/// Sets `key` in `table` to `value`, keeping the comment and spacing around a value it replaces;
/// a value equal to the one there, of the same type, keeps its line as written, as comments
/// inside an array would otherwise go.
fn put(table: &mut dyn TableLike, key: &str, value: &Json) {
    if let Some(Item::Value(old)) = table.get(key)
        && !old.is_datetime()
        && json_value(old) == *value
    {
        return;
    }
    let new = toml_value(value);
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        None => {
            table.insert(key, Item::Value(new));
        }
    }
}

/// `value`, already checked, as a TOML value.
fn toml_value(value: &Json) -> Value {
    match value {
        Json::String(text) => text.as_str().into(),
        Json::Bool(flag) => (*flag).into(),
        Json::Number(number) => match number.as_i64() {
            Some(integer) => integer.into(),
            None => number.as_f64().unwrap_or_default().into(),
        },
        Json::Array(items) => Value::Array(items.iter().map(toml_value).collect()),
        Json::Object(members) => {
            let mut table = InlineTable::new();
            for (name, member) in members {
                table.insert(name, toml_value(member));
            }
            Value::InlineTable(table)
        }
        Json::Null => unreachable!("check refuses a null where a value goes"),
    }
}

/// A TOML item as JSON.
fn json(item: &Item) -> Json {
    match item {
        Item::None => Json::Null,
        Item::Value(value) => json_value(value),
        Item::Table(table) => Json::Object(
            table
                .iter()
                .map(|(key, item)| (key.to_string(), json(item)))
                .collect(),
        ),
        Item::ArrayOfTables(tables) => Json::Array(
            tables
                .iter()
                .map(|table| {
                    Json::Object(
                        table
                            .iter()
                            .map(|(key, item)| (key.to_string(), json(item)))
                            .collect(),
                    )
                })
                .collect(),
        ),
    }
}

/// A TOML value as JSON; a date or time is its TOML text, and a float JSON can't hold is `null`.
fn json_value(value: &Value) -> Json {
    match value {
        Value::String(text) => Json::from(text.value().as_str()),
        Value::Integer(integer) => Json::from(*integer.value()),
        Value::Float(float) => {
            serde_json::Number::from_f64(*float.value()).map_or(Json::Null, Json::Number)
        }
        Value::Boolean(flag) => Json::from(*flag.value()),
        Value::Datetime(datetime) => Json::from(datetime.value().to_string()),
        Value::Array(items) => Json::Array(items.iter().map(json_value).collect()),
        Value::InlineTable(table) => Json::Object(
            table
                .iter()
                .map(|(key, value)| (key.to_string(), json_value(value)))
                .collect(),
        ),
    }
}

/// Removes `key` from the table at `tables`, as [`Settings::set`] describes for `null`.
fn remove(document: &mut DocumentMut, tables: &[String], key: &str) {
    let mut item = document.as_item_mut();
    for name in tables {
        match item
            .as_table_like_mut()
            .and_then(|table| table.get_mut(name))
        {
            Some(next) if next.is_table_like() => item = next,
            _ => return,
        }
    }
    match item {
        Item::Table(section) => {
            if !section.get(key).is_some_and(Item::is_value) {
                section.remove(key);
                return;
            }
        }
        // An inline table holds no comments to keep.
        other => {
            if let Some(section) = other.as_table_like_mut() {
                section.remove(key);
            }
            return;
        }
    }
    let Some(section) = table_mut(document.as_table_mut(), tables) else {
        return;
    };
    let comment = section
        .key(key)
        .and_then(|key| raw(key.leaf_decor().prefix()))
        .and_then(comment_lines);
    let next = section
        .iter()
        .skip_while(|(name, _)| *name != key)
        .skip(1)
        .find(|(_, item)| item.is_value())
        .map(|(name, _)| name.to_string());
    section.remove(key);
    let Some(comment) = comment else {
        drop_if_bare(document.as_table_mut(), tables);
        return;
    };
    if let Some(next) = next {
        let mut next = section.key_mut(&next).expect("the key is in the table");
        let decor = next.leaf_decor_mut();
        let old = raw(decor.prefix()).unwrap_or_default().to_string();
        decor.set_prefix(comment + &old);
        return;
    }
    let place: Place = tables.iter().map(|name| (name.clone(), None)).collect();
    let order = tables_in_order(document.as_table());
    let Some(target) = order
        .iter()
        .skip_while(|(at, _)| *at != place)
        .skip(1)
        .find(|(_, written)| *written)
        .map(|(at, _)| at.clone())
    else {
        let old = raw(Some(document.trailing())).unwrap_or_default();
        let trailing = comment + old;
        document.set_trailing(trailing);
        return;
    };
    let first = !order
        .iter()
        .take_while(|(at, _)| *at != target)
        .any(|(_, written)| *written);
    let table = table_at(document.as_table_mut(), &target).expect("the table was found");
    let decor = table.decor_mut();
    let old = raw(decor.prefix())
        .map(str::to_string)
        .unwrap_or_else(|| if first { "" } else { "\n" }.to_string());
    decor.set_prefix(comment + &old);
}

/// The table at `tables` below `root`, when each is a table with a header.
fn table_mut<'a>(root: &'a mut Table, tables: &[String]) -> Option<&'a mut Table> {
    let mut table = root;
    for name in tables {
        table = table.get_mut(name)?.as_table_mut()?;
    }
    Some(table)
}

/// Removes the table at `tables` when it holds nothing and has no comment of its own.
fn drop_if_bare(root: &mut Table, tables: &[String]) {
    let Some((last, above)) = tables.split_last() else {
        return;
    };
    let Some(parent) = table_mut(root, above) else {
        return;
    };
    let Some(Item::Table(section)) = parent.get(last) else {
        return;
    };
    let commented = |decor: &toml_edit::Decor| {
        [decor.prefix(), decor.suffix()]
            .into_iter()
            .any(|raw_text| raw(raw_text).is_some_and(|text| text.contains('#')))
    };
    let header = parent.key(last).map(toml_edit::Key::leaf_decor);
    if section.is_empty() && !commented(section.decor()) && !header.is_some_and(commented) {
        parent.remove(last);
    }
}

/// `path` resolved, to tell whether two paths name the same file and to lock and write it:
/// absolute, its longest part that exists resolved through every link, and the rest, which
/// doesn't exist yet, joined to it, a `..` there undoing the part before it, as it will once
/// saving creates the folders. A file there is its own path through every link.
fn same_file_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut missing = Vec::new();
    let mut existing = absolute.clone();
    loop {
        if let Ok(mut resolved) = fs::canonicalize(&existing) {
            for part in missing.iter().rev() {
                match Path::new(part).components().next() {
                    Some(Component::ParentDir) => {
                        resolved.pop();
                    }
                    Some(Component::CurDir) | None => {}
                    Some(_) => resolved.push(part),
                }
            }
            return resolved;
        }
        let Some(last) = existing.components().next_back() else {
            return absolute;
        };
        missing.push(last.as_os_str().to_os_string());
        if !existing.pop() {
            return absolute;
        }
    }
}

/// The text of a parsed decoration.
fn raw(text: Option<&toml_edit::RawString>) -> Option<&str> {
    text?.as_str()
}

/// The whole lines of a key's prefix, when they hold a comment: the text up to its last line
/// break, leaving the key's own indentation.
fn comment_lines(prefix: &str) -> Option<String> {
    let end = prefix.rfind('\n')?;
    let lines = &prefix[..=end];
    lines.contains('#').then(|| lines.to_string())
}

/// Where a table is: the keys from the top, each with its index when it is an array of tables.
type Place = Vec<(String, Option<usize>)>;

/// The document's tables in the order it writes them, as `toml_edit` does, each with whether it
/// writes anything there (a header, or for the top level, a value).
fn tables_in_order(root: &Table) -> Vec<(Place, bool)> {
    fn visit(
        table: &Table,
        place: &mut Place,
        array: bool,
        last: &mut isize,
        out: &mut Vec<(isize, Place, bool)>,
    ) {
        if !table.is_dotted() {
            if let Some(position) = table.position() {
                *last = position;
            }
            let written = if place.is_empty() {
                !table.get_values().is_empty()
            } else {
                array || !(table.is_implicit() && table.get_values().is_empty())
            };
            out.push((*last, place.clone(), written));
        }
        for (key, item) in table.iter() {
            match item {
                Item::Table(child) => {
                    place.push((key.to_string(), None));
                    visit(child, place, false, last, out);
                    place.pop();
                }
                Item::ArrayOfTables(children) => {
                    for (index, child) in children.iter().enumerate() {
                        place.push((key.to_string(), Some(index)));
                        visit(child, place, true, last, out);
                        place.pop();
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    visit(root, &mut Vec::new(), false, &mut 0, &mut out);
    out.sort_by_key(|(position, place, _)| (!place.is_empty(), *position));
    out.into_iter()
        .map(|(_, place, written)| (place, written))
        .collect()
}

/// The table at `place`.
fn table_at<'a>(root: &'a mut Table, place: &[(String, Option<usize>)]) -> Option<&'a mut Table> {
    let mut table = root;
    for (key, index) in place {
        table = match (table.get_mut(key)?, index) {
            (Item::Table(child), None) => child,
            (Item::ArrayOfTables(children), Some(index)) => children.get_mut(*index)?,
            _ => return None,
        };
    }
    Some(table)
}
