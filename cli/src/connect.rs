//! `chrome-use connect` — zero-confirmation control of the user's real,
//! logged-in Chrome via the `ab-connect` MV3 extension over Chrome **native
//! messaging** (no localhost port, no token; Chrome authenticates the extension
//! to this host by id).
//!
//! Two pieces live here:
//! - `run_connect` — `--install` writes the native-messaging host manifest (and
//!   a tiny launcher) so Chrome will spawn us; with no flag it reports status.
//! - `run_nm_host` — the hidden `__nm-host` mode Chrome launches: it speaks the
//!   native-messaging stdio framing (4-byte little-endian length + JSON).
//!
//! This step wires the transport end-to-end (Chrome ⇄ host). Bridging the host
//! to the daemon's relay + CdpClient is layered on next.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Native-messaging host name; must match `HOST_NAME` in the extension and the
/// manifest filename. Every shipped extension, the Web Store build included,
/// connects to this name, so renaming it breaks the relay for them.
pub const HOST_NAME: &str = "com.agent_browser.connect";

/// Every native-messaging host name this CLI installs and accepts.
pub const HOST_NAMES: &[&str] = &[HOST_NAME];

/// Stable id of the `ab-connect` extension, pinned by the `key` in its
/// manifest.json. This fork ships the extension for developer-mode "Load
/// unpacked", and Chrome only lets this extension talk to our native-messaging
/// host.
pub const EXTENSION_ID: &str = "ciiljdlhdpfckdcfkphgmfalanpdejep";

/// Upstream Chrome Web Store extension id (not published by ArcheMind).
/// Never allowed in `allowed_origins` and never installed; kept solely so
/// `extension status` can detect it and ask the user to remove it.
const UPSTREAM_STORE_EXTENSION_ID: &str = "knfcmbamhjmaonkfnjhldjedeobeafmk";

/// Legacy macOS configuration-profile identifiers that force-installed the
/// extension (earlier agent-browser/pwtk/leeguoo releases and earlier
/// ArcheMind profile builds). None are generated anymore; `extension status`
/// and `extension install` still detect them so the user can remove them.
const LEGACY_PROFILE_IDS: &[&str] = &[
    "work.pwtk.agent-browser.ab-connect",
    "work.pwtk.chrome-use.ab-connect",
    "com.leeguoo.chrome-use.connect",
    "org.archemind.chrome-use.connect",
];

/// `chrome-use browsers` — list the Chrome profiles whose ab-connect worker is
/// currently connected to the relay, so an agent/user can pin a session to one
/// with `--browser <id|email>` (issue #60). Local; no daemon.
pub fn run_browsers(json: bool) {
    let profiles = list_relay_profiles();
    // The profile the CLI drives without `--browser`. Must match what actually
    // gets bound, not the last `hello` writer — marking the wrong row `default`
    // was the third symptom of #319.
    let default = driving_profile().map(|(id, _)| id);
    if json {
        let arr: Vec<_> = profiles
            .iter()
            .map(|(id, email, ws)| {
                serde_json::json!({
                    "id": id,
                    "email": email,
                    "wsUrl": ws,
                    "default": default.as_deref() == Some(id.as_str()),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": { "browsers": arr }
            }))
            .unwrap_or_default()
        );
        return;
    }
    if profiles.is_empty() {
        // A stale native-host launcher (its target binary moved/deleted) makes
        // Chrome's connectNative fail instantly, so the relay never connects and
        // this list is empty for a reason that has nothing to do with the
        // extension version. Surface that cause instead of only blaming ab-connect.
        let host = native_host_report();
        if !host.manifests.is_empty() && !host.is_healthy() {
            let bin = host.target_bin.as_deref().unwrap_or("<unresolved>");
            println!(
                "no connected Chrome profiles.\n\
                 The native-messaging host is broken: its launcher points at a binary that is \
                 missing or not executable ({bin}).\n\
                 Chrome can't start the host, so the relay can't connect. Fix it:\n  \
                 chrome-use extension connect      (repoints the host at this binary)\n  \
                 chrome-use doctor                 (full diagnosis)"
            );
            return;
        }
        println!(
            "no connected Chrome profiles.\n\
             (needs ab-connect \u{2265}0.5.3; if Chrome is running, try `chrome-use reconnect` \
             or `chrome-use doctor`.)"
        );
        return;
    }
    println!("Connected Chrome profiles — drive one with `--browser <id|email>`:");
    for (id, email, _) in &profiles {
        let mark = if default.as_deref() == Some(id.as_str()) {
            "  (default)"
        } else {
            ""
        };
        match email {
            Some(e) => println!("  {e}  [{id}]{mark}"),
            None => println!(
                "  {id}{mark}  (no email — grant the ext `identity` permission to show it)"
            ),
        }
    }
}

/// `chrome-use extension <install|uninstall|status>` (local; no daemon).
/// `args` is the cleaned argv including the leading "extension".
pub fn run_connect(args: &[String], json: bool) {
    let install = args.iter().any(|a| a == "--install" || a == "install");
    let uninstall = args.iter().any(|a| a == "--uninstall" || a == "uninstall");

    if uninstall {
        let removed = remove_host_manifests();
        let profile_removed = remove_force_install_profile();
        if json {
            report(
                json,
                true,
                &format!("removed {removed} native-host manifest(s)"),
            );
        } else {
            println!("✓ removed {removed} native-host manifest(s).");
            if profile_removed {
                println!("✓ removed ~/.chrome-use/ab-connect.mobileconfig");
            }
            if cfg!(target_os = "macos") {
                let legacy_ids = approved_legacy_profiles();
                for id in legacy_ids {
                    println!(
                        "  Remove legacy policy profile: System Settings → General → Device Management (or: profiles remove -identifier {id})"
                    );
                }
            }
            println!(
                "  To remove the browser extension itself, open chrome://extensions and remove chrome-use (id {EXTENSION_ID})."
            );
        }
        return;
    }
    if install {
        run_install(args, json);
        return;
    }

    // Status.
    let manifests = installed_host_manifests();
    let installed = !manifests.is_empty();
    let extension_status = chrome_extension_status();
    let upstream_extension = upstream_extension_status();
    let relay_url = relay_url();
    // Emitted and printed right next to `drivingProfileId`, so it must describe
    // THAT profile rather than whichever worker last wrote the generic sidecar.
    let live_extension_version = relay_ext_version_driving();
    let expected_extension_version = env!("AB_CONNECT_VERSION");
    let driving_profile = driving_profile();
    let profiles = chrome_profiles();
    let policy = managed_policy_state();
    let legacy_ids = approved_legacy_profiles();
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": {
                    "installed": installed,
                    "manifests": manifests.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "manifest": manifests.first().map(|p| p.display().to_string()),
                    "hostNames": HOST_NAMES,
                    "extensionIds": {
                        "unpacked": EXTENSION_ID,
                    },
                    "extensionId": EXTENSION_ID,
                    "expectedExtensionVersion": expected_extension_version,
                    "bundledExtensionVersion": expected_extension_version,
                    "liveExtensionVersion": live_extension_version,
                    "relayUp": relay_url.is_some(),
                    "relayUrl": relay_url,
                    "chromeExtension": extension_status,
                    "upstreamExtension": upstream_extension,
                    "drivingProfileId": driving_profile.as_ref().map(|(id, _)| id.clone()),
                    "drivingProfileEmail": driving_profile.as_ref().and_then(|(_, e)| e.clone()),
                    "profiles": profiles,
                    "policy": {
                        "state": policy.as_str(),
                        "staleEntry": match &policy { PolicyState::Stale(e) => Some(e.clone()), _ => None },
                        "staleProfileIds": legacy_ids,
                    },
                }
            }))
            .unwrap_or_default()
        );
    } else if installed {
        println!("✓ native-messaging host installed ({HOST_NAME}).");
        for path in &manifests {
            println!("  {}", path.display());
        }
        println!("  unpacked extension id: {EXTENSION_ID}");
        println!("  bundled extension version (ships with this CLI): {expected_extension_version}");
        match &live_extension_version {
            Some(ver) => println!("{}", ext_version_line(ver, expected_extension_version)),
            None => {
                println!("  live extension version: unknown (relay has not reported hello yet)")
            }
        }
        if relay_url.is_some() {
            println!("✓ extension relay (__nm-host): up");
        } else {
            println!("  extension relay (__nm-host): not currently connected");
        }
        match &driving_profile {
            Some((id, Some(email))) => println!("✓ driving Chrome profile: {email} ({id})"),
            Some((id, None)) => println!(
                "✓ driving Chrome profile id: {id} \
                 (grant the extension the optional `identity` permission to also see the email)"
            ),
            None => println!(
                "  driving Chrome profile: unknown (extension predates profile reporting, or \
                 hasn't sent hello yet)"
            ),
        }
        if let Some(status) = extension_status {
            print_chrome_extension_status(&status, expected_extension_version);
        } else {
            println!("  Chrome profile extension status: not found in any Chrome profile");
        }
        let zh = ui_zh();
        let with_ext = profiles.iter().filter(|p| p.extension.is_some()).count();
        if zh {
            println!(
                "\n  Chrome profile（找到 {} 个，{} 个已装扩展）：",
                profiles.len(),
                with_ext
            );
        } else {
            println!(
                "\n  Chrome profiles ({} found, {} with the extension):",
                profiles.len(),
                with_ext
            );
        }
        for p in &profiles {
            match &p.extension {
                Some(ext) => println!(
                    "    ✓ {}  —  {}",
                    p.label(),
                    ext.version.as_deref().unwrap_or("?")
                ),
                None => println!(
                    "    ✗ {}  —  {}",
                    p.label(),
                    if zh { "未安装" } else { "missing" }
                ),
            }
        }
        if let Some(up) = &upstream_extension {
            if zh {
                println!(
                    "  ! 检测到上游 Chrome 商店版扩展（{}）—— 请在 chrome://extensions 中移除，改用本 fork 的本地解压扩展。",
                    up.id
                );
            } else {
                println!(
                    "  ! upstream Chrome Web Store extension detected ({}) — remove it at chrome://extensions and load this fork's unpacked extension instead.",
                    up.id
                );
            }
        }
        if let PolicyState::Stale(entry) = &policy {
            if zh {
                println!(
                    "  ! 检测到旧版强制安装策略（{entry}）—— 请在 系统设置 → 通用 → 设备管理 中删除对应的描述文件。"
                );
            } else {
                println!(
                    "  ! legacy force-install policy detected ({entry}) — remove its configuration profile in System Settings → General → Device Management."
                );
            }
        }
        if !legacy_ids.is_empty() {
            if zh {
                println!(
                    "  ! 检测到旧版策略描述文件（{}）—— 请在 系统设置 → 通用 → 设备管理 中删除，或运行 `profiles remove -identifier <id>`",
                    legacy_ids.join(", ")
                );
            } else {
                println!(
                    "  ! legacy policy profile(s) installed ({}) — remove in System Settings → General → Device Management, or `profiles remove -identifier <id>`",
                    legacy_ids.join(", ")
                );
            }
        }
    } else {
        println!("✗ not installed. Run: chrome-use extension install");
    }
}

/// Locate the fork's unpacked `extensions/ab-connect` directory when available
/// alongside the binary, in `CHROME_USE_EXTENSION_DIR`, or in the current repo.
fn find_unpacked_extension_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CHROME_USE_EXTENSION_DIR") {
        let p = PathBuf::from(dir);
        if p.join("manifest.json").is_file() {
            return Some(p);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            if let Some(parent) = bin_dir.parent() {
                candidates.push(parent.join("chrome-extension"));
                candidates.push(parent.join("extensions").join("ab-connect"));
            }
            if let Some(grand) = bin_dir.parent().and_then(|p| p.parent()) {
                candidates.push(grand.join("extensions").join("ab-connect"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("extensions").join("ab-connect"));
    }
    candidates
        .into_iter()
        .find(|p| p.join("manifest.json").is_file())
}

/// `extension install [--no-open]` — registers the native-messaging host for
/// our unpacked extension id ([`EXTENSION_ID`]) and guides developer-mode
/// "Load unpacked" at `chrome://extensions`. Never generates or opens a macOS
/// `.mobileconfig` profile.
fn run_install(args: &[String], json: bool) {
    let host = install_native_host();
    if let Err(e) = &host {
        report(json, false, &format!("install failed: {e}"));
        return;
    }
    let host_paths = host.unwrap_or_default();
    let no_open = args.iter().any(|a| a == "--no-open");
    let ext_dir = find_unpacked_extension_dir();
    let profiles = chrome_profiles();
    let with_ext = profiles.iter().filter(|p| p.extension.is_some()).count();
    let upstream_extension = upstream_extension_status();
    let policy = managed_policy_state();
    let legacy_ids = approved_legacy_profiles();

    if !no_open && !json {
        open_chrome_extensions();
    }

    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": {
                    "installed": host_paths,
                    "extensionId": EXTENSION_ID,
                    "extensionDir": ext_dir.as_ref().map(|p| p.display().to_string()),
                    "profiles": profiles,
                    "upstreamExtension": upstream_extension,
                    "policy": {
                        "state": policy.as_str(),
                        "staleEntry": match &policy { PolicyState::Stale(e) => Some(e.clone()), _ => None },
                        "staleProfileIds": legacy_ids,
                    },
                }
            }))
            .unwrap_or_default()
        );
        return;
    }

    let zh = ui_zh();
    if zh {
        println!("chrome-use 安装向导 — 连接你的 Chrome\n");
        println!("[1/2] native-messaging host（仅允许本 fork 扩展 {EXTENSION_ID}）");
        println!("  ✓ 已安装（{} 项配置）", host_paths.len());
        println!(
            "\n[2/2] 在 Chrome 加载已解压的扩展（找到 {} 个 profile，{} 个已装扩展）",
            profiles.len(),
            with_ext
        );
    } else {
        println!("chrome-use setup — connect your real Chrome\n");
        println!("[1/2] native-messaging host (allows only unpacked extension {EXTENSION_ID})");
        println!("  ✓ installed ({} registration(s))", host_paths.len());
        println!(
            "\n[2/2] load the unpacked extension in Chrome ({} profile(s) found, {} with extension)",
            profiles.len(),
            with_ext
        );
    }
    for p in &profiles {
        match &p.extension {
            Some(ext) => println!(
                "  ✓ {}  —  {}{}",
                p.label(),
                if zh { "扩展 " } else { "extension " },
                ext.version.as_deref().unwrap_or("?")
            ),
            None => println!(
                "  ✗ {}  —  {}",
                p.label(),
                if zh { "未安装" } else { "missing" }
            ),
        }
    }

    if with_ext == 0 && extension_blocked_by_policy() {
        print_blocked_by_policy_guidance(zh);
        return;
    }

    if zh {
        println!("\n  步骤：");
        println!("  1. 在 Chrome 打开 chrome://extensions");
        println!("  2. 打开右上角「开发者模式」");
        println!("  3. 点「加载已解压的扩展程序」，选择扩展目录：");
        if let Some(dir) = &ext_dir {
            println!("     {}", dir.display());
        } else {
            println!("     extensions/ab-connect");
        }
    } else {
        println!("\n  Steps:");
        println!("  1. Open chrome://extensions in Chrome");
        println!("  2. Turn on \"Developer mode\" (top right)");
        println!("  3. Click \"Load unpacked\" and select the extension folder:");
        if let Some(dir) = &ext_dir {
            println!("     {}", dir.display());
        } else {
            println!("     extensions/ab-connect");
        }
    }

    if let Some(up) = &upstream_extension {
        if zh {
            println!(
                "\n  ! 检测到上游 Chrome 商店版扩展（{}），请在 chrome://extensions 中将其移除。",
                up.id
            );
        } else {
            println!(
                "\n  ! Upstream Chrome Web Store extension detected ({}); remove it in chrome://extensions.",
                up.id
            );
        }
    }
    if !legacy_ids.is_empty() {
        if zh {
            println!(
                "\n  ! 检测到旧版策略描述文件（{}），请在 系统设置 → 通用 → 设备管理 中删除：",
                legacy_ids.join(", ")
            );
        } else {
            println!(
                "\n  ! Legacy configuration profile(s) detected ({}); remove in System Settings → General → Device Management:",
                legacy_ids.join(", ")
            );
        }
        for id in &legacy_ids {
            println!("     (or: profiles remove -identifier {id})");
        }
    }

    #[cfg(not(target_os = "windows"))]
    crate::silence::offer_install_time_consent();

    if zh {
        println!("\n验证：chrome-use browsers");
    } else {
        println!("\nverify:  chrome-use browsers");
    }
}

/// stdin+stderr are TTYs → a wait/confirm flow is safe (same rule as silence).
pub fn interactive_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Chinese UI for the human-facing setup/guide text? Honors CHROME_USE_LANG
/// (`zh`/`en` override), then the POSIX locale chain. JSON output stays
/// English — it's for agents, and keys/values are contract, not prose.
pub fn ui_zh() -> bool {
    if let Ok(explicit) = std::env::var("CHROME_USE_LANG") {
        if !explicit.is_empty() {
            return explicit.to_lowercase().starts_with("zh");
        }
    }
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.to_lowercase().starts_with("zh"))
}

/// Write the launcher script + native-messaging host manifest(s) (macOS/Linux),
/// or register the host in the Windows registry (Windows).
fn install_native_host() -> Result<Vec<String>, String> {
    let home = dirs::home_dir().ok_or("no home dir")?;
    let ab_dir = home.join(".chrome-use");
    std::fs::create_dir_all(&ab_dir).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        install_native_host_windows(&ab_dir, &exe)
    }
    #[cfg(not(target_os = "windows"))]
    {
        install_native_host_unix(&ab_dir, &exe)
    }
}

/// macOS/Linux: write an `nm-host.sh` launcher and drop a host manifest into
/// every Chromium-family `NativeMessagingHosts` directory that exists.
#[cfg(not(target_os = "windows"))]
fn install_native_host_unix(
    ab_dir: &std::path::Path,
    exe: &std::path::Path,
) -> Result<Vec<String>, String> {
    // Chrome execs the manifest `path` directly with the calling extension's
    // origin as argv[1]; a launcher lets us run the binary in __nm-host mode
    // regardless of how/where chrome-use is installed.
    let launcher = ab_dir.join("nm-host.sh");
    let script = format!(
        "#!/bin/sh\n# chrome-use native-messaging host launcher (auto-generated)\nexec \"{}\" __nm-host \"$@\"\n",
        exe.display()
    );
    std::fs::write(&launcher, script).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755));
    }

    // Write a manifest under every accepted host name, so the extension's
    // `connectNative(<its host name>)` finds a matching host json.
    let mut written = Vec::new();
    for dir in native_messaging_dirs() {
        if let Some(parent) = dir.parent() {
            if !parent.exists() {
                continue; // that browser isn't installed
            }
        }
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for host in HOST_NAMES {
            let manifest = native_host_manifest_json(host, &launcher.display().to_string());
            let body = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
            let path = dir.join(format!("{host}.json"));
            std::fs::write(&path, &body).map_err(|e| e.to_string())?;
            written.push(path.display().to_string());
        }
    }
    if written.is_empty() {
        return Err("no Chrome/Chromium NativeMessagingHosts directory found".into());
    }
    Ok(written)
}

/// Build the native-messaging host manifest JSON. Only our fork's unpacked
/// extension id ([`EXTENSION_ID`]) is allowed to connect.
fn native_host_manifest_json(host: &str, executable_path: &str) -> serde_json::Value {
    serde_json::json!({
        "name": host,
        "description": "chrome-use connect — native messaging host",
        "path": executable_path,
        "type": "stdio",
        "allowed_origins": [
            format!("chrome-extension://{EXTENSION_ID}/"),
        ],
    })
}

/// Windows: write host manifest(s) under `~/.chrome-use` whose `path` points
/// straight at `chrome-use.exe` (Chrome runs it directly, and main() enters
/// __nm-host mode when argv[1] is a `chrome-extension://…` origin), then
/// register each manifest under every Chromium-family browser's per-user
/// `NativeMessagingHosts` registry key.
#[cfg(target_os = "windows")]
fn install_native_host_windows(
    ab_dir: &std::path::Path,
    exe: &std::path::Path,
) -> Result<Vec<String>, String> {
    let mut registered = Vec::new();
    for host in HOST_NAMES {
        let manifest = native_host_manifest_json(host, &exe.display().to_string());
        let body = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        let manifest_path = ab_dir.join(format!("{host}.json"));
        std::fs::write(&manifest_path, &body).map_err(|e| e.to_string())?;
        let mp = manifest_path.display().to_string();
        for key in win_browser_nmh_keys(host) {
            if win_reg_add(&key, &mp) {
                registered.push(format!("{key} -> {mp}"));
            }
        }
    }
    if registered.is_empty() {
        return Err(
            "failed to register the native-messaging host in the Windows registry \
                    (reg.exe returned an error for every browser key)"
                .into(),
        );
    }
    Ok(registered)
}

/// Per-user (HKCU) `NativeMessagingHosts` registry keys for the Chromium-family
/// browsers, for one host name. Writing to a browser that isn't installed is
/// harmless — the key is simply never read.
#[cfg(target_os = "windows")]
fn win_browser_nmh_keys(host: &str) -> Vec<String> {
    [
        r"Software\Google\Chrome\NativeMessagingHosts",
        r"Software\Chromium\NativeMessagingHosts",
        r"Software\Microsoft\Edge\NativeMessagingHosts",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
    ]
    .iter()
    .map(|base| format!(r"HKCU\{base}\{host}"))
    .collect()
}

/// `reg add "<key>" /ve /t REG_SZ /d "<manifest path>" /f` — set the key's
/// default value to the manifest path. Returns whether reg.exe succeeded.
#[cfg(target_os = "windows")]
fn win_reg_add(key: &str, manifest_path: &str) -> bool {
    std::process::Command::new("reg")
        .args(["add", key, "/ve", "/t", "REG_SZ", "/d", manifest_path, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `reg delete "<key>" /f`. Returns whether reg.exe succeeded (missing key also
/// reports failure, which the caller ignores).
#[cfg(target_os = "windows")]
fn win_reg_delete(key: &str) -> bool {
    std::process::Command::new("reg")
        .args(["delete", key, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Remove any leftover `.mobileconfig` file written by an earlier version (the
/// installed profile itself is removed by the user from System Settings, or
/// via `profiles remove`).
fn remove_force_install_profile() -> bool {
    dirs::home_dir()
        .map(|h| h.join(".chrome-use").join("ab-connect.mobileconfig"))
        .filter(|p| p.exists())
        .map(|p| std::fs::remove_file(&p).is_ok())
        .unwrap_or(false)
}

fn remove_host_manifests() -> usize {
    let mut n = 0;
    // Windows keeps the manifests under ~/.chrome-use (pointed at by registry
    // keys); Unix keeps them in each browser's NativeMessagingHosts dir.
    #[cfg(target_os = "windows")]
    let dirs: Vec<PathBuf> = dirs::home_dir()
        .map(|h| vec![h.join(".chrome-use")])
        .unwrap_or_default();
    #[cfg(not(target_os = "windows"))]
    let dirs: Vec<PathBuf> = native_messaging_dirs();
    for dir in dirs {
        for host in HOST_NAMES {
            let path = dir.join(format!("{host}.json"));
            if path.exists() && std::fs::remove_file(&path).is_ok() {
                n += 1;
            }
        }
    }
    // Windows: also drop the registry keys that pointed at those manifests.
    #[cfg(target_os = "windows")]
    for host in HOST_NAMES {
        for key in win_browser_nmh_keys(host) {
            let _ = win_reg_delete(&key);
        }
    }
    n
}

/// Per-OS NativeMessagingHosts directories for Chrome + Chromium-family
/// browsers. Windows registers hosts in the registry instead, so this is
/// unused there.
#[cfg(not(target_os = "windows"))]
fn native_messaging_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(app_support) = dirs::config_dir() {
            for sub in [
                "Google/Chrome",
                "Google/Chrome Beta",
                "Google/Chrome Canary",
                "Chromium",
                "Microsoft Edge",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs_out.push(app_support.join(sub).join("NativeMessagingHosts"));
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(config) = dirs::config_dir() {
            for sub in [
                "google-chrome",
                "chromium",
                "microsoft-edge",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs_out.push(config.join(sub).join("NativeMessagingHosts"));
            }
        }
    }
    dirs_out
}

/// Health of the native-messaging host launcher — the `nm-host.sh` that Chrome
/// execs to reach the CLI. The classic silent failure: the launcher is
/// generated with `exec "<current binary>"` at install time, so if that binary
/// later moves or is deleted (e.g. a `cargo clean` on a dev build, or an
/// installer that relocated the release), Chrome's `connectNative` fails
/// instantly and the relay never connects — while `browsers` only reports
/// "no connected profiles", giving no hint of the real cause.
#[derive(Debug, Clone, Default)]
pub struct NativeHostReport {
    /// Installed `*.json` host manifests (empty ⇒ host not registered at all).
    pub manifests: Vec<PathBuf>,
    /// Launcher script path the manifests point at (`~/.chrome-use/nm-host.sh`).
    pub launcher: Option<PathBuf>,
    pub launcher_exists: bool,
    pub launcher_executable: bool,
    /// Binary the launcher `exec`s, parsed from its script body.
    pub target_bin: Option<String>,
    pub target_exists: bool,
    pub target_executable: bool,
    /// The launcher points into a `target/debug|release` build tree — fragile:
    /// a `cargo clean`/rebuild elsewhere will delete it out from under Chrome.
    pub target_is_dev_build: bool,
}

impl NativeHostReport {
    /// The launcher resolves to a runnable binary.
    pub fn is_healthy(&self) -> bool {
        self.launcher_exists
            && self.launcher_executable
            && self.target_exists
            && self.target_executable
    }
}

/// Extract the binary path from a native-host launcher script body, i.e. the
/// `<path>` in `exec "<path>" __nm-host "$@"`. Pure so it can be unit-tested.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn parse_launcher_target(script: &str) -> Option<String> {
    for line in script.lines() {
        let line = line.trim();
        let rest = match line.strip_prefix("exec ") {
            Some(r) => r.trim(),
            None => continue,
        };
        // Quoted form: exec "…/chrome-use" __nm-host "$@"
        if let Some(after) = rest.strip_prefix('"') {
            if let Some(end) = after.find('"') {
                return Some(after[..end].to_string());
            }
        }
        // Unquoted fallback: exec /path/chrome-use __nm-host "$@"
        if let Some(tok) = rest.split_whitespace().next() {
            return Some(tok.to_string());
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn path_is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Inspect the native-messaging host launcher and the binary it targets.
/// Drives the `chrome-use doctor` native-host check.
pub fn native_host_report() -> NativeHostReport {
    let mut report = NativeHostReport {
        manifests: installed_host_manifests(),
        ..Default::default()
    };

    // The launcher path is authoritative from the manifest (not assumed), so a
    // manifest that points somewhere unexpected is still diagnosed correctly.
    let launcher = report
        .manifests
        .iter()
        .find_map(|m| {
            let body = std::fs::read_to_string(m).ok()?;
            let v: serde_json::Value = serde_json::from_str(&body).ok()?;
            v.get("path")?.as_str().map(PathBuf::from)
        })
        .or_else(|| dirs::home_dir().map(|h| h.join(".chrome-use").join("nm-host.sh")));

    if let Some(launcher) = launcher {
        report.launcher_exists = launcher.exists();
        #[cfg(target_os = "windows")]
        {
            report.launcher_executable = launcher.is_file();
        }
        #[cfg(not(target_os = "windows"))]
        {
            report.launcher_executable = path_is_executable(&launcher);
        }
        // Windows: the manifest `path` IS the target binary (chrome-use.exe) —
        // there is no shell launcher to parse, so treat it as the target.
        #[cfg(target_os = "windows")]
        {
            let bin = launcher.display().to_string();
            report.target_exists = launcher.exists();
            report.target_executable = launcher.is_file();
            report.target_is_dev_build =
                bin.contains(r"\target\debug\") || bin.contains(r"\target\release\");
            report.target_bin = Some(bin);
        }
        #[cfg(not(target_os = "windows"))]
        if let Ok(script) = std::fs::read_to_string(&launcher) {
            if let Some(bin) = parse_launcher_target(&script) {
                let bin_path = Path::new(&bin);
                report.target_exists = bin_path.exists();
                report.target_executable = path_is_executable(bin_path);
                report.target_is_dev_build =
                    bin.contains("/target/debug/") || bin.contains("/target/release/");
                report.target_bin = Some(bin);
            }
        }
        report.launcher = Some(launcher);
    }

    report
}

/// Rewrite the native-messaging host launcher + manifests to point at the
/// CURRENTLY running binary. Public repair entry point for `doctor --fix` and
/// self-heal paths. Returns the manifest paths written.
pub fn reinstall_native_host() -> Result<Vec<String>, String> {
    install_native_host()
}

fn installed_host_manifests() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "windows")]
    let dirs: Vec<PathBuf> = dirs::home_dir()
        .map(|h| vec![h.join(".chrome-use")])
        .unwrap_or_default();
    #[cfg(not(target_os = "windows"))]
    let dirs: Vec<PathBuf> = native_messaging_dirs();
    for dir in dirs {
        for host in HOST_NAMES {
            let path = dir.join(format!("{host}.json"));
            if path.exists() {
                out.push(path);
            }
        }
    }
    out
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ChromeExtensionStatus {
    id: String,
    name: Option<String>,
    version: Option<String>,
    path: Option<String>,
    profile_file: String,
    idle_version: Option<String>,
    idle_path: Option<String>,
    active_permissions: Vec<String>,
    disable_reasons: Vec<String>,
    active_bit: Option<bool>,
    from_webstore: Option<bool>,
}

fn chrome_profile_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(not(target_os = "windows"))]
    if let Some(config) = dirs::config_dir() {
        #[cfg(target_os = "macos")]
        {
            for sub in [
                "Google/Chrome",
                "Google/Chrome Beta",
                "Google/Chrome Canary",
                "Chromium",
            ] {
                roots.push(config.join(sub));
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            for sub in [
                "google-chrome",
                "google-chrome-beta",
                "google-chrome-unstable",
                "chromium",
            ] {
                roots.push(config.join(sub));
            }
        }
    }
    // Windows keeps browser profiles under LOCALAPPDATA, not the Roaming
    // AppData that `config_dir()` returns — reading the wrong root made every
    // Windows install report "0 profiles found / not found in any Chrome
    // profile" even while the relay was up and driving one (issue #183).
    #[cfg(target_os = "windows")]
    if let Some(local) = dirs::data_local_dir() {
        for sub in [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Google/Chrome SxS",
            "Chromium",
        ] {
            let mut root = local.clone();
            for part in sub.split('/') {
                root.push(part);
            }
            roots.push(root.join("User Data"));
        }
    }
    roots
}

/// One real Chrome profile, from `Local State`'s `profile.info_cache`, with the
/// per-profile extension install status. This is what "did the extension reach
/// every profile?" is answered from — a person routinely has 10+ profiles
/// (one per account), and only profiles WITH the extension can be driven.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChromeProfileInfo {
    /// Browser data root, e.g. `…/Google/Chrome`.
    root: String,
    /// Profile directory name: `Default`, `Profile 2`, …
    dir: String,
    /// Human name shown in Chrome's profile switcher.
    name: Option<String>,
    /// Signed-in Google account, when the profile has one.
    email: Option<String>,
    extension: Option<ChromeExtensionStatus>,
}

impl ChromeProfileInfo {
    /// `Default` first, then `Profile N` numerically, then anything else.
    fn sort_key(&self) -> (u8, u64, String) {
        if self.dir == "Default" {
            (0, 0, String::new())
        } else if let Some(n) = self
            .dir
            .strip_prefix("Profile ")
            .and_then(|s| s.parse().ok())
        {
            (1, n, String::new())
        } else {
            (2, 0, self.dir.clone())
        }
    }

    fn label(&self) -> String {
        let mut parts = vec![self.dir.clone()];
        if let Some(n) = &self.name {
            parts.push(n.clone());
        }
        if let Some(e) = &self.email {
            parts.push(e.clone());
        }
        parts.join("  ")
    }
}

/// Every profile of every installed Chrome-family browser, enumerated from
/// `Local State` (the authoritative registry — profile dirs are NOT guessable:
/// deleting Profile 3 leaves a numbering gap, and this user-visible bug shipped
/// once as a hardcoded `Profile 1..3` scan that missed Profile 4-14).
fn chrome_profiles() -> Vec<ChromeProfileInfo> {
    let mut out = Vec::new();
    for root in chrome_profile_roots() {
        let Ok(text) = std::fs::read_to_string(root.join("Local State")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(cache) = value
            .pointer("/profile/info_cache")
            .and_then(|v| v.as_object())
        else {
            continue;
        };
        for (dir, info) in cache {
            out.push(ChromeProfileInfo {
                root: root.display().to_string(),
                dir: dir.clone(),
                name: info
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string),
                email: info
                    .get("user_name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string),
                extension: profile_extension_status(&root, dir),
            });
        }
    }
    out.sort_by_key(|p| p.sort_key());
    out
}

fn profile_extension_status(root: &Path, dir: &str) -> Option<ChromeExtensionStatus> {
    for file in ["Secure Preferences", "Preferences"] {
        if let Some(status) = chrome_extension_status_from_file(&root.join(dir).join(file)) {
            return Some(status);
        }
    }
    None
}

fn chrome_extension_status() -> Option<ChromeExtensionStatus> {
    chrome_profiles().into_iter().find_map(|p| p.extension)
}

fn upstream_extension_status() -> Option<ChromeExtensionStatus> {
    for root in chrome_profile_roots() {
        let Ok(text) = std::fs::read_to_string(root.join("Local State")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(cache) = value
            .pointer("/profile/info_cache")
            .and_then(|v| v.as_object())
        else {
            continue;
        };
        for dir in cache.keys() {
            for file in ["Secure Preferences", "Preferences"] {
                if let Some(status) =
                    upstream_extension_status_from_file(&root.join(dir).join(file))
                {
                    return Some(status);
                }
            }
        }
    }
    None
}

/// State of any leftover Chrome ExtensionInstallForcelist policy on macOS.
/// This fork installs via developer-mode "Load unpacked", so any remaining
/// force-install entry for chrome-use is stale and should be removed.
#[derive(Debug, Clone, PartialEq)]
enum PolicyState {
    /// A legacy forcelist entry for chrome-use is still active in Managed Preferences.
    Stale(String),
    /// No chrome-use forcelist entry.
    Absent,
    /// Not macOS, or managed preferences unreadable.
    Unknown,
}

impl PolicyState {
    fn as_str(&self) -> &'static str {
        match self {
            PolicyState::Stale(_) => "stale",
            PolicyState::Absent => "absent",
            PolicyState::Unknown => "unknown",
        }
    }
}

fn managed_policy_state() -> PolicyState {
    if !cfg!(target_os = "macos") {
        return PolicyState::Unknown;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let domains = [
        format!("/Library/Managed Preferences/{user}/com.google.Chrome"),
        "/Library/Managed Preferences/com.google.Chrome".to_string(),
    ];
    for domain in domains {
        let Ok(out) = std::process::Command::new("defaults")
            .args(["read", &domain, "ExtensionInstallForcelist"])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let entry = line
                .trim()
                .trim_matches(|c| c == '"' || c == ',' || c == ';');
            let is_ours = entry.contains(EXTENSION_ID)
                || entry.contains(UPSTREAM_STORE_EXTENSION_ID)
                || entry.contains("agent-browser");
            if is_ours && entry.contains(';') {
                return PolicyState::Stale(entry.trim_matches('"').to_string());
            }
        }
    }
    PolicyState::Absent
}

/// How the live unpacked extension version compares to the build bundled with
/// this CLI.
#[derive(Debug, PartialEq)]
pub enum ExtVersionVerdict {
    /// Live == bundled.
    Current,
    /// Live is behind the bundled unpacked build.
    BehindBundled,
    /// Live is newer than the bundled build.
    AheadOfBundled,
}

pub fn classify_ext_version(live: &str, bundled: &str) -> ExtVersionVerdict {
    if live == bundled {
        return ExtVersionVerdict::Current;
    }
    if crate::upgrade::version_is_newer(live, bundled) {
        return ExtVersionVerdict::AheadOfBundled;
    }
    ExtVersionVerdict::BehindBundled
}

pub fn ext_version_line(live: &str, bundled: &str) -> String {
    match classify_ext_version(live, bundled) {
        ExtVersionVerdict::Current => format!("✓ live extension version: {live}"),
        ExtVersionVerdict::AheadOfBundled => {
            format!("✓ live extension version: {live} (newer than the {bundled} this CLI bundles)")
        }
        ExtVersionVerdict::BehindBundled => format!(
            "  ! live extension version: {live} — behind the {bundled} this CLI bundles.\n\
             \x20   Reload the unpacked extension at chrome://extensions (Developer mode → reload)."
        ),
    }
}

pub fn update_instruction() -> String {
    "chrome://extensions → Developer mode → reload the unpacked chrome-use extension".to_string()
}

pub fn outdated_extension_note() -> Option<String> {
    let live = relay_ext_version_driving()?;
    let bundled = env!("AB_CONNECT_VERSION");
    if classify_ext_version(&live, bundled) != ExtVersionVerdict::BehindBundled {
        return None;
    }
    Some(format!(
        "\nThe unpacked ab-connect extension driving this browser is {live}; this CLI bundles \
         {bundled}. Reload it before digging further: {}",
        update_instruction()
    ))
}

/// Whether an enterprise/managed-Chrome policy BLOCKS our unpacked extension.
fn extension_blocked_by_policy() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let domains = [
        format!("/Library/Managed Preferences/{user}/com.google.Chrome"),
        "/Library/Managed Preferences/com.google.Chrome".to_string(),
    ];
    let read = |domain: &str, key: &str| -> String {
        std::process::Command::new("defaults")
            .args(["read", domain, key])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    };
    for domain in &domains {
        let blocklist = read(domain, "ExtensionInstallBlocklist");
        if blocklist.is_empty() {
            continue;
        }
        let ours_listed = blocklist.contains(EXTENSION_ID);
        let block_all = blocklist
            .lines()
            .any(|l| l.trim().trim_matches(|c| c == '"' || c == ',') == "*");
        if ours_listed {
            return true;
        }
        if block_all {
            let allowlist = read(domain, "ExtensionInstallAllowlist");
            if !allowlist.contains(EXTENSION_ID) {
                return true;
            }
        }
    }
    false
}

fn print_blocked_by_policy_guidance(zh: bool) {
    if zh {
        println!(
            "\n⚠ 你的 Chrome 由所在组织托管，其策略「屏蔽」了本扩展（ID: {EXTENSION_ID}）。\n\
             \x20 这是企业策略，我们无法也不应绕过。三选一即可继续用 chrome-use："
        );
        println!(
            "  A) 让 IT / 管理员把本扩展加入白名单：在 Chrome 的\n\
             \x20    ExtensionInstallAllowlist 策略里加上 {EXTENSION_ID}。"
        );
        println!(
            "  B) 不用扩展，直接走 CDP：用 --remote-debugging-port 启动 Chrome，或\n\
             \x20    `chrome-use open --launch <url>`。"
        );
        println!("  C) 换一个个人 / 未托管的 Chrome 或 profile（没被企业策略纳管的）。");
    } else {
        println!(
            "\n⚠ Your Chrome is managed by your organization, and its policy BLOCKS this\n\
             \x20 extension (ID: {EXTENSION_ID}). That's enterprise policy — we can't and\n\
             \x20 shouldn't override it. Pick ONE to keep using chrome-use:"
        );
        println!(
            "  A) Ask IT/your admin to allowlist it: add {EXTENSION_ID} to Chrome's\n\
             \x20    ExtensionInstallAllowlist policy."
        );
        println!(
            "  B) Skip the extension — drive Chrome over CDP: launch with\n\
             \x20    --remote-debugging-port, or `chrome-use open --launch <url>`."
        );
        println!("  C) Use a personal / unmanaged Chrome or profile (not enrolled in your org).");
    }
}

/// Legacy configuration profiles still installed in macOS System Settings.
fn approved_legacy_profiles() -> Vec<&'static str> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let Ok(out) = std::process::Command::new("profiles").arg("list").output() else {
        return Vec::new();
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    LEGACY_PROFILE_IDS
        .iter()
        .copied()
        .filter(|id| text.contains(id))
        .collect()
}

/// Is a Chrome-family browser process alive at all? The extension relay can
/// only come up inside a running browser, so with nothing running every wait
/// for the relay is a wait for nothing (#213: `open` sat on "relay dropped —
/// reconnecting…" for 98s with Chrome quit, then gave up with "no connected
/// Chrome profiles" — and never once tried to start it).
pub(crate) fn chrome_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        [
            "Google Chrome",
            "Google Chrome Beta",
            "Google Chrome Canary",
            "Chromium",
        ]
        .iter()
        .any(|app| {
            std::process::Command::new("pgrep")
                .args(["-x", app])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        ["chrome", "google-chrome", "chromium", "chromium-browser"]
            .iter()
            .any(|bin| {
                std::process::Command::new("pgrep")
                    .args(["-x", bin])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            })
    }
    #[cfg(not(unix))]
    {
        true // no cheap probe; keep the old behaviour (wait for the relay)
    }
}

/// Which profile to start when Chrome is not running. `--browser <id|email>`
/// wins when it names a profile; otherwise prefer a profile that actually has
/// the extension (a relay can only come from there), then Chrome's own order
/// (`Default`, `Profile 2`, …). Starting a specific profile is what skips the
/// profile picker on multi-profile installs — the picker is a window with no
/// tabs, so the relay never comes up behind it (#213).
pub(crate) fn pick_launch_profile<'a>(
    profiles: &'a [ChromeProfileInfo],
    selector: Option<&str>,
) -> Option<&'a ChromeProfileInfo> {
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = sel.to_ascii_lowercase();
        if let Some(p) = profiles.iter().find(|p| {
            p.dir.eq_ignore_ascii_case(sel)
                || p.email
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains(&lower))
                || p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(sel))
        }) {
            return Some(p);
        }
    }
    profiles
        .iter()
        .find(|p| p.extension.is_some())
        .or_else(|| profiles.first())
}

/// Start Chrome directly into one profile so the extension relay can come up.
/// Returns a human description of what was launched, or None when nothing
/// could be (no profiles found, unknown browser flavour, spawn failure).
// The per-platform cfg blocks each end in `return`: on macOS the block is
// followed by the other two, so it is a statement, not the fn tail.
#[allow(clippy::needless_return)]
pub(crate) fn launch_chrome_for_relay(selector: Option<&str>) -> Option<String> {
    let profiles = chrome_profiles();
    let profile = pick_launch_profile(&profiles, selector)?;
    let profile_arg = format!("--profile-directory={}", profile.dir);
    let label = profile
        .email
        .clone()
        .or_else(|| profile.name.clone())
        .unwrap_or_else(|| profile.dir.clone());
    let root = Path::new(&profile.root);
    #[cfg(target_os = "macos")]
    {
        let app = match root.file_name().and_then(|s| s.to_str()) {
            Some("Chrome") => "Google Chrome",
            Some("Chrome Beta") => "Google Chrome Beta",
            Some("Chrome Canary") => "Google Chrome Canary",
            Some("Chromium") => "Chromium",
            _ => return None,
        };
        let ok = std::process::Command::new("open")
            .args(["-na", app, "--args", &profile_arg])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        return ok.then(|| format!("{app} ({label})"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let bin = match root.file_name().and_then(|s| s.to_str()) {
            Some("google-chrome") => "google-chrome",
            Some("google-chrome-beta") => "google-chrome-beta",
            Some("google-chrome-unstable") => "google-chrome-unstable",
            Some("chromium") => "chromium",
            _ => return None,
        };
        let ok = std::process::Command::new(bin)
            .arg(&profile_arg)
            .spawn()
            .is_ok();
        return ok.then(|| format!("{bin} ({label})"));
    }
    #[cfg(not(unix))]
    {
        let _ = (profile_arg, label, root);
        None
    }
}

/// Open `chrome://extensions` in the user's Chrome browser. Best-effort; no-op
/// when `AGENT_BROWSER_NO_AUTO_OPEN` is set.
pub fn open_chrome_extensions() {
    if std::env::var("AGENT_BROWSER_NO_AUTO_OPEN").is_ok() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        for app in [
            "Google Chrome",
            "Google Chrome Beta",
            "Google Chrome Canary",
            "Chromium",
        ] {
            let bin = PathBuf::from(format!("/Applications/{app}.app/Contents/MacOS/{app}"));
            if !bin.is_file() {
                continue;
            }
            let running = std::process::Command::new("pgrep")
                .args(["-x", app])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if running {
                let _ = std::process::Command::new(&bin)
                    .arg("chrome://extensions")
                    .status();
                let _ = std::process::Command::new("open")
                    .args(["-a", app])
                    .status();
            } else {
                let _ = std::process::Command::new("open")
                    .args(["-a", app, "--args", "chrome://extensions"])
                    .status();
            }
            return;
        }
        let _ = std::process::Command::new("open")
            .args(["-a", "Google Chrome", "--args", "chrome://extensions"])
            .status();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for bin in [
            "google-chrome",
            "google-chrome-beta",
            "chromium",
            "chromium-browser",
        ] {
            if std::process::Command::new(bin)
                .arg("chrome://extensions")
                .spawn()
                .is_ok()
            {
                return;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", "chrome", "chrome://extensions"])
            .status();
    }
}

fn chrome_extension_status_from_file(path: &Path) -> Option<ChromeExtensionStatus> {
    extension_status_from_file_by_id(path, EXTENSION_ID)
}

fn upstream_extension_status_from_file(path: &Path) -> Option<ChromeExtensionStatus> {
    extension_status_from_file_by_id(path, UPSTREAM_STORE_EXTENSION_ID)
}

fn extension_status_from_file_by_id(path: &Path, id: &str) -> Option<ChromeExtensionStatus> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let settings = value
        .pointer(&format!("/extensions/settings/{id}"))
        .and_then(|v| v.as_object())?;
    Some(parse_chrome_extension_status(
        id,
        &serde_json::Value::Object(settings.clone()),
        path,
    ))
}

fn parse_chrome_extension_status(
    id: &str,
    settings: &serde_json::Value,
    profile_file: &Path,
) -> ChromeExtensionStatus {
    let manifest = settings.get("manifest");
    let idle_manifest = settings.pointer("/idle_install_info/manifest");
    let active_permissions = settings
        .pointer("/active_permissions/api")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let disable_reasons = settings
        .get("disable_reasons")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.as_str()
                        .map(ToString::to_string)
                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    ChromeExtensionStatus {
        id: id.to_string(),
        name: manifest
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        version: manifest
            .and_then(|m| m.get("version"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        path: settings
            .get("path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        profile_file: profile_file.display().to_string(),
        idle_version: idle_manifest
            .and_then(|m| m.get("version"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        idle_path: settings
            .pointer("/idle_install_info/path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        active_permissions,
        disable_reasons,
        active_bit: settings.get("active_bit").and_then(|v| v.as_bool()),
        from_webstore: settings.get("from_webstore").and_then(|v| v.as_bool()),
    }
}

fn print_chrome_extension_status(status: &ChromeExtensionStatus, expected_version: &str) {
    println!(
        "  Chrome profile extension: {} (unpacked, id {})",
        status.name.as_deref().unwrap_or("unknown"),
        status.id
    );
    if let Some(ver) = &status.version {
        println!("  active manifest version: {ver}");
        if classify_ext_version(ver, expected_version) == ExtVersionVerdict::BehindBundled {
            println!(
                "! active extension {ver} is older than bundled {expected_version}; reload it at chrome://extensions"
            );
        }
    }
    if !status.disable_reasons.is_empty() {
        println!(
            "! extension has disable reasons: {} (open chrome://extensions/?id={} and enable it)",
            status.disable_reasons.join(", "),
            status.id
        );
    }
    if !status.active_permissions.is_empty() {
        println!(
            "  active permissions: {}",
            status.active_permissions.join(", ")
        );
    }
}

/// True if the ab-connect native-messaging host manifest is present — i.e. the
/// user has set up the extension path. When installed, auto-connect treats the
/// dialog-free extension relay as the *intended* transport and refuses to fall
/// back to a raw debug port (which would pop Chrome 136+'s "Allow remote
/// debugging?" consent modal). The relay-url file comes and goes with the
/// service worker; this manifest is the durable signal that the extension is
/// the chosen path.
pub fn host_installed() -> bool {
    // Windows keeps the manifests under ~/.chrome-use (registry keys point at
    // them); Unix keeps them in each browser's NativeMessagingHosts dir.
    #[cfg(target_os = "windows")]
    let dirs: Vec<PathBuf> = dirs::home_dir()
        .map(|h| vec![h.join(".chrome-use")])
        .unwrap_or_default();
    #[cfg(not(target_os = "windows"))]
    let dirs: Vec<PathBuf> = native_messaging_dirs();
    dirs.into_iter().any(|d| {
        HOST_NAMES
            .iter()
            .any(|h| d.join(format!("{h}.json")).exists())
    })
}

/// Register the native-messaging host manifest if it isn't already, so the CLI
/// sets up its own half of the relay with **zero user action** (no manual
/// `chrome-use extension install`). Returns true if the host is present
/// afterwards (already was, or we just wrote it). Best-effort: a write failure
/// returns false rather than erroring.
pub fn ensure_host_installed() -> bool {
    host_installed() || install_native_host().is_ok()
}

/// Best-effort open `url` in the user's default browser (the Web Store install
/// page). No-op when `AGENT_BROWSER_NO_AUTO_OPEN` is set, so headless/CI/agent
/// contexts can suppress it. Failures are swallowed — opening a page is a
/// convenience, never load-bearing.
pub fn open_url(url: &str) {
    if std::env::var("AGENT_BROWSER_NO_AUTO_OPEN").is_ok() {
        return;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    };
    let _ = cmd.arg(url).status();
}

/// Message for when the relay can't be reached AND the host wasn't registered.
pub fn extension_not_installed_message() -> String {
    let dir_hint = find_unpacked_extension_dir()
        .map(|p| format!("\n  Extension folder: {}", p.display()))
        .unwrap_or_default();
    format!(
        "chrome-use couldn't reach your Chrome — the unpacked browser extension ({EXTENSION_ID}) isn't connected yet.\n\n\
         I registered the native-messaging host for you and opened chrome://extensions.\n\
         Turn on Developer mode, click \"Load unpacked\", and select the chrome-use extension folder.{dir_hint}\n\n\
         Prefer a throwaway browser instead? `chrome-use --launch --profile auto open <url>` \
         launches a separate Chrome that keeps your login."
    )
}

fn report(json: bool, ok: bool, msg: &str) {
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "success": ok, "error": if ok { serde_json::Value::Null } else { serde_json::json!(msg) }, "message": msg }))
                .unwrap_or_default()
        );
    } else if ok {
        println!("✓ {msg}");
    } else {
        eprintln!("✗ {msg}");
    }
    if !ok {
        std::process::exit(1);
    }
}

// ---- native messaging host (`__nm-host`) ----------------------------------

fn nm_log(line: &str) {
    let path = dirs::home_dir()
        .map(|h| h.join(".chrome-use").join("nm-host.log"))
        .unwrap_or_else(|| PathBuf::from("/tmp/ab-nm-host.log"));
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn random_guid() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Where the daemon/CLI reads the relay's CDP WebSocket URL (perms 600).
///
/// Cross-binary handoff: the native-messaging *host* writes it and the CLI reads
/// it, but the two may be different binaries under different brand dirs after
/// the agent-browser → chrome-use rename. Read from whichever brand dir actually
/// has the file (an old `agent-browser` host writes `~/.agent-browser`; a
/// `chrome-use` host writes `~/.chrome-use`); default to [`config_home`].
fn relay_url_path() -> PathBuf {
    if let Some(path) = relay_url_override(std::env::var_os("CHROME_USE_RELAY_DIR"))
        .expect("relay configuration must be validated at process startup")
    {
        return path;
    }
    if let Some(home) = dirs::home_dir() {
        for base in [".chrome-use", ".agent-browser"] {
            let p = home.join(base).join("relay-cdp-url");
            if p.exists() {
                return p;
            }
        }
        return crate::connection::config_home().join("relay-cdp-url");
    }
    PathBuf::from("/tmp/ab-relay-cdp-url")
}

/// Scope native-host registration and discovery without changing HOME or the
/// user's ordinary registry. Set the same absolute directory in host and CLI.
fn relay_url_override(directory: Option<std::ffi::OsString>) -> Result<Option<PathBuf>, String> {
    let Some(directory) = directory.filter(|dir| !dir.is_empty()) else {
        return Ok(None);
    };
    let directory = PathBuf::from(directory);
    if !directory.is_absolute() {
        return Err("CHROME_USE_RELAY_DIR must be an absolute path, set identically in the native host and CLI".into());
    }
    Ok(Some(directory.join("relay-cdp-url")))
}

pub fn validate_relay_configuration() -> Result<(), String> {
    relay_url_override(std::env::var_os("CHROME_USE_RELAY_DIR")).map(|_| ())
}

/// The live relay CDP WebSocket URL, if the native-messaging host is running
/// (it writes the file on connect and removes it on exit). Used by
/// `chrome-use extension connect` to attach without the user copying a URL.
pub fn relay_url() -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(relay_url_path()) {
        let s = s.trim().to_string();
        if s.starts_with("ws://") {
            return Some(s);
        }
    }
    if let Some((_, _, ws)) = most_recently_focused_profile() {
        return Some(ws);
    }
    list_relay_profiles()
        .into_iter()
        .next()
        .map(|(_, _, ws)| ws)
}

/// Append a one-line record of how a CDP connection was established, to
/// `~/.chrome-use/connect-mode.log`. This is the smoking-gun detector for the
/// "Allow remote debugging?" consent modal: that modal ONLY appears on a raw
/// remote-debugging attach / a browser we launched with a debug port — NEVER on
/// the extension relay. When the modal reappears, this log says which session
/// took which path and when, so we can tell a code regression (`raw-port` /
/// `launched` while the relay was up) from Chrome's own extension-debugger
/// consent UX. Low volume (one line per connection); best-effort, never fails a
/// connection.
pub fn log_connect_mode(ws_url: &str, launched: bool, session: &str) {
    let relay = relay_url();
    let relay_up = relay.is_some();
    let mode = if launched {
        "launched(debug-port)"
    } else if relay.as_deref() == Some(ws_url) {
        "relay"
    } else if ws_url.contains("127.0.0.1") || ws_url.contains("localhost") {
        "raw-port-attach"
    } else {
        "remote-ws"
    };
    // A raw-port attach or a self-launch while the relay was available is the
    // exact thing that pops the consent modal — flag it loudly in the line.
    let suspect = (mode == "raw-port-attach" || launched) && relay_up;
    let line = format!(
        "session={session} mode={mode} relay_up={relay_up}{} ws={ws_url}\n",
        if suspect { " CONSENT-MODAL-RISK" } else { "" }
    );
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".chrome-use").join("connect-mode.log");
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Sidecar recording the connected extension's version, written by the host when
/// it receives the extension's `hello` (sibling of `relay-cdp-url`). Lets
/// `doctor` surface which extension build is live without a CDP round-trip.
fn relay_ext_version_path() -> PathBuf {
    relay_url_path().with_file_name("relay-ext-version")
}

/// Version of the connected `ab-connect` extension, if the host learned it from
/// the extension's `hello`. `None` when no extension has connected since the
/// host started, or the extension predates version reporting.
pub fn relay_ext_version() -> Option<String> {
    let s = std::fs::read_to_string(relay_ext_version_path())
        .ok()?
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Sidecar recording WHICH Chrome profile the relay is bound to, written by the
/// host from the extension's `hello` (issue #60). With many profiles, "logged
/// out" on a site is otherwise indistinguishable from "wrong profile entirely" —
/// this lets `doctor`/`extension status` name the driving profile. Sibling of
/// `relay-cdp-url`.
fn relay_ext_profile_path() -> PathBuf {
    relay_url_path().with_file_name("relay-ext-profile")
}

/// Read one version sidecar, treating blank as absent.
fn read_ext_version_file(path: PathBuf) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Choose between the two notions of "driving": the focus-based winner (same
/// source the endpoint selection uses) and the generic last-`hello` sidecar.
///
/// Pure, so the preference is testable without touching the filesystem.
/// `most_recently_focused_profile` deliberately returns `None` when the choice
/// is not clean — fewer than two profiles, any profile whose extension is too
/// old to report focus, or a tie — and in exactly those cases the generic
/// sidecar is the best answer available, so it is the fallback, not the
/// primary.
fn prefer_focused_profile(
    focused: Option<(String, Option<String>)>,
    generic: Option<(String, Option<String>)>,
) -> Option<(String, Option<String>)> {
    focused.or(generic)
}

/// The profile the CLI is actually driving, for anything that REPORTS it.
///
/// There used to be two answers in this codebase. The header line and the
/// endpoint selection used `most_recently_focused_profile()`; the `profile:`
/// line, `drivingProfileId`, `browsers`' default column, doctor, and the
/// version resolver used `relay_ext_profile()` — the generic sidecar, which
/// belongs to whoever sent `hello` last. With two profiles connected those
/// disagree, which is what #319 actually was: `status` printed
/// `driving 27ade1bc…` above `profile: 696d9cb7…`. Fixing the version's
/// per-profile storage (v1.5.122) did not help, because the lookup still used
/// the wrong id. One answer, used everywhere that reports it.
pub fn driving_profile() -> Option<(String, Option<String>)> {
    prefer_focused_profile(
        most_recently_focused_profile().map(|(id, email, _)| (id, email)),
        relay_ext_profile(),
    )
}

/// The extension version of the profile the relay is actually DRIVING.
///
/// Use this wherever a version is shown next to a profile. Falls back to the
/// generic sidecar when the driving profile is unknown or has no per-profile
/// file: an extension too old to report `profileId` writes only the generic
/// one, and reporting "unknown" for those would be a regression dressed up as
/// a fix.
pub fn relay_ext_version_driving() -> Option<String> {
    if let Some((id, _)) = driving_profile() {
        if let Some(version) = read_ext_version_file(relay_ext_version_path_for(&id)) {
            return Some(version);
        }
    }
    relay_ext_version()
}

/// The Chrome profile the relay is currently driving, as `(id, email)` learned
/// from the extension's `hello`. `id` is a stable per-profile UUID (always
/// present on a new-enough extension); `email` is the signed-in account, only
/// present when the profile granted the optional `identity` permission. `None`
/// when no profile-aware extension has connected yet.
pub fn relay_ext_profile() -> Option<(String, Option<String>)> {
    let s = std::fs::read_to_string(relay_ext_profile_path()).ok()?;
    parse_ext_profile(&s)
}

/// Parse the `relay-ext-profile` sidecar JSON into `(id, email)`. Pure, so the
/// shape can be unit-tested without touching the filesystem. Returns `None` when
/// the id is absent/blank; an empty/missing email becomes `None`.
fn parse_ext_profile(s: &str) -> Option<(String, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(s.trim()).ok()?;
    let id = v.get("id").and_then(|x| x.as_str())?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let email = v
        .get("email")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((id, email))
}

// --- Per-profile relay endpoints (issue #60 `--browser` selection) -----------
//
// With several Chrome profiles, each profile's extension worker spawns its OWN
// native-messaging host, and they all clobber the single `relay-cdp-url` (last
// writer wins) — which is why the bound profile is non-deterministic. To let a
// session *pick* a profile deterministically, each host ALSO writes a stable
// per-profile sidecar keyed by the `hello`'s profileId:
//   relay-cdp-url-<id>      — that host's ws URL (unique per host/profile)
//   relay-ext-profile-<id>  — {id,email}
// removed by that host on disconnect. `--browser <id|email-substr>` resolves to
// `relay-cdp-url-<id>`; the generic file stays the (last-writer) default.

/// Milliseconds since the Unix epoch on the host clock. Used to timestamp
/// per-profile focus so profiles on the same machine are directly comparable.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep a profileId safe as a filename suffix. profileIds are UUIDs, but be
/// defensive against anything the extension might report.
fn sanitize_profile_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn relay_url_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-cdp-url-{}", sanitize_profile_id(id)))
}

fn relay_ext_profile_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-ext-profile-{}", sanitize_profile_id(id)))
}

/// The extension version reported by ONE profile's worker.
///
/// The generic `relay-ext-version` is written by whichever worker sent `hello`
/// last, so with several profiles connected it can describe a profile other
/// than the one being driven — `status` printed "live 0.5.21" next to a driving
/// profile that was on 0.5.26 (#319). The endpoint already had this per-profile
/// treatment (`relay_url_path_for`); the version did not. Same naming and same
/// sanitiser, so the pair stays findable together on disk.
fn relay_ext_version_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-ext-version-{}", sanitize_profile_id(id)))
}

/// Every profile whose extension worker is currently connected: `(id, email,
/// ws_url)`. Reads the per-profile sidecars next to `relay-cdp-url`. Powers
/// `chrome-use browsers` and `--browser` resolution.
pub fn list_relay_profiles() -> Vec<(String, Option<String>, String)> {
    let Some(dir) = relay_url_path().parent().map(|p| p.to_path_buf()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(suffix) = name.strip_prefix("relay-ext-profile-") else {
            continue;
        };
        // Resolve via the recorded id (not the filename suffix) so email rides along.
        let Some((id, email)) = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|s| parse_ext_profile(&s))
        else {
            continue;
        };
        // Pair with its live ws URL; skip if the endpoint file is gone (host died).
        let Some(ws) = std::fs::read_to_string(relay_url_path_for(suffix))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.starts_with("ws://"))
        else {
            continue;
        };
        out.push((id, email, ws));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Resolve a `--browser` selector to a profile's relay ws URL. Matches a
/// profileId (exact or prefix) or an email substring (case-insensitive).
/// Returns `Err` with the available list when nothing/ambiguous matches.
pub fn relay_url_for_browser(selector: &str) -> Result<String, String> {
    relay_profile_for_browser(selector).map(|(_, _, ws)| ws)
}

/// The same resolution, but keeping the profile's identity as well as its
/// endpoint.
///
/// `--remember` needs the *account*, not the socket: a rule is written against
/// a portable key (a gaia id) that only `Local State` can supply, and email is
/// the one field both the relay and `Local State` carry. Dropping it here and
/// re-resolving later would mean matching the selector twice and possibly
/// landing on a different profile the second time.
pub fn relay_profile_for_browser(
    selector: &str,
) -> Result<(String, Option<String>, String), String> {
    let profiles = list_relay_profiles();
    let ws = match_browser(&profiles, selector)?;
    profiles
        .into_iter()
        .find(|(_, _, w)| *w == ws)
        .ok_or_else(|| format!("--browser: could not identify the profile behind '{selector}'"))
}

/// Pure selector→ws-url resolution (separated from the filesystem read so it can
/// be unit-tested). Matches a profileId (exact, then prefix) or an email
/// substring (case-insensitive). Exact id wins over prefix/email so a full id is
/// never ambiguous; otherwise multiple matches are an explicit error.
fn match_browser(
    profiles: &[(String, Option<String>, String)],
    selector: &str,
) -> Result<String, String> {
    let sel = selector.trim();
    let sel_lc = sel.to_lowercase();
    if let Some((_, _, ws)) = profiles.iter().find(|(id, _, _)| id == sel) {
        return Ok(ws.clone());
    }
    let matches: Vec<&(String, Option<String>, String)> = profiles
        .iter()
        .filter(|(id, email, _)| {
            id.starts_with(sel)
                || email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase().contains(&sel_lc))
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.2.clone()),
        [] => Err(format!(
            "--browser: no connected Chrome profile matches '{sel}'.{}",
            render_browser_list(profiles)
        )),
        many => Err(format!(
            "--browser: '{sel}' is ambiguous ({} profiles match) — use a longer id/email.{}",
            many.len(),
            render_browser_list(profiles)
        )),
    }
}

/// Human-readable list of connected profiles for error messages and `browsers`.
fn render_browser_list(profiles: &[(String, Option<String>, String)]) -> String {
    if profiles.is_empty() {
        return " (no profile-aware extension is connected — needs ab-connect ≥0.5.3)".to_string();
    }
    let mut s = String::from("\nConnected Chrome profiles:");
    for (id, email, _) in profiles {
        match email {
            Some(e) => s.push_str(&format!("\n  {e}  ({id})")),
            None => s.push_str(&format!("\n  {id}")),
        }
    }
    s
}

/// Short one-line label for a profile in a warning (email if known, else id).
pub fn profile_label(id: &str, email: Option<&str>) -> String {
    match email {
        Some(e) if !e.is_empty() => format!("{e} ({id})"),
        _ => id.to_string(),
    }
}

/// A per-profile record's focus timestamp (host-clock millis). `0` when the
/// record predates focus tracking (old extension), so such profiles sort last.
fn parse_focused_at(s: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(s.trim())
        .ok()
        .and_then(|v| v.get("focusedAt").and_then(|x| x.as_u64()))
        .unwrap_or(0)
}

/// Pure default-profile selection. Given `(id, email, ws, focusedAt)` for every
/// connected profile, pick the most recently focused one — the profile the user
/// is actively using. Returns `None` (caller keeps the legacy last-writer
/// default and warns) when there are fewer than two profiles, when no profile
/// carries focus data, or when the newest focus is a tie (genuinely ambiguous —
/// never guess between equally-fresh profiles).
fn pick_focused_default(
    profiles: &[(String, Option<String>, String, u64)],
) -> Option<(String, Option<String>, String)> {
    if profiles.len() < 2 {
        return None;
    }
    // Any profile without focus data (0) makes the comparison unreliable — an
    // old-extension profile the user is actively using reports no focus, so it
    // would be silently bypassed. Fall back to the warn+legacy path instead.
    if profiles.iter().any(|p| p.3 == 0) {
        return None;
    }
    let max = profiles.iter().map(|p| p.3).max().unwrap_or(0);
    if max == 0 {
        return None;
    }
    let mut at_max = profiles.iter().filter(|p| p.3 == max);
    let winner = at_max.next()?;
    if at_max.next().is_some() {
        return None; // tie on the freshest focus → ambiguous
    }
    Some((winner.0.clone(), winner.1.clone(), winner.2.clone()))
}

/// The connected profile the CLI should drive by default when `--browser` isn't
/// given: the most recently focused one. `None` when there are fewer than two
/// profiles (unambiguous / legacy path) or the choice is ambiguous. Reads the
/// per-profile focus timestamps written by the native host.
pub fn most_recently_focused_profile() -> Option<(String, Option<String>, String)> {
    let enriched: Vec<(String, Option<String>, String, u64)> = list_relay_profiles()
        .into_iter()
        .map(|(id, email, ws)| {
            let focused = std::fs::read_to_string(relay_ext_profile_path_for(&id))
                .map(|s| parse_focused_at(&s))
                .unwrap_or(0);
            (id, email, ws, focused)
        })
        .collect();
    pick_focused_default(&enriched)
}

/// Hidden `__nm-host` mode: launched by Chrome for the ab-connect extension.
///
/// Bridges the extension (native-messaging stdio, envelope protocol) to a local
/// **CDP WebSocket endpoint** that chrome-use connects to like any Chrome.
/// `relay::RelayState` translates envelope ⇄ raw CDP and emulates browser-level
/// Target discovery. The ws URL carries an unguessable guid (written to a 600
/// file) so only this user's chrome-use — not arbitrary local processes —
/// can drive the browser. No token, no user interaction.
pub fn run_nm_host() {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            nm_log(&format!("[nm-host] runtime build failed: {e}"));
            return;
        }
    };
    rt.block_on(nm_host_main());
}

async fn nm_host_main() {
    use crate::native::relay::{RelayOut, RelayState};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, Mutex};

    /// client_id -> unbounded sender feeding that client's ws writer.
    type ClientMap = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<String>>>>;

    nm_log(&format!(
        "[nm-host] start argv={:?}",
        std::env::args().skip(1).collect::<Vec<_>>()
    ));

    let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => {
            nm_log(&format!("[nm-host] bind failed: {e}"));
            return;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let guid = random_guid();
    let url = format!("ws://127.0.0.1:{port}/{guid}");
    let url_path = relay_url_path();
    if let Some(p) = url_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if std::fs::write(&url_path, &url).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&url_path, std::fs::Permissions::from_mode(0o600));
        }
    }
    nm_log(&format!("[nm-host] cdp endpoint {url}"));

    let state = Arc::new(Mutex::new(RelayState::new()));
    let clients: ClientMap = Arc::new(Mutex::new(HashMap::new()));
    let next_client_id = Arc::new(AtomicU64::new(1));
    let (to_ext, mut to_ext_rx) = mpsc::channel::<Vec<u8>>(4096);

    // Single writer to Chrome (extension) over stdout, native-messaging framed.
    tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(frame) = to_ext_rx.recv().await {
            let len = (frame.len() as u32).to_ne_bytes();
            if out.write_all(&len).await.is_err() || out.write_all(&frame).await.is_err() {
                break;
            }
            let _ = out.flush().await;
        }
    });

    // Accept chrome-use CDP clients on the guid-scoped ws endpoint.
    {
        let state = state.clone();
        let clients = clients.clone();
        let next_client_id = next_client_id.clone();
        let to_ext = to_ext.clone();
        let guid = guid.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(x) => x,
                    Err(_) => break,
                };
                let st = state.clone();
                let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                let (ctx, crx) = mpsc::unbounded_channel::<String>();
                clients.lock().await.insert(client_id, ctx);
                let tx = to_ext.clone();
                let g = guid.clone();
                let cls = clients.clone();
                tokio::spawn(async move {
                    handle_cdp_client(stream, g, st, client_id, crx, tx, cls).await;
                });
            }
        });
    }

    // Extension → host frames.
    let mut stdin = tokio::io::stdin();
    // The profileId this host got from `hello` — so we can clean up our
    // per-profile sidecars on disconnect (issue #60).
    let mut bound_profile_id: Option<String> = None;
    let mut bound_profile_email: Option<String> = None;
    loop {
        let mut len_buf = [0u8; 4];
        if stdin.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_ne_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        if stdin.read_exact(&mut buf).await.is_err() {
            break;
        }
        let v: serde_json::Value = match serde_json::from_slice(&buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Extension version handshake: record it next to the relay URL so
        // `doctor` can report which extension build is live (and whether it's
        // behind). Best-effort; the message carries no CDP payload.
        if v.get("method").and_then(|m| m.as_str()) == Some("hello") {
            let capabilities = v
                .get("capabilities")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(ToString::to_string));
            state.lock().await.set_extension_capabilities(capabilities);
            let reported_version = v.get("version").and_then(|x| x.as_str());
            if let Some(ver) = reported_version {
                let _ = std::fs::write(relay_ext_version_path(), ver);
            }
            // Record which profile is driving (issue #60), if the extension
            // reported one. Stored as JSON so `email` can be added when present.
            if let Some(id) = v.get("profileId").and_then(|x| x.as_str()) {
                let email = v.get("profileEmail").and_then(|x| x.as_str());
                let rec = serde_json::json!({ "id": id, "email": email }).to_string();
                let _ = std::fs::write(relay_ext_profile_path(), &rec);
                // Stable per-profile endpoint so `--browser <id>` can pin to THIS
                // profile regardless of who last clobbered the generic file.
                let _ = std::fs::write(relay_url_path_for(id), &url);
                // ...and the version alongside it, for the same reason: the
                // generic file belongs to whoever said `hello` last, which is
                // not necessarily the profile we drive (#319). Only here — the
                // `focus` ping below carries no version, so it must not write
                // one and blank out a good value.
                if let Some(ver) = reported_version {
                    let _ = std::fs::write(relay_ext_version_path_for(id), ver);
                }
                // The per-profile record also carries a focus timestamp (host
                // clock, so it's comparable across profiles) — baseline it at
                // connect and refresh it on `focus` pings. Lets the CLI default to
                // the profile the user is actively using instead of the last one
                // to connect (the "wrong profile / logged out" complaint).
                let per = serde_json::json!({
                    "id": id,
                    "email": email,
                    "focusedAt": now_millis(),
                })
                .to_string();
                let _ = std::fs::write(relay_ext_profile_path_for(id), &per);
                bound_profile_id = Some(id.to_string());
                bound_profile_email = email.map(ToString::to_string);
            }
            continue;
        }
        // The extension pings `focus` when a real window of this profile gains
        // focus. Refresh this profile's focus timestamp so the CLI's default
        // profile selection tracks the window the user is actually using.
        if v.get("method").and_then(|m| m.as_str()) == Some("focus") {
            if let Some(id) = &bound_profile_id {
                let per = serde_json::json!({
                    "id": id,
                    "email": bound_profile_email,
                    "focusedAt": now_millis(),
                })
                .to_string();
                let _ = std::fs::write(relay_ext_profile_path_for(id), &per);
            }
            continue;
        }
        let outs = {
            let mut s = state.lock().await;
            s.handle_ext_message(&v, "")
        };
        for o in outs {
            match o {
                RelayOut::ToClient { to, msg } => {
                    let text = msg.to_string();
                    let cls = clients.lock().await;
                    match to {
                        // Command reply → only the client that issued it.
                        Some(cid) => {
                            if let Some(tx) = cls.get(&cid) {
                                let _ = tx.send(text);
                            }
                        }
                        // CDP event → fan out to every connected client.
                        None => {
                            for tx in cls.values() {
                                let _ = tx.send(text.clone());
                            }
                        }
                    }
                }
                RelayOut::ToExt(m) => {
                    let _ = to_ext.send(m.to_string().into_bytes()).await;
                }
            }
        }
    }
    nm_log("[nm-host] stdin EOF — Chrome closed the port");
    // Drop this profile's per-profile sidecars so `browsers` doesn't list a dead
    // endpoint (issue #60).
    if let Some(id) = &bound_profile_id {
        let _ = std::fs::remove_file(relay_url_path_for(id));
        let _ = std::fs::remove_file(relay_ext_profile_path_for(id));
        // The version sidecar belongs to this set too. Leaving it behind is the
        // same shape as the bug this fix is about: a per-profile file added
        // without being added to the group that gets written, read and cleaned
        // together.
        let _ = std::fs::remove_file(relay_ext_version_path_for(id));
    }
    // If other Chrome profiles are still connected, restore the generic files
    // to point to an active profile instead of breaking the relay for remaining profiles.
    let remaining = list_relay_profiles();
    if let Some((rem_id, rem_email, rem_ws)) = remaining.into_iter().next() {
        let _ = std::fs::write(relay_url_path(), &rem_ws);
        let rec = serde_json::json!({ "id": rem_id, "email": rem_email }).to_string();
        let _ = std::fs::write(relay_ext_profile_path(), &rec);
        if let Some(ver) = read_ext_version_file(relay_ext_version_path_for(&rem_id)) {
            let _ = std::fs::write(relay_ext_version_path(), &ver);
        } else {
            let _ = std::fs::remove_file(relay_ext_version_path());
        }
    } else {
        let _ = std::fs::remove_file(relay_url_path());
        let _ = std::fs::remove_file(relay_ext_version_path());
        let _ = std::fs::remove_file(relay_ext_profile_path());
    }
}

#[allow(clippy::too_many_arguments)]
// The handshake-callback Result type is dictated by tokio-tungstenite's
// accept_hdr_async contract; its Err variant (an http Response) can't be shrunk.
#[allow(clippy::result_large_err)]
async fn handle_cdp_client(
    stream: tokio::net::TcpStream,
    guid: String,
    state: std::sync::Arc<tokio::sync::Mutex<crate::native::relay::RelayState>>,
    client_id: u64,
    mut from_relay: tokio::sync::mpsc::UnboundedReceiver<String>,
    to_ext: tokio::sync::mpsc::Sender<Vec<u8>>,
    clients: std::sync::Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<u64, tokio::sync::mpsc::UnboundedSender<String>>,
        >,
    >,
) {
    use crate::native::relay::ClientRoute;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let want_path = format!("/{guid}");
    let cb = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
              resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
        if req.uri().path() == want_path {
            Ok(resp)
        } else {
            let mut reject = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(
                Some("forbidden".to_string()),
            );
            *reject.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
            Err(reject)
        }
    };
    let ws = match tokio_tungstenite::accept_hdr_async(stream, cb).await {
        Ok(ws) => ws,
        Err(_) => return,
    };
    nm_log("[nm-host] cdp client connected");
    // Ask the extension to (re)attach + announce every tab so this client
    // discovers the user's existing tabs instead of racing an empty list.
    let _ = to_ext.send(br#"{"method":"attachAll"}"#.to_vec()).await;
    let (mut tx, mut rx) = ws.split();
    loop {
        tokio::select! {
            relayed = from_relay.recv() => match relayed {
                Some(text) => { if tx.send(Message::Text(text)).await.is_err() { break } }
                None => break,
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let v: serde_json::Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let route = { state.lock().await.route_client_command(client_id, &v) };
                    match route {
                        ClientRoute::Local(reply) => {
                            if tx.send(Message::Text(reply.to_string())).await.is_err() { break }
                        }
                        ClientRoute::Forward(env) => {
                            let _ = to_ext.send(env.to_string().into_bytes()).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {}
            },
        }
    }
    // Unregister and forget this client's in-flight commands.
    clients.lock().await.remove(&client_id);
    state.lock().await.drop_client(client_id);
    nm_log("[nm-host] cdp client disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn profile(dir: &str, email: Option<&str>, with_ext: bool) -> ChromeProfileInfo {
        ChromeProfileInfo {
            root: "/Users/x/Library/Application Support/Google/Chrome".to_string(),
            dir: dir.to_string(),
            name: Some(format!("name-{dir}")),
            email: email.map(ToString::to_string),
            extension: with_ext.then(|| ChromeExtensionStatus {
                id: EXTENSION_ID.to_string(),
                name: Some("chrome-use".to_string()),
                version: Some("0.5.28".to_string()),
                path: Some(
                    "/Users/x/Library/Application Support/Someone Dock/chrome-extension"
                        .to_string(),
                ),
                profile_file: "Secure Preferences".to_string(),
                idle_version: None,
                idle_path: None,
                active_permissions: Vec::new(),
                disable_reasons: Vec::new(),
                active_bit: Some(true),
                from_webstore: Some(false),
            }),
        }
    }

    // #213: with Chrome quit, `open` waited the full relay deadline and then
    // failed without ever starting the browser. When we do start it, the
    // profile choice decides whether the relay can come up at all (only a
    // profile with the extension has one) and whether the multi-profile
    // picker — a tabless window the relay never appears behind — is skipped.
    #[test]
    fn relay_registry_discovery_is_scoped() {
        const KEY: &str = "CHROME_USE_TEST_PRIVATE_REGISTRY";
        if std::env::var_os(KEY).is_some() {
            let profiles = list_relay_profiles();
            assert!(
                profiles.len() == 1 && profiles[0].0 == "fixture-only-profile",
                "discovery escaped the isolated registry"
            );
            assert!(relay_url_for_browser("fixture-only-profile").is_ok());
            assert!(relay_url_for_browser("unregistered-profile").is_err());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("relay-ext-profile-fixture-only-profile"),
            r#"{"id":"fixture-only-profile","email":null}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("relay-cdp-url-fixture-only-profile"),
            "ws://127.0.0.1:1/fixture-not-a-real-endpoint",
        )
        .unwrap();
        // No generic relay-cdp-url file exists: explicit discovery must not fall
        // back to the user's ordinary registry just because this one is new.
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "connect::tests::relay_registry_discovery_is_scoped",
                "--nocapture",
            ])
            .env(KEY, "1")
            .env("CHROME_USE_RELAY_DIR", dir.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "isolated registry subprocess failed"
        );
    }

    #[test]
    fn an_explicit_relay_directory_does_not_use_the_default_registry() {
        let root = std::env::temp_dir().join("candidate-relay-registry");
        assert_eq!(
            relay_url_override(Some(root.clone().into_os_string())),
            Ok(Some(root.join("relay-cdp-url")))
        );
        assert_eq!(relay_url_override(None), Ok(None));
        assert_eq!(
            relay_url_override(Some(std::ffi::OsString::new())),
            Ok(None)
        );
        assert!(relay_url_override(Some("relative-path".into())).is_err());
    }

    #[test]
    fn launch_profile_prefers_browser_selector_then_extension_then_default() {
        let profiles = vec![
            profile("Default", Some("personal@gmail.com"), false),
            profile("Profile 2", Some("work@example.com"), true),
            profile("Profile 7", Some("other@example.com"), true),
        ];
        // --browser matches by email substring, dir, or display name.
        assert_eq!(
            pick_launch_profile(&profiles, Some("other@")).unwrap().dir,
            "Profile 7"
        );
        assert_eq!(
            pick_launch_profile(&profiles, Some("profile 2"))
                .unwrap()
                .dir,
            "Profile 2"
        );
        assert_eq!(
            pick_launch_profile(&profiles, Some("name-Default"))
                .unwrap()
                .dir,
            "Default"
        );
        // An unknown selector must not pick something random: fall back to the
        // first profile that has the extension, since that is the only one a
        // relay can come from.
        assert_eq!(
            pick_launch_profile(&profiles, Some("nobody")).unwrap().dir,
            "Profile 2"
        );
        assert_eq!(
            pick_launch_profile(&profiles, None).unwrap().dir,
            "Profile 2"
        );
        // No extension anywhere: Chrome's own order (Default first).
        let bare = vec![
            profile("Profile 3", None, false),
            profile("Default", None, false),
        ];
        let mut sorted = bare.clone();
        sorted.sort_by_key(|p| p.sort_key());
        assert_eq!(pick_launch_profile(&sorted, None).unwrap().dir, "Default");
        // Nothing to launch from an empty list.
        assert!(pick_launch_profile(&[], None).is_none());
    }

    #[test]
    fn parse_launcher_target_quoted() {
        let script =
            "#!/bin/sh\n# comment\nexec \"/Users/leo/.local/bin/chrome-use\" __nm-host \"$@\"\n";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/Users/leo/.local/bin/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_handles_spaces_in_path() {
        let script = "exec \"/Users/leo/Application Support/chrome-use\" __nm-host \"$@\"";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/Users/leo/Application Support/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_unquoted_fallback() {
        let script = "#!/bin/sh\nexec /opt/bin/chrome-use __nm-host \"$@\"\n";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/opt/bin/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_none_without_exec() {
        assert_eq!(parse_launcher_target("#!/bin/sh\necho hi\n"), None);
    }

    #[test]
    fn parse_launcher_target_detects_dev_build_path() {
        // The exact shape that stranded the agent: a deleted debug build.
        let script =
            "exec \"/Users/leo/github.com/agent-browser-stealth/cli/target/debug/chrome-use\" __nm-host \"$@\"";
        let bin = parse_launcher_target(script).unwrap();
        assert!(bin.contains("/target/debug/"));
    }

    #[test]
    fn native_host_report_is_healthy_requires_executable_launcher_and_target() {
        let mut r = NativeHostReport {
            launcher_exists: true,
            launcher_executable: true,
            target_exists: true,
            target_executable: true,
            ..Default::default()
        };
        assert!(r.is_healthy());
        r.launcher_executable = false;
        assert!(!r.is_healthy());
        r.launcher_executable = true;
        r.target_exists = false;
        assert!(!r.is_healthy());
    }

    #[test]
    fn match_browser_resolves_by_id_email_prefix_and_errors() {
        let p = |id: &str, email: Option<&str>, ws: &str| {
            (id.to_string(), email.map(|e| e.to_string()), ws.to_string())
        };
        let profiles = vec![
            p("uuid-aaa", Some("me@example.com"), "ws://127.0.0.1:1/a"),
            p("uuid-bbb", None, "ws://127.0.0.1:2/b"),
            p("ccc-work", Some("work@corp.com"), "ws://127.0.0.1:3/c"),
        ];
        // exact id
        assert_eq!(
            match_browser(&profiles, "uuid-bbb").unwrap(),
            "ws://127.0.0.1:2/b"
        );
        // unique prefix
        assert_eq!(
            match_browser(&profiles, "ccc").unwrap(),
            "ws://127.0.0.1:3/c"
        );
        // email substring (case-insensitive)
        assert_eq!(
            match_browser(&profiles, "WORK@corp").unwrap(),
            "ws://127.0.0.1:3/c"
        );
        // exact id wins even though "uuid-aaa" is also a prefix of itself
        assert_eq!(
            match_browser(&profiles, "uuid-aaa").unwrap(),
            "ws://127.0.0.1:1/a"
        );
        // ambiguous prefix
        assert!(match_browser(&profiles, "uuid-").is_err());
        // no match
        let e = match_browser(&profiles, "nope").unwrap_err();
        assert!(e.contains("no connected Chrome profile matches 'nope'"));
        // empty set
        assert!(match_browser(&[], "anything")
            .unwrap_err()
            .contains("no connected"));
    }

    #[test]
    fn sanitize_profile_id_keeps_safe_chars() {
        assert_eq!(
            sanitize_profile_id("cedc799c-9af4-4718"),
            "cedc799c-9af4-4718"
        );
        assert_eq!(sanitize_profile_id("a/b c..d"), "a_b_c..d");
        assert_eq!(sanitize_profile_id("../etc/passwd"), ".._etc_passwd");
    }

    #[test]
    fn parse_focused_at_reads_timestamp_or_zero() {
        assert_eq!(
            parse_focused_at(r#"{"id":"a","focusedAt":1700000000000}"#),
            1700000000000
        );
        assert_eq!(parse_focused_at(r#"{"id":"a","email":"x@y.z"}"#), 0); // old record
        assert_eq!(parse_focused_at("not json"), 0);
    }

    #[test]
    fn pick_focused_default_picks_most_recent() {
        let p = |id: &str, at: u64| (id.to_string(), None, format!("ws://{id}"), at);

        // fewer than two → None (single profile is unambiguous, handled elsewhere)
        assert_eq!(pick_focused_default(&[p("a", 5)]), None);

        // clear winner → the freshest focus
        let got = pick_focused_default(&[p("a", 10), p("b", 30), p("c", 20)]);
        assert_eq!(got.map(|w| w.0), Some("b".to_string()));

        // no focus data at all (old extension on every profile) → None (warn+legacy)
        assert_eq!(pick_focused_default(&[p("a", 0), p("b", 0)]), None);

        // tie on the freshest → ambiguous → None (never guess)
        assert_eq!(pick_focused_default(&[p("a", 30), p("b", 30)]), None);

        // partial focus data (a profile with no data may be the focused one on an
        // old extension) → ambiguous → None, so we warn + keep the legacy default
        assert_eq!(pick_focused_default(&[p("a", 0), p("b", 7)]), None);
    }

    #[test]
    fn profile_label_prefers_email() {
        assert_eq!(profile_label("uuid", Some("me@x.com")), "me@x.com (uuid)");
        assert_eq!(profile_label("uuid", None), "uuid");
        assert_eq!(profile_label("uuid", Some("")), "uuid");
    }
    #[test]
    fn the_reported_driving_profile_prefers_focus_over_the_last_hello_writer() {
        let focused = || Some(("focused".to_string(), Some("f@x".to_string())));
        let generic = || Some(("last-hello".to_string(), None));

        // The whole point: when the two disagree, focus wins — that is the one
        // the endpoint selection actually binds (#319).
        assert_eq!(
            super::prefer_focused_profile(focused(), generic()).map(|(id, _)| id),
            Some("focused".to_string())
        );
        // `most_recently_focused_profile` returns None whenever the choice is
        // not clean (one profile, an extension too old to report focus, a tie).
        // Those are exactly the cases where the generic sidecar is right, so it
        // must still be used rather than reporting nothing.
        assert_eq!(
            super::prefer_focused_profile(None, generic()).map(|(id, _)| id),
            Some("last-hello".to_string())
        );
        assert_eq!(super::prefer_focused_profile(None, None), None);
    }

    #[test]
    fn the_per_profile_version_sidecar_is_named_like_its_endpoint_sibling() {
        // This bug was exactly "the endpoint got per-profile treatment, the
        // version did not" (#319). Pin the pair so they cannot drift apart
        // again: same directory, same sanitiser, matching prefixes.
        let id = "27ade1bc-9f/00 XX";
        let endpoint = super::relay_url_path_for(id);
        let version = super::relay_ext_version_path_for(id);
        let profile = super::relay_ext_profile_path_for(id);

        assert_eq!(
            endpoint.parent(),
            version.parent(),
            "the version sidecar must sit next to the endpoint it describes"
        );
        assert_eq!(
            version.file_name().and_then(|n| n.to_str()),
            Some("relay-ext-version-27ade1bc-9f_00_XX"),
            "unexpected name — the id must be sanitised the same way as the siblings"
        );
        assert_eq!(
            profile.file_name().and_then(|n| n.to_str()),
            Some("relay-ext-profile-27ade1bc-9f_00_XX")
        );
        // A path separator in a profile id must never escape the directory.
        assert!(
            !version
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap()
                .contains('/'),
            "a sanitised id must not reintroduce a path separator"
        );
    }

    #[test]
    fn parse_ext_profile_reads_id_and_optional_email() {
        // id + email present
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-1","email":"me@example.com"}"#),
            Some(("uuid-1".to_string(), Some("me@example.com".to_string())))
        );
        // id only (no identity permission) → email None
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-2","email":null}"#),
            Some(("uuid-2".to_string(), None))
        );
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-3"}"#),
            Some(("uuid-3".to_string(), None))
        );
        // blank email is treated as absent
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-4","email":"  "}"#),
            Some(("uuid-4".to_string(), None))
        );
        // missing/blank id → None; malformed → None
        assert_eq!(parse_ext_profile(r#"{"email":"x@y.z"}"#), None);
        assert_eq!(parse_ext_profile(r#"{"id":"   "}"#), None);
        assert_eq!(parse_ext_profile("not json"), None);
    }

    #[test]
    fn native_host_manifest_allows_only_unpacked_extension_id() {
        let m = native_host_manifest_json(HOST_NAME, "/usr/local/bin/chrome-use");
        let origins = m["allowed_origins"].as_array().unwrap();
        assert_eq!(origins.len(), 1);
        assert_eq!(
            origins[0].as_str().unwrap(),
            format!("chrome-extension://{EXTENSION_ID}/")
        );
        assert!(!m.to_string().contains(UPSTREAM_STORE_EXTENSION_ID));
    }

    #[test]
    fn legacy_profile_ids_include_upstream_and_prior_archemind_profiles() {
        assert!(LEGACY_PROFILE_IDS.contains(&"com.leeguoo.chrome-use.connect"));
        assert!(LEGACY_PROFILE_IDS.contains(&"org.archemind.chrome-use.connect"));
    }

    #[test]
    fn extension_status_from_file_accepts_only_unpacked_id_and_separates_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let pref = dir.path().join("Preferences");
        let body = json!({
            "extensions": {
                "settings": {
                    UPSTREAM_STORE_EXTENSION_ID: {
                        "from_webstore": true,
                        "path": "knfcmbamhjmaonkfnjhldjedeobeafmk/0.5.109_0",
                        "manifest": { "name": "chrome-use", "version": "0.5.109" }
                    }
                }
            }
        });
        std::fs::write(&pref, body.to_string()).unwrap();
        assert!(
            chrome_extension_status_from_file(&pref).is_none(),
            "upstream Web Store extension must not be accepted as ours"
        );
        let up = upstream_extension_status_from_file(&pref).unwrap();
        assert_eq!(up.id, UPSTREAM_STORE_EXTENSION_ID);

        let with_unpacked = json!({
            "extensions": {
                "settings": {
                    EXTENSION_ID: {
                        "from_webstore": false,
                        "path": "/Users/test/chrome-extension",
                        "manifest": { "name": "chrome-use", "version": "0.5.28" }
                    },
                    UPSTREAM_STORE_EXTENSION_ID: {
                        "from_webstore": true,
                        "path": "knfcmbamhjmaonkfnjhldjedeobeafmk/0.5.109_0",
                        "manifest": { "name": "chrome-use", "version": "0.5.109" }
                    }
                }
            }
        });
        std::fs::write(&pref, with_unpacked.to_string()).unwrap();
        let ours = chrome_extension_status_from_file(&pref).unwrap();
        assert_eq!(ours.id, EXTENSION_ID);
        assert_eq!(ours.version.as_deref(), Some("0.5.28"));
    }

    #[test]
    fn classify_ext_version_compares_against_bundled_build() {
        assert_eq!(
            classify_ext_version("0.5.28", "0.5.28"),
            ExtVersionVerdict::Current
        );
        assert_eq!(
            classify_ext_version("0.5.20", "0.5.28"),
            ExtVersionVerdict::BehindBundled
        );
        assert_eq!(
            classify_ext_version("0.5.29", "0.5.28"),
            ExtVersionVerdict::AheadOfBundled
        );
        assert!(ext_version_line("0.5.28", "0.5.28").starts_with('✓'));
        assert!(ext_version_line("0.5.20", "0.5.28").contains("chrome://extensions"));
    }

    #[test]
    fn not_installed_message_guides_to_unpacked_load_never_webstore_or_restart() {
        let m = extension_not_installed_message();
        assert!(m.contains("chrome://extensions"));
        assert!(m.contains("Load unpacked"));
        assert!(m.contains(EXTENSION_ID));
        assert!(!m.contains("chromewebstore.google.com"));
        assert!(!m.contains(UPSTREAM_STORE_EXTENSION_ID));
        assert!(!m.contains("--remote-debugging-port"));
        assert!(!m.to_lowercase().contains("quit chrome"));
    }

    #[test]
    fn parses_unpacked_extension_manifest_and_permissions() {
        let settings = json!({
            "from_webstore": false,
            "active_bit": true,
            "path": "/Users/test/Library/Application Support/Someone Dock/chrome-extension",
            "manifest": { "name": "chrome-use", "version": "0.5.28" },
            "active_permissions": { "api": ["debugger", "nativeMessaging"] }
        });

        let status = parse_chrome_extension_status(
            EXTENSION_ID,
            &settings,
            Path::new("/tmp/Secure Preferences"),
        );

        assert_eq!(status.id, EXTENSION_ID);
        assert_eq!(status.name.as_deref(), Some("chrome-use"));
        assert_eq!(status.version.as_deref(), Some("0.5.28"));
        assert_eq!(
            status.active_permissions,
            vec!["debugger", "nativeMessaging"]
        );
        assert_eq!(status.from_webstore, Some(false));
    }

    #[test]
    fn parses_numeric_disable_reasons_for_permission_prompts() {
        let settings = json!({
            "path": "/Users/test/chrome-extension",
            "manifest": { "name": "chrome-use", "version": "0.5.28" },
            "disable_reasons": [4, "permissions_increase"]
        });

        let status = parse_chrome_extension_status(
            EXTENSION_ID,
            &settings,
            Path::new("/tmp/Secure Preferences"),
        );

        assert_eq!(status.version.as_deref(), Some("0.5.28"));
        assert_eq!(status.disable_reasons, vec!["4", "permissions_increase"]);
    }

    #[test]
    fn update_instruction_guides_unpacked_reload() {
        let text = update_instruction();
        assert!(text.contains("chrome://extensions"));
        assert!(text.contains("Developer mode"));
    }
}
