//! Braintrust settings from the process environment and `.env.braintrust`.
//!
//! Shared by this crate and `braintrust-sdk-rust`. Not a stable API.
//!
//! Each setting resolves as: caller option, then a nonblank process
//! environment value, then the nearest `.env.braintrust` for allowlisted
//! variables, then the default. Nothing here modifies the process environment.

use std::collections::HashMap;
use std::env::{self, VarError};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::{fmt, fs, io};

pub const API_KEY: &str = "BRAINTRUST_API_KEY";
/// Read from the process environment only, never from `.env.braintrust`.
pub const INGEST_KEY: &str = "BRAINTRUST_INGEST_KEY";
pub const API_URL: &str = "BRAINTRUST_API_URL";
pub const APP_URL: &str = "BRAINTRUST_APP_URL";
pub const ORG_NAME: &str = "BRAINTRUST_ORG_NAME";
pub const PROJECT: &str = "BRAINTRUST_PROJECT";
pub const PROJECT_ID: &str = "BRAINTRUST_PROJECT_ID";
pub const ENVIRONMENT_TYPE: &str = "BRAINTRUST_ENVIRONMENT_TYPE";
pub const ENVIRONMENT_NAME: &str = "BRAINTRUST_ENVIRONMENT_NAME";

/// The only variables that may be read from `.env.braintrust`.
const FILE_ALLOWLIST: [&str; 8] = [
    API_KEY,
    APP_URL,
    API_URL,
    PROJECT,
    PROJECT_ID,
    ORG_NAME,
    ENVIRONMENT_TYPE,
    ENVIRONMENT_NAME,
];
pub const FILE_NAME: &str = ".env.braintrust";
/// The lookup covers the start directory and this many parents.
const MAX_PARENTS: usize = 64;

/// Read a process environment variable. Missing, empty and whitespace-only
/// values are unset; a value that is not valid Unicode is an error.
pub fn try_var(name: &str) -> Result<Option<String>, VarError> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Like [`try_var`], treating a value that is not valid Unicode as unset.
pub fn var(name: &str) -> Option<String> {
    try_var(name).ok().flatten()
}

/// Resolves settings from the process environment, falling back to the
/// nearest `.env.braintrust` for allowlisted variables.
///
/// The file is found and read once, on the first lookup that needs it, from
/// the working directory at that time. Later changes to the working directory
/// or the file do not affect this resolver.
#[derive(Default)]
pub struct Ambient {
    root: Option<PathBuf>,
    file: OnceLock<HashMap<&'static str, String>>,
}

impl fmt::Debug for Ambient {
    // Values may be credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ambient")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl Ambient {
    /// Search from the working directory at first lookup.
    pub fn new() -> Self {
        Self::default()
    }

    /// Search from `dir` instead of the working directory.
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(dir.into()),
            file: OnceLock::new(),
        }
    }

    /// The nonblank environment value, else the `.env.braintrust` value.
    pub fn try_get(&self, name: &str) -> Result<Option<String>, VarError> {
        Ok(match try_var(name)? {
            Some(value) => Some(value),
            None => self.file_value(name).map(str::to_owned),
        })
    }

    /// Like [`Self::try_get`], treating a non-Unicode environment value as unset.
    pub fn get(&self, name: &str) -> Option<String> {
        var(name).or_else(|| self.file_value(name).map(str::to_owned))
    }

    /// The nonblank value of an allowlisted variable in the nearest
    /// `.env.braintrust`. A nearer file hides every file above it, even when
    /// it lacks the variable.
    pub fn file_value(&self, name: &str) -> Option<&str> {
        self.file
            .get_or_init(|| self.discover())
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
    }

    fn discover(&self) -> HashMap<&'static str, String> {
        let Some(start) = self.root.clone().or_else(|| env::current_dir().ok()) else {
            return HashMap::new();
        };
        for dir in start.ancestors().take(MAX_PARENTS + 1) {
            match fs::read_to_string(dir.join(FILE_NAME)) {
                Ok(contents) => return parse(&contents).unwrap_or_default(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                // An unreadable nearest file ends the search.
                Err(_) => break,
            }
        }
        HashMap::new()
    }
}

/// Parse dotenv syntax, keeping allowlisted variables. `None` if any line is
/// malformed.
fn parse(contents: &str) -> Option<HashMap<&'static str, String>> {
    let mut values = HashMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map_or(line, str::trim_start);
        let (key, raw) = line.split_once('=')?;
        let key = key.trim_end();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return None;
        }
        let value = parse_value(raw)?;
        if let Some(name) = FILE_ALLOWLIST.into_iter().find(|name| *name == key) {
            values.insert(name, value);
        }
    }
    Some(values)
}

/// Parse the text after `=`, including any whitespace that follows it.
fn parse_value(raw: &str) -> Option<String> {
    let quoted = raw.trim_start();
    let Some(quote) = quoted.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        // An unquoted value ends at a comment that follows whitespace, so
        // `KEY= # note` is empty while `KEY=#value` keeps its `#`.
        let end = raw
            .char_indices()
            .find(|&(i, c)| c == '#' && raw[..i].ends_with(char::is_whitespace))
            .map_or(raw.len(), |(i, _)| i);
        return Some(raw[..end].trim().to_owned());
    };
    let mut value = String::new();
    let mut chars = quoted[1..].chars();
    loop {
        match chars.next()? {
            c if c == quote => break,
            '\\' if quote == '"' => match chars.next()? {
                'n' => value.push('\n'),
                c @ ('"' | '\\') => value.push(c),
                c => value.extend(['\\', c]),
            },
            c => value.push(c),
        }
    }
    let rest = chars.as_str().trim_start();
    (rest.is_empty() || rest.starts_with('#')).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "braintrust-env-config-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, contents: &str) {
        fs::write(dir.join(FILE_NAME), contents).unwrap();
    }

    #[test]
    fn parses_wizard_syntax_and_ignores_other_variables() {
        let dir = temp_dir("syntax");
        write(
            &dir,
            "# generated\n\nBRAINTRUST_API_KEY=plain-key\n\
             export BRAINTRUST_APP_URL=https://app.example.com\n\
             BRAINTRUST_API_URL=\"https://api.example.com\" # comment\n\
             BRAINTRUST_PROJECT='my project'\n\
             BRAINTRUST_ORG_NAME=org # trailing\n\
             BRAINTRUST_ENVIRONMENT_NAME=\"a \\\"b\\\"\"\n\
             OPENAI_API_KEY=unrelated\n",
        );
        let ambient = Ambient::from_dir(&dir);
        assert_eq!(ambient.file_value(API_KEY), Some("plain-key"));
        assert_eq!(ambient.file_value(APP_URL), Some("https://app.example.com"));
        assert_eq!(ambient.file_value(API_URL), Some("https://api.example.com"));
        assert_eq!(ambient.file_value(PROJECT), Some("my project"));
        assert_eq!(ambient.file_value(ORG_NAME), Some("org"));
        assert_eq!(ambient.file_value(ENVIRONMENT_NAME), Some("a \"b\""));
        assert_eq!(ambient.file_value("OPENAI_API_KEY"), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_comment_after_an_empty_assignment_is_not_a_value() {
        let values = parse(
            "BRAINTRUST_API_URL= # use default\n\
             BRAINTRUST_APP_URL=\t# use default\n\
             BRAINTRUST_PROJECT=#literal\n",
        )
        .unwrap();
        assert_eq!(values.get(API_URL).map(String::as_str), Some(""));
        assert_eq!(values.get(APP_URL).map(String::as_str), Some(""));
        assert_eq!(values.get(PROJECT).map(String::as_str), Some("#literal"));
    }

    #[test]
    fn nearest_file_is_a_boundary() {
        let root = temp_dir("nearest");
        let child = root.join("a").join("b");
        fs::create_dir_all(&child).unwrap();
        write(
            &root,
            "BRAINTRUST_API_KEY=root-key\nBRAINTRUST_PROJECT=root\n",
        );
        assert_eq!(
            Ambient::from_dir(&child).file_value(API_KEY),
            Some("root-key")
        );

        write(
            &root.join("a"),
            "BRAINTRUST_API_KEY=near-key\nBRAINTRUST_PROJECT=  \n",
        );
        let ambient = Ambient::from_dir(&child);
        assert_eq!(ambient.file_value(API_KEY), Some("near-key"));
        // Blank or missing in the nearest file is not found, never the parent's.
        assert_eq!(ambient.file_value(PROJECT), None);
        assert_eq!(ambient.file_value(ORG_NAME), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_or_malformed_nearest_file_is_not_found() {
        let root = temp_dir("unreadable");
        write(&root, "BRAINTRUST_API_KEY=root-key\n");
        let child = root.join("child");
        // A directory where the file should be cannot be read.
        fs::create_dir_all(child.join(FILE_NAME)).unwrap();
        assert_eq!(Ambient::from_dir(&child).file_value(API_KEY), None);

        let malformed = root.join("malformed");
        fs::create_dir_all(&malformed).unwrap();
        write(&malformed, "BRAINTRUST_API_KEY=\"unterminated\n");
        assert_eq!(Ambient::from_dir(&malformed).file_value(API_KEY), None);
        write(&malformed, "BRAINTRUST_API_KEY=key\nnot an assignment\n");
        assert_eq!(Ambient::from_dir(&malformed).file_value(API_KEY), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn search_covers_sixty_four_parents() {
        let root = temp_dir("depth");
        write(&root, "BRAINTRUST_API_KEY=far-key\n");
        let mut dir = root.clone();
        for _ in 0..64 {
            dir.push("d");
        }
        fs::create_dir_all(dir.join("d")).unwrap();
        assert_eq!(Ambient::from_dir(&dir).file_value(API_KEY), Some("far-key"));
        assert_eq!(Ambient::from_dir(dir.join("d")).file_value(API_KEY), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_is_read_once_per_resolver() {
        let dir = temp_dir("cache");
        write(&dir, "BRAINTRUST_API_KEY=first\n");
        let ambient = Ambient::from_dir(&dir);
        assert_eq!(ambient.file_value(API_KEY), Some("first"));
        write(&dir, "BRAINTRUST_API_KEY=second\n");
        assert_eq!(ambient.file_value(API_KEY), Some("first"));
        assert_eq!(Ambient::from_dir(&dir).file_value(API_KEY), Some("second"));
        fs::remove_dir_all(dir).unwrap();
    }
}
