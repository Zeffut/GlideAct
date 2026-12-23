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
| `Observation::to_compact_text` | compact rendering sent to the models (~60–80% smaller than the raw tree): one line per element with its centre (`@x,y`, plus the size for areas over 300x100), and no line for text that repeats the link or button around it (a third of a web page) |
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
   long to wait for a first change; 0.5 s after a click or a command, for which a button that
   merely takes the keyboard is not a change; 1 s after an app/URL launch), screenshot if `auto` judges it useful, Jev completion check
   (`completion_threshold`), then next turn.
   Inside a turn, what follows an app or URL launch waits for it to be in front, and an action
   aimed at an element of the previous screen is refused. Text typed right after a shortcut
   or menu command waits for the screen to settle.
   The model is told of clicks that landed for nothing (`Observation::without_effect`): on
   the label of a row whose state stayed the same, on the button of a dialog still open.
   What the user declined is not asked again; the task ends if the model insists.
5. Between each action: UI commands (stop, pause, redirect, speech) and takeover detection. After
   a takeover the rest of the batch is dropped, since the screen it was planned for is stale.
6. **Speech in progress** (`Agent::start_listening`, `UserCommand::Speech`): a task can start
   on the first words of a sentence. The words that follow (`done: false`) reach the planner
   on its next turn as "still talking, so far: …"; the whole utterance (`done: true`) as
   "finished". While the user talks, `done` or a plain answer does not end the task: it waits
   (`Phase::Listening`) for more words or for the end of the sentence (8 s at most). Only words
   that say something are worth a turn (`telling_words`: not "avec de la"), and one that comes
   while the planner was asked with nothing new drops that request. They end a `wait` too. Words that only extend what the planner saw never cancel its batch; words
   that contradict it ("Safari… non, Chrome") do. A new utterance during a task sends an
   empty `Speech` first, so the task does not end in the middle of it.
   **Pause** (`Agent::start_at_pause`, `Speech { pause: true }`): when the user goes quiet, the
   planner gets a quick transcript as "most likely complete" without waiting for the careful
   one. Until the careful one confirms it (`trust_confirmed`), only what moves around and light
   clicks (`safety::is_light_click`) are done, and light clicks only while the user stays
   quiet; typing, keys and committing clicks wait. If the careful one finds no words, nothing
   more is done. New words at a pause or at the end drop an answer that has not called a tool
   yet (`unless_news`), and the planner is asked again at once.
   A careful transcript that only spells a name otherwise ("Nanci", "Nancy") starts nothing
   over (`same_words`; never when a number, a negation or "sans"/"avec" differs). A planner
   told "still talking" that answers with nothing to do is asked again once the sentence is over.
   **Named on the screen** (`fastpath::named`): at each such word, the fast model is asked, next to
   the planner, which element of the screen the latest words name, "none" included. Sure enough
   and a light click (`safety::is_light_click`), it is pressed at once; the planner's request
   under way is dropped and asked again with what was done, to go on or undo it. Each thing is
   pressed once that way (`tapped`): a second one, or taking it back, is for the planner.
   In mid-sentence the planner's own actions run if they can be taken back
   (`safety::is_reversible`: light clicks, text not sent, searches, moving around); the others
   wait for the end of the sentence, and are dropped if it says something else.
   **Reflex** (`agent/reflex.rs`): "ouvre Uber Eats pour me…" opens the app or the site while
   the user goes on, before any model has read it. Only for a name that is known (installed
   apps, a list of common sites) and complete (no longer name starts like it), after words that are plainly a request, or after
   "sur" in "commande un tacos sur…"; not when
   a preference names it, nor when a window already shows it. The planner is told.
   A lone `wait` ends as soon as the screen has changed and settled.
   In a list of options with a "+" each, a click on the name presses its "+" (`adds_instead`),
   after scrolling to it if needed: all the choices of a dialog fit in one turn.
   The user's last words are repeated at the end of each turn, to check the choices against.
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
   Each earlier task keeps, besides its request and outcome, what the user said during it
   (answers, details, corrections: "During it they also said"), and a task that failed keeps
   the model's last note on where it was: the prompt says never to ask again for what was
   said, and to redo from it what a site reset (a cart emptied by signing in).
   `max_steps` is not a dead stop: on the last step allowed, the model is told to tell the
   user where it is and ask whether to go on (`check_in_if_due`), with three steps to do it;
   whatever the user says gives the task `max_steps` more.
8. **Secrets** (`vault.rs`): card numbers, security codes, expiry dates and passwords the
   user dictates are replaced by tags (`[secret:carte-1]`) before anything else sees the
   words: the model, the history, the events, the log. The screen sent to the model has
   the same values replaced by their tags, and the digits of filled payment fields
   masked; no screenshot is taken while one is filled. The model types the tag with
   `type_text`; `perform` swaps in the real value for the keys only, after the user
   agrees once per secret and site. A tag the vault does not hold is refused. Values stay
   in memory for 30 minutes at most, and go when the user hangs up or closes the bar.
9. **`point_out`** is answered by the loop, not the actuator: the target is placed with the
   screen the model saw and sent as `AgentEvent::PointOut { mark }`. Shapes: circle,
   arrow, underline, marker, box and note (a short handwritten text). As in Skydive, they
   are for showing and teaching ("où est…", "comment on fait…") and stay until cleared
   (`clear_marks`, the overlay's clear button, at most 15 min) unless `seconds` is given;
   each turn lists the marks still shown, so the model can clear them. Every click, typing,
   scroll or drag aimed at an element also sends a 1.2 s `target` mark: a frame with the
   element's first words, so the user can follow what the agent does.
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
`session.rs` transcribes after 160 ms of silence, first quickly (`Pause`), then carefully
(`Final`), and drops both if the user goes on (`Resumed`). Measured in real time on six
recordings: `Pause` 0.55 to 0.8 s after the last word, `Final` 1.4 to 1.7 s. The model takes
about 800 MB of memory and 6 s to load, at startup.

### Safety (`safety.rs`)

`rule_check` (instant) → `SafetyGate::assess` (Jev, only for actions that can
commit something: clicks, `submit`, Return, drag). Fast path:
`assess_with_prior` reuses the `irreversible` answer that was already fetched.
Checkboxes, radios and switches are not judged on their name (ticking "Pay the
rent" pays nothing), only by Jev, whose question leaves out what the user can
undo in the same place. The actuator refuses any click or scroll on a macOS
permission or password window (`app::system_prompts`): only the user answers those.

### Providers (`glide-models`)

- `anthropic`: Messages API, SSE, `cache_control` on system + tools and on the user turn before the last one (the history up to there is the same in the next request: only the latest screen is replaced), images in base64. `effort = "low"` by default so that the first action comes quickly, and on Claude Sonnet 5.5 `thinking: between_tools` (Claude Haiku 5.5: `disabled`), which turns thinking off; thinking blocks are never replayed, because earlier screens are removed from the history. The log gives each step's time to the first token, input, cached and output tokens.
- `openai-compatible`: Chat Completions, SSE, parallel `tool_calls` by `index`
  (emitted when the next index starts), `role: tool` results, images as data URLs.
  Covers OpenAI, OpenRouter, Groq, Together, Gemini (OpenAI endpoint), Ollama, vLLM, LM Studio.
- Tuned HTTP client: HTTP/2, `tcp_nodelay`, keep-alive, `warm_up()`. `Agent::warm_up` also sends the instructions and the tools
  once, when the last request is older than 4.5 minutes, so that the first turn finds them cached.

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
- **Chromium browsers**, whatever their name: known by the framework they ship
  (`app::is_chromium`). Their pages are given twice, once in the tab: the second is left
  out. A page says where it was when it was made, off by up to 50 points in a window that
  slid open: everything in it is moved to where the view around it is (`page_shift`). Their
  first answer to a hit test is a guess: it is asked again 10 ms later.
  Screenshot (`CGDisplayCreateImage` → JPEG q70) in parallel with the tree.
  `glide-platform` is optimized in debug builds too: a screenshot takes 10 ms, not 640.
- **Beyond the screen**: what a web page holds above and below the visible part goes in
  `Observation::beyond` (60 ms and 250 elements at most), listed for the planner without
  positions. The captured elements are kept (`ax::remember`), so that `Actuator::locate`
  finds the live place of a target just before acting: it scrolls with `AXScrollToVisible`
  to what is out of sight, or past the edge of a panel that scrolls on its own (a hit test
  tells), and follows what has moved since the capture. Chromium squeezes what is scrolled
  out of a panel flat against its edge: lines less than 6 points high count as out of sight.
- **Rows**: of buttons that share a name ("Increment" on every line of a menu), each says
  what it acts on (`button "Increment" for "Cordon bleu"`, `Observation::name_rows`). Pages
  put a row's text before or after its buttons, so the order of the listing misleads.
- **Dialogs of a page**: when one really covers the page (a hit test on what is beside it),
  the page behind is left out of the listing (`Observation::keep_dialog`), and `locate`
  refuses an element that a dialog has come to cover since the capture.
- **One-line fields**: text typed into one by its id replaces what it held. The field must
  have the keyboard first (`ax::confirm_focus`), or nothing is typed.
- **What pops up** (`clear_the_way`): before a click, a menu that is still closing is waited
  for, and what a browser suggests under a field is closed with Escape if it covers the
  target. Both would take the click.
- **Lists**: browsers give the choices of a list several times, some piled up on the list
  itself; only the real ones are kept (`Observation::tidy_lists`). In a batch, what follows
  a click on a list is not executed: the choices were not on the screen the model saw.
- **Late pages** (`Observation::page_is_late`): when the address has changed and the page has
  not, what was clicked is on its way. The next look waits for it, up to 4 s: a second click
  would close it.
- **Noises**: a sound during a task does not stop it. If the model ended for one, it is told
  to go on, once. Said while a confirmation waits, what is neither yes nor no is no refusal.
- **Robot checks**: "I am not a robot" boxes are always refused, only the user answers them.
- **Orders and payments** (`purchase.rs`): found by rules alone, by click, by coordinates or by
  Return, whatever the role of the button (some shops make it a checkbox). Always confirmed, even
  with confirmations off, with the site and the total, by a click in the overlay (not Enter, not
  the voice). Done alone in its turn, dropped if the site or total changed since the yes, and never
  pressed twice until the user speaks again. If the judge does not answer, risky names are confirmed.
- **Bench fence** (`bench.rs`): the scripted runs act only on their own local pages, folder and
  three system apps; they can neither agree to a purchase nor press such a button.
- **Fast clicks** end the task by themselves only if a click is what was asked ("clique sur
  Partager"). For "ajoute le burger", the fast model checks the result, and the planner goes on
  when the click only opened the item.
- **Dates** are typed from their first part on. An open menu is closed before typing elsewhere: it
  would take the click and the text.
- **Selection**: what is selected in a list is marked `*selected*`, and files are named by
  their field's value in "What changed", so that the model sees where they went.
- **Wrong ids**: a click comes with the name of its element; if that is the name of another
  one, it is refused (`tools::wrong_id`).
- **Sliders** take a number with `type_text`, set through `AXValue`.
- **Focus**: when several elements claim it, or none does (the field in which Finder renames
  a file), the app is asked for `AXFocusedUIElement`.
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
an API engine), `Pause` when they go quiet (local engine), `Final` at the end. `Stabilizer` turns partials into the words two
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
"code", digits typed on their own, email addresses, and what the vault would hide (`redact.rs`). The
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
over the screen they are on; it ignores the mouse and hides once they have faded or been
cleared. Annotations look hand-drawn, in red ink (an uneven circle whose end runs past its
start, a bowed underline, handwriting). Nothing is drawn for the agent's own clicks:
marks are only for what it wants to show.
Saying only "stop" / "arrête" stops the task at once, without the model. Saying only
"encore" / "encore un peu" / "continue" within 90 s of a request whose only action was a
scroll or a move key does it again, without the judge or the model. A request settled by
the fast path shows no text: the screen shows it.
While a question waits for its answer, talk that does not answer it (to someone else, about
something else) leaves it standing: the model calls `done` with nothing, the question is
asked again (3 times at most) instead of the task ending. Once the model found nothing to
do in what the user is saying, it is shown the rest at the end of the sentence, not at each
new word. Small options the user did not mention (sides, extras) take the usual choice.
Screenshots are taken at the screen's size in points when it fits the model (≤ 1568 px),
so a pixel is a point and no coordinate is converted. A key pasted
in the settings is saved when the field is left, and the agent is built again so that it
counts from the next task.

## Bench

`scripts/banc/banc.py` runs spoken-style requests on the real Mac and checks what was
really done: local pages report what they received, files are looked up on disk.

```bash
scripts/build-desktop.sh --features bench
scripts/banc/banc.py --list
BANC_SORTIE=/tmp/banc scripts/banc/banc.py web        # or long, mac, voix, tacos, tout, task names
BANC_MODELE=claude-haiku-5-5 scripts/banc/banc.py web # another model
BANC_APP=/tmp/glideact scripts/banc/banc.py web       # another build
```

It takes the mouse and keyboard: it waits for 45 s without activity (for `BANC_PATIENCE`
seconds at most), plays a sound at both
ends (not with `BANC_SILENCE=1`), and stops as soon as the user touches the Mac. `glideact --bench LOG` (only with the
`bench` feature) is the app without windows, driven by JSON lines; `reset` also takes a
recorded `screen` (`glide observe --json`), to compare models without touching the Mac: on it
only choices react (boxes, radio buttons, options with a "+").
`glide observe --reveal NAME [--set N]` tries scrolling to an element, or a slider.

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
      former default, belongs to another assistant on the test Mac. While a task runs the
      shortcut stops it; presses less than 500 ms apart (a key held down, or hammered) count
      once. Closing the overlay (Escape, second press) stops the task too: out of sight,
      the agent must not go on acting.
- [x] Localized app names: `open -a` does not know them, Spotlight does (about 35 ms).
- [ ] Overlay: does it really not steal focus in voice mode? Does `activate_app` restore the target app?
- [ ] Microphone: permission prompt, VAD threshold `0.015` against real levels.
