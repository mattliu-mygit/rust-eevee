//! A repository's starter environment file, from the files on its default branch: what a product
//! writes for a repository that has none, for the user to check, rather than leave them to write
//! one from nothing.
//!
//! For each ecosystem whose lockfiles it finds ([`Tool::for_lockfile`]), the file gets a setup
//! step installing the projects a change touches (`where` left at `changed`), its public
//! registry hosts in `setup_network` ([`Tool::hosts`]), and a store: a lockfile glob of each name
//! found (`go.sum` for Go, whose `go.mod` marks the project), the steps' caches (`.cache`) and each
//! JavaScript project's `node_modules` and Python project's `.venv` as archives, pruned, and 2
//! kept. Lockfiles under a skipped folder ([`crate::skipped_folder`]: vendored or generated
//! folders, test fixtures, test data, and examples) are left out, by the rule the steps and store
//! builds share, as are those whose path the file can't name, such as one with a control
//! character, which git allows. Work environments reach no host (`work_network` off).
//!
//! The image is the caller's: a product passes its default image, or [`IMAGE_PLACEHOLDER`] for
//! the user to replace. The file's `generated` key says who wrote it and what to check, and that
//! a private registry's host and token are for the user to add, which no lockfile shows; a
//! product reading the file takes `generated` out ([`crate::shared::read_environment`]) and, while
//! it is there, says the file is unchecked, such as when its setup fails. Deleting the key says
//! the user checked it. A starter never replaces a file ([`Starter::write_new`]), so it never
//! writes over an edit.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use serde_json::{Value, json};

use crate::file::{EnvironmentFile, Format};
use crate::steps::Tool;
use crate::stores::Git;

/// The image a starter names when the caller has none, for the user to replace.
pub const IMAGE_PLACEHOLDER: &str = "registry.example.com/example-org/image:1";

/// A starter environment file ([`starter`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Starter {
    /// The file as it is written, `generated` included.
    pub value: Value,
    /// The file as a product reads it.
    pub file: EnvironmentFile,
    /// The ecosystems whose lockfiles it found, in [`Tool::ALL`]'s order; none when the files hold
    /// no lockfile a step installs from, and the file then has no setup and no store.
    pub tools: Vec<Tool>,
}

/// The starter environment file of repo (`owner/name`), whose default branch holds files (paths
/// relative to its top), naming image, written by writer, such as `Whooper`, which its
/// `generated` note names.
pub fn starter(files: &[String], image: &str, repo: &str, writer: &str) -> Starter {
    let mut tools: BTreeSet<Tool> = BTreeSet::new();
    let mut lockfiles: BTreeSet<String> = BTreeSet::new();
    let mut archive: BTreeSet<String> = BTreeSet::new();
    for file in files {
        // A path the file can't name, such as one with a control character, which git allows,
        // is left out like a skipped folder's.
        if !crate::steps::plain_relative(file) || crate::in_skipped_folder(file) {
            continue;
        }
        let (dir, name) = file.rsplit_once('/').unwrap_or(("", file.as_str()));
        let Some(tool) = Tool::for_lockfile(name) else {
            continue;
        };
        tools.insert(tool);
        // Go's lockfile is go.sum, beside the go.mod that marks the project.
        let lockfile = match tool {
            Tool::Go => "go.sum",
            _ => name,
        };
        lockfiles.insert(format!("**/{lockfile}"));
        let under = |folder: &str| match dir {
            "" => format!("{}/{folder}", crate::stores::CHECKOUT),
            dir => format!("{}/{dir}/{folder}", crate::stores::CHECKOUT),
        };
        let folder = match tool {
            Tool::Npm | Tool::Pnpm | Tool::Yarn | Tool::Bun => Some(under("node_modules")),
            Tool::Uv | Tool::Pip => Some(under(".venv")),
            Tool::Go | Tool::Cargo => None,
        };
        // A folder the store may not archive, such as one under the checkout's `.git`, isn't.
        archive.extend(folder.filter(|f| crate::stores::archive_allowed(f)));
    }
    let generated = json!({
        "note": format!("{writer} wrote this file for {repo} from the lockfiles on its default branch. Check its image, setup, hosts, and store, then delete this key: {writer} never writes the file again, and while the key is here, work whose setup fails says {writer} wrote it."),
        "private_registries": format!("{writer} can't tell whether the setup needs a private package registry. If it does, add the registry's host to setup_network's hosts and a setup secret for its token, such as \"setup_secrets\": [{{\"name\": \"NPM_TOKEN\", \"from\": \"keychain\", \"service\": \"<service>\", \"account\": \"<account>\"}}], and name it in the step that installs from it, as {{\"uses\": \"npm\", \"token\": \"NPM_TOKEN\"}}; eevee's README, \"Setup secrets\", has recipes."),
    });
    let value = match tools.is_empty() {
        true => json!({
            "generated": generated,
            "image": image,
            "work_network": {"mode": "off"},
        }),
        false => {
            let steps: Vec<Value> = tools.iter().map(|t| json!({"uses": t.name()})).collect();
            let hosts: BTreeSet<&str> = tools
                .iter()
                .flat_map(|t| t.hosts().iter().copied())
                .collect();
            let mut archive: Vec<String> = archive.into_iter().collect();
            archive.insert(0, ".cache".into());
            json!({
                "generated": generated,
                "image": image,
                "setup": {"steps": steps},
                "setup_network": {"mode": "allow", "hosts": hosts},
                "work_network": {"mode": "off"},
                "store": {
                    "lockfiles": lockfiles,
                    "keep": 2,
                    "archive": archive,
                    "prune": true,
                },
            })
        }
    };
    let mut read = value.clone();
    read.as_object_mut().expect("an object").remove("generated");
    let file = EnvironmentFile::parse(&read.to_string(), &Format::default())
        .expect("a starter file reads back");
    Starter {
        value,
        file,
        tools: tools.into_iter().collect(),
    }
}

impl Starter {
    /// The file's text, as written.
    pub fn text(&self) -> String {
        serde_json::to_string_pretty(&self.value).expect("JSON values encode") + "\n"
    }

    /// Writes the file at path, making its folder, but never over a file there, even one that
    /// appeared meanwhile, which fails saying so.
    pub fn write_new(&self, path: &Path) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("couldn't write {}: {e}", path.display());
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(failed)?;
        }
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "{} exists already; a starter file is written only where there is none, so move it aside first to start over",
                    path.display()
                ));
            }
            Err(e) => return Err(failed(e)),
        };
        file.write_all(self.text().as_bytes()).map_err(failed)
    }
}

/// The files commit holds in git's clone, paths relative to its top, which git lists from the
/// commit's folders alone, so a blob-less clone needs no file's contents.
pub fn files_at(git: &Git, commit: &str) -> Result<Vec<String>, String> {
    let listed = git.run(&["ls-tree", "-r", "-z", "--name-only", commit], None)?;
    Ok(listed
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}

/// The files of the default branch as git's clone last fetched it (origin's `HEAD`, else the
/// clone's own), without asking the remote: [`files_at`] of the newest commit,
/// [`Git::default_head`], asks it.
pub fn default_branch_files(git: &Git) -> Result<Vec<String>, String> {
    files_at(git, "refs/remotes/origin/HEAD").or_else(|_| files_at(git, "HEAD"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_starter_file_installs_each_ecosystem_and_reaches_its_registries() {
        let made = starter(
            &files(&[
                "go.mod",
                "go.sum",
                "web/bun.lock",
                "web/package.json",
                "tools/py/uv.lock",
                "vendor/x/package-lock.json",
                "web/node_modules/y/yarn.lock",
                "skills/review/evals/fixtures/case-1/uv.lock",
                "web/__fixtures__/app/package-lock.json",
                "pkg/test-data/go.sum",
                "examples/demo/Cargo.lock",
                "docs/Sample/pnpm-lock.yaml",
                "README.md",
            ]),
            "registry.example.com/tools:2",
            "example-org/widgets",
            "Example Tool",
        );
        let file = &made.value;
        assert_eq!(file["image"], "registry.example.com/tools:2");
        let note = file["generated"]["note"].as_str().unwrap();
        assert!(
            note.starts_with("Example Tool wrote this file for example-org/widgets"),
            "{note}"
        );
        assert!(
            file["generated"]["private_registries"]
                .as_str()
                .unwrap()
                .contains("setup_secrets"),
            "{file}"
        );
        assert_eq!(
            file["setup"],
            json!({"steps": [{"uses": "bun"}, {"uses": "go"}, {"uses": "uv"}]})
        );
        assert_eq!(made.tools, [Tool::Bun, Tool::Go, Tool::Uv]);
        assert_eq!(
            file["setup_network"]["hosts"],
            json!([
                "files.pythonhosted.org",
                "proxy.golang.org",
                "pypi.org",
                "registry.npmjs.org",
                "storage.googleapis.com",
                "sum.golang.org"
            ])
        );
        assert_eq!(
            file["store"]["lockfiles"],
            json!(["**/bun.lock", "**/go.sum", "**/uv.lock"])
        );
        assert_eq!(
            file["store"]["archive"],
            json!([".cache", "head/tools/py/.venv", "head/web/node_modules"])
        );
        let store = made.file.store.as_ref().unwrap();
        assert!(store.prune && store.keep == 2);
        // The text written is the value, generated included.
        let read: Value = serde_json::from_str(&made.text()).unwrap();
        assert_eq!(&read, file);
    }

    #[test]
    fn a_repo_with_no_lockfile_gets_no_setup() {
        let made = starter(
            &files(&["README.md", "vendor/go.mod"]),
            IMAGE_PLACEHOLDER,
            "o/r",
            "eevee-env",
        );
        assert!(made.value["setup"].is_null() && made.tools.is_empty());
        assert!(made.file.setup.is_none() && made.file.store.is_none());
        assert_eq!(made.file.image, IMAGE_PLACEHOLDER);
    }

    #[test]
    fn a_path_the_file_cant_name_is_left_out() {
        let made = starter(
            &files(&[
                "web\napp/package-lock.json",
                "bad\u{7f}/uv.lock",
                "tab\there/go.sum",
                "/abs/bun.lock",
                "a//b/yarn.lock",
                ".git/package-lock.json",
                "api/package-lock.json",
            ]),
            IMAGE_PLACEHOLDER,
            "o/r",
            "eevee-env",
        );
        assert_eq!(made.tools, [Tool::Npm]);
        assert_eq!(
            made.value["store"]["lockfiles"],
            json!(["**/package-lock.json"])
        );
        assert_eq!(
            made.value["store"]["archive"],
            json!([".cache", "head/api/node_modules"])
        );
    }
}
