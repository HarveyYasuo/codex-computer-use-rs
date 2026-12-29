# codex-computer-use-rs

A Rust reimplementation of the Windows computer-use helpers shipped with the
Codex desktop app:

- `codex-computer-use.exe` — window-targeted helper (`list_windows`,
  `get_window_state`, `click_element`, …)
- `codex-computer-use-swift.exe` — full-desktop helper (`desktop_get_screenshot`,
  `desktop_click`, …)

Both are reimplemented here as a single self-contained binary that speaks the
exact JSON-lines stdio protocol used by `@oai/cua`.

## Protocol

The helper is spawned by the JavaScript layer and talks over stdin/stdout, one
JSON object per line:

```
-> {"id":1,"method":"list_windows","params":{},"meta":{"x-oai-cua-request-budget-ms":10000}}
<- {"id":1,"ok":true,"result":[{"app":"process:notepad.exe","id":123456,"title":"Untitled - Notepad"}]}
<- {"id":2,"ok":false,"error":"window 123456 is no longer available"}
```

An approval response replaces `result`:

```
<- {"id":3,"ok":false,"error":"computer use requires approval",
    "approvalRequest":{"app":"process:notepad.exe","displayName":"Notepad",
                       "riskLevel":"low","allowPersistentApproval":true}}
```

The client retries the same call with
`meta["x-oai-cua-approved-app"] = <app>`. Launching an app requires approval, and
so does computer-audio recording (`app: "computer-audio"`).

### Window API

| Method | Params | Result |
| --- | --- | --- |
| `list_windows` | – | `Window[]` |
| `list_apps` | – | `{id, displayName, windows, isRunning}[]` |
| `get_window` | `{id, app?}` | `Window` |
| `get_window_state` | `{window, include_screenshot, include_text}` | `{window, screenshots, accessibility}` |
| `activate_window` | `{window}` | `null` |
| `click` | `{window, x, y, screenshotId?, click_count, mouse_button}` | `{"method":"mouse","changed":bool}` |
| `click_element` | `{window, element_index, click_count, mouse_button}` | `{"method":"mouse","changed":bool}` |
| `scroll` | `{window, x, y, screenshotId?, scrollX, scrollY}` | `null` |
| `scroll_element` | `{window, element_index, scrollX, scrollY}` | `null` |
| `drag` | `{window, from_x, from_y, to_x, to_y, screenshotId?}` | `null` |
| `type_text` | `{window, text}` | `null` |
| `press_key` | `{window, key}` | `null` |
| `perform_secondary_action` | `{window, element_index, action}` | `null` |
| `set_value` | `{window, element_index, value}` | `null` |
| `launch_app` | `{app}` | `Window` (after approval) |
| `start_audio_recording` | `{max_duration_ms}` | `null` |
| `stop_audio_recording` | – | `{filepath}` |
| `diagnostic_state` | – | object |
| `end_turn` / `close` | – | `null` |

`Window = {app, id, title?}`; `id` is the raw `HWND`. Coordinates are relative
to the screenshot returned by `get_window_state` (`originX`/`originY` are the
screen position of that image).

`get_window_state` returns:

```jsonc
{
  "window": { "app": "process:notepad.exe", "id": 123456, "title": "Untitled - Notepad" },
  "screenshots": [{
    "id": "screenshot-0", "zIndex": 0,
    "url": "data:image/jpeg;base64,...",
    "originX": 640, "originY": 360, "width": 1430, "height": 748
  }],
  "accessibility": {
    "tree": "Window: \"…\"\n- window \"…\" [ID: 0]\n  …",
    "focused_element": "text field \"Search\"",
    "document_text": "…", "selected_text": "…", "selected_elements": ["…"]
  }
}
```

### Desktop API

`desktop_get_screenshot` returns `{url}` (absolute screen coordinates, all
monitors). `desktop_click` requires a recent desktop screenshot and rejects
coordinates outside that image or after the virtual desktop changes. Input
methods take `operation_id` and optional `drag_id`:
`desktop_click`, `desktop_scroll`, `desktop_move`, `desktop_mouse_down`,
`desktop_mouse_up`, `desktop_type_text`, `desktop_press_key`, `desktop_paste`,
`desktop_cancel`, `desktop_close`, `desktop_cleanup_mouse_up`.

## Build and run

```powershell
cargo build --release
target\release\codex-computer-use-rs.exe --parent-pid <codex-pid>
```

The helper exits when its parent process exits. Physical Escape (injected Escape
events are ignored) cancels an active MCP request; the server stays alive and
the client receives:

> Computer Use was stopped by the user with the physical Escape key.

`SKY_ENABLE_AUDIO=1` exposes the audio methods. `--help` and `--version` are
available for manual use.

### Status overlay

While a request is in flight, the helper shows the same kind of affordance as
the Codex app:

- a click-through, always-on-top blue pill at the top of the working area with
  “Codex is using your computer · Esc to cancel”, an animated gradient and a
  pulsing status dot;
- a blue ring that follows the cursor, with an expanding ripple on each click.

Both are `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` windows rendered
with Direct2D/DirectWrite, they fade in/out around each operation, and they are
excluded from screenshots with `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`
so the model never sees the overlay in its own captures.

Environment:

| Variable | Effect |
| --- | --- |
| `CUA_NO_OVERLAY=1` | Disable the pill and cursor ring entirely |
| `CUA_OVERLAY_TITLE` | Pill title (default `Codex is using your computer`) |
| `CUA_OVERLAY_HINT` | Secondary text (default `Esc to cancel`) |
| `CUA_OVERLAY_HOLD_MS` | How long the pill stays after the last activity (default `20000`) |
| `CUA_OVERLAY_CAPTURE=1` | Keep the overlay visible in captures (troubleshooting only) |
| `CUA_OVERLAY_DEBUG=1` | Log overlay start/show/hide diagnostics to stderr |

When used from OpenCode, set `CUA_OVERLAY_TITLE` so the pill names the client
that is actually driving the desktop.

## Use from OpenCode (MCP)

The same binary doubles as a Model Context Protocol stdio server:

```powershell
target\release\codex-computer-use-rs.exe --mcp
```

Register it globally so every OpenCode project can drive the desktop:

```jsonc title="~/.config/opencode/opencode.json"
{
  "mcp": {
    "servers": {
      "computer-use": {
        "type": "local",
        "command": [
          "C:\\path\\to\\codex-computer-use-rs.exe",
          "--mcp"
        ],
        // Keep screenshots as native image blocks instead of Code Mode values.
        "codemode": false,
        "environment": {
          "SKY_ENABLE_AUDIO": "1",
          "CUA_OVERLAY_TITLE": "OpenCode is using your computer"
        }
      }
    }
  }
}
```

Or with the CLI:

```powershell
opencode mcp add computer-use --global -- C:\path\to\codex-computer-use-rs.exe --mcp
opencode mcp list
```

OpenCode exposes the tools as `computer_use_<tool>`. The server also publishes
instructions that OpenCode adds to the system prompt, so the model knows to list
windows, read state, act, and verify.

| Tool | Purpose |
| --- | --- |
| `computer_use_list_windows` | Enumerate targetable windows with HWNDs |
| `computer_use_get_window_state` | Screenshot (image block) + accessibility tree |
| `computer_use_wait_for` | Wait locally for a UI Automation element to appear, disappear, or change value |
| `computer_use_batch` | Validate and run up to 10 ordered window actions in one call |
| `computer_use_activate_window` | Restore/raise a window |
| `computer_use_click` | Click by `element_index` or screenshot coordinates |
| `computer_use_type_text` | Type text (clipboard paste with fallback) |
| `computer_use_press_key` | Key chords (`Control_L+a`, `Return`, …) |
| `computer_use_scroll` / `computer_use_drag` | Pointer gestures |
| `computer_use_drag_path` | One continuous multi-point stroke (drawing, signatures) |
| `computer_use_set_value` | Set a UIA value directly |
| `computer_use_perform_secondary_action` | Raise / scroll / expand / collapse |
| `computer_use_launch_app` | Launch an app and return its window |
| `computer_use_desktop_screenshot` | Full virtual desktop image |
| `computer_use_desktop_click` / `_type_text` / `_press_key` / `_scroll` / `_drag` | Whole-screen input |
| `computer_use_record_audio` | WASAPI loopback recording (WAV path) |
| `computer_use_stats` | Call counts, capture/tree time and dedupe savings |
| `autodraw_begin` | Load + quantize an image, map the target canvas |
| `autodraw_run` | Draw the next prepared layer (the model picks the color) |
| `autodraw_review` | Record the mandatory per-layer review |
| `autodraw_status` / `autodraw_cancel` | Session state, next step, cancellation |
| `autodraw_call` | Raw passthrough to any `autodraw_*` MCP tool |

`autodraw_*` is the bundled [AutoDraw](extensions/autodraw/README.md) extension:
it turns an image into quantized color layers and draws them with optimized
strokes instead of a `drag_path` polyline. AutoDraw only draws: the model selects
the colour and brush with the computer-use tools before each layer. See
[extensions/autodraw/README.md](extensions/autodraw/README.md) for the runtime
sync script and the review contract.

Notes:

- `wait_for` accepts `window_id`, `condition` (`appears`, `disappears` or
  `value_changes`), and at least one of `text` or `role`. It polls UI Automation
  locally, without screenshots, with a 5,000 ms default timeout and a 12,000 ms
  maximum. Physical Escape cancels the wait. The response reports `matched`,
  `elapsed_ms`, the matched element and its current `element_index`, and whether
  `snapshot_replaced` is true. A returned index is valid for an immediate
  `click_element`; repeated polls replace the window's cached UIA snapshot, and
  the result reports that replacement. The response also includes `truncated`
  for the final UIA walk. `value_changes` compares the selected element's value
  or name against its first poll, using `automation_id` or UI Automation's
  `RuntimeId` to keep tracking the same element when its name changes. A
  truncated/incomplete tree cannot satisfy `disappears`.

- `batch` accepts `steps: [{action, arguments}]` for `click`, `type_text`,
  `press_key`, `scroll`, `drag` and `wait_for`. It validates every step before
  running any, rejects nested batches, and stops after the first action error
  or `wait_for` result with `matched:false`. The response includes each
  attempted step and the number left unexecuted. The total limit is 25 seconds;
  physical Escape cancels the whole batch. `wait_for` can refresh internal UIA
  state without advancing the incremental tree baseline. Element indices stay
  tied to their RuntimeId while the element exists; a removed index errors and
  is never reused.

  ```json
  {"steps":[
    {"action":"click","arguments":{"window_id":123,"element_index":34}},
    {"action":"wait_for","arguments":{"window_id":123,"condition":"appears","text":"Se muestra 1"}}
  ]}
  ```

- `get_window_state` accepts `detail` (`both` | `screenshot` | `tree`, default `both`),
  `compact` (default `true`), `visible_only` (default `true`), `dedupe` (default
  `true`), `incremental` (default `false`), `full_snapshot` (default `false`)
  and `max_dimension` (default `1280`). With `incremental: true`, it returns
  only added, changed and removed elements relative to the last tree sent to
  the model. The first read, a truncated tree, a projection change or many
  changed elements returns a complete tree; truncated trees never report
  removals. `full_snapshot: true` forces a complete tree. UIA indices remain
  stable by RuntimeId and deleted indices are never reused. Internal snapshots
  from `wait_for` and `find_elements` do not advance the sent-tree baseline.
  Compact mode omits offscreen and purely structural nodes and shortens the
  indentation; indices still identify the same RuntimeId across reads.
- Screenshots are downscaled so the longest side is 1280 px (1920×1080 → 1280×720,
  ~1.2k tokens instead of ~2.8k). Coordinates stay in the returned image's space
  and are mapped back to the screen automatically.
- Identical consecutive responses for the same window are replaced by a
  one-line note; the ids from the previous snapshot stay valid. Send
  `dedupe: false` to repeat the response and image. `force: true` bypasses image
  dedupe. It does not force a full accessibility tree; use `full_snapshot: true`
  for that while incremental mode is enabled.
- Screenshot dedupe compares the encoded image and a fine 128x72 luminance
  signature. A matching signature suppresses capture noise from otherwise
  unchanged frames, while small changes such as checkboxes, highlights and thin
  lines change the signature and are sent. `force: true` sends the image again.
- `click` and `click_element` verify that another app does not cover the target,
  detect visual changes and newly opened windows from the same process, and
  preserve the repeated-selection loop brake. They restore the pointer after a
  click unless a same-process menu or popup remains under the click point; in
  that case they leave the pointer there so hover menus stay open.
  `desktop_click` checks the point against the latest desktop screenshot and
  clears the repeated click history on success.
- Every snapshot stays in the conversation, so the cumulative cost grows with
  each call. Re-read state only after actions that change the screen, and prefer
  `detail: "screenshot"` for visual checks (~1.2k tokens, ~150 ms).
- `launch_app` brings the new window to the foreground and waits (up to 6 s)
  until it has laid out UI, then reports `ready`. Keyboard input is only sent
  after activation is confirmed: if a window refuses the foreground, the call
  fails instead of typing into another app.
- `computer_use_stats` reports helper calls by method, total capture/tree time,
  the last call's breakdown and how much dedupe saved, which makes it easy to
  separate model latency from tool latency.
- `drag_path` samples one stroke every ~5 px, spreads those moves over
  `duration_ms` and reports the move count and real elapsed time. A circle is a
  single call with ~240 pointer moves instead of two dozen `drag` calls.
- `autodraw_begin`/`autodraw_run` refuse to start when another window covers the
  image rectangle: AutoDraw injects raw mouse input at canvas + pixel offsets, so
  an overlapping window would silently receive the strokes. Coordinates are
  screenshot-relative by default; use `coords: "screen"` for physical pixels.
- AutoDraw requires a manual review after every layer; `autodraw_run` stops at
  `awaiting_review` unless `auto_approve: true` is passed.
- Colour and tool selection is the model's job: use the computer-use tools in
  the target application, then call `autodraw_run` for that layer.
- Tool calls are the user's consent: the MCP layer auto-approves the single
  approval prompt the helper raises for `launch_app` and computer audio.
- `codemode: false` is recommended so OpenCode passes screenshots to the model
  as native image content blocks rather than through the Code Mode sandbox.
- Physical Escape interrupts the active request, including `wait_for` and the
  entire `batch`; injected Escape is ignored. In MCP mode the call returns the
  canonical stop error and the server remains available. Escape while idle only
  hides the overlay and does not affect a later request. Interrupts are scoped
  to the active session and expire after 20 seconds.
- Use `permissions` with `effect: "deny"` and a pattern such as
  `computer_use_desktop_*` to hide whole-screen tools from an agent.

## Architecture

| Module | Responsibility |
| --- | --- |
| `protocol.rs` | JSON-lines envelopes, request parsing, argument helpers |
| `sys.rs` | window enumeration/filtering, process identity, DWM bounds, activation, clipboard, Start Menu catalog |
| `capture.rs` | Windows.Graphics.Capture (free-threaded frame pool + `TryGetNextFrame`) with a GDI fallback, JPEG encoding |
| `uia.rs` | cached UI Automation tree, element state, document/selected text, native actions |
| `input.rs` | `SetCursorPos` + `SendInput` mouse/keyboard, key-chord parser, verified clipboard paste |
| `audio.rs` | WASAPI loopback capture resampled to 24 kHz stereo 16-bit WAV |
| `interrupt.rs` | low-level keyboard hook for the physical Escape interrupt |
| `autodraw.rs` | AutoDraw MCP child process: JSON-RPC client, runtime discovery, per-process state dir |
| `mcp.rs` | MCP stdio server (`--mcp`): tool schemas, image content blocks, auto-approval |

### Fidelity notes

- **Wire contract** is derived from the shipped `@oai/cua` 0.2.6 client and its
  `window2`/`desktop` type definitions; method names, parameter shapes, result
  validation, timeouts (10 s default, 15 s for screenshot/type/paste/launch) and
  the approval envelope match.
- **Capture** uses `GraphicsCaptureItem` → `Direct3D11CaptureFramePool` →
  `ID3D11Texture2D` → JPEG, with `SetIsCursorCaptureEnabled(true)` and
  `SetIsBorderRequired(false)`, falling back to GDI when WGC is unavailable
  (minimized windows, unsupported compositions).
- **Accessibility** uses a UIA cache request (`TreeScope_Subtree`, properties +
  patterns) walked through the control view, and renders role/name/states/value,
  `[ID: n]` element indices, secondary actions, document text and selected text.
  The traversal is bounded by node count and the request budget so slow trees
  cannot exceed the client timeout.
- **Input** reproduces the observed `SendInput` path, button aliases
  (`left/right/middle`, `l/r/m`), 1–3 click counts, wheel scrolling, drag
  interpolation, verified clipboard paste (`Ctrl+V` after reading the clipboard
  back) with a Unicode-typing fallback, and X11-style key chords
  (`Control_L+Shift_L+period`, `KP_0`, `Return`, …). Positive scroll deltas
  scroll down/right as documented; `window2.scroll` takes pixel deltas while
  `desktop_scroll` takes wheel units (`120` = one notch). Desktop coordinates
  are screenshot-relative and offset by the virtual-screen origin.
- `click` and `click_element` restore the cursor position after clicking. If a
  same-process menu or popup remains under the click point, the cursor stays
  there so hover-dependent menus do not close.
- Every pointer move is injected with `SendInput` (absolute, virtual desktop)
  rather than `SetCursorPos`. Only injected input reaches the target as a
  `WM_MOUSEMOVE` stream while a button is held: with `SetCursorPos` a drawing
  app only saw the button-down and button-up coordinates, so any multi-point
  stroke collapsed to a straight line between them, or to a dot when the path
  was closed. Moves also stay correct after a window is moved (the screenshot
  origin is shifted by the delta) and are refused after a resize until the
  client takes a fresh screenshot.
- **Overlay** recreates the status pill and synthetic-cursor halo with
  Direct2D/DirectWrite on layered, click-through, no-activate windows, and
  excludes them from captures. The pill stays up for 20 s after the last
  activity (and at least 1.5 s per appearance) so consecutive tool calls do not
  make it blink.
- **Audio** enumerates the default render endpoint, initializes WASAPI loopback
  in shared mode, converts the mix format to 16-bit and resamples to 24 kHz
  stereo, writing `codex-computer-use-audio-<pid>-<ts>.wav` in the temp directory.

### Intentionally not implemented

- Hiding the system cursor with a `--system-cursor-manager` child process. The
  flag is accepted and returns immediately; the halo is drawn in addition to the
  system pointer rather than replacing it.
- Authenticode signer/publisher verification and browser-URL policy for the app
  catalog; `launch_app` uses `ShellExecuteW` plus approval prompts.
- Codex `config.toml` / notify-hook rewriting and the cross-turn interrupt marker
  files, which belong to the surrounding Codex client rather than the helper.
- Excel/Word native paste and background `IWebBrowser2` navigation from the Swift
  helper; paste uses the standard clipboard path.

The accessibility tree's exact prose layout is not byte-identical to the
shipped helper (the client treats it as opaque text), but carries the same
information and the same `[ID: n]` element indexing used by
`click_element`/`set_value`/`perform_secondary_action`.

## Tests

```powershell
cargo test          # protocol, key parsing, coordinate and naming helpers
```

The AutoDraw extension adds unit tests for content-addressed uploads, resizing,
alpha flattening and review persistence. Its live flow is exercised manually
against Paint (prepare, select the colour with computer-use, draw, review)
because it depends on the real desktop.

Manual protocol smoke tests live outside the repository and exercise
window enumeration, screenshots, tree snapshots, click/type/paste round-trips,
`set_value`, stale-screenshot and out-of-bounds rejection, approval retries, and
WASAPI loopback with real system audio.
