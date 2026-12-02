use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::ipc::lua_compat;
use crate::models::{HyprClient, HyprMonitor};

const DISPATCH_MODE_UNKNOWN: u8 = 0;
const DISPATCH_MODE_CLASSIC: u8 = 1;
const DISPATCH_MODE_LUA: u8 = 2;

/// A Lua-config Hyprland instance evaluates `dispatch <args>` as
/// `return hl.dispatch(<args>)`, so a classic dispatcher string fails Lua
/// parsing with an error like this.
fn looks_like_lua_rejection(resp: &str) -> bool {
    resp.contains("hl.dispatch") || resp.contains("dispatch in lua is a shorthand")
}

/// Classic `setfloating` only toggles and takes a bare address selector. Strip a
/// force `on`/`off`/`toggle` prefix so restore can speak one dialect; Lua mode
/// keeps the prefix and maps it to `action = "on"|"off"`.
fn classic_setfloating_args(args: &str) -> std::borrow::Cow<'_, str> {
    let Some(rest) = args.strip_prefix("setfloating ") else {
        return std::borrow::Cow::Borrowed(args);
    };
    for prefix in ["on ", "off ", "toggle "] {
        if let Some(selector) = rest.strip_prefix(prefix)
            && selector.starts_with("address:")
        {
            return std::borrow::Cow::Owned(format!("setfloating {selector}"));
        }
    }
    std::borrow::Cow::Borrowed(args)
}

/// Resolved Hyprland socket paths for a running instance.
#[derive(Debug, Clone)]
pub struct HyprSocketPaths {
    pub socket1: PathBuf,
    pub socket2: PathBuf,
}

impl HyprSocketPaths {
    pub fn from_env() -> Result<Self> {
        let his = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .context("HYPRLAND_INSTANCE_SIGNATURE not set — is Hyprland running?")?;
        let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".into());
        let dir = PathBuf::from(runtime).join("hypr").join(his);
        Ok(Self {
            socket1: dir.join(".socket.sock"),
            socket2: dir.join(".socket2.sock"),
        })
    }

    #[cfg(test)]
    pub const fn new(socket1: PathBuf, socket2: PathBuf) -> Self {
        Self { socket1, socket2 }
    }
}

async fn send_recv(socket_path: &Path, request: &str) -> Result<String> {
    let mut stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connecting to {}", socket_path.display()))?;
    stream.write_all(request.as_bytes()).await?;
    stream.shutdown().await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}

/// Single IPC handle to a Hyprland instance. Create once, pass by reference.
pub struct HyprCtl {
    paths: HyprSocketPaths,
    dispatch_mode: AtomicU8,
}

impl HyprCtl {
    pub const fn new(paths: HyprSocketPaths) -> Self {
        Self {
            paths,
            dispatch_mode: AtomicU8::new(DISPATCH_MODE_UNKNOWN),
        }
    }

    pub fn from_env() -> Result<Self> {
        Ok(Self {
            paths: HyprSocketPaths::from_env()?,
            dispatch_mode: AtomicU8::new(DISPATCH_MODE_UNKNOWN),
        })
    }

    pub const fn socket_paths(&self) -> &HyprSocketPaths {
        &self.paths
    }

    async fn json(&self, command: &str) -> Result<String> {
        send_recv(&self.paths.socket1, &format!("j/{command}")).await
    }

    async fn plain(&self, command: &str) -> Result<String> {
        send_recv(&self.paths.socket1, command).await
    }

    pub async fn get_clients(&self) -> Result<Vec<HyprClient>> {
        let raw = self.json("clients").await?;
        serde_json::from_str(&raw).context("parsing hyprctl clients JSON")
    }

    pub async fn get_client_by_address(&self, address: &str) -> Result<Option<HyprClient>> {
        let clients = self.get_clients().await?;
        let normalized = address.trim_start_matches("0x");
        Ok(clients
            .into_iter()
            .find(|c| c.address.trim_start_matches("0x") == normalized))
    }

    /// Issue a classic-syntax dispatch. On a Lua-config Hyprland instance
    /// (where `dispatch <args>` is evaluated as Lua and rejects classic
    /// strings outright), transparently translates via [`lua_compat`] and
    /// retries. The detected mode is cached after the first call.
    pub async fn dispatch(&self, args: &str) -> Result<String> {
        match self.dispatch_mode.load(Ordering::Relaxed) {
            DISPATCH_MODE_LUA => {
                let translated = lua_compat::translate_dispatch(args)?;
                self.plain(&format!("dispatch {translated}")).await
            }
            DISPATCH_MODE_CLASSIC => {
                let classic_args = classic_setfloating_args(args);
                self.plain(&format!("dispatch {classic_args}")).await
            }
            _ => {
                let classic_args = classic_setfloating_args(args);
                let resp = self.plain(&format!("dispatch {classic_args}")).await?;
                if looks_like_lua_rejection(&resp) {
                    self.dispatch_mode
                        .store(DISPATCH_MODE_LUA, Ordering::Relaxed);
                    let translated = lua_compat::translate_dispatch(args)?;
                    self.plain(&format!("dispatch {translated}")).await
                } else {
                    self.dispatch_mode
                        .store(DISPATCH_MODE_CLASSIC, Ordering::Relaxed);
                    Ok(resp)
                }
            }
        }
    }

    /// Issue a classic-syntax `keyword` (config-value set). Translation for
    /// Lua-config instances is not yet confirmed/implemented — a rejection is
    /// logged so it's diagnosable via journalctl rather than silently eaten.
    pub async fn keyword(&self, args: &str) -> Result<String> {
        let resp = self.plain(&format!("keyword {args}")).await?;
        if looks_like_lua_rejection(&resp) {
            tracing::warn!(
                "lua_compat: keyword {args:?} was rejected by a Lua-config Hyprland \
                 instance and translation isn't implemented yet: {resp}"
            );
        }
        Ok(resp)
    }

    pub async fn get_monitors(&self) -> Result<Vec<HyprMonitor>> {
        let raw = self.json("monitors").await?;
        serde_json::from_str(&raw).context("parsing hyprctl monitors JSON")
    }

    pub async fn get_monitor_map(&self) -> Result<HashMap<i64, String>> {
        let monitors = self.get_monitors().await?;
        Ok(monitors.into_iter().map(|m| (m.id, m.name)).collect())
    }

    pub async fn get_option(&self, name: &str) -> Result<bool> {
        let raw = self.plain(&format!("getoption {name}")).await?;
        Ok(raw.contains("int: 1"))
    }

    pub async fn get_option_str(&self, name: &str) -> Result<String> {
        let raw = self.plain(&format!("getoption {name}")).await?;
        for line in raw.lines() {
            if let Some(val) = line.strip_prefix("str: ") {
                return Ok(val.trim().trim_matches('"').to_string());
            }
        }
        anyhow::bail!("no str value in getoption response for {name}")
    }

    /// Query the active tiling layout (e.g. "dwindle", "master").
    pub async fn get_layout(&self) -> Result<String> {
        self.get_option_str("general:layout").await
    }
}

#[cfg(test)]
mod tests {
    use super::classic_setfloating_args;

    #[test]
    fn classic_strips_setfloating_force_actions() {
        assert_eq!(
            classic_setfloating_args("setfloating on address:0xabc"),
            "setfloating address:0xabc"
        );
        assert_eq!(
            classic_setfloating_args("setfloating off address:0xabc"),
            "setfloating address:0xabc"
        );
        assert_eq!(
            classic_setfloating_args("setfloating toggle address:0xabc"),
            "setfloating address:0xabc"
        );
        assert_eq!(
            classic_setfloating_args("setfloating address:0xabc"),
            "setfloating address:0xabc"
        );
        assert_eq!(
            classic_setfloating_args("focuswindow address:0xabc"),
            "focuswindow address:0xabc"
        );
    }
}
