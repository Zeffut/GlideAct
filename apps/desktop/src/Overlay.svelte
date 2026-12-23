<script lang="ts">
  import { onMount, tick } from "svelte";
  import { api, onAgent, onSummoned, onVoice } from "./lib/api";
  import { say } from "./lib/say";
  import type { AgentEvent, MissingKeys } from "./lib/types";
  import Orb from "./Orb.svelte";

  type Mode = "voice" | "typing";
  type Result = { text: string; ok: boolean; settings?: boolean };

  let mode = $state<Mode>("voice");
  let input = $state("");
  let inputEl = $state<HTMLInputElement>();
  let running = $state(false);
  let transcript = $state("");
  let listening = $state(false);
  let level = $state(0);
  /** What the agent is doing, in a few words. */
  let doing = $state("");
  let confirm = $state<{ request_id: number; description: string; reason: string; purchase: boolean } | null>(null);
  let question = $state<string | null>(null);
  let paused = $state<string | null>(null);
  let learned = $state<string | null>(null);
  /** Annotations meant to stay are on the screen: offer to clear them. */
  let drawn = $state(false);
  let result = $state<Result | null>(null);
  let missing = $state<MissingKeys>({ planner: null, voice: null });
  let lastEsc = 0;
  let main = $state<HTMLElement>();

  const typing = $derived(mode === "typing" || !!question);
  const asksKey = $derived(!!missing.planner && !running);
  const mood = $derived(
    paused || confirm ? "paused" : running ? "working" : result && !result.ok ? "trouble" : listening ? "hearing" : "idle",
  );
  const status = $derived(
    confirm
      ? "Waiting for you"
      : paused
        ? "Paused"
        : listening && transcript
          ? transcript
          : running
            ? doing || "Working"
            : transcript && !result
              ? transcript
              : "Listening",
  );

  /** Raw provider errors say little to a user: name the fix. */
  function failure(error: unknown): Result {
    const text = String(error);
    if (/credit balance is too low/i.test(text)) {
      return { ok: false, text: "No API credits left for this key. Max, Ultra and Team plans include some: claude.ai, Settings, Billing." };
    }
    if (/\b40[13]\b|invalid.{0,3}api.{0,3}key/i.test(text)) {
      return { ok: false, text: "This API key was refused.", settings: true };
    }
    return { ok: false, text };
  }

  /** Long enough to read it at a glance; failures stay a bit longer. */
  function readingMs(r: Result): number {
    const ms = 2200 + 55 * r.text.length;
    return Math.min(r.ok ? 7000 : 12000, Math.max(r.ok ? 2500 : 6000, ms));
  }

  // What the agent says goes away by itself: the overlay is a glance, not a page.
  $effect(() => {
    const r = result;
    if (!r?.text || r.settings) return;
    const t = setTimeout(() => {
      if (result === r) result = null;
    }, readingMs(r));
    return () => clearTimeout(t);
  });

  function reset() {
    doing = "";
    confirm = null;
    question = null;
    paused = null;
    learned = null;
    result = null;
  }

  async function submit(text: string) {
    text = text.trim();
    if (!text) return;
    input = "";
    if (question) {
      question = null;
      await api.send({ type: "answer", text });
    } else if (running) {
      await api.send({ type: "redirect", text });
    } else {
      reset();
      running = true;
      try {
        await api.startTask(text);
      } catch (e) {
        running = false;
        input = text;
        missing = await api.missingKeys();
        if (!missing.planner) result = failure(e);
      }
    }
  }

  function handleAgent(e: AgentEvent) {
    switch (e.type) {
      case "started":
        running = true;
        break;
      case "action":
        doing = say(e.description) ?? doing;
        // It goes on: the question was answered.
        question = null;
        // While the user is still talking, their words stay on screen.
        if (!listening) transcript = "";
        break;
      case "confirmation_required":
        confirm = { request_id: e.request_id, description: e.description, reason: e.reason, purchase: e.purchase };
        break;
      case "question":
        question = e.question;
        if (mode === "typing") api.focusOverlay().then(() => inputEl?.focus());
        break;
      case "point_out":
        if (e.mark.seconds <= 0) drawn = true;
        break;
      case "clear_marks":
        drawn = false;
        break;
      case "preference_learned":
        learned = e.rule;
        break;
      case "paused":
        paused = e.reason;
        break;
      case "resumed":
        paused = null;
        break;
      case "finished":
        running = false;
        result = { text: e.summary, ok: true };
        break;
      case "failed":
        running = false;
        result = failure(e.error);
        break;
      case "stopped":
        running = false;
        reset();
        transcript = "";
        break;
    }
  }

  async function answerConfirm(approved: boolean) {
    if (!confirm) return;
    const id = confirm.request_id;
    confirm = null;
    await api.send({ type: "confirm", request_id: id, approved });
  }

  async function setMode(m: Mode) {
    if (m === "voice") {
      try {
        await api.voiceStart();
        mode = m;
      } catch (e) {
        result = failure(e);
      }
    } else {
      mode = m;
      await api.voiceStop();
      await api.focusOverlay();
      await tick();
      inputEl?.focus();
    }
  }

  async function onKey(e: KeyboardEvent) {
    if (confirm) {
      // Money leaves only on a click, never on a key meant for something else.
      if (e.key === "Enter") {
        if (confirm.purchase) return e.preventDefault();
        return void answerConfirm(true);
      }
      if (e.key === "Escape") return void answerConfirm(false);
    }
    if (e.key === "d" && e.metaKey) {
      e.preventDefault();
      return void setMode(mode === "voice" ? "typing" : "voice");
    }
    if (e.key === "Escape") {
      const now = Date.now();
      if (running && now - lastEsc < 1000) await api.stop();
      else if (!running) await api.hideOverlay();
      lastEsc = now;
    }
  }

  onMount(() => {
    const subs = [
      onAgent(handleAgent),
      onVoice((e) => {
        switch (e.type) {
          case "level":
            level = e.value;
            break;
          case "speech_started":
            listening = true;
            transcript = "";
            break;
          case "partial":
            transcript = e.text;
            break;
          case "final":
            listening = false;
            transcript = e.text;
            // Said aloud, the answer replaces the question.
            if (question && e.text.trim()) question = null;
            // The backend already started the task / redirected it; mirror it.
            if (!running) {
              reset();
            }
            break;
          case "stopped":
            listening = false;
            level = 0;
            break;
          case "error":
            listening = false;
            result = failure(e.message);
            break;
        }
      }),
      onSummoned(async (m) => {
        missing = m;
        if (!running) {
          result = null;
          transcript = "";
        }
        // Nobody is listening without the keys: type instead.
        const silent = m.planner || m.voice || !(await api.getConfig()).voice.enabled;
        if (mode === "typing" || silent) await setMode("typing");
        main?.animate(
          [{ opacity: 0, transform: "translateY(-8px) scale(0.96)" }, { opacity: 1, transform: "none" }],
          { duration: 180, easing: "ease-out" },
        );
      }),
    ];
    // The window is exactly as big as what it shows: the rest of the screen stays clickable.
    const fit = new ResizeObserver(() => main && api.fitOverlay(main.offsetWidth, main.offsetHeight));
    if (main) fit.observe(main);
    return () => {
      fit.disconnect();
      subs.forEach((p) => p.then((u) => u()));
    };
  });
</script>

<svelte:window onkeydown={onKey} />

<main bind:this={main}>
  <button
    class="face"
    title={typing ? "Speak (⌘D)" : "Type (⌘D)"}
    aria-label={typing ? "Speak" : "Type"}
    onclick={() => setMode(mode === "voice" ? "typing" : "voice")}
  >
    <Orb {mood} {level} />
  </button>

  <div class={["pill", { typing }]} data-tauri-drag-region>
    {#if typing}
      <input
        bind:this={inputEl}
        bind:value={input}
        aria-label="Your request"
        placeholder={question ? "Your answer" : running ? (doing || "Working") : "Ask anything"}
        onkeydown={(e) => e.key === "Enter" && submit(input)}
      />
      {#if !running}
        <button class="icon" title="Settings" aria-label="Settings" onclick={() => api.openSettings()}>
          <svg viewBox="0 0 16 16"><path d="M2 5h6M12 5h2M2 11h2M8 11h6" /><circle cx="10" cy="5" r="1.8" /><circle cx="6" cy="11" r="1.8" /></svg>
        </button>
      {/if}
    {:else}
      <span class="status" title={paused} data-tauri-drag-region>{status}</span>
    {/if}
    {#if drawn}
      <button
        class="icon"
        title="Clear the drawings"
        aria-label="Clear the drawings"
        onclick={() => {
          drawn = false;
          api.clearMarks();
        }}
      >
        <svg viewBox="0 0 16 16"><path d="M3 11.5 8.5 6l3 3L6 14.5H3.5z M8.5 6 11 3.5l3 3L11.5 9 M7 14.5h6.5" /></svg>
      </button>
    {/if}
    <button
      class="stop"
      title={running ? "Stop (Esc Esc)" : "Close (Esc)"}
      aria-label={running ? "Stop" : "Close"}
      onclick={() => (running ? api.stop() : api.hideOverlay())}
    ></button>
  </div>

  {#if confirm}
    <div class="card" role="alertdialog" aria-label="Confirmation">
      <p>{confirm.description[0]?.toUpperCase() + confirm.description.slice(1)}</p>
      <p class="muted">{confirm.reason}</p>
      <div class="row">
        <button onclick={() => answerConfirm(false)}>Don’t</button>
        <button class="primary" onclick={() => answerConfirm(true)}>{confirm.purchase ? "Place the order" : "Allow"}</button>
      </div>
    </div>
  {:else if question}
    <div class="card"><p>{question}</p></div>
  {:else if asksKey}
    <div class="card">
      <p>Add your API key to get started.</p>
      <div class="row"><button class="primary" onclick={() => api.openSettings()}>Add the key</button></div>
    </div>
  {:else if result?.text}
    <div class="card" role="status">
      <p>{result.text}</p>
      {#if result.settings}
        <div class="row"><button class="primary" onclick={() => api.openSettings()}>Settings</button></div>
      {/if}
    </div>
  {/if}

  {#if learned}
    <div class="card">
      <p><span class="muted">I’ll remember:</span> {learned}</p>
      <div class="row">
        <button onclick={async () => { if (learned) await api.forgetPreference(learned); learned = null; }}>Forget</button>
        <button onclick={() => (learned = null)}>OK</button>
      </div>
    </div>
  {/if}
</main>

<style>
  main {
    width: max-content;
    max-width: 380px;
    margin: 0 auto;
    padding: 8px 18px 20px;
    display: flex;
    flex-direction: column;
    align-items: center;
  }
  .face {
    padding: 0;
    background: none;
    border-radius: 50%;
  }
  .pill,
  .card {
    background: var(--surface);
    box-shadow: 0 0 0 0.5px var(--line), 0 4px 14px rgba(0, 0, 0, 0.16);
  }
  /* Tucked under the orb. */
  .pill {
    margin-top: -5px;
    display: flex;
    align-items: center;
    gap: 8px;
    height: 26px;
    padding: 0 5px 0 12px;
    border-radius: 13px;
    max-width: 340px;
    box-sizing: border-box;
  }
  .pill.typing {
    width: 340px;
    height: 34px;
    padding: 0 8px 0 15px;
    border-radius: 17px;
  }
  .status {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
    font-size: 12px;
    font-weight: 500;
  }
  input {
    flex: 1;
    min-width: 0;
    border: none;
    outline: none;
    background: transparent;
    padding: 0;
    font-size: 14px;
  }
  input::placeholder {
    color: var(--muted);
  }
  .stop {
    flex: none;
    width: 17px;
    height: 17px;
    padding: 0;
    display: grid;
    place-items: center;
    background: var(--fg);
  }
  .stop:hover {
    background: var(--fg);
    opacity: 0.75;
  }
  .stop::after {
    content: "";
    width: 6px;
    height: 6px;
    border-radius: 1.5px;
    background: var(--on-fg);
  }
  .icon {
    flex: none;
    width: 20px;
    height: 20px;
    padding: 0;
    background: none;
    color: var(--muted);
  }
  .icon svg {
    display: block;
    width: 16px;
    margin: auto;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.4;
    stroke-linecap: round;
  }
  .card {
    margin-top: 10px;
    padding: 12px 16px;
    border-radius: 18px;
    font-size: 14px;
    line-height: 1.4;
    animation: appear 160ms ease-out;
  }
  p {
    margin: 0;
    overflow-wrap: anywhere;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 8;
    line-clamp: 8;
    overflow: hidden;
    user-select: text;
    -webkit-user-select: text;
  }
  .muted {
    color: var(--muted);
  }
  p.muted {
    font-size: 12px;
    margin-top: 2px;
  }
  .row {
    display: flex;
    justify-content: flex-end;
    gap: 6px;
    margin-top: 10px;
  }
  @keyframes appear {
    from {
      opacity: 0;
      transform: translateY(-4px);
    }
  }
</style>
