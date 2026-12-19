<script lang="ts">
  import { onMount, tick } from "svelte";
  import { api, onAgent, onSummoned, onVoice } from "./lib/api";
  import type { AgentEvent, Phase, Route } from "./lib/types";

  type Mode = "voice" | "typing";
  type Step = { description: string; route: Route; failed?: string };

  let mode = $state<Mode>("voice");
  let input = $state("");
  let inputEl = $state<HTMLInputElement>();
  let running = $state(false);
  let phase = $state<Phase | null>(null);
  let goal = $state("");
  let transcript = $state("");
  let listening = $state(false);
  let level = $state(0);
  let steps = $state<Step[]>([]);
  let thinking = $state("");
  let confirm = $state<{ request_id: number; description: string; reason: string } | null>(null);
  let question = $state<string | null>(null);
  let paused = $state<string | null>(null);
  let result = $state<{ text: string; ok: boolean; ms?: number } | null>(null);
  let lastEsc = 0;

  const phaseLabel: Record<Phase, string> = {
    observing: "Looking",
    deciding: "Deciding",
    thinking: "Thinking",
    acting: "Acting",
  };

  function reset() {
    steps = [];
    thinking = "";
    confirm = null;
    question = null;
    paused = null;
    result = null;
    phase = null;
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
      goal = text;
      running = true;
      await api.startTask(text);
    }
  }

  function handleAgent(e: AgentEvent) {
    switch (e.type) {
      case "started":
        running = true;
        break;
      case "phase":
        phase = e.phase;
        break;
      case "thinking":
        thinking = (thinking + e.delta).slice(-240);
        break;
      case "action":
        steps = [...steps.slice(-3), { description: e.description, route: e.route }];
        break;
      case "action_failed":
        steps = [...steps.slice(-3), { description: e.description, route: "planner", failed: e.error }];
        break;
      case "confirmation_required":
        confirm = { request_id: e.request_id, description: e.description, reason: e.reason };
        break;
      case "question":
        question = e.question;
        if (mode === "typing") api.focusOverlay().then(() => inputEl?.focus());
        break;
      case "paused":
        paused = e.reason;
        break;
      case "resumed":
        paused = null;
        break;
      case "finished":
        running = false;
        phase = null;
        result = { text: e.summary, ok: true, ms: e.elapsed_ms };
        break;
      case "failed":
        running = false;
        phase = null;
        result = { text: e.error, ok: false };
        break;
      case "stopped":
        running = false;
        phase = null;
        result = { text: "Stopped", ok: false };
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
    mode = m;
    if (m === "voice") {
      await api.voiceStart();
    } else {
      await api.voiceStop();
      await api.focusOverlay();
      await tick();
      inputEl?.focus();
    }
  }

  async function onKey(e: KeyboardEvent) {
    if (confirm) {
      if (e.key === "Enter") return void answerConfirm(true);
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
            // The backend already started the task / redirected it; mirror it.
            if (!running) {
              reset();
              goal = e.text;
            }
            break;
          case "stopped":
            listening = false;
            level = 0;
            break;
          case "error":
            listening = false;
            result = { text: e.message, ok: false };
            break;
        }
      }),
      onSummoned(() => {
        if (!running) {
          result = null;
          transcript = "";
        }
        if (mode === "typing") inputEl?.focus();
      }),
    ];
    return () => subs.forEach((p) => p.then((u) => u()));
  });
</script>

<svelte:window onkeydown={onKey} />

<main data-tauri-drag-region>
  <div class="bar" data-tauri-drag-region>
    <button
      class={["mic", { on: mode === "voice", hot: listening }]}
      style:--level={Math.min(1, level * 12)}
      title="Voice / typing (⌘D)"
      onclick={() => setMode(mode === "voice" ? "typing" : "voice")}
    >
      {mode === "voice" ? "●" : "⌨"}
    </button>

    {#if mode === "typing" || question}
      <input
        bind:this={inputEl}
        bind:value={input}
        placeholder={question ?? (running ? "Change of plan…" : "What should I do?")}
        onkeydown={(e) => e.key === "Enter" && submit(input)}
      />
    {:else}
      <div class="line" data-tauri-drag-region>
        {#if transcript}
          <span class="transcript">{transcript}</span>
        {:else if running}
          <span class="muted">{goal}</span>
        {:else}
          <span class="muted">Listening… (⌘D to type)</span>
        {/if}
      </div>
    {/if}

    {#if running}
      <span class="phase">{phase ? phaseLabel[phase] : ""}</span>
      <button class="stop" title="Stop (Esc Esc)" onclick={() => api.stop()}>■</button>
    {:else}
      <button class="gear" title="Settings" onclick={() => api.openSettings()}>⚙</button>
    {/if}
  </div>

  {#if confirm}
    <div class="panel warn">
      <div><strong>{confirm.description}</strong></div>
      <div class="muted">{confirm.reason}</div>
      <div class="row">
        <button class="primary" onclick={() => answerConfirm(true)}>Allow ⏎</button>
        <button onclick={() => answerConfirm(false)}>Deny esc</button>
      </div>
    </div>
  {:else if paused}
    <div class="panel"><span class="muted">⏸ {paused}</span></div>
  {/if}

  {#if steps.length || thinking}
    <ul class="steps">
      {#each steps as s}
        <li class={{ failed: !!s.failed }}>
          <span class={["badge", { fast: s.route === "fast_path" }]}>{s.route === "fast_path" ? "⚡" : "◆"}</span>
          {s.description}
          {#if s.failed}<span class="muted"> — {s.failed}</span>{/if}
        </li>
      {/each}
      {#if thinking && running}
        <li class="muted thinking">{thinking}</li>
      {/if}
    </ul>
  {/if}

  {#if result}
    <div class={["panel", { error: !result.ok }]}>
      {result.text}
      {#if result.ms !== undefined}<span class="muted"> · {(result.ms / 1000).toFixed(1)} s</span>{/if}
    </div>
  {/if}
</main>

<style>
  main {
    padding: 8px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .bar,
  .panel,
  .steps {
    background: var(--bg);
    backdrop-filter: blur(24px) saturate(1.4);
    -webkit-backdrop-filter: blur(24px) saturate(1.4);
    border: 1px solid var(--line);
    border-radius: 16px;
    box-shadow: 0 10px 30px rgba(0, 0, 0, 0.35);
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px;
    height: 36px;
  }
  .bar input {
    flex: 1;
    border: none;
    background: transparent;
    font-size: 15px;
  }
  .line {
    flex: 1;
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
    font-size: 15px;
  }
  .mic {
    width: 32px;
    height: 32px;
    border-radius: 50%;
    padding: 0;
    color: var(--muted);
  }
  .mic.on {
    color: var(--accent);
    box-shadow: 0 0 0 calc(var(--level) * 6px) rgba(110, 231, 183, 0.25);
    transition: box-shadow 60ms linear;
  }
  .mic.hot {
    color: #fff;
    background: rgba(110, 231, 183, 0.35);
  }
  .phase {
    color: var(--muted);
    font-size: 12px;
    min-width: 60px;
    text-align: right;
  }
  .stop {
    color: var(--warn);
  }
  .panel {
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .panel.warn {
    border-color: rgba(248, 113, 113, 0.5);
  }
  .panel.error {
    color: var(--warn);
  }
  .row {
    display: flex;
    gap: 8px;
  }
  .steps {
    list-style: none;
    margin: 0;
    padding: 8px 12px;
    font-size: 13px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .steps li {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }
  .steps li.failed {
    color: var(--warn);
  }
  .badge {
    display: inline-block;
    width: 16px;
    color: var(--accent);
  }
  .badge.fast {
    color: var(--fast);
  }
  .thinking {
    font-style: italic;
  }
  .muted {
    color: var(--muted);
  }
  .transcript {
    color: var(--fg);
  }
</style>
