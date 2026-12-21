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
| `Observation::changes_since` | what the last actions changed (app, window, page, elements, values), kept in the history when the screens are elided |
| `Action` / `Target` | click, type_text, press_keys, scroll, drag, open_app, open_url, wait, done, ask_user; target = element id or point |
| `LanguageModel` | streaming with `ModelEvent::ToolCall` emitted as soon as a call is complete |
| `FastJudge` | batches of `YesNo` / `Choice` (≤255) / `Score` (≤10) questions |
| `Agent` / `TaskHandle` | `start(goal)` → `AgentEvent` stream + `UserCommand` channel |

### Agent loop (`agent/mod.rs`)

1. `observe` (tree, plus a screenshot for the planner if `auto`: the model does not know the place yet).
2. **Fast path** (`agent/fastpath.rs`): one Jev request with `route` +
   `element` + `irreversible`. If `route` and `element` ≥ `fast_path_min_confidence`
   → action (with safety check from the same answer) → done.
   Timeout (`timeout_ms`) or error → planner. An action that fails, is declined or is
   blocked goes to the planner too, with what was tried.
   With `fast.speculate` (default), the planner request is sent at the same time as each Jev
   question (route, goal reached) and cancelled if Jev's answer makes it useless: Jev's delay
   is no longer added to the planner's, at the price of one unused request per finished task.
3. **Planner**: streaming request; each `ToolCall` → `parse_tool_call` →
   safety → `Actuator::perform`, in order. On a refusal, error or redirect,
   the rest of the batch is marked "not executed" and sent back to the model.
4. After the turn: observe until the screen has changed and is still (`settle_ms` is how
   long to wait for a first change; 1 s after an app/URL launch), screenshot if `auto` judges it useful, Jev completion check
   (`completion_threshold`), then next turn.
   Inside a turn, what follows an app or URL launch waits for it to be in front, and an action
   aimed at an element of the previous screen is refused. Text typed right after a shortcut
   or menu command waits for the screen to settle.
   What the user declined is not asked again; the task ends if the model insists.
5. Between each action: UI commands (stop, pause, redirect, speech) and takeover detection. After
   a takeover the rest of the batch is dropped, since the screen it was planned for is stale.
6. **Speech in progress** (`Agent::start_listening`, `UserCommand::Speech`): a task can start
   on the first words of a sentence. The words that follow (`done: false`) reach the planner
   on its next turn as "still talking, so far: …"; the whole utterance (`done: true`) as
   "finished". While the user talks, `done` or a plain answer does not end the task: it waits
   (`Phase::Listening`) for more words, gathered for 400 ms, or for the end of the sentence
   (8 s at most). Words that only extend what the planner saw never cancel its batch; words
   that contradict it ("Safari… non, Chrome") do. A new utterance during a task sends an
   empty `Speech` first, so the task does not end in the middle of it.
7. **Undo on "laisse tomber"**: each task keeps the tabs it opened (`open_url`) and the apps
   that came to the front with no window before (checked on the next screen, or just after
   the task when it ended on the launch). The list goes to the planner with the user's next
   words, and with "Just before, the user asked" in the next task; the prompt says to close
   them, and only them, when the user drops the request. What tasks too old for the last six
   opened is kept for 30 minutes too, so that "c'est fini" can close everything the
   conversation opened.
   `done` takes `hang_up`: the user is finished altogether. `Finished { hang_up }` makes the
   app stop listening and close the overlay 2.5 s later.
   A question asked while the user is still talking waits for their words; if they give
   what the model asked, it is never shown.
8. **Secrets** (`vault.rs`): card numbers, security codes, expiry dates and passwords the
   user dictates are replaced by tags (`[secret:carte-1]`) before anything else sees the
   words: the model, the history, the events, the log. The screen sent to the model has
   the same values replaced by their tags, and the digits of filled payment fields
   masked; no screenshot is taken while one is filled. The model types the tag with
   `type_text`; `perform` swaps in the real value for the keys only, after the user
   agrees once per secret and site. A tag the vault does not hold is refused. Values stay
   in memory for 30 minutes at most, and go when the user hangs up or closes the bar.
9. **`point_out`** is answered by the loop, not the actuator: the target is placed with the
   screen the model saw and sent as `AgentEvent::PointOut { mark }`.
10. `Error::Connection` (network, 429, 5xx) is retried 4 times over about 12 s, keeping the
   task's state; other errors end the task.

### Preferences (`preferences.rs`)

The planner calls `note_correction {rule, quote, replaces?}` when the user corrects it. The core
checks that `quote` is something the user said in this task, counts one correction per message,
and makes the rule a preference at the second one, or at once for a standing order ("always",
"toujours", "from now on"…). Learned rules, and those corrected once, go into the system prompt
of the next task. The first message also recalls the request made just before (5 min at most),
which the new one may be correcting. The file is read again at each task, so deletions apply.

`agent/browser.rs`: `open_app` on a browser that is neither the default one
(`Perception::default_browser`) nor named by the user or a preference is refused, and the planner
is told to use `open_url`.

### Local speech (`glide-voice/src/whisper.rs`)

whisper.cpp in-process on Metal, model `large-v3-turbo` quantised to 5 bits. Compared on 20
synthetic French commands: the macOS engine (`SpeechTranscriber`) answers in 60 ms but misses
most app names, and ignores contextual strings; Whisper gets them when the prompt lists the
open and installed apps (`glide_platform::app_names`). Only the start of the 30 s window is
encoded (`audio_window`): 0.6 s instead of 1.1 s; below 768 units it starts repeating itself.
`session.rs` starts the final transcription after 200 ms of silence and drops it if the user
goes on. Measured in real time: 0.8 to 1.1 s from the last word to the text. The model takes
about 800 MB of memory and 6 s to load, at startup.

### Safety (`safety.rs`)

`rule_check` (instant) → `SafetyGate::assess` (Jev, only for actions that can
commit something: clicks, `submit`, Return, drag). Fast path:
`assess_with_prior` reuses the `irreversible` answer that was already fetched.

### Providers (`glide-models`)

- `anthropic`: Messages API, SSE, `cache_control` on system + tools, images in base64. `effort = "low"` by default so that the first action comes quickly; thinking blocks are never replayed, because earlier screens are removed from the history.
- `openai-compatible`: Chat Completions, SSE, parallel `tool_calls` by `index`
  (emitted when the next index starts), `role: tool` results, images as data URLs.
  Covers OpenAI, OpenRouter, Groq, Together, Gemini (OpenAI endpoint), Ollama, vLLM, LM Studio.
- Tuned HTTP client: HTTP/2, `tcp_nodelay`, keep-alive, `warm_up()`.

### Jev (`glide-jev`)

`POST https://api.typesafe.ai/v1/systemone`, `Authorization: Bearer`, body
`{model, state, questions: {id: {type: noul|choice|score, instructions, criteria}}}`.
Answers keyed by question id. Kinds Jev doesn't support (e.g. `box`) are ignored.

### macOS (`glide-platform`)

- **Perception**: focused app (AX `AXFocusedApplication`, falling back to the window list, then NSWorkspace),
  tree via `AXUIElementCopyMultipleAttributeValues` (1 IPC per node), 0.25 s
  timeout per call, 150 ms budget. Browser engines build their tree on request:
  `AXManualAccessibility` for Electron, `AXEnhancedUserInterface` for Gecko and the
  Chromium browsers; the first observation waits up to 1 s for it. Anonymous groups
  are skipped so they don't use up the element budget.
  Screenshot (`CGDisplayCreateImage` → JPEG q70) in parallel with the tree.
- **Actuation**: CGEvents from a private source carrying the marker `0x474C4944`,
  Unicode typing in chunks of 20 UTF-16 units, chords via a keycode table,
  pixel scrolling, drags with intermediate events, `open -a` / `open URL`.
- **Keyboard layout** (`layout.rs`): characters are mapped to keys with `UCKeyTranslate`;
  arrows and function keys carry the flags of a real keyboard, which system shortcuts need.
- **Menus and windows**: `AXPress` on menu items and `AXRaise` on windows, found by title.
- **Takeover**: listen-only event tap that ignores our marker; fallback: the pointer
  moved more than 4 pt.

### Voice (`glide-voice`)

cpal on a dedicated thread → mono → 16 kHz through a windowed-sinc filter (a plain
interpolation folds what lies above 8 kHz back over the voice: 46 % of words wrong
instead of 36 % on noisy test recordings) → 20 ms frames → energy VAD with
hysteresis and 200 ms pre-roll (the silence that ends an utterance is 900 ms longer
when the last partial sounds cut short: a comma, "et", "de", "euh") → `Partial` every 400 ms during speech (700 ms with
an API engine), `Final` at the end. `Stabilizer` turns partials into the words two
transcriptions in a row agree on; the app starts a task once they hold two words that
are not little words ("ouvre le" is not enough) and do not just announce a request
("tu peux", "je voudrais") → filter for Whisper hallucinations ("Sous-titres réalisés par…", one word four times or more for a cough or a laugh, a
character or two of another script) and for sentences it
writes twice on short clips. Final transcripts read 20 s of Whisper's 30 s window
(partials 10 s): fewer errors than the 15 s used before, for about 40 % more time.
STT: any `/audio/transcriptions` endpoint (Groq `whisper-large-v3-turbo` by default).

### Desktop app (`apps/desktop`)

Tauri 2 (`LSUIElement`, no Dock icon) + Svelte 5. One instance at a time. The terminal gets the main events
(`RUST_LOG` to change); `~/Library/Logs/GlideAct/glideact.log` gets every detail, kept on the
Mac and started over past 20 MB: voice (start and end of speech, each partial and final with
its timing, pauses held open), stable words, each screen seen, each turn sent to the model,
its answer, tokens and stop reason, each call and its result, and how the task ended. Both
mask numbers of 8 digits or more (cards, phones), codes after "CVV", "cryptogramme" or
"code", digits typed on their own, and what the vault would hide (`redact.rs`). The
log file and its folder, and `preferences.toml`, are readable by the user only. Transparent overlay with no
decorations, always on top, shown **without taking focus**; the target app
(frontmost when the shortcut was pressed) gets focus back when a task starts only if
typing in the overlay took it: otherwise a task would go back to that app after the
previous task had moved on to another one.
It shows an orb and one pill (a word or two on what is going on, and stop), plus
a card when there is something to read or decide. The window is resized to that
content (`fit_overlay`), so the rest of the screen stays clickable, and it lets
the agent's own clicks through when they fall on it (`on_step_aside`).
Keys in the Keychain (`keyring`), loaded into the process environment at startup.
Marks from `point_out` are drawn in a second transparent window (`?view=marks`)
over the screen they are on; it ignores the mouse and hides once they have faded.

## Checklist for the first Mac run

Things that only a real Mac can validate:

- [x] AX tree on Discord, Claude, Plaud (Electron), Zen (Gecko) and Finder, macOS 27:
      about 90 ms in release on a 190-element window. To repeat without switching apps:
      `GLIDE_TEST_PIDS=<pid>,… cargo test -p glide-platform -- --ignored --nocapture live_tree`.
- [ ] AX tree on Mail, Safari, Chrome and Xcode.
- [x] Event tap: our key events are recognised as ours (20 of 20, `live_own_events`),
      and so are mouse events (`tests/live_mac.rs`).
- [x] Event tap and keyboard: created with the permissions already granted to the host app.
- [x] Menu commands by title, in French, on TextEdit (2–11 ms, debug build).
- [ ] Permissions of a rebuilt, unsigned app: macOS 27.3 is reported to change how
      Accessibility is granted to agents.
- [x] `CGDisplayCreateImage` still works on macOS 27 (deprecated: ScreenCaptureKit stays on the roadmap).
- [x] Clicks, typing, shortcuts, scrolling, window drag and Space switching on TextEdit and
      Finder (`tests/live_mac.rs`): 20–170 ms to see the effect of most actions. None of our
      mouse or key events was taken for the user's.
- [x] Long text (`typing_loses_nothing`): sent blind as key events, TextEdit lost a 20-character
      chunk about once in 25 texts of 1140 characters, longer pauses or not. Aimed at a native
      field, text over 20 characters is inserted through accessibility (`ax::insert_text`): 10 of
      10 exact, in about 60 ms. At the caret, and in web pages, each chunk waits for the last one
      to show up (`ax::Echo`): 25 of 25 complete. The result is compared with the field: a
      missing chunk is put back (`ax::put_back`), or reported to the model.
- [x] Finder: new window, go to a folder by path, close it (`tests/live_mac.rs`).
- [x] Locked screen: every action is refused, nothing reaches the login window
      (`live_locked_screen_gets_nothing`).
- [ ] 0–8 ms delays in `fast` mode: enough for Electron and web views?
- [x] Unicode typing (keycode 0) in Terminal: 5 accented lines of about 300 characters, nothing lost.
- [ ] Unicode typing in games.
- [x] System Settings: open two panes by URL (200 to 800 ms), search, quit. Its French name has
      a no-break space, now read as a plain one.
- [x] Safari on a local page (`web_page`): buttons, fields, tab, scrolling, 11 of 11 texts of
      1140 characters exact (1.1 s each). Sent blind, 4 in 10 had two neighbouring chunks
      swapped; `ax::Echo` now waits for each chunk to show up in the field.
- [x] Full task through `glide run` with a scripted local model: open TextEdit, cmd+N, type,
      check, in 2.1 s. Typing waits for a text field to have the focus
      (`wait_for_text_focus`), and commands get 500 ms to bring up a dialog.
- [x] Overlay: shows and hides with its shortcut without taking the focus. Option+space, the
      former default, belongs to another assistant on the test Mac.
- [x] Localized app names: `open -a` does not know them, Spotlight does (about 35 ms).
- [ ] Overlay: does it really not steal focus in voice mode? Does `activate_app` restore the target app?
- [ ] Microphone: permission prompt, VAD threshold `0.015` against real levels.
