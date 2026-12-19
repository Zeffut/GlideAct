# GlideAct

**A fast, open, model-agnostic computer-use agent you drive by voice.**
Summon it with a shortcut, say what you want ("reply to Marie that it's fine
for Thursday", "open the latest invoice and download it"), and GlideAct does it
on your Mac while you watch, with its own pointer and keyboard.

The idea is the same as OpenAI's Skydive, with three differences:

| | Skydive | GlideAct |
|---|---|---|
| Models | GPT only, in OpenAI's cloud | **Any model**: Anthropic, OpenAI, Gemini, OpenRouter, Groq, Ollama/vLLM/LM Studio locally… |
| Speed | One large model per decision | **Two systems**: [Jev](https://typesafe.ai) (70–500 ms) for snap decisions, a planner only when needed |
| Access | Pro plan, Mac app only, no API | Open source, **scriptable CLI** (`glide run "…"`), configurable |

> Status: **v0.1 scaffold**. The core, the providers, Jev, voice and the CLI are
> implemented and tested (98 tests). The macOS backend compiles and passes lint
> but **has not yet run on a real Mac**. See the [roadmap](#roadmap).

## How it's fast

```
 hotkey ─► overlay + mic open, HTTP/2 connections to the models pre-opened
 voice  ─► partial transcripts every 700 ms, final at end of speech (~600 ms of silence)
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

Other optimizations:
- **Text first**: the model sees a compact accessibility listing (`[12] button "Send" @(x,y wxh)`)
  rather than a screenshot. Screenshots only when the tree is poor (games, canvas) or
  when an action had no visible effect (`screenshots = "auto"`).
- **Small history**: only the latest screen is sent; older ones are elided.
- **Prompt caching** (Anthropic) on the system prompt and tools.
- **Native input**: CGEvents with no artificial delay in `fast` mode, Unicode typing
  that works regardless of keyboard layout.
- Rust everywhere, LTO release build, a ~60 KB (gzip 23 KB) UI.

## Safety

- **Confirmation** before any irreversible action: zero-latency rules (multilingual
  "Send/Envoyer/Delete/Supprimer/Pay…" buttons, `cmd+⌫`), then Jev for everything else.
- **Takeover**: touching the mouse or keyboard pauses the agent; it resumes
  1.5 s after you stop.
- **Stop**: `Esc` twice, the ■ button, or Ctrl-C in the CLI.
- **Blocked apps** (Keychain, 1Password by default).
- API keys in the macOS Keychain, never in the config file.

## Installation (development)

Requirements: Rust ≥ 1.85, Node ≥ 20, macOS 13+ to drive the screen.

```bash
git clone https://github.com/zeffut/glideact && cd glideact
cargo run -p glide-cli -- init             # writes ~/.config/glideact/config.toml
export ANTHROPIC_API_KEY=…  TYPESAFE_API_KEY=…  GROQ_API_KEY=…
cargo run -p glide-cli -- doctor           # permissions, keys, latency
```

Desktop app:

```bash
cd apps/desktop && npm install && npm run tauri dev
```

Default shortcut: `⌥ Space`. `⌘D` toggles between voice and typing.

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

- [ ] First run on a Mac: validate the AX tree, events and takeover (see the checklist in ARCHITECTURE)
- [ ] ScreenCaptureKit instead of `CGDisplayCreateImage` (deprecated on macOS 15)
- [ ] Voice replies (TTS) for answers and confirmations
- [ ] Local STT (whisper.cpp) as a feature
- [ ] Planner speculation from partial transcripts
- [ ] Windows backend (UI Automation + SendInput), then Linux (AT-SPI)
- [ ] Automated latency benchmarks on reference scenarios
