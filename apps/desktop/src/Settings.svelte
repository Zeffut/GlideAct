<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "./lib/api";
  import type { Config, Permissions, Preference } from "./lib/types";

  let cfg = $state<Config | null>(null);
  let perms = $state<Permissions | null>(null);
  let keys = $state<Record<string, string>>({});
  let keySet = $state<Record<string, boolean>>({});
  /** The configuration as saved, to know whether there is something to save. */
  let original = $state("");
  const dirty = $derived(!!cfg && (JSON.stringify(cfg) !== original || Object.values(keys).some((v) => v?.trim())));
  let saveError = $state("");
  let prefs = $state<Preference[]>([]);
  let prefsError = $state("");

  async function refreshPrefs() {
    try {
      prefs = await api.preferences();
      prefsError = "";
    } catch (e) {
      prefsError = String(e);
    }
  }

  async function forget(rule: string) {
    await api.forgetPreference(rule);
    await refreshPrefs();
  }

  const presets: Record<string, Partial<Config["planner"]>> = {
    "Anthropic": { provider: "anthropic", model: "claude-sonnet-5-5", base_url: null, api_key_env: "ANTHROPIC_API_KEY" },
    "OpenAI": { provider: "openai-compatible", model: "gpt-5.2", base_url: null, api_key_env: "OPENAI_API_KEY" },
    "OpenRouter": { provider: "openai-compatible", model: "anthropic/claude-sonnet-5-5", base_url: "https://openrouter.ai/api/v1", api_key_env: "OPENROUTER_API_KEY" },
    "Groq": { provider: "openai-compatible", model: "openai/gpt-oss-120b", base_url: "https://api.groq.com/openai/v1", api_key_env: "GROQ_API_KEY" },
    "Gemini": { provider: "openai-compatible", model: "gemini-3-flash", base_url: "https://generativelanguage.googleapis.com/v1beta/openai", api_key_env: "GEMINI_API_KEY" },
    "Ollama (local)": { provider: "openai-compatible", model: "qwen3-vl", base_url: "http://localhost:11434/v1", api_key_env: null },
  };

  const CUSTOM = "Other";
  const provider = $derived.by(() => {
    const p = cfg?.planner;
    if (!p) return CUSTOM;
    const same = ([, v]: [string, Partial<Config["planner"]>]) => v.provider === p.provider && (v.base_url || null) === (p.base_url || null);
    return Object.entries(presets).find(same)?.[0] ?? CUSTOM;
  });

  function keyNames(c: Config): string[] {
    return [...new Set([c.planner.api_key_env, c.fast.api_key_env, c.voice.stt.engine === "api" ? c.voice.stt.api_key_env : null].filter((k): k is string => !!k))];
  }

  async function refreshKeys() {
    if (!cfg) return;
    for (const k of keyNames(cfg)) keySet[k] = await api.hasSecret(k);
  }

  onMount(async () => {
    cfg = await api.getConfig();
    original = JSON.stringify(cfg);
    perms = await api.permissions();
    await refreshKeys();
    await refreshPrefs();
  });

  function applyPreset(name: string) {
    if (!cfg || !presets[name]) return;
    cfg.planner = { ...cfg.planner, ...presets[name] };
    refreshKeys();
  }

  /** A pasted key is kept as soon as the field is left: no Save to forget. */
  async function saveKey(name: string) {
    const value = keys[name]?.trim();
    if (!value) return;
    try {
      await api.setSecret(name, value);
      keys[name] = "";
      await refreshKeys();
    } catch (e) {
      saveError = `Key not saved: ${e}`;
    }
  }

  async function save() {
    if (!cfg) return;
    saveError = "";
    try {
      for (const [name, value] of Object.entries(keys)) {
        if (value.trim()) await api.setSecret(name, value.trim());
      }
      keys = {};
      await api.saveConfig($state.snapshot(cfg));
      original = JSON.stringify(cfg);
      await refreshKeys();
    } catch (e) {
      saveError = `Not saved: ${e}`;
    }
  }
</script>

{#snippet key(name: string, label: string)}
  <label>
    <span>{label}</span>
    <input
      type="password"
      autocomplete="off"
      placeholder={keySet[name] ? "Saved in the Keychain" : "Paste your key"}
      bind:value={keys[name]}
      onchange={() => saveKey(name)}
    />
  </label>
{/snippet}

{#snippet permission(label: string, granted: boolean)}
  <div class="item">
    <span>{label}</span>
    {#if granted}
      <span class="muted">Allowed</span>
    {:else}
      <button onclick={async () => { await api.requestPermissions(); perms = await api.permissions(); }}>Allow…</button>
    {/if}
  </div>
{/snippet}

{#if cfg}
  <main>
    <section>
      <h2>Model</h2>
      <div class="group">
        <label>
          <span>Provider</span>
          <select value={provider} onchange={(e) => applyPreset(e.currentTarget.value)}>
            {#each Object.keys(presets) as p (p)}<option>{p}</option>{/each}
            {#if provider === CUSTOM}<option>{CUSTOM}</option>{/if}
          </select>
        </label>
        {#if cfg.planner.api_key_env}{@render key(cfg.planner.api_key_env, "API key")}{/if}
        {#if cfg.planner.provider === "anthropic"}
          <label>
            <span>Thinking</span>
            <select bind:value={() => cfg?.planner.effort || "low", (v) => { if (cfg) cfg.planner.effort = v; }}>
              <option value="low">Low, fastest</option>
              <option value="medium">Medium</option>
              <option value="high">High, slowest</option>
            </select>
          </label>
        {/if}
      </div>
    </section>

    <section>
      <h2>General</h2>
      <div class="group">
        <label><span>Shortcut</span><input bind:value={cfg.ui.hotkey} /></label>
        <label><span>Listen when opened</span><input type="checkbox" class="switch" bind:checked={cfg.voice.enabled} /></label>
        <label><span>Ask before sending, deleting or paying</span><input type="checkbox" class="switch" bind:checked={cfg.safety.confirm_irreversible} /></label>
        <label>
          <span>Action speed</span>
          <select bind:value={cfg.agent.action_speed}>
            <option value="fast">Fast</option>
            <option value="balanced">Balanced</option>
            <option value="deliberate">Deliberate</option>
          </select>
        </label>
      </div>
    </section>

    {#if perms}
      <section>
        <h2>Permissions</h2>
        <div class="group">
          {@render permission("Accessibility", perms.accessibility)}
          {@render permission("Screen recording", perms.screen_recording)}
          {@render permission("Microphone", perms.microphone)}
        </div>
      </section>
    {/if}

    <section>
      <h2>Instructions</h2>
      <div class="group">
        <textarea rows="3" aria-label="Instructions" bind:value={cfg.agent.custom_instructions} placeholder="Use Apple Mail for email."></textarea>
      </div>
    </section>

    <section>
      <h2>Learned from your corrections</h2>
      <div class="group">
        {#if prefsError}
          <div class="item warn">{prefsError}</div>
        {:else if prefs.length === 0}
          <div class="item muted">Nothing yet. Correct the same thing twice and it is remembered.</div>
        {/if}
        {#each prefs as p (p.rule)}
          <div class="item">
            <span>{p.rule}{#if !p.learned}<small>Corrected once, not followed yet</small>{/if}</span>
            <button onclick={() => forget(p.rule)} aria-label={`Forget: ${p.rule}`}>Forget</button>
          </div>
        {/each}
      </div>
    </section>

    <details>
      <summary>Advanced</summary>
      <h2>Model</h2>
      <div class="group">
        <label>
          <span>Protocol</span>
          <select bind:value={cfg.planner.provider}>
            <option value="anthropic">Anthropic</option>
            <option value="openai-compatible">OpenAI-compatible</option>
          </select>
        </label>
        <label><span>Model</span><input bind:value={cfg.planner.model} /></label>
        <label><span>Address</span><input bind:value={cfg.planner.base_url} placeholder="Default" /></label>
        <label><span>Key name</span><input bind:value={cfg.planner.api_key_env} onchange={refreshKeys} placeholder="None" /></label>
        <label>
          <span>Screenshots</span>
          <select bind:value={cfg.agent.screenshots}>
            <option value="auto">When needed</option>
            <option value="always">Always</option>
            <option value="never">Never</option>
          </select>
        </label>
      </div>

      <h2>Voice</h2>
      <div class="group">
        <label><span>Hold the shortcut to talk</span><input type="checkbox" class="switch" bind:checked={cfg.ui.push_to_talk} /></label>
        <label>
          <span>Transcription</span>
          <select bind:value={cfg.voice.stt.engine} onchange={refreshKeys}>
            <option value="local">On this Mac</option>
            <option value="api">Online service</option>
          </select>
        </label>
        {#if cfg.voice.stt.engine === "api"}
          {#if cfg.voice.stt.api_key_env && cfg.voice.stt.api_key_env !== cfg.planner.api_key_env}
            {@render key(cfg.voice.stt.api_key_env, "API key")}
          {/if}
          <label><span>Address</span><input bind:value={cfg.voice.stt.base_url} /></label>
          <label><span>Model</span><input bind:value={cfg.voice.stt.model} /></label>
        {:else}
          <label><span>Model file</span><input bind:value={cfg.voice.stt.model_path} placeholder="Default" /></label>
        {/if}
        <label><span>Language</span><input bind:value={cfg.voice.stt.language} placeholder={cfg.voice.stt.engine === "api" ? "Automatic" : "Language of the Mac"} /></label>
      </div>

      <h2>Fast decisions (Jev)</h2>
      <div class="group">
        <label><span>Use Jev</span><input type="checkbox" class="switch" bind:checked={cfg.fast.enabled} /></label>
        {#if cfg.fast.enabled}
          {@render key(cfg.fast.api_key_env, "API key")}
          <label><span>Minimum confidence</span><input type="number" step="0.05" min="0.5" max="1" bind:value={cfg.fast.fast_path_min_confidence} /></label>
          <label><span>Timeout (ms)</span><input type="number" bind:value={cfg.fast.timeout_ms} /></label>
          <label><span>Ask the model at the same time<small>Faster, uses more tokens</small></span><input type="checkbox" class="switch" bind:checked={cfg.fast.speculate} /></label>
        {/if}
      </div>
    </details>
  </main>

  {#if dirty || saveError}
    <footer>
      <span class="warn">{saveError}</span>
      <button class="primary" onclick={save}>Save</button>
    </footer>
  {/if}
{/if}

<style>
  main {
    max-width: 480px;
    margin: 0 auto;
    padding: 20px 24px 72px;
  }
  h2 {
    font-size: 12px;
    font-weight: 500;
    color: var(--muted);
    margin: 22px 12px 6px;
  }
  section:first-child h2 {
    margin-top: 0;
  }
  .group {
    background: var(--group);
    border-radius: 12px;
    overflow: hidden;
  }
  label,
  .item {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 16px;
    min-height: 40px;
    padding: 4px 12px;
    box-sizing: border-box;
  }
  .group > * + * {
    border-top: 0.5px solid var(--line);
  }
  input:not([type="checkbox"]),
  select {
    border: none;
    outline: none;
    background: transparent;
    text-align: right;
    text-align-last: right;
    padding: 4px 0;
  }
  input:not([type="checkbox"]) {
    flex: 1;
    min-width: 0;
  }
  select {
    appearance: none;
    -webkit-appearance: none;
    padding-right: 16px;
    background: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 8 12' fill='none' stroke='%238a8a92' stroke-width='1.4' stroke-linecap='round' stroke-linejoin='round'%3E%3Cpath d='M1.5 4 4 1.5 6.5 4M1.5 8 4 10.5 6.5 8'/%3E%3C/svg%3E") right center / 8px no-repeat;
  }
  label:focus-within {
    box-shadow: inset 0 0 0 2px var(--accent);
    border-radius: 12px;
  }
  .switch {
    appearance: none;
    -webkit-appearance: none;
    outline: none;
    flex: none;
    margin: 0;
    width: 36px;
    height: 21px;
    border-radius: 11px;
    background: var(--off);
    transition: background 150ms;
  }
  .switch::before {
    content: "";
    display: block;
    width: 17px;
    height: 17px;
    margin: 2px;
    border-radius: 50%;
    background: #fff;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.25);
    transition: transform 150ms;
  }
  .switch:checked {
    background: #2f86ff;
  }
  .switch:checked::before {
    transform: translateX(15px);
  }
  textarea {
    display: block;
    width: 100%;
    box-sizing: border-box;
    border: none;
    outline: none;
    resize: none;
    background: transparent;
    padding: 10px 12px;
    line-height: 1.4;
  }
  ::placeholder {
    color: var(--muted);
    opacity: 0.8;
  }
  .muted,
  small {
    color: var(--muted);
  }
  small {
    display: block;
    font-size: 11px;
  }
  .warn {
    color: var(--warn);
  }
  summary {
    margin: 26px 12px 0;
    color: var(--muted);
  }
  footer {
    position: fixed;
    inset: auto 0 0;
    padding: 12px 24px;
    display: flex;
    justify-content: flex-end;
    align-items: center;
    gap: 14px;
    background: var(--page);
    border-top: 0.5px solid var(--line);
  }
</style>
