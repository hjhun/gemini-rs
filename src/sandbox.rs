//! Commands the model starts, or that run what it wrote, under bubblewrap: the
//! system is read only but for the workspace and a `/tmp` of their own, with no
//! network and without the sockets under `/run`, which lead out.
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub network: bool,
    /// What else may be written, such as a build cache.
    pub writable: Vec<PathBuf>,
}

impl Settings {
    /// The `sandbox` entry of the user's file.
    pub fn from_json(value: &Value) -> Result<Option<Self>, &'static str> {
        const WRONG: &str =
            "sandbox must be true, false or {\"network\": bool, \"writable\": [..]}";
        match value {
            Value::Bool(on) => Ok(on.then(Self::default)),
            Value::Object(map) => {
                if map.keys().any(|k| k != "network" && k != "writable") {
                    return Err(WRONG);
                }
                let network = map.get("network").map_or(Some(false), Value::as_bool);
                let writable = map.get("writable").map_or(Some(Vec::new()), |list| {
                    list.as_array()?
                        .iter()
                        .map(|path| path.as_str().map(expanded))
                        .collect()
                });
                match (network, writable) {
                    (Some(network), Some(writable)) => Ok(Some(Self { network, writable })),
                    _ => Err(WRONG),
                }
            }
            _ => Err(WRONG),
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").unwrap_or_default().into()
}

fn expanded(path: &str) -> PathBuf {
    path.strip_prefix("~/")
        .map_or_else(|| path.into(), |rest| home().join(rest))
}

struct Sandbox {
    settings: Settings,
    workspace: PathBuf,
}

static ACTIVE: OnceLock<Sandbox> = OnceLock::new();

impl Sandbox {
    /// `bwrap`, up to where the command to run is to be added.
    fn command(&self, directory: &Path) -> Command {
        let mut bwrap = Command::new("bwrap");
        bwrap.args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]);
        bwrap.args(["--unshare-pid", "--die-with-parent"]);
        bwrap.args(["--tmpfs", "/tmp", "--tmpfs", "/run"]);
        if self.settings.network {
            // Where the resolver's configuration may live.
            bwrap.args([
                "--ro-bind-try",
                "/run/systemd/resolve",
                "/run/systemd/resolve",
            ]);
        } else {
            bwrap.arg("--unshare-net");
        }
        for path in &self.settings.writable {
            bwrap.arg("--bind-try").args([path, path]);
        }
        bwrap.arg("--bind").args([&self.workspace, &self.workspace]);
        // What git would run or obey later, outside the sandbox.
        for kept in [".git/hooks", ".git/config"] {
            let path = self.workspace.join(kept);
            bwrap.arg("--ro-bind-try").args([&path, &path]);
        }
        bwrap.arg("--chdir").arg(directory).arg("--");
        bwrap
    }
}

/// A sandbox around `workspace` that has been seen to work.
fn prepare(settings: Settings, workspace: &Path) -> io::Result<Sandbox> {
    let workspace = workspace.canonicalize()?;
    let home = home().canonicalize().unwrap_or_else(|_| home());
    if home.starts_with(&workspace) {
        return Err(io::Error::other(
            "the sandbox needs a workspace that does not contain your home directory",
        ));
    }
    let sandbox = Sandbox {
        settings,
        workspace,
    };
    let probe = sandbox
        .command(&sandbox.workspace)
        .arg("true")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("sandbox: bwrap: {e}")))?;
    if !probe.status.success() {
        return Err(io::Error::other(format!(
            "sandbox: bwrap cannot be used here: {}",
            String::from_utf8_lossy(&probe.stderr).trim()
        )));
    }
    Ok(sandbox)
}

/// Whether commands could be sandboxed here, and if not why.
pub fn usable(workspace: &Path) -> io::Result<()> {
    prepare(Settings::default(), workspace).map(drop)
}

/// Puts every later command of this process in the sandbox. Fails rather than
/// leaving them outside it.
pub fn enable(settings: Settings, workspace: &Path) -> io::Result<()> {
    ACTIVE
        .set(prepare(settings, workspace)?)
        .map_err(|_| io::Error::other("sandbox: already set up"))
}

pub fn enabled() -> bool {
    ACTIVE.get().is_some()
}

/// The program to start for a command in `directory`: the shell, inside the
/// sandbox if there is one.
pub(crate) fn shell(directory: &Path) -> Command {
    match ACTIVE.get() {
        Some(sandbox) => {
            let mut bwrap = sandbox.command(directory);
            bwrap.arg("sh");
            bwrap
        }
        None => Command::new("sh"),
    }
}
