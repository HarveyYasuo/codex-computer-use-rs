# AutoDraw extension

AutoDraw quantizes a bitmap into a handful of colour layers and draws each layer
with optimized mouse strokes. **It only draws.** It never chooses colours,
brushes or tools: the model does that with the computer-use tools in whatever
application the user has open (Paint, Krita, Photoshop, ...), then asks AutoDraw
to draw the next layer.

This is the difference between `drag_path` and `autodraw_run`:

| | `drag_path` | `autodraw_run` |
| --- | --- | --- |
| input | list of points | image (path or base64) |
| strokes | one continuous path | AutoDraw's gap-aware stroke planner |
| layers | manual | one quantized colour layer per call |

## Layout

```
extensions/autodraw/
  palette.example.json   (unused) example of a former recipe format
  sync-runtime.ps1       copies the Windows runtime into runtime/
  runtime/               stock AutoDraw.exe + dependencies (git-ignored, ~73 MB)
  runtime-fast/          patched build: 1 ms timer, high priority, speed overrides
```

`runtime/` and `runtime-fast/` are not committed. Populate `runtime/` with
`sync-runtime.ps1`; the computer-use server also accepts an explicit path
through `CUA_AUTODRAW_EXE`. `runtime-fast/` is produced from the patched
AutoDraw source tree (the `speed` section below lists the changes).

## Tools

- `autodraw_begin` – load + quantize an image and map the canvas.
- `autodraw_run` – start the next pending layer, wait for the strokes, and
  (optionally) approve it. It does not touch the palette.
- `autodraw_status` – server version, session, layer states, next step.
- `autodraw_review` – record the mandatory review after a layer.
- `autodraw_cancel` – cancel the running layer.
- `autodraw_call` – raw passthrough to any `autodraw_*` MCP tool.

## Workflow

For every layer the model must:

1. Read the layer colour (`autodraw_status` / `autodraw_call get_session`).
2. Select that colour and the brush with **computer-use** in the target app.
3. Call `autodraw_run { max_layers: 1 }`.
4. Review the canvas and call `autodraw_review { decision: "approved" }`.

With `auto_approve: true` and `max_layers: 0` AutoDraw draws all pending layers
in one call, but the model still has to set the colour before each layer, so
unattended runs only make sense when the palette does not change.

## Canvas and coordinates

- `window_id` + `coords:"screenshot"` (default): canvas coordinates come from the
  latest `get_window_state` screenshot of that window.
- `coords:"screen"`: physical screen pixels.
- `max_side`: downscale the image before drawing. Time scales with pixel count,
  so 0.71x the side is roughly 2x faster. Transparent PNGs are composited over
  white first, because AutoDraw removes alpha with its own background colour.

The canvas must be at least as large as the image and inside AutoDraw's 16-bit
screen range. AutoDraw draws with the **active brush**: a 1 px pencil reproduces
a small image exactly; thicker brushes trade fidelity for visibility.

## Review contract

AutoDraw refuses to start layer N+1 until layer N is approved. If it is
interrupted mid-layer it enters `recovery_required` and never replays the layer;
inspect the canvas and use `autodraw_review {reconcile:true}` only when the
layer is actually complete.

## Stopping

- The configured stop key (`Keybind_StopDrawing` in
  `%LOCALAPPDATA%\AutoDraw\Config.json`) cancels the layer immediately but
  leaves it partial. The stock binding is Left Alt, which also fires on
  Alt+Tab and loses the layer; F12 avoids that.
- **Escape** cancels the current MCP request; the server also sends
  `autodraw_cancel`.
- `autodraw_cancel` is the explicit tool equivalent.

## Safety

- The drawing window must own the foreground; it is reactivated once if needed.
- The image rectangle is sampled at its corners and centre; if another window
  covers it, the call fails before any stroke is sent.
- The AutoDraw child runs in a job object with `KILL_ON_JOB_CLOSE`, so a crashed
  server cannot leave an orphaned drawer moving the mouse.

## Speed

AutoDraw waits once per pixel and again per disconnected-pixel gap. On Windows
those waits go through `Task.Delay`, so the ~15.6 ms system timer is the real
floor: the unpatched build spends roughly 25-30 ms per pixel.

`runtime-fast/` is built from the AutoDraw source with three changes: it calls
`timeBeginPeriod(1)` at MCP startup, raises its process priority (and disables
power throttling) so the rate does not decay in the background, and it reads two
optional environment variables:

| Variable | Effect |
| --- | --- |
| `AUTODRAW_GAP_MS` | Wait between disconnected strokes in milliseconds. |
| `AUTODRAW_PIXEL_MS` | Wait after each pixel of a continuous stroke. |

With `AUTODRAW_GAP_MS=2` and `AUTODRAW_PIXEL_MS=0.5` the same layer goes from
95.9 s to 7.3 s (~30.2 -> 2.3 ms/px) with no visible gaps.

`locate_exe` prefers `runtime-fast/AutoDraw.exe` when it exists and falls back to
`runtime/`, so every MCP client gets the patched build by default. The patched
build also reports its effective timing in `initialize`; the tool output shows it
as `speed: gap X ms, pixel Y ms`, and a build that ignores the overrides is
called out explicitly.

### Choosing a speed from the tools

The speed is a tool argument, not something the model has to infer:

- `speed: "fast"` - 2 ms gap, 0.5 ms/pixel. Desktop paint apps such as Paint.
- `speed: "balanced"` - 12 ms, 2 ms. **Default** when neither the call nor the
  environment sets anything.
- `speed: "careful"` - 40 ms, 6 ms. Games and in-app canvases (Roblox drawing
  surfaces, for example) that skip or merge strokes drawn quickly.

`gap_ms` and `pixel_ms` override either value of the preset, which is how you
tune a target that needs a margin between the presets. Both `autodraw_begin` and
`autodraw_run` accept them. AutoDraw reads its timing once at startup, so a
change restarts the helper process; the restart is refused while a layer is
still drawing, and the drawn layers are preserved because sessions live on disk.

Tip for Paint: `Ctrl+A` selects the whole canvas and switches to the
**selection** tool. After clearing a canvas that way, click the pencil again
before drawing, or the strokes become a selection rectangle.

## Runtime configuration

| Variable | Purpose |
| --- | --- |
| `CUA_AUTODRAW_EXE` | Explicit path to `AutoDraw.exe`. |
| `CUA_AUTODRAW_STATE_DIR` | Shared state directory (sessions, uploads). |
| `CUA_NO_INTERRUPT` | Do not install the global Escape hook (scripted runs). |

## Syncing the runtime

```powershell
.\extensions\autodraw\sync-runtime.ps1 -Source "D:\AutoDraw\runtime"
```

The script keeps only the Windows subset (drops other RID folders and `.pdb`
files) and prints the file count, size and `AutoDraw.exe` SHA-256.
