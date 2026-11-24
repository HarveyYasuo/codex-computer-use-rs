# AutoDraw extension

AutoDraw quantizes a bitmap into a handful of color layers and draws each layer
with optimized mouse strokes. The bundled `runtime/` is a real MCP stdio server
(`AutoDraw.exe --mcp --mcp-state-dir <dir>`), so the computer-use MCP server
supervises it as a child process instead of reimplementing the drawing logic.

This is the difference between `drag_path` and `autodraw_run`:

| | `drag_path` | `autodraw_run` |
| --- | --- | --- |
| input | list of points | image (path or base64) |
| color | whatever is active | one layer per quantized color |
| strokes | one continuous path | AutoDraw's own gap-aware stroke planner |
| layers | manual | automatic, one at a time |

## Layout

```
extensions/autodraw/
  palette.example.json   example color-selection recipe
  sync-runtime.ps1       copies the Windows runtime into runtime/
  runtime/               AutoDraw.exe + dependencies (git-ignored, ~73 MB)
```

`runtime/` is not committed. Populate it with `sync-runtime.ps1`; the computer-use
server also accepts an explicit path through `CUA_AUTODRAW_EXE`.

## Tools

The computer-use MCP server exposes six AutoDraw tools:

- `autodraw_begin` – load + quantize an image, optionally map the canvas.
- `autodraw_run` – select each layer color, start one layer, wait for completion.
- `autodraw_status` – server version, session, layer states, next step.
- `autodraw_review` – record the mandatory review after each layer.
- `autodraw_cancel` – cancel the running layer.
- `autodraw_call` – raw passthrough to any `autodraw_*` MCP tool.

## The review contract

AutoDraw refuses to start layer *N+1* until layer *N* has been approved, because
the caller is expected to look at the canvas. Two safe ways to work:

1. **Verified** (default): `autodraw_run {max_layers:1}` stops at
   `awaiting_review`; take a screenshot, compare it with the layer, then call
   `autodraw_review {decision:"approved"}` and repeat.
2. **Unattended**: `autodraw_run {max_layers:0, auto_approve:true}` records
   approvals without visual checks. Faster, but a failed stroke is only noticed
   at the end.

If AutoDraw is interrupted mid-layer it enters `recovery_required` and never
replays the layer. Inspect the canvas and call
`autodraw_review {reconcile:true}` only when the layer is actually complete.

## Coordinates

- `window_id` + `coords:"screenshot"` (default): canvas and palette coordinates
  come from the latest `get_window_state` screenshot of that window.
- `coords:"screen"`: physical screen pixels.

The canvas must be at least as large as the image and inside AutoDraw's 16-bit
screen range.

## Colors

AutoDraw draws with whatever color and brush the drawing app currently uses. The
server can select a color before each layer:

- `palette:"paint_swatches"` – reads Paint's accessible swatches, samples their
  real pixels, and clicks the closest one. Requires Paint's Colors palette to be
  open and the window in the foreground.
- `palette_steps` / `palette_file` – a JSON recipe of `click`, `move`, `key`,
  `type` and `wait` actions. `type` supports `{hex}`, `{color}`, `{index}` and
  `{total}` placeholders. See `palette.example.json`.
- `palette:"none"` – you select the color and brush yourself.

Paint freezes when synthetic input arrives faster than it can repaint, so the
defaults are deliberately slow: 350 ms after each palette action and 500 ms
before the layer starts. Raise `step_delay_ms` / `settle_ms` if Paint still
stalls; lower them only for fast canvases.

The target window must own the foreground. Every palette action re-checks this
and aborts if focus moved, and `autodraw_run` activates the window first when
Windows allows it.

AutoDraw draws with the *active brush*: strokes are canvas + pixel offsets, so a
1 px pencil reproduces a small image exactly, while large images need a wider
brush (or a proportionally smaller `color_count`) to finish in reasonable time.
Select the brush once in the drawing app; the palette recipe only changes color.

## Stopping a drawing

- **Left Alt** is AutoDraw's own stop hotkey (`Keybind_StopDrawing`). It
  cancels the layer immediately, but the layer stays partial: the session goes
  to `recovery_required` and the layer is never replayed.
- **Escape** cancels the current MCP request; the computer-use server also
  sends `autodraw_cancel` so AutoDraw stops instead of drawing on.
- `autodraw_cancel` is the explicit tool equivalent.

After a stop, inspect the canvas. If the layer is genuinely complete, call
`autodraw_review {reconcile:true}`; if it is partial, start a new session
instead of approving it.

## Safety

AutoDraw injects raw mouse input at `canvas + pixel offset`, so the server guards
every layer:

- the drawing window must own the foreground, and it is reactivated once if it
  does not;
- the image rectangle is sampled at its corners and centre; if another window
  covers any sample, the call fails before any stroke is sent;
- palette actions abort as soon as focus leaves the drawing window;
- the AutoDraw child runs inside a Windows job object with
  `KILL_ON_JOB_CLOSE`, so a crashed or force-killed MCP server cannot leave an
  orphaned drawer still moving the mouse.

## Runtime configuration
| Variable | Purpose |
| --- | --- |
| `CUA_AUTODRAW_EXE` | Explicit path to `AutoDraw.exe`. |
| `CUA_AUTODRAW_STATE_DIR` | Shared state directory (sessions, uploads). |
| `CUA_AUTODRAW_PALETTE` | Default palette recipe file. |

Without `CUA_AUTODRAW_STATE_DIR` the server uses
`%LOCALAPPDATA%\codex-computer-use-rs\autodraw\session-<pid>`, which keeps two
MCP clients from fighting over AutoDraw's `active-session.txt`.

## Typical flow from any model

```text
list_windows                      -> find the drawing app, e.g. mspaint
get_window_state {window_id}      -> cache a screenshot for coordinates
autodraw_begin {
  image_path: "C:\\art\\mario.png",
  color_count: 8,
  window_id: 123,
  canvas: { x: 60, y: 140, width: 800, height: 600 }
}
autodraw_run { max_layers: 1 }
get_window_state { window_id: 123 }     -> verify the layer
autodraw_review { decision: "approved" }
... repeat autodraw_run/autodraw_review ...
```

## Syncing the runtime

```powershell
.\extensions\autodraw\sync-runtime.ps1 -Source "D:\AutoDraw\runtime"
```

The script keeps only the Windows subset (drops other RID folders and `.pdb`
files) and prints the file count, size and `AutoDraw.exe` SHA-256 so a runtime
swap is visible in the diff.
