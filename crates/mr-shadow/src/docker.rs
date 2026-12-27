//! A thin wrapper over the `docker` command-line tool.

use std::ffi::OsString;
use std::process::{Command, Stdio};

use crate::{Result, ShadowError};

/// Label put on every container and volume this tool creates.
pub const LABEL: &str = "mreplay.shadow";

#[derive(Debug, Clone)]
pub struct Docker {
    bin: OsString,
}

impl Default for Docker {
    fn default() -> Self {
        Docker::new()
    }
}

impl Docker {
    /// Uses `$MREPLAY_DOCKER` if set (e.g. `podman`), otherwise `docker`.
    pub fn new() -> Self {
        Docker { bin: std::env::var_os("MREPLAY_DOCKER").unwrap_or_else(|| "docker".into()) }
    }

    pub fn command(&self) -> Command {
        Command::new(&self.bin)
    }

    /// Run `docker <args>` and return its standard output.
    pub fn output<S: AsRef<str>>(&self, args: &[S]) -> Result<String> {
        let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
        let out = self
            .command()
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| ShadowError::DockerMissing(e.to_string()))?;
        if !out.status.success() {
            return Err(ShadowError::Docker {
                command: summarize(&args),
                message: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The server's version: also a check that Docker is installed and running.
    pub fn server_version(&self) -> Result<String> {
        self.output(&["version", "--format", "{{.Server.Version}}"]).map(|s| s.trim().to_owned())
    }

    /// Whether a container (`kind = "container"`) or volume (`"volume"`) of that name exists.
    pub fn exists(&self, kind: &str, name: &str) -> bool {
        self.command()
            .args([kind, "inspect", name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn running(&self, container: &str) -> bool {
        self.output(&["inspect", "-f", "{{.State.Running}}", container]).is_ok_and(|s| s.trim() == "true")
    }

    /// The host port that `container_port/tcp` is published on.
    pub fn host_port(&self, container: &str, container_port: u16) -> Result<u16> {
        let out = self.output(&["port", container, &format!("{container_port}/tcp")])?;
        out.lines().filter_map(|l| l.trim().rsplit_once(':').and_then(|(_, p)| p.parse().ok())).next().ok_or_else(
            || ShadowError::Invalid(format!("container {container} publishes no port for {container_port}")),
        )
    }

    /// The last lines of a container's log, for error messages.
    pub fn logs_tail(&self, container: &str, lines: usize) -> String {
        let out = self.command().args(["logs", "--tail", &lines.to_string(), container]).stdin(Stdio::null()).output();
        match out {
            Ok(o) => {
                let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&o.stderr));
                s.trim().to_owned()
            }
            Err(_) => String::new(),
        }
    }
}

/// A short form of a command line for error messages.
fn summarize(args: &[&str]) -> String {
    let s = args.join(" ");
    if s.chars().count() > 160 { s.chars().take(159).collect::<String>() + "…" } else { s }
}
