use std::path::{Path, PathBuf};

use anyhow::{ensure, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

const ALLOW_TOOLS: &[&str] = &[
    "start_session",
    "end_session",
    "list_sessions",
    "list_windows",
    "screenshot",
    "get_ui_tree",
    "click",
    "move_mouse",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "set_value",
    "element_action",
    "choose_file",
    "wait",
    "permissions",
    "phone_list",
    "phone_apps",
    "phone_start_session",
    "ios_simulator_list",
    "ios_simulator_apps",
    "ios_simulator_start_session",
    "android_emulator_list",
    "android_emulator_apps",
    "android_emulator_start_session",
    "batch",
];

const DENY_APPS: &[&str] = &[
    "Keychain Access",
    "Passwords",
    "1Password",
    "onepassword",
    "Bitwarden",
    "System Settings",
    "System Preferences",
    "Terminal",
    "iTerm",
    "Warp",
    "Ghostty",
    "kitty",
    "Alacritty",
    "WezTerm",
    "Script Editor",
    "Automator",
    "Shortcuts",
];

/// Refused in bundle mode whatever the policy file lists.
pub(crate) const TERMINALS: &[&str] = &[
    "Terminal",
    "iTerm",
    "Warp",
    "Ghostty",
    "kitty",
    "Alacritty",
    "WezTerm",
    "Script Editor",
];

/// What the policy and the risk judge say about one call.
#[allow(dead_code)] // the guard binary uses this once exec is wired to risk::judge
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Confirm(String),
    Deny(String),
}

/// What a desktop `start_session` may carry besides the launch keys.
const START_KEYS: &[&str] = &[
    "app",
    "active_window",
    "foreground",
    "new_instance",
    "display",
    "display_width",
    "display_height",
    // false returns at launch; the guard then polls for the window.
    "wait",
];

/// These choose what the started process runs and how.
const LAUNCH_KEYS: &[&str] = &["args", "env", "cwd"];

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    allow_tools: Vec<String>,
    lanes: Lanes,
    deny_apps: Vec<String>,
    allow_apps: Vec<String>,
    allow_active_window: bool,
    allow_launch_args: bool,
    max_type_text: usize,
    /// Off silences confirmations, except in bundle mode.
    confirm: bool,
    /// Set by `OCU_BUNDLE=1`, never by the policy file.
    #[serde(skip)]
    bundle: bool,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Lanes {
    desktop: bool,
    phone: bool,
    ios_simulator: bool,
    android_emulator: bool,
}

impl Default for Lanes {
    fn default() -> Self {
        Self {
            desktop: true,
            phone: true,
            ios_simulator: true,
            android_emulator: true,
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            allow_tools: strings(ALLOW_TOOLS),
            lanes: Lanes::default(),
            deny_apps: strings(DENY_APPS),
            allow_apps: Vec::new(),
            allow_active_window: false,
            allow_launch_args: false,
            max_type_text: 4000,
            confirm: true,
            bundle: false,
        }
    }
}

impl Policy {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let bundle = std::env::var_os("OCU_BUNDLE").is_some_and(|v| v == "1");
        Self::load_with(path, bundle)
    }

    pub fn load_with(path: Option<&Path>, bundle: bool) -> Result<Self> {
        let mut policy = Self::read(path)?;
        policy.bundle = bundle;
        Ok(policy)
    }

    fn read(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading policy {}", path.display()))?;
        // serde would also take an array as a struct, field by position.
        ensure!(
            text.trim_start().starts_with('{'),
            "policy {} is not a JSON object",
            path.display()
        );
        serde_json::from_str(&text).with_context(|| format!("parsing policy {}", path.display()))
    }

    /// Whether the tool is listed and its lane is on.
    pub fn allows_tool(&self, name: &str) -> bool {
        // batch belongs to no lane: each of its steps is judged against its own.
        let lane = if name == "batch" {
            true
        } else if name.starts_with("phone_") {
            self.lanes.phone
        } else if name.starts_with("ios_simulator_") {
            self.lanes.ios_simulator
        } else if name.starts_with("android_emulator_") {
            self.lanes.android_emulator
        } else {
            self.lanes.desktop
        };
        lane && self.allow_tools.iter().any(|t| t == name)
    }

    /// `judge` first, then the risk judge's answer as far as this policy lets
    /// it stand.
    #[allow(dead_code)] // the guard binary uses this once exec is wired to risk::judge
    pub fn verdict(&self, name: &str, args: &Value, risk: Verdict) -> Verdict {
        match (self.judge(&Value::from(name), args), risk) {
            (Err(reason), _) => Verdict::Deny(reason),
            (Ok(()), Verdict::Confirm(_)) if !self.confirm && !self.bundle => Verdict::Allow,
            (Ok(()), risk) => risk,
        }
    }

    /// Judges one `tools/call`; the error is the reason it is blocked.
    pub fn judge(&self, name: &Value, args: &Value) -> Result<(), String> {
        let Some(name) = name.as_str() else {
            return Err("tools/call without a string name".into());
        };
        if !self.allows_tool(name) {
            return Err(format!("tool \"{name}\" is not allowed by policy"));
        }
        match name {
            "start_session" => {
                self.judge_launch(args)?;
                self.judge_app(args, true)
            }
            "phone_start_session"
            | "ios_simulator_start_session"
            | "android_emulator_start_session" => self.judge_app(args, false),
            "type_text" => self.judge_length(&args["text"]),
            "set_value" => self.judge_length(&args["value"]),
            _ => Ok(()),
        }
    }

    fn judge_length(&self, text: &Value) -> Result<(), String> {
        let chars = text.as_str().map_or(0, |t| t.chars().count());
        if chars > self.max_type_text {
            return Err(format!(
                "text has {chars} characters, over the limit of {}",
                self.max_type_text
            ));
        }
        Ok(())
    }

    /// A desktop start may carry only the keys this guard knows, and the
    /// launch keys only when they are empty or the policy lets them through.
    fn judge_launch(&self, args: &Value) -> Result<(), String> {
        let Some(args) = args.as_object() else {
            return Err("start_session arguments are not an object".into());
        };
        for (key, value) in args {
            let empty = match value {
                Value::Null => true,
                Value::Array(a) => a.is_empty(),
                Value::Object(o) => o.is_empty(),
                _ => false,
            };
            let launch = LAUNCH_KEYS.contains(&key.as_str());
            if !(START_KEYS.contains(&key.as_str()) || launch && (empty || self.allow_launch_args))
            {
                return Err(format!(
                    "start_session argument \"{key}\" is not allowed by policy"
                ));
            }
        }
        Ok(())
    }

    fn judge_app(&self, args: &Value, desktop: bool) -> Result<(), String> {
        let active = args.get("active_window");
        if !self.allow_active_window
            && !matches!(active, None | Some(Value::Null | Value::Bool(false)))
        {
            return Err("active_window is not allowed by policy".into());
        }
        let Some(app) = args.get("app") else {
            return Ok(());
        };
        let Some(app) = app.as_str() else {
            return Err("app is not a string".into());
        };
        let full = normalize(app);
        // Driving Tandem would let a task answer its own confirms.
        let file = app.trim_end_matches('/').rsplit('/').next().unwrap_or(app);
        let file = file.strip_suffix(".app").unwrap_or(file);
        let tandem = |name: &str| name.eq_ignore_ascii_case("tandem");
        if tandem(&normalize(file)) || file.rsplit('.').next().is_some_and(tandem) {
            return Err(format!("app \"{app}\" is Tandem itself"));
        }
        let terminals = TERMINALS.iter().filter(|_| self.bundle).copied();
        let mut denied = self.deny_apps.iter().map(String::as_str).chain(terminals);
        if let Some(entry) = denied.find(|e| full.contains(&normalize(e))) {
            return Err(format!("app \"{app}\" matches the denied app \"{entry}\""));
        }
        // The engine runs a name that is no installed app as a command on PATH,
        // so only a name it will find as a bundle may reach it.
        if desktop && self.bundle {
            let name = app.trim_end_matches(".app");
            if !app_names(&app_dirs()).any(|n| n.eq_ignore_ascii_case(name)) {
                return Err(format!("no app named \"{app}\""));
            }
        }
        // A desktop path can name any executable, so it passes only when
        // the policy lists that exact path.
        if desktop && app.contains(['/', '\\']) {
            if self.allow_apps.iter().any(|e| e == app) {
                return Ok(());
            }
            return Err(format!(
                "app path \"{app}\" is not in allow_apps; pass the app's name or bundle id"
            ));
        }
        if self.allow_apps.is_empty() || self.allow_apps.iter().any(|e| normalize(e) == full) {
            Ok(())
        } else {
            Err(format!("app \"{app}\" is not in allow_apps"))
        }
    }
}

// shortcut: mirrors APP_DIRS in ocu-macos session.rs; bundle mode is macOS only,
// elsewhere it refuses every desktop app.
fn app_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        "/System/Applications/Utilities",
        "/System/Library/CoreServices",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Applications"));
    }
    dirs
}

/// The names of the `.app` bundles in `dirs`, without the extension.
fn app_names(dirs: &[PathBuf]) -> impl Iterator<Item = String> + '_ {
    dirs.iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|entries| entries.flatten())
        .filter_map(|e| {
            let file = e.file_name();
            file.to_str()?.strip_suffix(".app").map(str::to_string)
        })
}

/// The installed app a spoken or typed name means ("text edit" is TextEdit), to
/// put in `start_session` before it is judged.
#[allow(dead_code)] // the guard binary uses this once exec rewrites `open` names
pub fn installed_app(name: &str) -> Option<String> {
    let want = normalize(name.trim_end_matches(".app"));
    app_names(&app_dirs()).find(|n| normalize(n) == want)
}

pub(crate) fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
