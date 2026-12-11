# Connecting to Chrome

## Driving the user's real, already-open Chrome (extension)

Use the **extension connect** flow to drive the user's *live*, logged-in Chrome
window (their real session) rather than a fresh browser. One-time setup:
`chrome-use extension install` + install the **chrome-use** Web Store extension.
After that, plain `chrome-use open <url>` auto-connects through the relay (so
Chrome's "Allow remote debugging?" popup never fires); `chrome-use extension
connect` (alias `reconnect`) is the explicit form, and the CLI self-heals
transient relay drops — usually just retry the command.

The extension popup shows Connected only after a reply from the native host.
While confirmation is pending it shows Connecting; missing-host errors are shown
verbatim. With an older host that does not answer the initial ping, the first
real CLI command can confirm the connection. This status confirms the host link,
not that every page or frame is drivable.

A restricted or detached child-frame command returns its error without detaching
the parent tab. Top-level recovery retries against the recovered tab ID, rather
than reusing an obsolete target. Re-read the page before retrying a failed frame action.
If a top-level action is interrupted after dispatch, the relay does not replay it
unless the command is safe to repeat or Chrome explicitly rejected it before dispatch.
`action_outcome_unknown` means the action may already have executed; JSON reports
`retryable: false`. Observe the current page before choosing another action.

- **`--launch`** opens an isolated, empty test profile (no cookies/login/extensions,
  relay off) — use when a clean browser is fine. On macOS this path disables
  Chrome's code-sign clone so interrupted automation sessions do not leak disk.
- **`--profile auto`** (or `AGENT_BROWSER_PROFILE=auto`) reuses the user's real
  Chrome profile — real cookies, login, extensions.
- Many profiles? `chrome-use browsers` lists connected ones; `--browser <id|email>`
  pins this session to one (sticky per session).

**Per-agent isolation is automatic:** each `--session <name>` gets its own colored
Chrome tab group + dedicated daemon and drives only tabs it created or explicitly
adopted, so
concurrent agents share one real Chrome without cross-talk and never touch
unadopted user tabs. With no `--session` / `AGENT_BROWSER_SESSION`, the name is
derived as `cu-<repo>-<tag>`, where `<tag>` hashes the first of these that is
set: an **agent** id (`AGENT_BROWSER_SESSION_ID`, `OPENCODE_PID`,
`CODEX_THREAD_ID`, `CMUX_SURFACE_ID`, `CMUX_CLAUDE_PID`, `CLAUDE_PID`), then a
conventionally-named one, then a **terminal** id (`TERM_SESSION_ID`,
`ITERM_SESSION_ID`, `TMUX_PANE`, `WT_SESSION`, …) — agent ids outrank terminal
ids, because two agents in one terminal tab share the terminal's. With none of
them set it falls back to the shared `default`. A command run from another
directory reuses the live daemon carrying the same tag, so tabs and refs survive
`cd` (explicit `--session` still wins). `chrome-use doctor` prints the name and
the variable it was keyed on. `adopt
<url|targetId>` drives a pre-existing tab on demand; OAuth/SSO popups and
cross-process redirects are followed automatically.

**Anti-detection ranking: real logged-in Chrome (extension connect) > headed launched
browser > headless (forbidden).** **Silent by default** — new tabs open un-focused and
the agent never force-fronts a tab (emulated focus keeps the page rendering).
`--humanize` adds human-like input; `chrome-use cf-status` checks/reuses Cloudflare
clearance.

Full detail: `chrome-use skills get real-chrome`


Chrome can refuse debugger access to an ordinary web tab containing another
extension's protected iframe. `debugger_access_denied` is non-retryable; use
`tab inspect <ref>` for browser metadata or a separate test profile. Reattaching
does not remove this restriction.

Relay navigation makes up to three bounded access checks while waiting for a
lifecycle event. A confirmed debugger access denial ends the wait early; a
successful check or a transient failure does not substitute for page readiness.
Fast pages can finish before any check is sent.

For isolated development, set `CHROME_USE_RELAY_DIR` to the same absolute
directory in the native-host launcher and the CLI. This scopes relay discovery
without changing HOME; combine it with unique session names and an explicit
`--browser` ID. Relative paths are rejected before discovery. Omit it for ordinary shared-profile discovery.

## Channel order on the extension relay

Each command takes the lightest channel that can serve it. Check `route` in
`--json` replies: `{"channel": "cs"|"cua"|"cdp", "reason": "..."}`.

1. **Reads** go through a content script (`chrome.scripting.executeScript` in
   the extension's isolated world, top frame only). No debugger is attached.
   Routed: `snapshot`, `get text|html|value|attr|count|box|url|title`.
2. **Writes** (`click`, `fill`, `press`) depend on desktop permission:
   - With `computer-use` available (`COMPUTER_USE_BIN`, then `PATH`, then the
     Someone Dock app bundle) and `computer-use status --json` reporting the
     driver running with macOS Accessibility, the element is located through
     the content script and the action runs through `computer-use call
     run_steps` with `delivery_mode: "background"` and
     `COMPUTER_USE_ALLOW_FOCUS=0` forced: it never steals focus and never
     escalates to foreground. A CUA `fill` is verified by reading the value
     back; a CUA click or press cannot be read back, so the reply says
     `"verified": false`.
   - Otherwise the write goes through CDP, attached on demand. That covers no
     desktop permission and targets CUA cannot reach: tab not the visible
     active tab, element hidden, off-screen or disabled, role other than
     button/link/textbox/searchbox/checkbox, empty or ambiguous accessible
     name, coordinate click, `--new-tab`, `press --hold`, `press --selector`,
     `--observe`, a CDP `@eN` ref.
   - If CUA reports it did not act (element not found, refusal), the write
     falls back to CDP. If CUA may have acted but failed, the command fails
     with `action_outcome_unknown` instead of repeating the action.
3. **Anything the content script cannot serve** falls back to CDP with the
   reason recorded: snapshot options other than `-i`, `-c`, `-d`, `-s`,
   `--urls`; `get text --all-frames`, `--pierce`, `--main`; a page the content
   script cannot access; an extension older than 0.5.29. Deterministic misses
   (element not found, stale ref) are reported, not retried on CDP.
4. **CDP is never resident.** Opening or adopting a tab does not attach the
   debugger. Session-setup commands (`X.enable`, `Emulation.set*`,
   `Target.setAutoAttach`, ...) are recorded while a tab is released and
   replayed on the attach caused by the first real CDP command. The debugger
   is released after 5 quiet seconds (options page "Release idle tabs after",
   minimum 1s, default 5; there is no "never" setting).
5. **Refs.** Content-script snapshots mint `@c1`, `@c2`, ..., a namespace
   separate from CDP `@e1`. A `@cN` ref is valid only on the tab whose
   snapshot minted it. When a `@cN` write goes to CDP, the CLI first resolves
   it to a CSS path through the content script. The content-script snapshot
   covers the top frame only (iframes are listed, not expanded) and says so.

Overrides (env vars, forwarded per command to the daemon; invalid values are
refused): `CHROME_USE_READ_CHANNEL=cs|cdp` (default `cs`) and
`CHROME_USE_WRITE_CHANNEL=auto|cua|cdp` (default `auto`). A forced channel that
cannot serve the command fails instead of falling back.

Debugging: with `AGENT_BROWSER_DEBUG=1` the daemon log (`<session>.log`)
records `[channel] route ...` decisions plus raw content-script and
computer-use inputs and outputs. The extension logs `[chrome-use]
debugger.attach / debugger.detach / cs_read.*` at console Verbose level, and
`chrome-use extension state` shows per-tab `attached` and `lastAttach.method`
(the CDP command that last attached the debugger).

Extension 0.5.29 adds the `scripting` permission and
`host_permissions: ["<all_urls>"]`. Reload the unpacked extension after
upgrading; Chrome may ask to approve the new permission.
