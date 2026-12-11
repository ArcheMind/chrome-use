//! Channel routing: which mechanism serves a read or a write on the extension
//! relay.
//!
//! Decision order (built in, not left to the agent):
//!
//! 1. **Reads** go through the content-script channel (`ABExt.csRead`,
//!    `chrome.scripting` in the extension's isolated world). No CDP session is
//!    loaded for them.
//! 2. **Writes** depend on desktop permission:
//!    - `computer-use` is present and its driver holds macOS Accessibility:
//!      locate the element through the content script, then act through
//!      `computer-use run_steps` in background delivery (no focus steal).
//!    - otherwise (or when the target is not something CUA can reach): act
//!      through CDP, which the extension attaches on demand and releases after a
//!      few quiet seconds.
//!
//! Anything the content script or CUA cannot do falls back to CDP with the
//! reason recorded. Every routed reply carries `route: {channel, reason}` and,
//! with `AGENT_BROWSER_DEBUG=1`, the daemon log carries the decision plus the
//! raw input/output of each external call.
//!
//! Overrides, forwarded per invocation by the client:
//! `CHROME_USE_READ_CHANNEL=cs|cdp`, `CHROME_USE_WRITE_CHANNEL=auto|cua|cdp`.
//! A forced channel that cannot serve the command fails instead of falling back.
//!
//! The decision logic, snapshot rendering and `computer-use` argument building
//! are pure functions so they are unit-tested; the I/O shims sit at the bottom.

use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// Actions whose channel is decided here.
pub const ROUTED_READS: &[&str] = &[
    "snapshot",
    "gettext",
    "innerhtml",
    "inputvalue",
    "getattribute",
    "count",
    "boundingbox",
    "url",
    "title",
];
pub const ROUTED_WRITES: &[&str] = &["click", "fill", "press"];

pub fn is_routed(action: &str) -> bool {
    ROUTED_READS.contains(&action) || ROUTED_WRITES.contains(&action)
}

pub fn is_read(action: &str) -> bool {
    ROUTED_READS.contains(&action)
}

/// Extension capability that implements `ABExt.csRead`.
pub const CS_READ_CAPABILITY: &str = "csRead";

// ---------------------------------------------------------------------------
// Preferences
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPref {
    Cs,
    Cdp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePref {
    Auto,
    Cua,
    Cdp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefs {
    pub read: ReadPref,
    pub write: WritePref,
}

pub fn parse_read_pref(v: &str) -> Option<ReadPref> {
    match v.trim().to_ascii_lowercase().as_str() {
        "cs" | "auto" | "" => Some(ReadPref::Cs),
        "cdp" => Some(ReadPref::Cdp),
        _ => None,
    }
}

pub fn parse_write_pref(v: &str) -> Option<WritePref> {
    match v.trim().to_ascii_lowercase().as_str() {
        "auto" | "" => Some(WritePref::Auto),
        "cua" => Some(WritePref::Cua),
        "cdp" => Some(WritePref::Cdp),
        _ => None,
    }
}

impl Prefs {
    /// From the `_readChannel` / `_writeChannel` the client forwarded. The
    /// client validates the values; anything else here means the default.
    pub fn from_cmd(cmd: &Value) -> Self {
        let read = cmd
            .get("_readChannel")
            .and_then(Value::as_str)
            .and_then(parse_read_pref)
            .unwrap_or(ReadPref::Cs);
        let write = cmd
            .get("_writeChannel")
            .and_then(Value::as_str)
            .and_then(parse_write_pref)
            .unwrap_or(WritePref::Auto);
        Prefs { read, write }
    }
}

// ---------------------------------------------------------------------------
// Route record
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub channel: &'static str,
    pub reason: String,
}

impl Route {
    pub fn cs() -> Self {
        Route {
            channel: "cs",
            reason: "read via content script".to_string(),
        }
    }
    pub fn cua(reason: impl Into<String>) -> Self {
        Route {
            channel: "cua",
            reason: reason.into(),
        }
    }
    pub fn cdp(reason: impl Into<String>) -> Self {
        Route {
            channel: "cdp",
            reason: reason.into(),
        }
    }
    pub fn to_json(&self) -> Value {
        json!({ "channel": self.channel, "reason": self.reason })
    }
}

/// Attach `route` to a successful reply's data object.
pub fn annotate(mut data: Value, route: &Route) -> Value {
    if let Some(obj) = data.as_object_mut() {
        obj.insert("route".to_string(), route.to_json());
        data
    } else {
        json!({ "result": data, "route": route.to_json() })
    }
}

pub fn debug_enabled() -> bool {
    std::env::var("AGENT_BROWSER_DEBUG").is_ok()
}

pub fn log(event: &str, detail: &Value) {
    if debug_enabled() {
        eprintln!("[channel] {event} {detail}");
    }
}

// ---------------------------------------------------------------------------
// Targets
// ---------------------------------------------------------------------------

/// A `@cN` content-script ref, as `cN`. Only the `@` form: a bare `c3` is a
/// valid CSS type selector and must keep meaning that.
pub fn cs_ref(selector: &str) -> Option<String> {
    let s = selector.trim().strip_prefix('@')?;
    let digits = s.strip_prefix('c')?;
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(s.to_string())
    } else {
        None
    }
}

/// Where the last content-script snapshot came from, so a `@cN` used on a
/// different tab is refused instead of resolving against the wrong page.
#[derive(Debug, Clone, Default)]
pub struct CsRefScope {
    pub target_id: Option<String>,
    pub ref_count: usize,
}

impl CsRefScope {
    pub fn check(&self, ref_id: &str, active_target: Option<&str>) -> Result<(), String> {
        let n: usize = ref_id.trim_start_matches('c').parse().unwrap_or(0);
        match self.target_id.as_deref() {
            None => Err(format!(
                "Unknown ref @{ref_id}: no content-script snapshot in this session. Run `snapshot` first."
            )),
            Some(t) if Some(t) != active_target => Err(format!(
                "Ref @{ref_id} came from a snapshot of another tab. Run `snapshot` on this tab first."
            )),
            _ if n == 0 || n > self.ref_count => Err(format!(
                "Unknown ref @{ref_id}: the last snapshot minted @c1..@c{}. Run `snapshot` again.",
                self.ref_count
            )),
            _ => Ok(()),
        }
    }
}

/// `{ref}` or `{selector}` args for a content-script op.
fn target_args(selector: &str) -> Value {
    match cs_ref(selector) {
        Some(r) => json!({ "ref": r }),
        None => json!({ "selector": selector }),
    }
}

// ---------------------------------------------------------------------------
// Read planning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ReadPlan {
    Cs { op: &'static str, args: Value },
    Cdp(String),
    Fail(String),
}

/// Snapshot options the content script implements. Everything else in the
/// command (other than routing/meta keys) needs the CDP snapshot.
const CS_SNAPSHOT_KEYS: &[&str] = &["interactive", "compact", "urls", "maxDepth", "selector"];
const META_KEYS: &[&str] = &["id", "action", "tab", "tabId"];

pub fn snapshot_needs_cdp(cmd: &Value) -> Option<String> {
    let obj = cmd.as_object()?;
    let mut extra: Vec<&str> = obj
        .iter()
        .filter(|(k, v)| {
            !k.starts_with('_')
                && !META_KEYS.contains(&k.as_str())
                && !CS_SNAPSHOT_KEYS.contains(&k.as_str())
                && !v.is_null()
                && v != &&Value::Bool(false)
        })
        .map(|(k, _)| k.as_str())
        .collect();
    extra.sort_unstable();
    extra
        .first()
        .map(|k| format!("snapshot option '{k}' needs the CDP snapshot"))
}

/// Selector-taking get commands that read through CDP-only machinery.
const CDP_ONLY_GET_FLAGS: &[&str] = &["allFrames", "pierce", "main"];

pub fn read_plan(
    action: &str,
    cmd: &Value,
    prefs: Prefs,
    cs_available: Result<(), String>,
) -> ReadPlan {
    if prefs.read == ReadPref::Cdp {
        return ReadPlan::Cdp("CHROME_USE_READ_CHANNEL=cdp".to_string());
    }
    if let Err(why) = cs_available {
        return ReadPlan::Cdp(why);
    }
    let selector = cmd.get("selector").and_then(Value::as_str);
    if let Some(sel) = selector {
        if super::element::parse_ref(sel).is_some() {
            return ReadPlan::Cdp(format!("{sel} is a CDP snapshot ref"));
        }
    }
    let with_target = |op: &'static str| match selector {
        Some(sel) => ReadPlan::Cs {
            op,
            args: target_args(sel),
        },
        None => ReadPlan::Fail(format!("{action}: missing 'selector' parameter")),
    };
    match action {
        "snapshot" => match snapshot_needs_cdp(cmd) {
            Some(why) => ReadPlan::Cdp(why),
            None => {
                let mut args = Map::new();
                for k in CS_SNAPSHOT_KEYS {
                    if let Some(v) = cmd.get(*k) {
                        if !v.is_null() {
                            args.insert((*k).to_string(), v.clone());
                        }
                    }
                }
                ReadPlan::Cs {
                    op: "snapshot",
                    args: Value::Object(args),
                }
            }
        },
        "gettext" => {
            if let Some(flag) = CDP_ONLY_GET_FLAGS
                .iter()
                .find(|f| cmd.get(**f).and_then(Value::as_bool) == Some(true))
            {
                return ReadPlan::Cdp(format!(
                    "get text --{} reads frames/shadow roots through CDP",
                    kebab(flag)
                ));
            }
            with_target("text")
        }
        "innerhtml" => with_target("html"),
        "inputvalue" => with_target("value"),
        "getattribute" => match (selector, cmd.get("attribute").and_then(Value::as_str)) {
            (Some(sel), Some(name)) => {
                let mut args = target_args(sel);
                args["name"] = json!(name);
                ReadPlan::Cs { op: "attr", args }
            }
            _ => ReadPlan::Fail("getattribute: missing 'selector' or 'attribute'".to_string()),
        },
        "count" => match selector {
            Some(sel) if cs_ref(sel).is_some() => {
                ReadPlan::Fail("count takes a CSS selector, not a ref".to_string())
            }
            Some(sel) => ReadPlan::Cs {
                op: "count",
                args: json!({ "selector": sel }),
            },
            None => ReadPlan::Fail("count: missing 'selector' parameter".to_string()),
        },
        "boundingbox" => with_target("box"),
        "url" | "title" => ReadPlan::Cs {
            op: "page",
            args: json!({}),
        },
        _ => ReadPlan::Cdp(format!("{action} has no content-script implementation")),
    }
}

fn kebab(flag: &str) -> String {
    let mut out = String::new();
    for c in flag.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Content-script failures that CDP would answer the same way: report them
/// instead of attaching the debugger to fail a second time.
pub fn cs_error_is_final(error: &str) -> bool {
    ["stale_ref", "not_found", "no_target"]
        .iter()
        .any(|code| error.contains(&format!("cs_read: {code}:")))
}

/// Shape a content-script read result like the CDP handler's reply.
pub fn read_response(action: &str, cmd: &Value, out: &Value) -> Result<Value, String> {
    let url = out.get("url").cloned().unwrap_or(Value::Null);
    match action {
        "snapshot" => {
            let nodes = out
                .get("nodes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let compact = cmd.get("compact").and_then(Value::as_bool) == Some(true);
            let mut tree = render_snapshot(&nodes, compact);
            if out.get("truncated").and_then(Value::as_bool) == Some(true) {
                tree.push_str("\n(truncated: the page has more nodes than one content-script snapshot returns; scope it with -s <selector>)");
            }
            let frames = out.get("frames").and_then(Value::as_u64).unwrap_or(0);
            if frames > 0 {
                tree.push_str(&format!(
                    "\n({frames} iframe(s) not expanded: the content-script snapshot reads the top frame; set CHROME_USE_READ_CHANNEL=cdp to pierce frames)"
                ));
            }
            let mut refs = Map::new();
            for n in &nodes {
                if let Some(r) = n.get("ref").and_then(Value::as_str) {
                    refs.insert(
                        r.to_string(),
                        json!({
                            "role": n.get("role").cloned().unwrap_or(Value::Null),
                            "name": n.get("name").cloned().unwrap_or(Value::Null),
                        }),
                    );
                }
            }
            Ok(json!({ "snapshot": tree, "origin": url, "refs": refs }))
        }
        "gettext" => {
            Ok(json!({ "text": out.get("text").cloned().unwrap_or(json!("")), "origin": url }))
        }
        "innerhtml" => Ok(json!({ "html": out.get("html").cloned().unwrap_or(json!("")) })),
        "inputvalue" => Ok(json!({ "value": out.get("value").cloned().unwrap_or(Value::Null) })),
        "getattribute" => {
            Ok(json!({ "value": out.get("value").cloned().unwrap_or(Value::Null), "origin": url }))
        }
        "count" => Ok(json!({
            "count": out.get("count").cloned().unwrap_or(json!(0)),
            "selector": cmd.get("selector").cloned().unwrap_or(Value::Null),
        })),
        "boundingbox" => {
            let b = out.get("box").ok_or("content script returned no box")?;
            Ok(json!({
                "x": b.get("x").cloned().unwrap_or(Value::Null),
                "y": b.get("y").cloned().unwrap_or(Value::Null),
                "width": b.get("w").cloned().unwrap_or(Value::Null),
                "height": b.get("h").cloned().unwrap_or(Value::Null),
            }))
        }
        "url" => Ok(json!({ "url": url })),
        "title" => Ok(json!({ "title": out.get("title").cloned().unwrap_or(json!("")) })),
        _ => Err(format!("{action}: no content-script reply shape")),
    }
}

/// Render content-script nodes in the snapshot's text form:
/// `- role "name" [ref=c1]`, indented by emitted nesting.
pub fn render_snapshot(nodes: &[Value], compact: bool) -> String {
    let mut lines = Vec::with_capacity(nodes.len());
    for n in nodes {
        let role = n.get("role").and_then(Value::as_str).unwrap_or("generic");
        let name = n.get("name").and_then(Value::as_str).unwrap_or("");
        let depth = if compact {
            0
        } else {
            n.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize
        };
        let mut line = format!("{}- {}", "  ".repeat(depth), role);
        if !name.is_empty() {
            line.push_str(&format!(
                " {}",
                serde_json::to_string(name).unwrap_or_default()
            ));
        }
        let mut attrs = Vec::new();
        if let Some(r) = n.get("ref").and_then(Value::as_str) {
            attrs.push(format!("ref={r}"));
        }
        if let Some(l) = n.get("level").and_then(Value::as_u64) {
            attrs.push(format!("level={l}"));
        }
        if let Some(c) = n.get("checked").and_then(Value::as_bool) {
            attrs.push(format!("checked={c}"));
        }
        if n.get("disabled").and_then(Value::as_bool) == Some(true) {
            attrs.push("disabled".to_string());
        }
        if !attrs.is_empty() {
            line.push_str(&format!(" [{}]", attrs.join(", ")));
        }
        if let Some(v) = n.get("value").and_then(Value::as_str) {
            if !v.is_empty() {
                line.push_str(&format!(": {v}"));
            }
        }
        if let Some(u) = n.get("url").and_then(Value::as_str) {
            if !u.is_empty() {
                line.push_str(&format!(" -> {u}"));
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Write planning
// ---------------------------------------------------------------------------

/// What a write needs from CUA, or why it cannot use CUA at all.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteGate {
    /// Eligible for CUA; `target` is the element selector/ref (None for a
    /// page-level key press).
    Cua { target: Option<String> },
    /// Must use CDP, for the given reason.
    Cdp(String),
}

/// Command-shape checks that need no I/O.
pub fn write_gate(
    action: &str,
    cmd: &Value,
    prefs: Prefs,
    cs_available: Result<(), String>,
) -> WriteGate {
    if prefs.write == WritePref::Cdp {
        return WriteGate::Cdp("CHROME_USE_WRITE_CHANNEL=cdp".to_string());
    }
    if let Err(why) = cs_available {
        return WriteGate::Cdp(why);
    }
    if cmd.get("observe").and_then(Value::as_bool) == Some(true) {
        return WriteGate::Cdp("--observe diffs CDP snapshots".to_string());
    }
    let selector = cmd.get("selector").and_then(Value::as_str);
    if let Some(sel) = selector {
        if super::element::parse_ref(sel).is_some() {
            return WriteGate::Cdp(format!("{sel} is a CDP snapshot ref"));
        }
    }
    match action {
        "click" => {
            if cmd.get("x").is_some() || cmd.get("y").is_some() {
                return WriteGate::Cdp("coordinate click is a CDP input event".to_string());
            }
            for flag in ["newTab", "follow", "button", "clickCount", "modifiers"] {
                if cmd
                    .get(flag)
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                {
                    return WriteGate::Cdp(format!("click option '{flag}' needs CDP"));
                }
            }
            match selector {
                Some(sel) => WriteGate::Cua {
                    target: Some(sel.to_string()),
                },
                None => WriteGate::Cdp("click without a target".to_string()),
            }
        }
        "fill" => match selector {
            Some(sel) => WriteGate::Cua {
                target: Some(sel.to_string()),
            },
            None => WriteGate::Cdp("fill without a target".to_string()),
        },
        "press" => {
            if cmd.get("hold").is_some_and(|v| !v.is_null()) {
                return WriteGate::Cdp("press --hold needs timed CDP key events".to_string());
            }
            if selector.is_some() {
                return WriteGate::Cdp(
                    "press --selector focuses the element through CDP".to_string(),
                );
            }
            let key = cmd.get("key").and_then(Value::as_str).unwrap_or("");
            if cua_key(key).is_none() {
                return WriteGate::Cdp(format!("key '{key}' has no computer-use equivalent"));
            }
            WriteGate::Cua { target: None }
        }
        _ => WriteGate::Cdp(format!("{action} has no computer-use implementation")),
    }
}

/// Content-script role -> computer-use step role. Only roles whose AX mapping
/// in Chrome is unambiguous; others go to CDP rather than guess.
pub fn cua_role(role: &str) -> Option<&'static str> {
    match role {
        "button" => Some("button"),
        "link" => Some("link"),
        "textbox" | "searchbox" => Some("textfield"),
        "checkbox" => Some("checkbox"),
        _ => None,
    }
}

/// Playwright-style key (`Enter`, `Control+a`) -> computer-use key + modifiers.
pub fn cua_key(key: &str) -> Option<(String, Vec<String>)> {
    let parts: Vec<&str> = key.split('+').collect();
    let (base, mods) = parts.split_last()?;
    let mut modifiers = Vec::new();
    for m in mods {
        modifiers.push(
            match m.to_ascii_lowercase().as_str() {
                "control" | "ctrl" => "ctrl",
                "meta" | "cmd" | "command" => "cmd",
                "shift" => "shift",
                "alt" | "option" => "option",
                _ => return None,
            }
            .to_string(),
        );
    }
    let named = match *base {
        "Enter" | "Return" => "return",
        "Tab" => "tab",
        "Escape" | "Esc" => "escape",
        "ArrowUp" => "up",
        "ArrowDown" => "down",
        "ArrowLeft" => "left",
        "ArrowRight" => "right",
        "Space" | " " => "space",
        "Backspace" | "Delete" => "delete",
        "Home" => "home",
        "End" => "end",
        "PageUp" => "pageup",
        "PageDown" => "pagedown",
        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => {
            return Some((k.to_ascii_lowercase(), modifiers));
        }
        k if k.len() >= 2
            && k.starts_with('F')
            && k[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) =>
        {
            return Some((k.to_ascii_lowercase(), modifiers));
        }
        _ => return None,
    };
    Some((named.to_string(), modifiers))
}

/// Whether a content-script `describe` result can be acted on through CUA.
/// Returns the CUA role on success, the reason otherwise.
pub fn cua_element_check(action: &str, desc: &Value) -> Result<&'static str, String> {
    let page = desc.get("page").cloned().unwrap_or(Value::Null);
    page_check(&page)?;
    if desc.get("visible").and_then(Value::as_bool) != Some(true) {
        return Err("element is not visible".to_string());
    }
    if desc.get("inViewport").and_then(Value::as_bool) != Some(true) {
        return Err("element is outside the viewport".to_string());
    }
    if desc.get("disabled").and_then(Value::as_bool) == Some(true) {
        return Err("element is disabled".to_string());
    }
    let role = desc.get("role").and_then(Value::as_str).unwrap_or("");
    let cua = cua_role(role).ok_or_else(|| format!("role '{role}' has no computer-use mapping"))?;
    if action == "fill" && cua != "textfield" {
        return Err(format!("fill target is a {role}, not a text field"));
    }
    let name = desc.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err("element has no accessible name to find it by".to_string());
    }
    let same = desc
        .get("sameRoleName")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if same != 1 {
        return Err(format!(
            "{same} visible elements share role '{role}' and name \"{name}\""
        ));
    }
    Ok(cua)
}

/// The tab must be the one its window shows, or a click lands on another page.
pub fn page_check(page: &Value) -> Result<(), String> {
    match page.get("visibilityState").and_then(Value::as_str) {
        Some("visible") => Ok(()),
        Some(other) => Err(format!(
            "tab is {other} (not the active tab of a visible window)"
        )),
        None => Err("content script reported no page state".to_string()),
    }
}

// ---------------------------------------------------------------------------
// computer-use
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopStatus {
    pub ok: bool,
    pub reason: String,
}

/// Interpret `computer-use status --json`. Desktop writes need the driver
/// daemon running and holding Accessibility (input events). Screen Recording
/// is not required: steps target elements by role/name through the AX tree.
pub fn desktop_status_from(status: &Value) -> DesktopStatus {
    let perms = status.get("permissions");
    let flag = |k: &str| perms.and_then(|p| p.get(k)).and_then(Value::as_bool);
    match (flag("daemon_running"), flag("accessibility")) {
        (Some(true), Some(true)) => DesktopStatus {
            ok: true,
            reason: "computer-use driver running with Accessibility".to_string(),
        },
        (Some(false), _) | (None, _) => DesktopStatus {
            ok: false,
            reason: "computer-use driver is not running".to_string(),
        },
        (_, _) => DesktopStatus {
            ok: false,
            reason: "computer-use driver lacks macOS Accessibility permission".to_string(),
        },
    }
}

/// Find the browser window showing the page: bounds equal to the page's
/// `window.screenX/Y/outerWidth/outerHeight` (±2pt), narrowed by title when
/// several match. Returns (pid, window_id).
pub fn match_window(windows: &Value, page: &Value) -> Result<(i64, i64), String> {
    let w = page
        .get("window")
        .ok_or("content script reported no window geometry")?;
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
    let (sx, sy, ow, oh) = match (
        num(w, "screenX"),
        num(w, "screenY"),
        num(w, "outerWidth"),
        num(w, "outerHeight"),
    ) {
        (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
        _ => return Err("content script reported incomplete window geometry".to_string()),
    };
    let title = page.get("title").and_then(Value::as_str).unwrap_or("");
    let list = windows
        .get("windows")
        .and_then(Value::as_array)
        .ok_or("list_windows returned no window list")?;
    let close = |a: f64, b: f64| (a - b).abs() <= 2.0;
    let by_bounds: Vec<&Value> = list
        .iter()
        .filter(|win| {
            let b = win.get("bounds").cloned().unwrap_or(Value::Null);
            matches!(
                (num(&b, "x"), num(&b, "y"), num(&b, "width"), num(&b, "height")),
                (Some(x), Some(y), Some(bw), Some(bh)) if close(x, sx) && close(y, sy) && close(bw, ow) && close(bh, oh)
            )
        })
        .collect();
    let chosen: Vec<&Value> = if by_bounds.len() > 1 && !title.is_empty() {
        by_bounds
            .iter()
            .copied()
            .filter(|win| {
                win.get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains(title))
            })
            .collect()
    } else {
        by_bounds
    };
    match chosen.as_slice() {
        [one] => {
            let pid = one.get("pid").and_then(Value::as_i64).ok_or("window has no pid")?;
            let wid = one.get("window_id").and_then(Value::as_i64).ok_or("window has no window_id")?;
            Ok((pid, wid))
        }
        [] => Err(format!(
            "no desktop window matches the tab's window ({sx},{sy} {ow}x{oh}); page zoom or a different display scale may be in effect"
        )),
        many => Err(format!("{} desktop windows match the tab's window geometry and title", many.len())),
    }
}

/// `run_steps` arguments for one write, background delivery only.
pub fn run_steps_args(
    action: &str,
    pid: i64,
    window_id: i64,
    role: Option<&str>,
    name: Option<&str>,
    cmd: &Value,
) -> Result<Value, String> {
    let step = match action {
        "click" => json!({ "click": { "role": role, "name": name } }),
        "fill" => {
            let value = cmd
                .get("value")
                .and_then(Value::as_str)
                .ok_or("fill: missing 'value'")?;
            json!({ "set_value": { "role": role, "name": name, "value": value } })
        }
        "press" => {
            let key = cmd.get("key").and_then(Value::as_str).unwrap_or("");
            let (k, mods) = cua_key(key)
                .ok_or_else(|| format!("key '{key}' has no computer-use equivalent"))?;
            let mut args = json!({ "key": k });
            if !mods.is_empty() {
                args["modifiers"] = json!(mods);
            }
            json!({ "press_key": args })
        }
        _ => return Err(format!("{action} has no computer-use step")),
    };
    Ok(json!({
        "pid": pid,
        "window_id": window_id,
        "delivery_mode": "background",
        "steps": [step],
    }))
}

/// How a `run_steps` call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CuaOutcome {
    Done,
    /// Nothing was dispatched (validation, element lookup, or a refusal the
    /// driver reports before acting). Safe to redo through CDP.
    NotDispatched(String),
    /// The step failed after dispatch; whether it took effect is unknown.
    Unknown(String),
}

/// Refusals the driver documents as "no input sent".
const REFUSAL_CODES: &[&str] = &[
    "select_menu_would_raise_window",
    "target_focus_unconfirmed",
    "background_input_refused",
    "focus_steal_blocked",
];

pub fn run_steps_outcome(out: &Value) -> CuaOutcome {
    if out.get("ok").and_then(Value::as_bool) == Some(true) {
        return CuaOutcome::Done;
    }
    let steps = out
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let failed = steps
        .iter()
        .find(|s| s.get("ok").and_then(Value::as_bool) == Some(false));
    let Some(step) = failed else {
        let code = out.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let detail = out.get("detail").and_then(Value::as_str).unwrap_or("");
        // A batch rejected as a whole executed nothing.
        if out.get("executed").and_then(Value::as_u64) == Some(0) || code == "invalid_batch" {
            return CuaOutcome::NotDispatched(format!("{code}: {detail}"));
        }
        return CuaOutcome::Unknown(format!("{code}: {detail}"));
    };
    let phase = step.get("phase").and_then(Value::as_str).unwrap_or("");
    let code = step.get("code").and_then(Value::as_str).unwrap_or("");
    let message = step.get("message").and_then(Value::as_str).unwrap_or("");
    let text = format!("{phase}/{code}: {message}");
    if phase == "find"
        || phase == "wait_for"
        || REFUSAL_CODES.contains(&code)
        || message.contains("effect \"refused\"")
    {
        CuaOutcome::NotDispatched(text)
    } else {
        CuaOutcome::Unknown(text)
    }
}

/// The `computer-use` binary: `COMPUTER_USE_BIN`, then `PATH`, then the
/// Someone Dock bundle.
pub fn computer_use_bin() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("COMPUTER_USE_BIN") {
        let p = std::path::PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("computer-use");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    [
        "/Applications/Someone Dock.app/Contents/Resources/bin/computer-use",
        "/Applications/Someone Dock Preview.app/Contents/Resources/bin/computer-use",
    ]
    .iter()
    .map(std::path::PathBuf::from)
    .find(|p| p.is_file())
}

/// Run `computer-use <args>` and parse its stdout as JSON. Focus stealing is
/// always disabled for this process, whatever the user's policy says.
pub async fn computer_use_json(args: &[&str], timeout: Duration) -> Result<Value, String> {
    let bin = computer_use_bin()
        .ok_or("computer-use binary not found (COMPUTER_USE_BIN, PATH, Someone Dock)")?;
    log(
        "cua.exec",
        &json!({ "bin": bin.display().to_string(), "args": args }),
    );
    let child = tokio::process::Command::new(&bin)
        .args(args)
        .env("COMPUTER_USE_ALLOW_FOCUS", "0")
        .stdin(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(timeout, child)
        .await
        .map_err(|_| {
            format!(
                "computer-use {} timed out after {}ms",
                args.first().unwrap_or(&""),
                timeout.as_millis()
            )
        })?
        .map_err(|e| format!("computer-use failed to start: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    log(
        "cua.result",
        &json!({ "status": out.status.code(), "stdout": stdout, "stderr": stderr }),
    );
    if !out.status.success() {
        return Err(format!(
            "computer-use {} exited {:?}: {}",
            args.first().unwrap_or(&""),
            out.status.code(),
            stderr.trim()
        ));
    }
    serde_json::from_str(stdout.trim()).map_err(|e| {
        format!(
            "computer-use returned non-JSON output ({e}): {}",
            stdout.trim()
        )
    })
}

/// Probe desktop permission, cached briefly so a burst of writes costs one
/// probe. A probe failure is a "no" with its reason, never an error.
pub async fn desktop_status(cache: &mut Option<(Instant, DesktopStatus)>) -> DesktopStatus {
    const TTL: Duration = Duration::from_secs(30);
    if let Some((at, status)) = cache.as_ref() {
        if at.elapsed() < TTL {
            return status.clone();
        }
    }
    let status = if !cfg!(target_os = "macos") {
        DesktopStatus {
            ok: false,
            reason: "computer-use writes are macOS-only".to_string(),
        }
    } else {
        match computer_use_json(&["status", "--json"], Duration::from_secs(5)).await {
            Ok(v) => desktop_status_from(&v),
            Err(e) => DesktopStatus {
                ok: false,
                reason: e,
            },
        }
    };
    *cache = Some((Instant::now(), status.clone()));
    status
}

// ---------------------------------------------------------------------------
// Routing flow
// ---------------------------------------------------------------------------

/// What routing needs from the daemon. The daemon implements it over the
/// relay and its CDP handlers; tests implement it with a recorder, which is
/// how "a read sends no CDP command" is checked.
#[allow(async_fn_in_trait)]
pub trait ChannelIo {
    /// Ok when `ABExt.csRead` can serve this session, else why not.
    async fn cs_available(&mut self) -> Result<(), String>;
    /// One content-script read op on the active tab.
    async fn cs_call(&mut self, op: &str, args: Value) -> Result<Value, String>;
    /// The CDP handler for a routed action.
    async fn cdp(&mut self, action: &str, cmd: &Value) -> Result<Value, String>;
    async fn desktop(&mut self) -> DesktopStatus;
    async fn computer_use(&mut self, args: &[&str], timeout: Duration) -> Result<Value, String>;
    fn active_target(&self) -> Option<String>;
    fn ref_scope(&mut self) -> &mut CsRefScope;
}

/// Route one action and attach its `route` to the reply.
pub async fn route<I: ChannelIo>(action: &str, cmd: &Value, io: &mut I) -> Result<Value, String> {
    let prefs = Prefs::from_cmd(cmd);
    let (result, route) = if is_read(action) {
        route_read(action, cmd, io, prefs).await
    } else {
        route_write(action, cmd, io, prefs).await
    };
    log(
        "route",
        &json!({
            "action": action,
            "route": route.to_json(),
            "ok": result.is_ok(),
            "error": result.as_ref().err(),
        }),
    );
    result.map(|v| annotate(v, &route))
}

fn check_ref<I: ChannelIo>(io: &mut I, ref_id: &str) -> Result<(), String> {
    let active = io.active_target();
    io.ref_scope().check(ref_id, active.as_deref())
}

async fn route_read<I: ChannelIo>(
    action: &str,
    cmd: &Value,
    io: &mut I,
    prefs: Prefs,
) -> (Result<Value, String>, Route) {
    let available = io.cs_available().await;
    let (op, args) = match read_plan(action, cmd, prefs, available) {
        ReadPlan::Fail(e) => return (Err(e), Route::cs()),
        ReadPlan::Cdp(reason) => return (io.cdp(action, cmd).await, Route::cdp(reason)),
        ReadPlan::Cs { op, args } => (op, args),
    };
    let by_ref = args.get("ref").and_then(Value::as_str).map(str::to_string);
    if let Some(r) = by_ref.as_deref() {
        if let Err(e) = check_ref(io, r) {
            return (Err(e), Route::cs());
        }
    }
    match io.cs_call(op, args).await {
        Ok(out) => {
            if action == "snapshot" {
                *io.ref_scope() = CsRefScope {
                    target_id: io.active_target(),
                    ref_count: out.get("refCount").and_then(Value::as_u64).unwrap_or(0) as usize,
                };
            }
            (read_response(action, cmd, &out), Route::cs())
        }
        // A `@cN` exists only for the content script, and a definite miss would
        // only miss again on CDP.
        Err(e) if by_ref.is_some() || cs_error_is_final(&e) => (Err(e), Route::cs()),
        Err(e) => (
            io.cdp(action, cmd).await,
            Route::cdp(format!("content script could not serve it: {e}")),
        ),
    }
}

async fn route_write<I: ChannelIo>(
    action: &str,
    cmd: &Value,
    io: &mut I,
    prefs: Prefs,
) -> (Result<Value, String>, Route) {
    let forced_cua = prefs.write == WritePref::Cua;
    let available = io.cs_available().await;
    let target = match write_gate(action, cmd, prefs, available) {
        WriteGate::Cua { target } => target,
        WriteGate::Cdp(reason) if forced_cua => {
            return (
                Err(format!("CHROME_USE_WRITE_CHANNEL=cua, but {reason}")),
                Route::cua(reason),
            )
        }
        WriteGate::Cdp(reason) => return (cdp_write(action, cmd, io).await, Route::cdp(reason)),
    };
    let desktop = io.desktop().await;
    let outcome = if desktop.ok {
        cua_write(action, cmd, io, target.as_deref()).await
    } else {
        Err(CuaFail::Before(format!(
            "no desktop permission: {}",
            desktop.reason
        )))
    };
    match outcome {
        Ok(v) => (
            Ok(v),
            Route::cua(format!("{}; background delivery", desktop.reason)),
        ),
        Err(CuaFail::Unknown(e)) => (Err(e), Route::cua(desktop.reason)),
        Err(CuaFail::Before(reason)) if forced_cua => (
            Err(format!("CHROME_USE_WRITE_CHANNEL=cua, but {reason}")),
            Route::cua(reason),
        ),
        Err(CuaFail::Before(reason)) => (cdp_write(action, cmd, io).await, Route::cdp(reason)),
    }
}

/// A CDP write. A `@cN` target is resolved to a fresh CSS path through the
/// content script first, since CDP cannot see the content script's refs.
async fn cdp_write<I: ChannelIo>(action: &str, cmd: &Value, io: &mut I) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(r) = selector.as_deref().and_then(cs_ref) else {
        return io.cdp(action, cmd).await;
    };
    check_ref(io, &r)?;
    let desc = io.cs_call("describe", json!({ "ref": r })).await?;
    let css = desc
        .get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            format!("@{r} has no CSS path (it is inside a shadow root), so CDP cannot address it")
        })?
        .to_string();
    let mut resolved = cmd.clone();
    resolved["selector"] = json!(css);
    let mut out = io.cdp(action, &resolved).await?;
    if let Some(obj) = out.as_object_mut() {
        for key in ["clicked", "filled"] {
            if obj.contains_key(key) {
                obj.insert(key.to_string(), json!(selector));
            }
        }
        obj.insert("resolvedSelector".to_string(), json!(css));
    }
    Ok(out)
}

#[derive(Debug)]
enum CuaFail {
    /// Nothing reached the page; the write may be redone through CDP.
    Before(String),
    /// The action may have happened; repeating it is the caller's decision.
    Unknown(String),
}

/// Locate through the content script, act through `computer-use run_steps`
/// (background delivery), then verify what can be verified.
async fn cua_write<I: ChannelIo>(
    action: &str,
    cmd: &Value,
    io: &mut I,
    target: Option<&str>,
) -> Result<Value, CuaFail> {
    let (page, role, name) = match target {
        Some(sel) => {
            if let Some(r) = cs_ref(sel) {
                check_ref(io, &r).map_err(CuaFail::Before)?;
            }
            let desc = io
                .cs_call("describe", target_args(sel))
                .await
                .map_err(|e| {
                    CuaFail::Before(format!("content script could not locate the target: {e}"))
                })?;
            let role = cua_element_check(action, &desc).map_err(CuaFail::Before)?;
            let name = desc
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (
                desc.get("page").cloned().unwrap_or(Value::Null),
                Some(role),
                Some(name),
            )
        }
        None => {
            let page = io.cs_call("page", json!({})).await.map_err(|e| {
                CuaFail::Before(format!("content script could not read the page: {e}"))
            })?;
            page_check(&page).map_err(CuaFail::Before)?;
            (page, None, None)
        }
    };
    let windows = io
        .computer_use(&["call", "list_windows", "{}"], Duration::from_secs(10))
        .await
        .map_err(CuaFail::Before)?;
    let (pid, window_id) = match_window(&windows, &page).map_err(CuaFail::Before)?;
    let args = run_steps_args(action, pid, window_id, role, name.as_deref(), cmd)
        .map_err(CuaFail::Before)?
        .to_string();
    let out = io
        .computer_use(&["call", "run_steps", &args], Duration::from_secs(70))
        .await
        .map_err(|e| {
            if e.contains("failed to start") || e.contains("binary not found") {
                CuaFail::Before(e)
            } else {
                CuaFail::Unknown(format!(
                    "action_outcome_unknown: computer-use run_steps failed ({e}). Read the page before repeating the action."
                ))
            }
        })?;
    match run_steps_outcome(&out) {
        CuaOutcome::Done => {}
        CuaOutcome::NotDispatched(m) => return Err(CuaFail::Before(format!("computer-use did not act: {m}"))),
        CuaOutcome::Unknown(m) => {
            return Err(CuaFail::Unknown(format!(
                "action_outcome_unknown: computer-use step failed after dispatch ({m}). Read the page before repeating the action."
            )))
        }
    }
    let label = target.unwrap_or("");
    match action {
        "fill" => {
            let want = cmd.get("value").and_then(Value::as_str).unwrap_or("");
            let got = io.cs_call("value", target_args(label)).await.map_err(|e| {
                CuaFail::Unknown(format!(
                    "computer-use set the field but reading it back failed: {e}"
                ))
            })?;
            match got.get("value").and_then(Value::as_str) {
                Some(v) if v == want => Ok(json!({ "filled": label, "verified": true })),
                // Setting a value is idempotent, so CDP may redo it.
                other => Err(CuaFail::Before(format!(
                    "computer-use set the field but the page reads {:?}",
                    other.unwrap_or("")
                ))),
            }
        }
        // An AX press has no read-back; say so rather than imply it was checked.
        "click" => Ok(json!({ "clicked": label, "verified": false })),
        _ => Ok(
            json!({ "pressed": cmd.get("key").cloned().unwrap_or(Value::Null), "verified": false }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs() -> Prefs {
        Prefs {
            read: ReadPref::Cs,
            write: WritePref::Auto,
        }
    }

    #[test]
    fn prefs_come_from_forwarded_overrides_and_default_to_auto() {
        assert_eq!(Prefs::from_cmd(&json!({})), prefs());
        let p = Prefs::from_cmd(&json!({ "_readChannel": "cdp", "_writeChannel": "CUA" }));
        assert_eq!(
            p,
            Prefs {
                read: ReadPref::Cdp,
                write: WritePref::Cua
            }
        );
        assert_eq!(parse_write_pref("bogus"), None);
        assert_eq!(parse_read_pref("cs"), Some(ReadPref::Cs));
    }

    #[test]
    fn only_at_c_digits_is_a_content_script_ref() {
        assert_eq!(cs_ref("@c12"), Some("c12".to_string()));
        assert_eq!(cs_ref("c12"), None, "a bare c12 is a CSS type selector");
        assert_eq!(cs_ref("@e3"), None);
        assert_eq!(cs_ref("@c"), None);
        assert_eq!(cs_ref("@cx1"), None);
    }

    #[test]
    fn ref_scope_refuses_other_tabs_and_unknown_numbers() {
        let scope = CsRefScope {
            target_id: Some("T1".into()),
            ref_count: 3,
        };
        assert!(scope.check("c2", Some("T1")).is_ok());
        assert!(scope
            .check("c4", Some("T1"))
            .unwrap_err()
            .contains("@c1..@c3"));
        assert!(scope
            .check("c1", Some("T2"))
            .unwrap_err()
            .contains("another tab"));
        assert!(CsRefScope::default()
            .check("c1", Some("T1"))
            .unwrap_err()
            .contains("Run `snapshot`"));
    }

    #[test]
    fn reads_go_to_the_content_script_by_default() {
        let plan = read_plan("gettext", &json!({ "selector": "@c3" }), prefs(), Ok(()));
        assert_eq!(
            plan,
            ReadPlan::Cs {
                op: "text",
                args: json!({ "ref": "c3" })
            }
        );
        let plan = read_plan(
            "getattribute",
            &json!({ "selector": "#a", "attribute": "href" }),
            prefs(),
            Ok(()),
        );
        assert_eq!(
            plan,
            ReadPlan::Cs {
                op: "attr",
                args: json!({ "selector": "#a", "name": "href" })
            }
        );
        assert_eq!(
            read_plan("url", &json!({}), prefs(), Ok(())),
            ReadPlan::Cs {
                op: "page",
                args: json!({})
            }
        );
        assert_eq!(
            read_plan("title", &json!({}), prefs(), Ok(())),
            ReadPlan::Cs {
                op: "page",
                args: json!({})
            }
        );
        let plan = read_plan(
            "snapshot",
            &json!({ "id": "1", "action": "snapshot", "interactive": true, "maxDepth": 3, "_clickMode": "x" }),
            prefs(),
            Ok(()),
        );
        assert_eq!(
            plan,
            ReadPlan::Cs {
                op: "snapshot",
                args: json!({ "interactive": true, "maxDepth": 3 })
            }
        );
    }

    #[test]
    fn reads_fall_back_to_cdp_only_with_a_reason() {
        let cdp = |p: ReadPlan| match p {
            ReadPlan::Cdp(r) => r,
            other => panic!("expected CDP, got {other:?}"),
        };
        assert_eq!(
            cdp(read_plan(
                "url",
                &json!({}),
                Prefs {
                    read: ReadPref::Cdp,
                    ..prefs()
                },
                Ok(())
            )),
            "CHROME_USE_READ_CHANNEL=cdp"
        );
        assert_eq!(
            cdp(read_plan(
                "url",
                &json!({}),
                prefs(),
                Err("not on the extension relay".into())
            )),
            "not on the extension relay"
        );
        assert!(cdp(read_plan(
            "gettext",
            &json!({ "selector": "@e4" }),
            prefs(),
            Ok(())
        ))
        .contains("CDP snapshot ref"));
        assert!(cdp(read_plan(
            "gettext",
            &json!({ "allFrames": true }),
            prefs(),
            Ok(())
        ))
        .contains("--all-frames"));
        assert!(cdp(read_plan(
            "snapshot",
            &json!({ "cursor": true }),
            prefs(),
            Ok(())
        ))
        .contains("'cursor'"));
        assert!(cdp(read_plan(
            "snapshot",
            &json!({ "diff": true }),
            prefs(),
            Ok(())
        ))
        .contains("'diff'"));
        // An option explicitly off is not an option in use.
        assert!(matches!(
            read_plan("snapshot", &json!({ "diff": false }), prefs(), Ok(())),
            ReadPlan::Cs { .. }
        ));
    }

    #[test]
    fn deterministic_content_script_misses_do_not_retry_on_cdp() {
        assert!(cs_error_is_final(
            "cs_read: not_found: no element matches #x"
        ));
        assert!(cs_error_is_final(
            "cs_read: stale_ref: ref c3 is no longer on this page"
        ));
        assert!(!cs_error_is_final(
            "cs_read: bad_selector: not a CSS selector: text=Go"
        ));
        assert!(!cs_error_is_final(
            "cs_read: executeScript failed: Cannot access contents"
        ));
    }

    #[test]
    fn snapshot_renders_like_the_tree_with_c_refs() {
        let nodes = vec![
            json!({ "role": "heading", "name": "Welcome", "level": 1, "depth": 0 }),
            json!({ "role": "textbox", "name": "Email", "ref": "c1", "value": "a@b.c", "depth": 1 }),
            json!({ "role": "checkbox", "name": "Agree", "ref": "c2", "checked": true, "disabled": true, "depth": 1 }),
            json!({ "role": "link", "name": "Docs", "ref": "c3", "url": "https://x/docs", "depth": 0 }),
        ];
        assert_eq!(
            render_snapshot(&nodes, false),
            "- heading \"Welcome\" [level=1]\n  - textbox \"Email\" [ref=c1]: a@b.c\n  - checkbox \"Agree\" [ref=c2, checked=true, disabled]\n- link \"Docs\" [ref=c3] -> https://x/docs"
        );
        assert!(render_snapshot(&nodes, true)
            .lines()
            .all(|l| l.starts_with("- ")));
    }

    #[test]
    fn read_replies_keep_the_cdp_handlers_shape() {
        let out = json!({
            "url": "https://x/", "nodes": [{ "role": "button", "name": "Go", "ref": "c1", "depth": 0 }],
            "frames": 1, "truncated": false
        });
        let r = read_response("snapshot", &json!({}), &out).unwrap();
        assert_eq!(r["origin"], "https://x/");
        assert_eq!(r["refs"]["c1"]["name"], "Go");
        assert!(r["snapshot"]
            .as_str()
            .unwrap()
            .contains("1 iframe(s) not expanded"));
        let r = read_response(
            "boundingbox",
            &json!({}),
            &json!({ "box": { "x": 1, "y": 2, "w": 3, "h": 4 } }),
        )
        .unwrap();
        assert_eq!(r, json!({ "x": 1, "y": 2, "width": 3, "height": 4 }));
        let r = read_response("title", &json!({}), &json!({ "title": "T", "url": "u" })).unwrap();
        assert_eq!(r, json!({ "title": "T" }));
    }

    #[test]
    fn write_gate_keeps_cdp_only_shapes_on_cdp() {
        let gate = |a: &str, c: Value| write_gate(a, &c, prefs(), Ok(()));
        assert_eq!(
            gate("click", json!({ "selector": "@c2" })),
            WriteGate::Cua {
                target: Some("@c2".into())
            }
        );
        assert_eq!(
            gate("fill", json!({ "selector": "#q", "value": "x" })),
            WriteGate::Cua {
                target: Some("#q".into())
            }
        );
        assert_eq!(
            gate("press", json!({ "key": "Enter" })),
            WriteGate::Cua { target: None }
        );
        let cdp = |g: WriteGate| match g {
            WriteGate::Cdp(r) => r,
            other => panic!("expected CDP, got {other:?}"),
        };
        assert!(cdp(gate("click", json!({ "x": 1, "y": 2 }))).contains("coordinate"));
        assert!(cdp(gate("click", json!({ "selector": "a", "newTab": true }))).contains("newTab"));
        assert!(cdp(gate("click", json!({ "selector": "@e1" }))).contains("CDP snapshot ref"));
        assert!(
            cdp(gate("click", json!({ "selector": "a", "observe": true }))).contains("--observe")
        );
        assert!(cdp(gate("press", json!({ "key": "Enter", "hold": 300 }))).contains("--hold"));
        assert!(
            cdp(gate("press", json!({ "key": "Enter", "selector": "#q" }))).contains("--selector")
        );
        assert!(cdp(gate("press", json!({ "key": "MediaPlayPause" })))
            .contains("no computer-use equivalent"));
        assert_eq!(
            cdp(write_gate(
                "click",
                &json!({ "selector": "a" }),
                Prefs {
                    write: WritePref::Cdp,
                    ..prefs()
                },
                Ok(())
            )),
            "CHROME_USE_WRITE_CHANNEL=cdp"
        );
    }

    #[test]
    fn keys_map_to_computer_use_names() {
        assert_eq!(cua_key("Enter"), Some(("return".into(), vec![])));
        assert_eq!(
            cua_key("Control+a"),
            Some(("a".into(), vec!["ctrl".into()]))
        );
        assert_eq!(
            cua_key("Meta+Shift+K"),
            Some(("k".into(), vec!["cmd".into(), "shift".into()]))
        );
        assert_eq!(cua_key("F5"), Some(("f5".into(), vec![])));
        assert_eq!(cua_key("F13"), None);
        assert_eq!(cua_key("Hyper+a"), None);
    }

    fn page(visibility: &str) -> Value {
        json!({
            "title": "Login", "visibilityState": visibility,
            "window": { "screenX": 0, "screenY": 30, "outerWidth": 1920, "outerHeight": 984 }
        })
    }

    #[test]
    fn element_check_requires_a_reachable_unambiguous_element() {
        let ok = json!({
            "role": "button", "name": "Sign in", "visible": true, "inViewport": true,
            "disabled": false, "sameRoleName": 1, "page": page("visible")
        });
        assert_eq!(cua_element_check("click", &ok), Ok("button"));
        let with = |k: &str, v: Value| {
            let mut d = ok.clone();
            d[k] = v;
            cua_element_check("click", &d).unwrap_err()
        };
        assert!(with("page", page("hidden")).contains("tab is hidden"));
        assert!(with("inViewport", json!(false)).contains("viewport"));
        assert!(with("visible", json!(false)).contains("not visible"));
        assert!(with("disabled", json!(true)).contains("disabled"));
        assert!(with("role", json!("slider")).contains("no computer-use mapping"));
        assert!(with("name", json!("")).contains("no accessible name"));
        assert!(with("sameRoleName", json!(2)).contains("2 visible elements"));
        assert!(cua_element_check("fill", &ok)
            .unwrap_err()
            .contains("not a text field"));
    }

    #[test]
    fn desktop_permission_needs_a_running_driver_with_accessibility() {
        let s = |d: bool, a: bool| json!({ "permissions": { "daemon_running": d, "accessibility": a, "screen_recording": false } });
        assert!(desktop_status_from(&s(true, true)).ok);
        assert!(desktop_status_from(&s(true, false))
            .reason
            .contains("Accessibility"));
        assert!(desktop_status_from(&s(false, true))
            .reason
            .contains("not running"));
        assert!(!desktop_status_from(&json!({})).ok);
    }

    #[test]
    fn window_is_matched_by_geometry_then_title() {
        // Shape taken from a real `computer-use call list_windows` reply.
        let windows = json!({ "windows": [
            { "pid": 82877, "window_id": 99036, "title": "passport.jd.com 想要", "bounds": { "x": 121.0, "y": 110.0, "width": 320.0, "height": 154.0 } },
            { "pid": 82877, "window_id": 98991, "title": "Login", "bounds": { "x": 0.0, "y": 30.0, "width": 1920.0, "height": 984.0 } },
            { "pid": 82877, "window_id": 1, "title": "Other", "bounds": { "x": 0.0, "y": 30.0, "width": 1920.0, "height": 984.0 } }
        ]});
        assert_eq!(match_window(&windows, &page("visible")), Ok((82877, 98991)));
        let mut p = page("visible");
        p["window"]["outerWidth"] = json!(800);
        assert!(match_window(&windows, &p)
            .unwrap_err()
            .contains("no desktop window"));
        p = page("visible");
        p["title"] = json!("");
        assert!(match_window(&windows, &p)
            .unwrap_err()
            .contains("2 desktop windows"));
    }

    #[test]
    fn run_steps_are_background_and_target_by_role_and_name() {
        let a = run_steps_args("click", 1, 2, Some("button"), Some("Go"), &json!({})).unwrap();
        assert_eq!(
            a,
            json!({ "pid": 1, "window_id": 2, "delivery_mode": "background",
                    "steps": [{ "click": { "role": "button", "name": "Go" } }] })
        );
        let f = run_steps_args(
            "fill",
            1,
            2,
            Some("textfield"),
            Some("Email"),
            &json!({ "value": "x@y" }),
        )
        .unwrap();
        assert_eq!(
            f["steps"][0],
            json!({ "set_value": { "role": "textfield", "name": "Email", "value": "x@y" } })
        );
        let p = run_steps_args("press", 1, 2, None, None, &json!({ "key": "Control+a" })).unwrap();
        assert_eq!(
            p["steps"][0],
            json!({ "press_key": { "key": "a", "modifiers": ["ctrl"] } })
        );
        assert!(
            a.get("foreground_fallback").is_none(),
            "never escalate to the foreground"
        );
    }

    #[test]
    fn run_steps_outcome_separates_not_dispatched_from_unknown() {
        assert_eq!(
            run_steps_outcome(&json!({ "ok": true, "executed": 1 })),
            CuaOutcome::Done
        );
        // Shapes taken from real `computer-use call run_steps` replies.
        let find = json!({ "executed": 1, "failed_step": 0, "ok": false, "steps": [
            { "code": "not_found", "index": 0, "message": "no button \"X\" in window 98991", "ok": false, "phase": "find", "tool": "click" }
        ], "total": 1 });
        assert!(
            matches!(run_steps_outcome(&find), CuaOutcome::NotDispatched(m) if m.starts_with("find/not_found"))
        );
        let invalid = json!({ "code": "invalid_batch", "detail": "click: invalid arguments", "executed": 0, "failed_step": 0, "ok": false });
        assert!(matches!(
            run_steps_outcome(&invalid),
            CuaOutcome::NotDispatched(_)
        ));
        let refused = json!({ "ok": false, "steps": [
            { "code": "select_menu_would_raise_window", "ok": false, "phase": "action", "message": "refused" }
        ]});
        assert!(matches!(
            run_steps_outcome(&refused),
            CuaOutcome::NotDispatched(_)
        ));
        let after = json!({ "ok": false, "steps": [
            { "code": "ax_error", "ok": false, "phase": "action", "message": "AXPress failed" }
        ]});
        assert!(
            matches!(run_steps_outcome(&after), CuaOutcome::Unknown(m) if m.contains("AXPress failed"))
        );
    }

    #[test]
    fn annotate_adds_route_to_the_reply() {
        let v = annotate(json!({ "clicked": "@c1" }), &Route::cua("x"));
        assert_eq!(
            v,
            json!({ "clicked": "@c1", "route": { "channel": "cua", "reason": "x" } })
        );
    }

    // ---- routing flow, against a recording fake of the daemon's I/O ----

    struct FakeIo {
        calls: Vec<String>,
        cs_available: Result<(), String>,
        cs: std::collections::HashMap<&'static str, Result<Value, String>>,
        cs_args: Vec<Value>,
        cdp_reply: Result<Value, String>,
        cdp_cmds: Vec<Value>,
        desktop: DesktopStatus,
        cua: std::collections::HashMap<&'static str, Result<Value, String>>,
        cua_args: Vec<Vec<String>>,
        target: Option<String>,
        scope: CsRefScope,
    }

    impl FakeIo {
        fn new(desktop_ok: bool) -> Self {
            let page = json!({
                "url": "https://x/login", "title": "Login", "visibilityState": "visible",
                "window": { "screenX": 0, "screenY": 30, "outerWidth": 1920, "outerHeight": 984 }
            });
            let mut cs = std::collections::HashMap::new();
            cs.insert("snapshot", Ok(json!({
                "url": "https://x/login", "refCount": 2, "frames": 0, "truncated": false,
                "nodes": [
                    { "ref": "c1", "role": "button", "name": "Sign in", "depth": 0, "selector": "#go" },
                    { "ref": "c2", "role": "textbox", "name": "Email", "depth": 0, "selector": "#email" }
                ]
            })));
            cs.insert(
                "describe",
                Ok(json!({
                    "role": "button", "name": "Sign in", "selector": "#go", "visible": true,
                    "inViewport": true, "disabled": false, "sameRoleName": 1, "page": page.clone()
                })),
            );
            cs.insert(
                "text",
                Ok(json!({ "text": "Sign in", "url": "https://x/login" })),
            );
            cs.insert("page", Ok(page));
            cs.insert("value", Ok(json!({ "value": "ada@example.com" })));
            let mut cua = std::collections::HashMap::new();
            cua.insert("list_windows", Ok(json!({ "windows": [
                { "pid": 42, "window_id": 7, "title": "Login", "bounds": { "x": 0.0, "y": 30.0, "width": 1920.0, "height": 984.0 } }
            ]})));
            cua.insert(
                "run_steps",
                Ok(json!({ "ok": true, "executed": 1, "total": 1 })),
            );
            FakeIo {
                calls: Vec::new(),
                cs_available: Ok(()),
                cs,
                cs_args: Vec::new(),
                cdp_reply: Ok(json!({ "clicked": "#go" })),
                cdp_cmds: Vec::new(),
                desktop: DesktopStatus {
                    ok: desktop_ok,
                    reason: if desktop_ok {
                        "driver ok".into()
                    } else {
                        "computer-use driver lacks macOS Accessibility permission".into()
                    },
                },
                cua,
                cua_args: Vec::new(),
                target: Some("T1".into()),
                scope: CsRefScope {
                    target_id: Some("T1".into()),
                    ref_count: 2,
                },
            }
        }
        fn cdp_calls(&self) -> usize {
            self.calls.iter().filter(|c| c.starts_with("cdp:")).count()
        }
        fn cua_calls(&self) -> usize {
            self.calls.iter().filter(|c| c.starts_with("cua:")).count()
        }
    }

    impl ChannelIo for FakeIo {
        async fn cs_available(&mut self) -> Result<(), String> {
            self.cs_available.clone()
        }
        async fn cs_call(&mut self, op: &str, args: Value) -> Result<Value, String> {
            self.calls.push(format!("cs:{op}"));
            self.cs_args.push(args);
            self.cs
                .get(op)
                .cloned()
                .unwrap_or_else(|| Err(format!("no fake for {op}")))
        }
        async fn cdp(&mut self, action: &str, cmd: &Value) -> Result<Value, String> {
            self.calls.push(format!("cdp:{action}"));
            self.cdp_cmds.push(cmd.clone());
            self.cdp_reply.clone()
        }
        async fn desktop(&mut self) -> DesktopStatus {
            self.calls.push("desktop".into());
            self.desktop.clone()
        }
        async fn computer_use(
            &mut self,
            args: &[&str],
            _timeout: Duration,
        ) -> Result<Value, String> {
            let tool = args.get(1).copied().unwrap_or("");
            self.calls.push(format!("cua:{tool}"));
            self.cua_args
                .push(args.iter().map(|a| a.to_string()).collect());
            let key: &'static str = if tool == "list_windows" {
                "list_windows"
            } else {
                "run_steps"
            };
            self.cua.get(key).cloned().unwrap()
        }
        fn active_target(&self) -> Option<String> {
            self.target.clone()
        }
        fn ref_scope(&mut self) -> &mut CsRefScope {
            &mut self.scope
        }
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn reads_never_reach_cdp_and_mint_refs_for_this_tab() {
        let mut io = FakeIo::new(true);
        io.scope = CsRefScope::default();
        let snap = run(route("snapshot", &json!({ "interactive": true }), &mut io)).unwrap();
        assert_eq!(snap["route"]["channel"], "cs");
        assert!(snap["snapshot"]
            .as_str()
            .unwrap()
            .contains("- button \"Sign in\" [ref=c1]"));
        assert_eq!(io.scope.target_id.as_deref(), Some("T1"));
        assert_eq!(io.scope.ref_count, 2);
        let text = run(route("gettext", &json!({ "selector": "@c1" }), &mut io)).unwrap();
        assert_eq!(text["text"], "Sign in");
        let url = run(route("url", &json!({}), &mut io)).unwrap();
        assert_eq!(url["url"], "https://x/login");
        assert_eq!(io.calls, vec!["cs:snapshot", "cs:text", "cs:page"]);
        assert_eq!(io.cs_args[1], json!({ "ref": "c1" }));
        assert_eq!(io.cdp_calls(), 0, "no read loaded CDP");
    }

    #[test]
    fn a_read_the_content_script_cannot_serve_falls_back_to_cdp_with_its_reason() {
        let mut io = FakeIo::new(false);
        io.cs.insert(
            "text",
            Err("cs_read: executeScript failed: Cannot access contents of url".into()),
        );
        io.cdp_reply = Ok(json!({ "text": "from cdp" }));
        let out = run(route("gettext", &json!({ "selector": "main" }), &mut io)).unwrap();
        assert_eq!(out["text"], "from cdp");
        assert_eq!(out["route"]["channel"], "cdp");
        assert!(out["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("Cannot access contents"));

        // An old extension: straight to CDP, the content script is not tried.
        let mut io = FakeIo::new(false);
        io.cs_available = Err("the connected extension predates content-script reads".into());
        io.cdp_reply = Ok(json!({ "title": "T" }));
        let out = run(route("title", &json!({}), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cdp");
        assert_eq!(io.calls, vec!["cdp:title"]);
    }

    #[test]
    fn a_definite_content_script_miss_is_reported_not_retried_on_cdp() {
        let mut io = FakeIo::new(false);
        io.cs.insert(
            "text",
            Err("cs_read: not_found: no element matches #x".into()),
        );
        assert!(run(route("gettext", &json!({ "selector": "#x" }), &mut io))
            .unwrap_err()
            .contains("not_found"));
        // A content-script ref has no CDP meaning, whatever the failure.
        io.cs
            .insert("text", Err("cs_read: executeScript failed: boom".into()));
        assert!(
            run(route("gettext", &json!({ "selector": "@c1" }), &mut io))
                .unwrap_err()
                .contains("boom")
        );
        assert_eq!(io.cdp_calls(), 0);
        // And a ref from another tab never reaches the page at all.
        io.target = Some("T2".into());
        assert!(
            run(route("gettext", &json!({ "selector": "@c1" }), &mut io))
                .unwrap_err()
                .contains("another tab")
        );
        assert_eq!(io.calls, vec!["cs:text", "cs:text"]);
    }

    #[test]
    fn without_desktop_permission_a_write_goes_to_cdp_with_the_ref_resolved() {
        let mut io = FakeIo::new(false);
        let out = run(route("click", &json!({ "selector": "@c1" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cdp");
        assert!(out["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("Accessibility"));
        assert_eq!(out["clicked"], "@c1");
        assert_eq!(out["resolvedSelector"], "#go");
        assert_eq!(
            io.cdp_cmds[0]["selector"], "#go",
            "CDP got the content script's CSS path, not @c1"
        );
        assert_eq!(io.calls, vec!["desktop", "cs:describe", "cdp:click"]);
        assert_eq!(io.cua_calls(), 0);
    }

    #[test]
    fn with_desktop_permission_a_write_goes_to_computer_use_in_the_background() {
        let mut io = FakeIo::new(true);
        let out = run(route("click", &json!({ "selector": "@c1" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cua");
        assert!(out["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("background delivery"));
        assert_eq!(out["clicked"], "@c1");
        assert_eq!(out["verified"], false, "an AX press has no read-back");
        assert_eq!(
            io.calls,
            vec![
                "desktop",
                "cs:describe",
                "cua:list_windows",
                "cua:run_steps"
            ]
        );
        assert_eq!(io.cdp_calls(), 0, "the write loaded no CDP session");
        let steps: Value = serde_json::from_str(&io.cua_args[1][2]).unwrap();
        assert_eq!(
            steps,
            json!({ "pid": 42, "window_id": 7, "delivery_mode": "background",
                    "steps": [{ "click": { "role": "button", "name": "Sign in" } }] })
        );
    }

    #[test]
    fn computer_use_that_did_not_act_falls_back_to_cdp() {
        let mut io = FakeIo::new(true);
        io.cua.insert("run_steps", Ok(json!({ "ok": false, "executed": 1, "steps": [
            { "code": "not_found", "phase": "find", "ok": false, "message": "no button \"Sign in\" in window 7" }
        ]})));
        let out = run(route("click", &json!({ "selector": "@c1" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cdp");
        assert!(out["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("find/not_found"));
        assert_eq!(io.cdp_calls(), 1);
    }

    #[test]
    fn computer_use_that_may_have_acted_is_an_error_not_a_retry() {
        let mut io = FakeIo::new(true);
        io.cua.insert(
            "run_steps",
            Ok(json!({ "ok": false, "executed": 1, "steps": [
                { "code": "ax_error", "phase": "action", "ok": false, "message": "AXPress failed" }
            ]})),
        );
        let err = run(route("click", &json!({ "selector": "@c1" }), &mut io)).unwrap_err();
        assert!(err.starts_with("action_outcome_unknown"));
        assert_eq!(
            io.cdp_calls(),
            0,
            "a click that may have landed is never repeated"
        );
    }

    #[test]
    fn a_computer_use_fill_is_verified_through_the_content_script() {
        let mut io = FakeIo::new(true);
        io.cs.insert(
            "describe",
            Ok(json!({
                "role": "textbox", "name": "Email", "selector": "#email", "visible": true,
                "inViewport": true, "disabled": false, "sameRoleName": 1,
                "page": io.cs["page"].clone().unwrap()
            })),
        );
        let ok = run(route(
            "fill",
            &json!({ "selector": "@c2", "value": "ada@example.com" }),
            &mut io,
        ))
        .unwrap();
        assert_eq!(ok["route"]["channel"], "cua");
        assert_eq!(ok["verified"], true);
        assert_eq!(io.calls.last().unwrap(), "cs:value");

        // The page did not take the value: fill is idempotent, so CDP redoes it.
        io.calls.clear();
        io.cs.insert("value", Ok(json!({ "value": "" })));
        io.cdp_reply = Ok(json!({ "filled": "#email" }));
        let redo = run(route(
            "fill",
            &json!({ "selector": "@c2", "value": "ada@example.com" }),
            &mut io,
        ))
        .unwrap();
        assert_eq!(redo["route"]["channel"], "cdp");
        assert!(redo["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("page reads"));
        assert_eq!(io.cdp_cmds.last().unwrap()["selector"], "#email");
    }

    #[test]
    fn an_element_computer_use_cannot_reach_goes_to_cdp() {
        let mut io = FakeIo::new(true);
        let mut d = io.cs["describe"].clone().unwrap();
        d["page"]["visibilityState"] = json!("hidden");
        io.cs.insert("describe", Ok(d));
        let out = run(route("click", &json!({ "selector": "#go" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cdp");
        assert!(out["route"]["reason"]
            .as_str()
            .unwrap()
            .contains("tab is hidden"));
        assert_eq!(io.cua_calls(), 0);
    }

    #[test]
    fn a_page_level_key_press_goes_to_computer_use() {
        let mut io = FakeIo::new(true);
        let out = run(route("press", &json!({ "key": "Enter" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cua");
        assert_eq!(out["pressed"], "Enter");
        assert_eq!(
            io.calls,
            vec!["desktop", "cs:page", "cua:list_windows", "cua:run_steps"]
        );
        let steps: Value = serde_json::from_str(&io.cua_args[1][2]).unwrap();
        assert_eq!(
            steps["steps"][0],
            json!({ "press_key": { "key": "return" } })
        );
    }

    #[test]
    fn forced_channels_fail_instead_of_falling_back() {
        let mut io = FakeIo::new(false);
        let err = run(route(
            "click",
            &json!({ "selector": "@c1", "_writeChannel": "cua" }),
            &mut io,
        ))
        .unwrap_err();
        assert!(err.contains("CHROME_USE_WRITE_CHANNEL=cua") && err.contains("Accessibility"));
        assert_eq!(io.cdp_calls(), 0);

        let mut io = FakeIo::new(true);
        let out = run(route(
            "click",
            &json!({ "selector": "#go", "_writeChannel": "cdp" }),
            &mut io,
        ))
        .unwrap();
        assert_eq!(
            out["route"],
            json!({ "channel": "cdp", "reason": "CHROME_USE_WRITE_CHANNEL=cdp" })
        );
        assert_eq!(
            io.calls,
            vec!["cdp:click"],
            "no desktop probe, no content script"
        );

        let mut io = FakeIo::new(true);
        let out = run(route("url", &json!({ "_readChannel": "cdp" }), &mut io)).unwrap();
        assert_eq!(out["route"]["channel"], "cdp");
        assert_eq!(io.calls, vec!["cdp:url"]);
    }

    #[cfg(unix)]
    #[test]
    fn computer_use_runs_with_focus_stealing_disabled() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cu-channel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("computer-use");
        std::fs::write(
            &bin,
            "#!/bin/sh\nprintf '{\"allow_focus\":\"%s\",\"arg1\":\"%s\",\"arg2\":\"%s\"}' \"$COMPUTER_USE_ALLOW_FOCUS\" \"$1\" \"$2\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Only this test sets COMPUTER_USE_BIN; the user's own policy says 1.
        std::env::set_var("COMPUTER_USE_BIN", &bin);
        std::env::set_var("COMPUTER_USE_ALLOW_FOCUS", "1");
        let out = run(computer_use_json(
            &["call", "run_steps"],
            Duration::from_secs(5),
        ));
        std::env::remove_var("COMPUTER_USE_BIN");
        std::env::remove_var("COMPUTER_USE_ALLOW_FOCUS");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            out.unwrap(),
            json!({ "allow_focus": "0", "arg1": "call", "arg2": "run_steps" })
        );
    }
}
