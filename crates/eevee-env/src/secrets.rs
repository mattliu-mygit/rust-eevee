//! Setup secrets: what `setup_secrets` lists, and making the values on the product's machine.
//!
//! Each entry is the name of a secret the provider holds, or an object whose `from` says where
//! the product finds the value before each setup:
//!
//! ```json
//! ["READ_TOKEN",
//!  {"name": "NPM_TOKEN", "from": "command", "command": ["example-cli", "token", "print"]},
//!  {"name": "AZURE_TOKEN", "from": "command", "command": ["az", "account", "get-access-token"],
//!   "json_field": "accessToken"},
//!  {"name": "REGISTRY_TOKEN", "from": "keychain", "service": "example-registry", "account": "ci"},
//!  {"name": "PIP_TOKEN", "from": "env", "variable": "PIP_TOKEN"},
//!  {"name": "CARGO_TOKEN", "from": "file", "path": "~/.config/example/token"}]
//! ```
//!
//! - `command` runs the argv without a shell; its output, trimmed, is the value, or the string at
//!   `json_field` (a dotted path, such as `credentials.token`) of its JSON output. An object with
//!   `command` and no `from`, `{"name", "command", "fix"}`, is this source.
//! - `keychain` reads the macOS Keychain's generic password with that service and account.
//! - `env` reads a variable of the product's own environment.
//! - `file` reads a file, `/`-absolute or under `~/`, that only its owner, the user running the
//!   product, may read or write (mode 0600 or 0400): its content, trimmed.
//!
//! Every entry may hold `fix`, saying how to mend a source that fails, such as "sign in with
//! example-cli login". A value is one line of at least [`SHORTEST`] characters, so a product can
//! find and replace it in output ([`Minted::hide`]).
//!
//! [`Minter::mint`] makes the values in memory, each within its time limit, and never prints or
//! logs one: a failure says why without what the source printed on its standard output.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::file::Error;
use eevee_sandbox::spawn::Spawn;

/// The shortest value a secret made on the product's machine may have: shorter text turns up in
/// output by chance, so it couldn't be replaced safely.
pub const SHORTEST: usize = 8;

/// How long a source may take, when the [`Minter`] says nothing else.
pub const MINT_LIMIT: Duration = Duration::from_secs(60);

/// The most a secret's source may print or a secret's file may hold.
const MOST_BYTES: usize = 1 << 20;

/// A setup secret: the variable the setup gets, and where its value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupSecret {
    /// The variable's name, such as `NPM_TOKEN`.
    pub name: String,
    pub source: SecretSource,
    /// How to mend a source that fails.
    pub fix: Option<String>,
}

impl SetupSecret {
    /// Whether the provider holds this secret, rather than the product making it.
    pub fn is_provider(&self) -> bool {
        self.source == SecretSource::Provider
    }
}

/// Where a setup secret's value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretSource {
    /// The provider holds a secret of this name.
    Provider,
    /// A program's output, or the string at `json_field` of its JSON output.
    Command {
        argv: Vec<String>,
        json_field: Option<String>,
    },
    /// The macOS Keychain's generic password with this service and account.
    Keychain { service: String, account: String },
    /// A variable of the product's environment.
    Env { variable: String },
    /// A file only its owner may read, as written: `/`-absolute or under `~/`.
    File { path: String },
}

impl SecretSource {
    /// Names the source without its value, for messages: `command example-cli`, `keychain
    /// service example`, `variable X`, `file ~/t`.
    pub fn describe(&self) -> String {
        match self {
            SecretSource::Provider => "the provider".into(),
            SecretSource::Command { argv, .. } => format!("command {}", argv[0]),
            SecretSource::Keychain { service, account } => {
                format!("the Keychain item with service {service} and account {account}")
            }
            SecretSource::Env { variable } => format!("variable {variable}"),
            SecretSource::File { path } => format!("file {path}"),
        }
    }
}

/// What setup_secrets must be.
pub(crate) const SECRETS: &str = r#"setup_secrets must list secrets: each the name of one the provider holds, or {"name": ..., "from": ..., "fix": ...} with from "command" ("command": [argv...], optional "json_field"), "keychain" ("service", "account"), "env" ("variable"), or "file" ("path", absolute or under ~/), where an object with command and no from is from "command"; fix, if given, says how to mend a source that fails; each name a variable's, such as "NPM_TOKEN", and named once"#;

/// Whether name is a variable's name.
pub(crate) fn variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The setup_secrets entries, or SECRETS.
pub(crate) fn parse_all(entries: &[Value]) -> Result<Vec<SetupSecret>, Error> {
    let mut seen = std::collections::BTreeSet::new();
    let mut secrets = Vec::new();
    for entry in entries {
        let secret = parse(entry).ok_or_else(|| Error::new(SECRETS))?;
        if !variable_name(&secret.name) || !seen.insert(secret.name.clone()) {
            return Err(Error::new(SECRETS));
        }
        secrets.push(secret);
    }
    Ok(secrets)
}

fn parse(entry: &Value) -> Option<SetupSecret> {
    let object = match entry {
        Value::String(name) => {
            return Some(SetupSecret {
                name: name.clone(),
                source: SecretSource::Provider,
                fix: None,
            });
        }
        Value::Object(object) => object,
        _ => return None,
    };
    let text = |key: &str| -> Option<String> {
        object
            .get(key)?
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
    };
    let fix = match object.get("fix") {
        None => None,
        Some(_) => Some(text("fix")?),
    };
    let from = match object.get("from") {
        None if object.contains_key("command") => "command".to_string(),
        None => return None,
        Some(_) => text("from")?,
    };
    let (keys, source): (&[&str], SecretSource) = match from.as_str() {
        "command" => {
            let argv = match object.get("command") {
                Some(Value::Array(argv)) if !argv.is_empty() => argv
                    .iter()
                    .map(|a| {
                        a.as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(String::from)
                    })
                    .collect::<Option<Vec<_>>>()?,
                _ => return None,
            };
            let json_field = match object.get("json_field") {
                None => None,
                Some(_) => {
                    Some(text("json_field").filter(|f| f.split('.').all(|p| !p.is_empty()))?)
                }
            };
            (
                &["command", "json_field"],
                SecretSource::Command { argv, json_field },
            )
        }
        "keychain" => (
            &["service", "account"],
            SecretSource::Keychain {
                service: text("service")?,
                account: text("account")?,
            },
        ),
        "env" => (
            &["variable"],
            SecretSource::Env {
                variable: text("variable").filter(|v| variable_name(v))?,
            },
        ),
        "file" => (
            &["path"],
            SecretSource::File {
                path: text("path").filter(|p| p.starts_with('/') || p.starts_with("~/"))?,
            },
        ),
        _ => return None,
    };
    let known = |k: &str| ["name", "from", "fix"].contains(&k) || keys.contains(&k);
    if !object.keys().all(|k| known(k)) {
        return None;
    }
    Some(SetupSecret {
        name: text("name")?,
        source,
        fix,
    })
}

/// A secret's value, which its `Debug` never shows.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    /// A value the product holds already, such as one made by a source of its own, or why it
    /// can't be one: a value is one line, since [`Minted::lines`] writes a `NAME=value` line per
    /// secret for the steps that read them, and at least [`SHORTEST`] characters, so it can be
    /// replaced in output. The reason never holds the value.
    pub fn new(value: &str) -> Result<SecretValue, String> {
        if value.contains(['\n', '\r', '\0']) {
            return Err("it is more than one line".into());
        }
        if value.chars().count() < SHORTEST {
            return Err(format!("it is shorter than {SHORTEST} characters"));
        }
        Ok(SecretValue(value.to_string()))
    }

    /// The value itself, for the setup's environment alone.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue([hidden])")
    }
}

/// The values made for one setup, as (name, value), in the file's order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Minted(pub Vec<(String, SecretValue)>);

impl Minted {
    /// text with each value, whole and as a JSON string escapes it, replaced by `[setup secret
    /// NAME]`, longest first.
    pub fn hide(&self, text: &str) -> String {
        let mut found: Vec<(String, &str)> = Vec::new();
        for (name, value) in &self.0 {
            let value = value.expose();
            found.push((value.to_string(), name));
            let json = serde_json::to_string(value).unwrap_or_default();
            let json = json.trim_matches('"');
            if json != value {
                found.push((json.to_string(), name));
            }
        }
        found.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        let mut text = text.to_string();
        for (value, name) in found {
            if value.len() >= SHORTEST {
                text = text.replace(&value, &format!("[setup secret {name}]"));
            }
        }
        text
    }

    /// `NAME=value` lines, for a step that reads the values on its standard input.
    pub fn lines(&self) -> Vec<u8> {
        self.0
            .iter()
            .map(|(name, value)| format!("{name}={}\n", value.expose()))
            .collect::<String>()
            .into_bytes()
    }
}

/// A secret that couldn't be made, why, and how to mend it. Its text never holds the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintFailure {
    pub name: String,
    /// Where the value was to come from ([`SecretSource::describe`]).
    pub source: String,
    pub why: String,
    pub fix: Option<String>,
}

impl fmt::Display for MintFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "couldn't make setup secret {} from {}: {}",
            self.name, self.source, self.why
        )?;
        match &self.fix {
            Some(fix) => write!(f, "; {fix}"),
            None => Ok(()),
        }
    }
}

/// What [`Minter::mint`] made: the values, and the secrets it couldn't make, which a product
/// reports and leaves out, so the setup runs without them as it would without a provider's
/// secret.
#[derive(Debug, Default)]
pub struct Minting {
    pub minted: Minted,
    pub failures: Vec<MintFailure>,
}

/// Makes setup secrets' values on the product's machine.
#[derive(Clone, Debug)]
pub struct Minter {
    /// How long each source may take; a command still running then is killed with everything it
    /// started.
    pub limit: Duration,
    /// The program that reads the Keychain: `/usr/bin/security`. Tests give a stand-in.
    pub keychain: PathBuf,
    /// The variables `env` reads; none means the product's own environment.
    pub variables: Option<BTreeMap<String, String>>,
    /// The folder `~/` means; none means `$HOME`.
    pub home: Option<PathBuf>,
}

impl Default for Minter {
    fn default() -> Minter {
        Minter {
            limit: MINT_LIMIT,
            keychain: PathBuf::from("/usr/bin/security"),
            variables: None,
            home: None,
        }
    }
}

impl Minter {
    /// Makes each secret that isn't the provider's, in order.
    pub fn mint(&self, secrets: &[SetupSecret]) -> Minting {
        let mut minting = Minting::default();
        for secret in secrets.iter().filter(|s| !s.is_provider()) {
            match self.value(&secret.source) {
                Ok(value) => minting.minted.0.push((secret.name.clone(), value)),
                Err(why) => minting.failures.push(MintFailure {
                    name: secret.name.clone(),
                    source: secret.source.describe(),
                    why,
                    fix: secret.fix.clone(),
                }),
            }
        }
        minting
    }

    /// One source's value, or why there is none.
    pub fn value(&self, source: &SecretSource) -> Result<SecretValue, String> {
        let raw = match source {
            SecretSource::Provider => return Err("the provider holds it".into()),
            SecretSource::Command { argv, json_field } => {
                let out = run(argv, self.limit)?;
                match json_field {
                    None => out,
                    Some(field) => pick(&out, field)?,
                }
            }
            SecretSource::Keychain { service, account } => {
                let argv = [
                    self.keychain.to_string_lossy().into_owned(),
                    "find-generic-password".into(),
                    "-s".into(),
                    service.clone(),
                    "-a".into(),
                    account.clone(),
                    "-w".into(),
                ];
                run(&argv, self.limit).map_err(|why| match why.starts_with("it exited 44") {
                    true => "the Keychain holds no such item".into(),
                    false => why,
                })?
            }
            SecretSource::Env { variable } => {
                let value = match &self.variables {
                    Some(variables) => variables.get(variable).cloned(),
                    None => std::env::var(variable).ok(),
                };
                value
                    .filter(|v| !v.trim().is_empty())
                    .ok_or("it isn't set")?
            }
            SecretSource::File { path } => self.read_file(path)?,
        };
        SecretValue::new(raw.trim())
    }

    /// The file's content, refused unless it is a file only its owner, this user, may use.
    fn read_file(&self, path: &str) -> Result<String, String> {
        let path = match path.strip_prefix("~/") {
            Some(rest) => {
                let home = match &self.home {
                    Some(home) => home.clone(),
                    None => std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .ok_or("HOME isn't set")?,
                };
                home.join(rest)
            }
            None => PathBuf::from(path),
        };
        let shown = path.display();
        let meta = std::fs::metadata(&path).map_err(|e| format!("can't read {shown}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{shown} isn't a file"));
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "{shown} has mode {mode:04o}, which lets other users read or change it; run chmod 600 on it"
            ));
        }
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me {
            return Err(format!("{shown} belongs to another user"));
        }
        if meta.len() > MOST_BYTES as u64 {
            return Err(format!("{shown} is larger than {MOST_BYTES} bytes"));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("can't read {shown}: {e}"))?;
        String::from_utf8(bytes).map_err(|_| format!("{shown} isn't UTF-8 text"))
    }
}

/// The string at the dotted path field of out's JSON.
fn pick(out: &str, field: &str) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(out).map_err(|_| "its output isn't JSON".to_string())?;
    let mut at = &value;
    for part in field.split('.') {
        at = at
            .as_object()
            .and_then(|o: &Map<String, Value>| o.get(part))
            .ok_or_else(|| format!("its JSON has no field {field}"))?;
    }
    at.as_str()
        .map(String::from)
        .ok_or_else(|| format!("its JSON's {field} isn't a string"))
}

/// Runs argv without a shell, its standard input empty, in a process group of its own, which is
/// killed if it runs past limit, and returns its standard output, or why not: why never holds
/// what it printed there. Output a process it left running still holds open is waited for a
/// second at most.
fn run(argv: &[String], limit: Duration) -> Result<String, String> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command
        .spawn_locked()
        .map_err(|e| format!("couldn't start it: {e}"))?;
    let read = |from: Box<dyn Read + Send>| {
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = from.take(MOST_BYTES as u64 + 1).read_to_end(&mut bytes);
            let _ = send.send(bytes);
        });
        receive
    };
    let out = read(Box::new(child.stdout.take().expect("piped")));
    let err = read(Box::new(child.stderr.take().expect("piped")));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        // It and whatever it started go, so nothing holds its output open. The child isn't
        // reaped yet, so its group id is still its own.
        // SAFETY: killpg with the child's own group id, which process_group(0) made.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        let _ = child.wait();
        return Err(format!(
            "it didn't end within {} seconds",
            limit.as_secs_f64()
        ));
    };
    let wait = Duration::from_secs(1);
    let out = out.recv_timeout(wait).unwrap_or_default();
    let err = err.recv_timeout(wait).unwrap_or_default();
    if out.len() > MOST_BYTES {
        return Err(format!("it printed more than {MOST_BYTES} bytes"));
    }
    let out = String::from_utf8(out).map_err(|_| "it printed something that isn't UTF-8")?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let said = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        let said: String = said.trim().chars().take(200).collect();
        let printed = out.trim();
        let code = match status.code() {
            Some(code) => format!("it exited {code}"),
            None => "a signal stopped it".into(),
        };
        // A line holding what it printed, which may be the value, is left out.
        return Err(
            match said.is_empty() || !printed.is_empty() && said.contains(printed) {
                true => code,
                false => format!("{code}: {said}"),
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_list(text: &str) -> Result<Vec<SetupSecret>, Error> {
        let value: Value = serde_json::from_str(text).unwrap();
        parse_all(value.as_array().unwrap())
    }

    #[test]
    fn a_secret_is_a_providers_name_or_a_source_with_from() {
        let secrets = parse_list(
            r#"["T", {"name": "M", "command": ["mint", "--ttl", "60"]},
                {"name": "N", "command": ["n"], "fix": "sign in with n login"},
                {"name": "C", "from": "command", "command": ["c"], "json_field": "a.b"},
                {"name": "K", "from": "keychain", "service": "s", "account": "a"},
                {"name": "E", "from": "env", "variable": "SOME_VAR"},
                {"name": "F", "from": "file", "path": "~/t", "fix": "write it"}]"#,
        )
        .unwrap();
        let sources: Vec<_> = secrets.iter().map(|s| s.source.clone()).collect();
        assert_eq!(
            sources,
            [
                SecretSource::Provider,
                SecretSource::Command {
                    argv: vec!["mint".into(), "--ttl".into(), "60".into()],
                    json_field: None
                },
                SecretSource::Command {
                    argv: vec!["n".into()],
                    json_field: None
                },
                SecretSource::Command {
                    argv: vec!["c".into()],
                    json_field: Some("a.b".into())
                },
                SecretSource::Keychain {
                    service: "s".into(),
                    account: "a".into()
                },
                SecretSource::Env {
                    variable: "SOME_VAR".into()
                },
                SecretSource::File { path: "~/t".into() },
            ]
        );
        assert_eq!(secrets[2].fix.as_deref(), Some("sign in with n login"));
        assert_eq!(secrets[6].fix.as_deref(), Some("write it"));
    }

    #[test]
    fn a_secret_not_as_the_docs_say_is_refused() {
        for secrets in [
            r#"[""]"#,
            r#"["A-B"]"#,
            r#"["T", "T"]"#,
            r#"["T", {"name": "T", "command": ["m"]}]"#,
            r#"[{"name": "M"}]"#,
            r#"[{"name": "M", "command": []}]"#,
            r#"[{"name": "M", "command": "mint"}]"#,
            r#"[{"name": "M", "command": ["mint", ""]}]"#,
            r#"[{"command": ["mint"]}]"#,
            r#"[{"name": "M", "command": ["mint"], "fix": ""}]"#,
            r#"[{"name": "M", "command": ["mint"], "shell": true}]"#,
            r#"[{"name": "M", "command": ["mint"], "json_field": "a..b"}]"#,
            r#"[{"name": "M", "from": "command"}]"#,
            r#"[{"name": "M", "from": "keychain", "service": "s"}]"#,
            r#"[{"name": "M", "from": "keychain", "service": "s", "account": "a", "command": ["x"]}]"#,
            r#"[{"name": "M", "from": "env", "variable": "A-B"}]"#,
            r#"[{"name": "M", "from": "file", "path": "relative/t"}]"#,
            r#"[{"name": "M", "from": "vault", "path": "/t"}]"#,
            r#"[{"name": "M", "from": "env", "variable": "V", "json_field": "x"}]"#,
            r#"[1]"#,
        ] {
            let e = parse_list(secrets).unwrap_err();
            assert!(
                e.message.contains("setup_secrets must list secrets"),
                "{secrets}: {}",
                e.message
            );
        }
    }

    #[test]
    fn hide_replaces_values_and_their_json_forms_but_not_short_text() {
        let minted = Minted(vec![
            ("A".into(), SecretValue("abc\"defgh".into())),
            ("B".into(), SecretValue("abc\"defgh-longer".into())),
        ]);
        assert_eq!(
            minted.hide(r#"x abc"defgh-longer y abc\"defgh z abc"#),
            "x [setup secret B] y [setup secret A] z abc"
        );
        assert_eq!(format!("{:?}", minted.0[0].1), "SecretValue([hidden])");
        assert_eq!(
            Minted(vec![("A".into(), SecretValue("v".into()))]).lines(),
            b"A=v\n"
        );
    }

    #[test]
    fn a_value_is_one_line_of_at_least_8_characters() {
        assert!(SecretValue::new("long-enough").is_ok());
        for (value, why) in [
            ("x1y2", "shorter than 8"),
            ("first-line\nsecond-line", "more than one line"),
            ("value-with\rreturn", "more than one line"),
            ("value-with\0nul-byte", "more than one line"),
        ] {
            let e = SecretValue::new(value).unwrap_err();
            assert!(e.contains(why), "{e}");
            assert!(!e.contains(value), "{e}");
        }
    }

    #[test]
    fn pick_finds_a_string_at_a_dotted_path() {
        assert_eq!(pick(r#"{"a": {"b": "x"}}"#, "a.b").unwrap(), "x");
        assert_eq!(pick("nope", "a").unwrap_err(), "its output isn't JSON");
        assert_eq!(
            pick(r#"{"a": 1}"#, "a").unwrap_err(),
            "its JSON's a isn't a string"
        );
        assert_eq!(
            pick(r#"{"a": 1}"#, "b").unwrap_err(),
            "its JSON has no field b"
        );
    }
}
