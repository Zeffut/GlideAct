<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "./lib/api";
  import type { Config, Permissions } from "./lib/types";

  let cfg = $state<Config | null>(null);
  let perms = $state<Permissions | null>(null);
  let keys = $state<Record<string, string>>({});
  let keySet = $state<Record<string, boolean>>({});
  let saved = $state("");

  const presets: Record<string, Partial<Config["planner"]>> = {
    "Anthropic": { provider: "anthropic", model: "claude-sonnet-5-5", base_url: null, api_key_env: "ANTHROPIC_API_KEY" },
    "OpenAI": { provider: "openai-compatible", model: "gpt-5.2", base_url: null, api_key_env: "OPENAI_API_KEY" },
    "OpenRouter": { provider: "openai-compatible", model: "anthropic/claude-sonnet-5-5", base_url: "https://openrouter.ai/api/v1", api_key_env: "OPENROUTER_API_KEY" },
    "Groq": { provider: "openai-compatible", model: "openai/gpt-oss-120b", base_url: "https://api.groq.com/openai/v1", api_key_env: "GROQ_API_KEY" },
    "Gemini": { provider: "openai-compatible", model: "gemini-3-flash", base_url: "https://generativelanguage.googleapis.com/v1beta/openai", api_key_env: "GEMINI_API_KEY" },
    "Ollama (local)": { provider: "openai-compatible", model: "qwen3-vl", base_url: "http://localhost:11434/v1", api_key_env: null },
  };

  function keyNames(c: Config): string[] {
    return [...new Set([c.planner.api_key_env, c.fast.api_key_env, c.voice.stt.api_key_env].filter((k): k is string => !!k))];
  }

  async function refreshKeys() {
    if (!cfg) return;
    for (const k of keyNames(cfg)) keySet[k] = await api.hasSecret(k);
  }

  onMount(async () => {
    cfg = await api.getConfig();
    perms = await api.permissions();
    await refreshKeys();
  });

  function applyPreset(name: string) {
    if (!cfg) return;
    cfg.planner = { ...cfg.planner, ...presets[name] };
    refreshKeys();
  }

  async function save() {
    if (!cfg) return;
    for (const [name, value] of Object.entries(keys)) {
      if (value.trim()) await api.setSecret(name, value.trim());
    }
    keys = {};
    await api.saveConfig($state.snapshot(cfg));
    await refreshKeys();
    saved = "Saved";
    setTimeout(() => (saved = ""), 1500);
  }
</script>

<div class="page">
  <h1>GlideAct</h1>
  {#if cfg}
    <section>
      <h2>Permissions</h2>
      {#if perms}
        <div class="perms">
          <span class={{ ok: perms.accessibility }}>Accessibility</span>
          <span class={{ ok: perms.screen_recording }}>Screen recording</span>
          <span class={{ ok: perms.microphone }}>Microphone</span>
          <button onclick={async () => { await api.requestPermissions(); perms = await api.permissions(); }}>Grant…</button>
        </div>
      {/if}
    </section>

    <section>
      <h2>Planner model</h2>
      <div class="presets">
        {#each Object.keys(presets) as p}
          <button onclick={() => applyPreset(p)}>{p}</button>
        {/each}
      </div>
      <label>Protocol
        <select bind:value={cfg.planner.provider}>
          <option value="anthropic">Anthropic</option>
          <option value="openai-compatible">OpenAI-compatible</option>
        </select>
      </label>
      <label>Model <input bind:value={cfg.planner.model} /></label>
      <label>Base URL <input bind:value={cfg.planner.base_url} placeholder="default" /></label>
      <label>Key name <input bind:value={cfg.planner.api_key_env} placeholder="none (local server)" /></label>
    </section>

    <section>
      <h2>Fast decisions (Jev)</h2>
      <label class="check"><input type="checkbox" bind:checked={cfg.fast.enabled} /> Use Jev for the fast path, safety checks and early stopping</label>
      <label>Fast path confidence <input type="number" step="0.05" min="0.5" max="1" bind:value={cfg.fast.fast_path_min_confidence} /></label>
      <label>Timeout (ms) <input type="number" bind:value={cfg.fast.timeout_ms} /></label>
    </section>

    <section>
      <h2>Voice</h2>
      <label class="check"><input type="checkbox" bind:checked={cfg.voice.enabled} /> Listen when summoned</label>
      <label class="check"><input type="checkbox" bind:checked={cfg.ui.push_to_talk} /> Push-to-talk (hold the shortcut)</label>
      <label>Speech-to-text URL <input bind:value={cfg.voice.stt.base_url} /></label>
      <label>STT model <input bind:value={cfg.voice.stt.model} /></label>
      <label>Language <input bind:value={cfg.voice.stt.language} placeholder="auto" /></label>
    </section>

    <section>
      <h2>API keys <small>(stored in the macOS Keychain)</small></h2>
      {#each keyNames(cfg) as k}
        <label>{k} {#if keySet[k]}<span class="ok">✓</span>{/if}
          <input type="password" placeholder={keySet[k] ? "•••••• (set)" : "paste key"} bind:value={keys[k]} />
        </label>
      {/each}
    </section>

    <section>
      <h2>Behaviour</h2>
      <label>Shortcut <input bind:value={cfg.ui.hotkey} /></label>
      <label>Action speed
        <select bind:value={cfg.agent.action_speed}>
          <option value="fast">Fast</option>
          <option value="balanced">Balanced</option>
          <option value="deliberate">Deliberate</option>
        </select>
      </label>
      <label>Screenshots
        <select bind:value={cfg.agent.screenshots}>
          <option value="auto">Auto (only when needed)</option>
          <option value="always">Always</option>
          <option value="never">Never</option>
        </select>
      </label>
      <label class="check"><input type="checkbox" bind:checked={cfg.safety.confirm_irreversible} /> Ask before sending, deleting or paying</label>
      <label>Custom instructions
        <textarea rows="3" bind:value={cfg.agent.custom_instructions} placeholder="Use Apple Mail for email."></textarea>
      </label>
    </section>

    <footer>
      <span class="ok">{saved}</span>
      <button class="primary" onclick={save}>Save</button>
    </footer>
  {/if}
</div>

<style>
  :global(body) {
    background: #141418;
    overflow: auto;
    user-select: text;
  }
  .page {
    padding: 20px 24px 64px;
    max-width: 640px;
  }
  h1 {
    font-size: 20px;
    margin: 0 0 12px;
  }
  h2 {
    font-size: 13px;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--muted);
    margin: 0 0 8px;
  }
  section {
    border-top: 1px solid var(--line);
    padding: 14px 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  label {
    display: grid;
    grid-template-columns: 170px 1fr;
    align-items: center;
    gap: 10px;
  }
  label.check {
    display: flex;
  }
  .presets,
  .perms {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    align-items: center;
  }
  .perms span {
    color: var(--warn);
  }
  .perms span.ok,
  .ok {
    color: var(--accent);
  }
  footer {
    position: fixed;
    bottom: 0;
    left: 0;
    right: 0;
    padding: 10px 24px;
    background: #141418;
    border-top: 1px solid var(--line);
    display: flex;
    justify-content: flex-end;
    gap: 12px;
    align-items: center;
  }
</style>
