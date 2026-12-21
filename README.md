# GlideAct

**A fast, open, model-agnostic computer-use agent you drive by voice.**
Summon it with a shortcut, say what you want ("reply to Marie that it's fine
for Thursday", "open the latest invoice and download it"), and GlideAct does it
on your Mac while you watch, with its own pointer and keyboard.

The idea is the same as OpenAI's Skydive, with three differences:

| | Skydive | GlideAct |
|---|---|---|
| Models | GPT only (GPT-6.1 Terra), in OpenAI's cloud | **Any model**: Anthropic, OpenAI, Gemini, OpenRouter, Groq, Ollama/vLLM/LM Studio locally… |
| Seeing the screen | Live video of the desktop | Accessibility text first, pixels only when needed |
| Speed | One realtime model for everything | **Two systems**: [Jev](https://typesafe.ai) (70–500 ms) for snap decisions, a planner only when needed |
| Access | Paid plans, inside the ChatGPT desktop app (macOS, Windows), weekly hours | Open source, **scriptable CLI** (`glide run "…"`), configurable |

> Status: **v0.1 scaffold**. The core, the providers, Jev, voice and the CLI are
> implemented and tested (137 tests). On a real Mac (macOS 27), it reads the screen, runs menu
> commands and drives the mouse and keyboard in TextEdit, Finder, Terminal, System Settings and
> Safari, and completes a short task end to end with a scripted model. **Voice and a task with a
> real model have not been tried yet**. See the [roadmap](#roadmap).

## How it's fast

```
 hotkey ─► overlay + mic open, HTTP/2 connections to the models pre-opened
 voice  ─► partial transcripts every 400 ms (700 ms through an API), final at end of speech
            │   (~600 ms of silence). As soon as two partials agree on a few words
            │   ("ouvre Safari"), the task starts on them while the user goes on talking.
            │
 observe ─► accessibility tree of the frontmost app (text, ~10–50 ms, no pixels)
            │
 System 1 ─► ONE Jev call answers 3 questions at once:
            │   • route: is this a one-step command (click X, scroll, back, close tab…)?
            │   • element: which of the 255 visible elements?
            │   • irreversible: does it send / delete / pay?
            ├─ confident ─► action executed, done. No generative model called.
            ▼
 System 2 ─► streaming planner (any model). Each tool call is executed the moment
            │ its arguments are complete, while the model writes the next one.
            │ Several actions per turn (click field → type → enter).
            ▼
 observe ─► Jev "is the goal reached?" ─► yes: stop (saves a planner turn)
```

The planner starts thinking while Jev answers, and is cancelled if it is not needed
(`fast.speculate`, on by default: faster, at the cost of some unused tokens).

**Working while you talk**: the planner gets the first words of the request, does what is
already clear (open the app or site), then gets the following words as they come, and does
not finish before you do. Nothing that sends, deletes or types dictated text happens before
the end of the sentence, and the last words win ("Safari… non, Chrome"). In a test with a
4.3 s sentence spoken to the microphone, Calculator was opened 2.7 s before its end.

**Showing, not only doing**: `point_out` draws over the screen, in a window that lets every
click through: a circle around something, an arrow to it, a marker or a box, with a label.
For "where is…?" or when you cannot find something.

Other optimizations:
- **Text first**: the model sees a compact accessibility listing (`[12] button "Send" @(x,y wxh)`)
  rather than a screenshot. Screenshots only at the start of a task, on arriving in another
  app, when the tree is poor (games, canvas), when an action had no visible effect, or when
  the model asks to look (`screenshots = "auto"`).
- **The whole picture**: each turn also tells the page address, keyboard focus, selected text,
  the windows of every app, and what the last actions changed. The last six tasks are
  remembered for 30 minutes.
- **Small history**: only the latest screen is sent; of older ones, only where they were and
  what changed is kept.
- **Prompt caching** (Anthropic) on the system prompt and tools.
- **Native input**: CGEvents with no artificial delay in `fast` mode, Unicode typing
  that works regardless of keyboard layout.
- Rust everywhere, LTO release build, a ~60 KB (gzip 23 KB) UI.

## The whole Mac, keyboard first

- **Menus without the mouse**: `select_menu ["File", "Export…"]` runs any command of the
  app's menu bar in a few ms, without opening the menu, in the app's own language.
- **Beyond the front window**: the agent also sees the app's other windows and the open
  apps, and goes to the copy that is already running instead of launching another.
- **Your browser**: web tasks open in your default browser. Another one is only used if you
  name it, and this is enforced in code, not just asked of the model.
- **Learns from corrections**: correct it twice on the same thing (or say "always…") and it
  becomes a preference, kept in `~/.config/glideact/preferences.toml`. See them and delete them
  in the settings or with `glide preferences`. Only your own words can create one, never what is
  on the screen; passwords, card numbers and keys are refused; confirmations still apply.
- **Voice stays on your Mac**: speech is recognised by Whisper on the GPU, without a key or a
  connection. It knows the names of your apps, and starts on the first short pause: the text is
  there about 1 s after your last word (M4). An online service remains possible.
- **Your keyboard layout**: shortcuts follow it (on AZERTY, `cmd+a` is not `cmd+q`).
- **Names as you say them**: "open Calendrier" finds Calendar.app.
- **No fixed delays**: after each action it goes on as soon as the screen is still, and
  waits longer only for apps that are slow.

## Safety

- **Confirmation** before any irreversible action: zero-latency rules (multilingual
  "Send/Envoyer/Delete/Supprimer/Pay…" buttons, `cmd+⌫`), then Jev for everything else.
  Return in a chat or comment field counts as sending.
- **Takeover**: touching the mouse or keyboard pauses the agent, even while it types. It
  resumes 1.5 s after you stop, drops what it had planned and looks at the screen again.
- **Stop**: `Esc` twice, the ■ button, or Ctrl-C in the CLI. Nothing is typed afterwards.
- **Lost connection**: the task waits and resumes without repeating what was done.
- **Blocked apps** (Keychain, 1Password by default).
- API keys in the macOS Keychain, never in the config file.

## Installation (development)

Requirements: Rust ≥ 1.88, CMake, Node ≥ 20, macOS 13+ to drive the screen.

```bash
git clone https://github.com/zeffut/glideact && cd glideact
cargo run -p glide-cli -- init             # writes ~/.config/glideact/config.toml
export ANTHROPIC_API_KEY=…  TYPESAFE_API_KEY=…  GROQ_API_KEY=…
cargo run -p glide-cli -- doctor           # permissions, keys, latency
```

Speech model (574 MB), once:

```bash
curl -L --create-dirs -o ~/Library/Application\ Support/GlideAct/models/ggml-large-v3-turbo-q5_0.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin
```

Desktop app:

```bash
cd apps/desktop && npm install && cd ../..
scripts/build-desktop.sh && target/debug/glideact
```

The script signs the app with your development certificate (Xcode makes one for any Apple
account), so macOS recognises it from one build to the next and does not ask again for the
Keychain once you clicked "Always Allow". `npm run tauri dev` works too, but asks each time.

Default shortcut: `⌥ ⇧ Space`. `⌘D` toggles between voice and typing.

## CLI

```bash
glide run "open Safari and go to github.com"
glide run --dry-run --observation fixtures/mail.json "fill the subject and send"
glide observe                 # what the agent sees, and how long it takes
glide decide "click Send"     # the Jev decision, without acting
glide bench                   # observation / Jev / planner time-to-first-token latency
glide --model gpt-5.2 run "…" # change model for one run
```

## Configuration

See [`config.example.toml`](config.example.toml). Examples of `[planner]`:

```toml
# Local, free, private
provider = "openai-compatible"
base_url = "http://localhost:11434/v1"
model = "qwen3-vl"
vision = true

# OpenRouter (any model)
provider = "openai-compatible"
base_url = "https://openrouter.ai/api/v1"
model = "anthropic/claude-sonnet-5-5"
api_key_env = "OPENROUTER_API_KEY"
```

With Claude, `effort = "low"` (the default) keeps thinking short so that actions start quickly. Claude Max, Ultra and Team plans include [monthly API credits](https://support.claude.com/en/articles/17154008-monthly-api-credits-for-max-ultra-and-team-plans): link a Console organization in claude.ai → Settings → Billing, then create an API key in that organization.

Without `TYPESAFE_API_KEY`, GlideAct works without a fast path (planner only).

## Repository layout

```
crates/
  glide-core      types (observation, actions), traits, agent loop, fast path, safety
  glide-models    Anthropic + OpenAI-compatible providers (SSE streaming, tool calls)
  glide-jev       TypeSafe Jev client (noul / choice / score)
  glide-platform  macOS: accessibility tree, screenshots, CGEvents, takeover; mock
  glide-voice     microphone (cpal), VAD, Whisper-compatible STT with partials
  glide-cli       `glide` command
apps/desktop      Tauri 2 app: Svelte 5 overlay, global shortcut, settings, tray
fixtures/         recorded screens for tests and --dry-run
docs/             architecture
```

Details: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Roadmap

- [ ] First run on a Mac: AX tree, screenshots, menus, clicks, typing, shortcuts, a web page and the overlay done; Electron apps, voice and a real model remain (see the checklist in ARCHITECTURE)
- [ ] ScreenCaptureKit instead of `CGDisplayCreateImage` (deprecated on macOS 15)
- [ ] Voice replies (TTS) for answers and confirmations
- [ ] Local STT (whisper.cpp) as a feature
- [x] Start the planner while Jev decides
- [x] Start the planner from partial transcripts
- [ ] Scripted suite for whole-Mac navigation (menus, Finder, Spaces, System Settings), with timings
- [ ] Windows backend (UI Automation + SendInput), then Linux (AT-SPI)
- [ ] Automated latency benchmarks on reference scenarios
