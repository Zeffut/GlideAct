# Architecture

## Principles

1. **System 1 / System 2.** Most voice commands are single-step ("click Send",
   "go back", "scroll"). A non-autoregressive classifier (Jev) settles them in one
   round-trip of a few hundred ms. The generative planner is reserved for what
   really needs it, and it can be any model.
2. **Text before pixels.** The accessibility tree is free to read, small, precise
   (exact coordinates, roles, values), and readable by Jev and by text-only
   models. Screenshots are the exception.
3. **Execute as early as possible.** Tool calls are executed while streaming, as soon
   as they are complete. Connections are opened when the shortcut is pressed,
   before the user has finished speaking.
4. **The user always has priority.** Confirmation for irreversible actions, pause
   on takeover, stop with Esc Esc.

## Crates

```
glide-core  ◄── glide-models   (LanguageModel)
            ◄── glide-jev      (FastJudge)
            ◄── glide-platform (Perception, Actuator, PermissionProbe)
            ◄── glide-voice    (VoiceConfig)
glide-cli, apps/desktop ──► all of the above
```

`glide-core` depends on no provider and no OS: the agent loop is tested with
scripted fakes (`crates/glide-core/src/agent/tests.rs`).

### Key types (`glide-core`)

| Type | Role |
|---|---|
| `Observation` | app, window, flattened tree of `UiElement` (dense ids), optional screenshot |
| `Observation::to_compact_text` | compact rendering sent to the models (~60–80% smaller than the raw tree) |
| `Action` / `Target` | click, type_text, press_keys, scroll, drag, open_app, open_url, wait, done, ask_user; target = element id or point |
| `LanguageModel` | streaming with `ModelEvent::ToolCall` emitted as soon as a call is complete |
| `FastJudge` | batches of `YesNo` / `Choice` (≤255) / `Score` (≤10) questions |
| `Agent` / `TaskHandle` | `start(goal)` → `AgentEvent` stream + `UserCommand` channel |

### Agent loop (`agent/mod.rs`)

1. `observe` (tree only).
2. **Fast path** (`agent/fastpath.rs`): one Jev request with `route` +
   `element` + `irreversible`. If `route` and `element` ≥ `fast_path_min_confidence`
   → action (with safety check from the same answer) → done.
   Timeout (`timeout_ms`) or error → planner, with no other cost.
3. **Planner**: streaming request; each `ToolCall` → `parse_tool_call` →
   safety → `Actuator::perform`, in order. On a refusal, error or redirect,
   the rest of the batch is marked "not executed" and sent back to the model.
4. After the turn: settle (`settle_ms`, 600 ms after an app/URL launch),
   re-observe, screenshot if `auto` judges it useful, Jev completion check
   (`completion_threshold`), then next turn.
5. Between each action: UI commands (stop, pause, redirect) and takeover detection.

### Safety (`safety.rs`)

`rule_check` (instant) → `SafetyGate::assess` (Jev, only for actions that can
commit something: clicks, `submit`, Return, drag). Fast path:
`assess_with_prior` reuses the `irreversible` answer that was already fetched.

### Providers (`glide-models`)

- `anthropic`: Messages API, SSE, `cache_control` on system + tools, images in base64.
- `openai-compatible`: Chat Completions, SSE, parallel `tool_calls` by `index`
  (emitted when the next index starts), `role: tool` results, images as data URLs.
  Covers OpenAI, OpenRouter, Groq, Together, Gemini (OpenAI endpoint), Ollama, vLLM, LM Studio.
- Tuned HTTP client: HTTP/2, `tcp_nodelay`, keep-alive, `warm_up()`.

### Jev (`glide-jev`)

`POST https://api.typesafe.ai/v1/systemone`, `Authorization: Bearer`, body
`{model, state, questions: {id: {type: noul|choice|score, instructions, criteria}}}`.
Answers keyed by question id. Kinds Jev doesn't support (e.g. `box`) are ignored.

### macOS (`glide-platform`)

- **Perception**: focused app (AX `AXFocusedApplication`, falling back to NSWorkspace),
  tree via `AXUIElementCopyMultipleAttributeValues` (1 IPC per node), 0.25 s
  timeout per call, 150 ms budget, `AXManualAccessibility` for Chromium/Electron.
  Screenshot (`CGDisplayCreateImage` → JPEG q70) in parallel with the tree.
- **Actuation**: CGEvents from a private source carrying the marker `0x474C4944`,
  Unicode typing in chunks of 20 UTF-16 units, chords via a keycode table,
  pixel scrolling, drags with intermediate events, `open -a` / `open URL`.
- **Takeover**: listen-only event tap that ignores our marker; fallback: the pointer
  moved more than 4 pt.

### Voice (`glide-voice`)

cpal on a dedicated thread → mono 16 kHz → 20 ms frames → energy VAD with
hysteresis and 200 ms pre-roll → `Partial` every 700 ms during speech, `Final`
at the end → filter for Whisper hallucinations ("Sous-titres réalisés par…").
STT: any `/audio/transcriptions` endpoint (Groq `whisper-large-v3-turbo` by default).

### Desktop app (`apps/desktop`)

Tauri 2 (`LSUIElement`, no Dock icon) + Svelte 5. Transparent overlay with no
decorations, always on top, shown **without taking focus**; the target app
(frontmost when the shortcut was pressed) gets focus back when a task starts.
Keys in the Keychain (`keyring`), loaded into the process environment at startup.

## Checklist for the first Mac run

Things that only a real Mac can validate:

- [ ] AX tree: completeness and time on Mail, Safari, Chrome, Xcode, Slack (Electron).
- [ ] Event tap: are our events (marker + pid) really ignored? Otherwise the agent
      will pause on its own clicks. Workaround: ignore the tap during `perform`.
- [ ] Event tap and keyboard: is the Input Monitoring permission needed?
- [ ] `CGDisplayCreateImage` on macOS 15 (otherwise migrate to ScreenCaptureKit).
- [ ] 0–8 ms delays in `fast` mode: enough for Electron and web views?
- [ ] Unicode typing (keycode 0) in Terminal and in games.
- [ ] `open -a` with localized app names.
- [ ] Overlay: does it really not steal focus in voice mode? Does `activate_app` restore the target app?
- [ ] Microphone: permission prompt, VAD threshold `0.015` against real levels.
