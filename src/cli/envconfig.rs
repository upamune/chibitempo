//! Named environments (`--env <name>`, `chibitempo env ...`): a small JSON
//! file holding a server URL and token file (or, only when explicitly set, a
//! token) per name.
//!
//! Location: `CHIBITEMPO_CONFIG_FILE`, else `$XDG_CONFIG_HOME/chibitempo/cli.json`,
//! else `~/.config/chibitempo/cli.json`. The file is written atomically with
//! mode 0600 in a directory created with mode 0700.
//!
//! ```json
//! { "environments": { "prod": { "url": "https://jobs.example.com", "token_file": "/etc/chibitempo/token" } } }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::error::{CliError, CliResult};

/// The settings of one environment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
    /// Only when set explicitly with `env set --token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl EnvEntry {
    /// The entry for output: never the token itself.
    pub fn to_json(&self, name: &str) -> Value {
        json!({
            "name": name,
            "url": self.url,
            "token_file": self.token_file,
            "has_token": self.token.is_some(),
        })
    }
}

/// The whole file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliConfig {
    #[serde(default)]
    pub environments: BTreeMap<String, EnvEntry>,
}

/// Where the configuration file lives.
pub fn config_path() -> CliResult<PathBuf> {
    if let Some(p) = std::env::var_os("CHIBITEMPO_CONFIG_FILE").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(dir).join("chibitempo").join("cli.json"));
    }
    match std::env::var_os("HOME").filter(|p| !p.is_empty()) {
        Some(home) => Ok(PathBuf::from(home)
            .join(".config")
            .join("chibitempo")
            .join("cli.json")),
        None => Err(CliError::config(
            "cannot locate the CLI config file: set CHIBITEMPO_CONFIG_FILE or HOME",
        )),
    }
}

/// Checks an environment name (`[A-Za-z0-9._-]{1,64}`).
pub fn check_name(name: &str) -> CliResult<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "invalid environment name {name:?}: use 1-64 characters of A-Z a-z 0-9 . _ -"
        )))
    }
}

/// Reads the file; a missing file is an empty configuration.
pub fn load(path: &Path) -> CliResult<CliConfig> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(CliConfig::default()),
        Err(e) => {
            return Err(CliError::config(format!("reading {}: {e}", path.display())));
        }
    };
    serde_json::from_str(&text).map_err(|e| {
        CliError::config(format!(
            "{} is not a valid CLI config file: {e}",
            path.display()
        ))
    })
}

/// Writes the file atomically, readable by its owner only.
pub fn save(path: &Path, config: &CliConfig) -> CliResult<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    let fail = |what: &str, e: std::io::Error| CliError::config(format!("{what}: {e}"));
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| fail(&format!("creating {}", dir.display()), e))?;
    let mut text = serde_json::to_string_pretty(config).expect("serialize the CLI config");
    text.push('\n');
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail(&format!("writing {}", path.display()), e));
    }
    Ok(())
}

/// Looks up an environment by name.
pub fn lookup(name: &str) -> CliResult<(EnvEntry, PathBuf)> {
    check_name(name)?;
    let path = config_path()?;
    let config = load(&path)?;
    match config.environments.get(name) {
        Some(entry) => {
            if entry.token.is_some() {
                warn_if_readable_by_others(&path);
            }
            Ok((entry.clone(), path))
        }
        None => Err(CliError::config(format!(
            "no environment {name:?} in {}; create it with `chibitempo env set {name} --url <url>`",
            path.display()
        ))),
    }
}

/// Warns when a file holding a token can be read by other users.
fn warn_if_readable_by_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(meta) = std::fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        super::output::write_stderr(&format!(
            "warning: {} holds a token but is readable by other users; run chmod 600 on it",
            path.display()
        ));
    }
}

/// Reads a token file (surrounding whitespace removed; must not be empty).
pub fn read_token_file(path: &Path) -> CliResult<String> {
    let token = std::fs::read_to_string(path).map_err(|e| {
        CliError::config(format!(
            "cannot read the token file {}: {e}",
            path.display()
        ))
    })?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(CliError::config(format!(
            "the token file {} is empty",
            path.display()
        )));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("chibitempo-envconfig-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn names() {
        check_name("prod").expect("ok");
        check_name("stg-2.eu_west").expect("ok");
        assert!(check_name("").is_err());
        assert!(check_name("a b").is_err());
        assert!(check_name(&"x".repeat(65)).is_err());
    }

    #[test]
    fn saved_files_are_private_and_round_trip() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("save");
        let path = dir.join("sub").join("cli.json");
        assert!(
            load(&path)
                .expect("missing is empty")
                .environments
                .is_empty()
        );
        let mut config = CliConfig::default();
        config.environments.insert(
            "prod".into(),
            EnvEntry {
                url: Some("http://10.0.0.1:7777".into()),
                token_file: Some("/etc/chibitempo/token".into()),
                token: None,
            },
        );
        save(&path, &config).expect("save");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let back = load(&path).expect("load");
        assert_eq!(back.environments["prod"], config.environments["prod"]);
        let shown = back.environments["prod"].to_json("prod");
        assert_eq!(shown["has_token"], false);
        std::fs::write(&path, "{not json").expect("write");
        assert!(load(&path).is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn token_files() {
        let dir = temp_dir("token");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("token");
        std::fs::write(&path, "  s3cret\n").expect("write");
        assert_eq!(read_token_file(&path).expect("read"), "s3cret");
        std::fs::write(&path, "\n").expect("write");
        let err = read_token_file(&path).expect_err("empty");
        assert!(err.message.contains("empty"));
        let err = read_token_file(&dir.join("missing")).expect_err("missing");
        assert!(err.message.contains("missing"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
